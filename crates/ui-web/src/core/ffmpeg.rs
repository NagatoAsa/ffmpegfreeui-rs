//! Pure FFmpeg backend model for the browser WebUI.
//!
//! The browser never scans local directories or probes local executables. The
//! service exposes the version/feature state, scan, save and capability
//! endpoints; this module maps their DTOs/requests/errors into the
//! target-independent model used by `crates/ui-web/src/ffmpeg.rs`
//! (`HttpFfmpegBackend`).
//!
//! - `GET /api/v1/ffmpeg` -> [`FfmpegStateSnapshot`] (`custom_dirs`,
//!   `feature_assignments`, 8-feature `resolved` table, `revision`); a missing
//!   or blank revision is rejected;
//! - `POST /api/v1/ffmpeg/scan` `{directories}` -> [`ScanEntry`] list (only the
//!   latest requested generation is accepted; stale generations are dropped);
//! - `PUT /api/v1/ffmpeg/versions` sends the explicit `custom_dirs` and
//!   feature assignments with `If-Match: <current revision>`; unknown feature
//!   keys and blank assignments are never submitted; `409`/`422` map to
//!   Chinese failure events and never update the cached server state;
//! - `GET /api/v1/ffmpeg/capabilities?feature=<id>` -> [`CapabilitiesSnapshot`]
//!   (including the VMAF model fields used by later tasks); the 8-feature
//!   selection is a query parameter (`primary_encode` default on the server).
//!
//! Platform-specific conversions (e.g. `FfmpegVersionEntry`/`FfmpegCapabilities`
//! types living in `platform-wasm`) stay in the wasm adapter, so this module is
//! compiled and unit-tested natively (`tests/ffmpeg_model.rs`).

use std::collections::BTreeMap;
use std::path::PathBuf;

use ffmpegfreeui_rs_core::ffmpeg::{
    ALL_FFMPEG_FEATURES, FeaturePrograms, FeatureProgramsTable, FfmpegComponent, FfmpegFeature,
};
use ffmpegfreeui_rs_core::settings::FfmpegVersionSettings;
use ffmpegfreeui_rs_ui::remote::ffmpeg::{FfmpegEvent, FfmpegStateData};
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::core::queue::HttpRequest;
use crate::core::settings::parse_api_error;

/// `GET /api/v1/ffmpeg` (current settings + 8-feature resolved paths + revision).
pub const FFMPEG_PATH: &str = "/api/v1/ffmpeg";
/// `POST /api/v1/ffmpeg/scan` (server-side version scan, does not write settings).
pub const FFMPEG_SCAN_PATH: &str = "/api/v1/ffmpeg/scan";
/// `PUT /api/v1/ffmpeg/versions` (revisioned version/feature settings).
pub const FFMPEG_VERSIONS_PATH: &str = "/api/v1/ffmpeg/versions";
/// `GET /api/v1/ffmpeg/capabilities` (`?feature=<stable id>`).
pub const FFMPEG_CAPABILITIES_PATH: &str = "/api/v1/ffmpeg/capabilities";

/// Parsed `GET /ffmpeg` / `PUT /ffmpeg/versions` body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegStateSnapshot {
    /// Mapped UI state (`resolved`, `custom_dirs`, `feature_assignments`).
    pub data: FfmpegStateData,
    /// Settings revision used as `If-Match` for the next save.
    pub revision: String,
}

#[derive(Debug, Deserialize)]
struct FfmpegStateDto {
    #[serde(default)]
    custom_dirs: Vec<String>,
    #[serde(default)]
    feature_assignments: BTreeMap<String, String>,
    #[serde(default)]
    resolved: Vec<FfmpegResolvedDto>,
    #[serde(default)]
    revision: String,
}

#[derive(Debug, Deserialize)]
struct FfmpegResolvedDto {
    #[serde(default)]
    feature: String,
    #[serde(default)]
    ffmpeg: String,
    #[serde(default)]
    ffprobe: String,
}

/// Parse a `GET /ffmpeg` or `PUT /ffmpeg/versions` body.
///
/// The revision is required (it is the `If-Match` token of the next save). The
/// resolved table is initialized with empty paths, so an empty `resolved` list
/// (or entries with empty paths) maps to "no FFmpeg available" instead of a
/// fabricated local path.
///
/// # Errors
/// Returns a Chinese message when the body is malformed or lacks a revision.
pub fn parse_state_response(text: &str) -> Result<FfmpegStateSnapshot, String> {
    let dto: FfmpegStateDto =
        serde_json::from_str(text).map_err(|error| format!("FFmpeg 状态响应解析失败：{error}"))?;
    let revision = dto.revision.trim();
    if revision.is_empty() {
        return Err("FFmpeg 状态响应缺少 revision".to_owned());
    }
    let mut resolved = FeatureProgramsTable::all_same(PathBuf::new(), PathBuf::new());
    for item in dto.resolved {
        let Some(feature) = FfmpegFeature::from_id(&item.feature) else {
            continue;
        };
        resolved.set(
            feature,
            FeaturePrograms {
                ffmpeg: resolved_executable_path(&item.ffmpeg),
                ffprobe: resolved_executable_path(&item.ffprobe),
            },
        );
    }
    Ok(FfmpegStateSnapshot {
        data: FfmpegStateData {
            resolved,
            custom_dirs: dto.custom_dirs,
            feature_assignments: dto.feature_assignments,
        },
        revision: revision.to_owned(),
    })
}

/// Normalize a server-resolved executable path.
///
/// When the service finds no executable it resolves the bare component name
/// (`ffmpeg`/`ffprobe`), which is not a usable file path; treat empty and
/// bare component names as "not resolved" (empty) so the browser shows the
/// no-FFmpeg guidance instead of claiming a path exists.
fn resolved_executable_path(raw: &str) -> PathBuf {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !(trimmed.contains('/') || trimmed.contains('\\')) {
        PathBuf::new()
    } else {
        PathBuf::from(trimmed)
    }
}

/// Scan source group (mirrors `platform::ffmpeg_versions::VersionGroup`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanGroup {
    /// Current directory / executable directory.
    CurrentDir,
    /// PATH / environment.
    Environment,
    /// User configured directory.
    Custom,
}

/// One scanned directory entry (mirrors `FfmpegVersionEntry` without the
/// platform type so this module is natively testable).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanEntry {
    /// Normalized folder path.
    pub folder: String,
    /// Source group.
    pub group: ScanGroup,
    /// Version token (`None` when unreadable).
    pub version: Option<String>,
    /// Present components.
    pub components: Vec<FfmpegComponent>,
    /// Shared build flag.
    pub shared: bool,
    /// Whether the entry is usable.
    pub available: bool,
}

#[derive(Debug, Deserialize)]
struct FfmpegScanResponseDto {
    #[serde(default)]
    entries: Vec<FfmpegScanEntryDto>,
}

#[derive(Debug, Deserialize)]
struct FfmpegScanEntryDto {
    #[serde(default)]
    folder: String,
    #[serde(default)]
    group: String,
    #[serde(default)]
    version: Option<String>,
    #[serde(default)]
    components: Vec<String>,
    #[serde(default)]
    shared: bool,
    #[serde(default)]
    available: bool,
}

/// Parse a `POST /ffmpeg/scan` response `{entries}`.
///
/// # Errors
/// Returns a Chinese message when the body is malformed.
pub fn parse_scan_response(text: &str) -> Result<Vec<ScanEntry>, String> {
    let dto: FfmpegScanResponseDto =
        serde_json::from_str(text).map_err(|error| format!("FFmpeg 扫描响应解析失败：{error}"))?;
    Ok(dto
        .entries
        .into_iter()
        .map(|entry| ScanEntry {
            folder: entry.folder,
            group: match entry.group.as_str() {
                "current_dir" => ScanGroup::CurrentDir,
                "custom" => ScanGroup::Custom,
                _ => ScanGroup::Environment,
            },
            version: entry.version,
            components: entry
                .components
                .into_iter()
                .filter_map(|name| match name.as_str() {
                    "ffmpeg" => Some(FfmpegComponent::Ffmpeg),
                    "ffprobe" => Some(FfmpegComponent::Ffprobe),
                    "ffplay" => Some(FfmpegComponent::Ffplay),
                    _ => None,
                })
                .collect(),
            shared: entry.shared,
            available: entry.available,
        })
        .collect())
}

/// Parsed `GET /ffmpeg/capabilities` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilitiesSnapshot {
    /// Feature stable id (server default `primary_encode`).
    pub feature: String,
    /// FFmpeg executable path used for probing.
    pub ffmpeg: String,
    /// Raw `ffmpeg -version` line.
    pub version: String,
    /// Available encoders.
    pub encoders: Vec<String>,
    /// Available filters.
    pub filters: Vec<String>,
    /// Hardware accelerators.
    pub hwaccels: Vec<String>,
    /// Container formats.
    pub formats: Vec<String>,
    /// Scanned libvmaf model names.
    pub vmaf_models: Vec<String>,
    /// Whether libvmaf HDR (zimg) is supported.
    pub vmaf_hdr: bool,
    /// Whether libvmaf CUDA is supported.
    pub vmaf_cuda: bool,
}

#[derive(Debug, Deserialize)]
struct CapabilitiesDto {
    #[serde(default)]
    feature: String,
    #[serde(default)]
    ffmpeg: String,
    #[serde(default)]
    version: String,
    #[serde(default)]
    encoders: Vec<String>,
    #[serde(default)]
    filters: Vec<String>,
    #[serde(default)]
    hwaccels: Vec<String>,
    #[serde(default)]
    formats: Vec<String>,
    #[serde(default)]
    vmaf_models: Vec<String>,
    #[serde(default)]
    vmaf_hdr: bool,
    #[serde(default)]
    vmaf_cuda: bool,
}

/// Parse a `GET /ffmpeg/capabilities` response.
///
/// # Errors
/// Returns a Chinese message when the body is malformed.
pub fn parse_capabilities_response(text: &str) -> Result<CapabilitiesSnapshot, String> {
    let dto: CapabilitiesDto =
        serde_json::from_str(text).map_err(|error| format!("FFmpeg 能力响应解析失败：{error}"))?;
    Ok(CapabilitiesSnapshot {
        feature: dto.feature,
        ffmpeg: dto.ffmpeg,
        version: dto.version,
        encoders: dto.encoders,
        filters: dto.filters,
        hwaccels: dto.hwaccels,
        formats: dto.formats,
        vmaf_models: dto.vmaf_models,
        vmaf_hdr: dto.vmaf_hdr,
        vmaf_cuda: dto.vmaf_cuda,
    })
}

fn bare_request(method: &'static str, path: impl Into<String>) -> HttpRequest {
    HttpRequest {
        method,
        path: path.into(),
        body: None,
        csrf: false,
        if_match: None,
    }
}

/// `GET /api/v1/ffmpeg` (current state/revision).
#[must_use]
pub fn state_request() -> HttpRequest {
    bare_request("GET", FFMPEG_PATH)
}

/// `POST /api/v1/ffmpeg/scan` with explicit `directories` (empty = server
/// default candidates).
#[must_use]
pub fn scan_request(dirs: &[String]) -> HttpRequest {
    HttpRequest {
        method: "POST",
        path: FFMPEG_SCAN_PATH.to_owned(),
        body: Some(json!({ "directories": dirs }).to_string()),
        csrf: true,
        if_match: None,
    }
}

/// `GET /api/v1/ffmpeg/capabilities?feature=<stable id>`.
#[must_use]
pub fn capabilities_request(feature: FfmpegFeature) -> HttpRequest {
    bare_request(
        "GET",
        format!("{FFMPEG_CAPABILITIES_PATH}?feature={}", feature.id()),
    )
}

fn trimmed_custom_dirs(settings: &FfmpegVersionSettings) -> Vec<String> {
    let mut dirs = Vec::with_capacity(settings.custom_dirs.len());
    for raw in &settings.custom_dirs {
        let dir = raw.trim();
        if dir.is_empty() || dirs.iter().any(|existing| existing == dir) {
            continue;
        }
        dirs.push(dir.to_owned());
    }
    dirs
}

fn explicit_assignments(settings: &FfmpegVersionSettings) -> BTreeMap<String, String> {
    let mut assignments = BTreeMap::new();
    for feature in ALL_FFMPEG_FEATURES {
        if let Some(dir) = settings.assigned_dir(feature) {
            let dir = dir.trim();
            if !dir.is_empty() {
                assignments.insert(feature.id().to_owned(), dir.to_owned());
            }
        }
    }
    assignments
}

/// `PUT /api/v1/ffmpeg/versions` with `custom_dirs`/`feature_assignments` and
/// `If-Match: <revision>`.
#[must_use]
pub fn versions_request(revision: &str, settings: &FfmpegVersionSettings) -> HttpRequest {
    let mut assignments = Map::new();
    for (feature, dir) in explicit_assignments(settings) {
        assignments.insert(feature, Value::String(dir));
    }
    let body = json!({
        "custom_dirs": trimmed_custom_dirs(settings),
        "feature_assignments": assignments,
    });
    HttpRequest {
        method: "PUT",
        path: FFMPEG_VERSIONS_PATH.to_owned(),
        body: Some(body.to_string()),
        csrf: true,
        if_match: Some(revision.to_owned()),
    }
}

/// A save plan against the cached server baseline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SavePlan {
    /// Send this `PUT /ffmpeg/versions` request.
    Request(HttpRequest),
    /// The local settings match the loaded server baseline: send nothing.
    NoChanges,
    /// No server state/revision is loaded yet: report an explicit failure
    /// instead of guessing `If-Match`.
    NotLoaded,
}

/// Failure mapping for `PUT /ffmpeg/versions`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveFailure {
    /// HTTP 409 (`details.current_revision`).
    Conflict {
        /// Current server revision.
        current_revision: String,
    },
    /// HTTP 422 (`details.field`/`details.reason`).
    FieldError {
        /// `details.field`.
        field: String,
        /// Chinese message.
        message: String,
    },
    /// Any other status/transport failure.
    Failed {
        /// Chinese message.
        message: String,
    },
}

impl SaveFailure {
    /// Convert to the backend failure event for `op` (`save_versions`).
    #[must_use]
    pub fn into_event(self, op: &str) -> FfmpegEvent {
        match self {
            Self::Conflict { current_revision } => {
                let message = if current_revision.trim().is_empty() {
                    "保存 FFmpeg 版本设置失败：FFmpeg 版本设置已被其他会话修改，请刷新后重试"
                        .to_owned()
                } else {
                    format!(
                        "保存 FFmpeg 版本设置失败：FFmpeg 版本设置已被其他会话修改，请刷新后重试（当前版本：{}）",
                        truncate_revision(&current_revision)
                    )
                };
                FfmpegEvent::Failed {
                    op: op.to_owned(),
                    message,
                }
            }
            Self::FieldError { message, .. } => FfmpegEvent::Failed {
                op: op.to_owned(),
                message: ffmpegfreeui_rs_ui::components::notice::ffmpeg_save_failure(&message),
            },
            Self::Failed { message } => FfmpegEvent::Failed {
                op: op.to_owned(),
                message: ffmpegfreeui_rs_ui::components::notice::ffmpeg_save_failure(&message),
            },
        }
    }
}

fn truncate_revision(revision: &str) -> String {
    let mut out: String = revision.chars().take(12).collect();
    if revision.chars().count() > 12 {
        out.push('…');
    }
    out
}

/// Map a non-2xx `PUT /ffmpeg/versions` response to a failure (`409` conflict,
/// `422` field error, everything else failed).
#[must_use]
pub fn map_save_failure(status: u16, text: &str) -> SaveFailure {
    let info = parse_api_error(status, text);
    match status {
        409 => SaveFailure::Conflict {
            current_revision: info.current_revision.unwrap_or_default(),
        },
        422 => {
            let field = info.field.unwrap_or_default();
            let message = if !info.message.is_empty() {
                info.message
            } else if let Some(reason) = info.reason {
                ffmpegfreeui_rs_ui::components::notice::invalid_setting_value(&field, &reason)
            } else {
                ffmpegfreeui_rs_ui::components::notice::setting_validation_failed(&field)
            };
            SaveFailure::FieldError { field, message }
        }
        _ => SaveFailure::Failed {
            message: info.message,
        },
    }
}

/// Remove the server's `扫描 FFmpeg 版本失败：` prefix before the UI state
/// machine adds it (avoid doubling the prefix).
#[must_use]
pub fn strip_scan_error_prefix(message: &str) -> String {
    message
        .strip_prefix("扫描 FFmpeg 版本失败：")
        .unwrap_or(message)
        .to_owned()
}

/// Client-side cache/model for the FFmpeg backend.
#[derive(Debug, Clone, Default)]
pub struct FfmpegModel {
    state: Option<FfmpegStateData>,
    revision: Option<String>,
    latest_scan_generation: Option<u64>,
    latest_capabilities_generation: Option<u64>,
    /// Latest `GET /ffmpeg` request sequence; saves advance it so a GET
    /// issued before/during a save cannot overwrite the saved baseline.
    state_request_seq: u64,
}

impl FfmpegModel {
    /// Empty model (no server state loaded yet).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Last loaded server state.
    #[must_use]
    pub fn state(&self) -> Option<&FfmpegStateData> {
        self.state.as_ref()
    }

    /// Last loaded server revision (`If-Match` for the next save).
    #[must_use]
    pub fn revision(&self) -> Option<&str> {
        self.revision.as_deref()
    }

    /// Whether a state snapshot + revision are loaded.
    #[must_use]
    pub fn is_loaded(&self) -> bool {
        self.state.is_some() && self.revision.is_some()
    }

    /// Apply a `GET /ffmpeg` response and emit `State`.
    pub fn apply_state(&mut self, snapshot: FfmpegStateSnapshot) -> FfmpegEvent {
        self.state = Some(snapshot.data.clone());
        self.revision = Some(snapshot.revision);
        FfmpegEvent::State {
            data: snapshot.data,
        }
    }

    /// Apply a successful `PUT /ffmpeg/versions` response and emit
    /// `VersionsSaved`.
    pub fn apply_saved(&mut self, snapshot: FfmpegStateSnapshot) -> FfmpegEvent {
        self.state = Some(snapshot.data.clone());
        self.revision = Some(snapshot.revision);
        // The save response is the authoritative new baseline; any state load
        // that started before it completed is stale.
        self.begin_save();
        FfmpegEvent::VersionsSaved {
            data: snapshot.data,
        }
    }

    /// Synchronize the cached revision after a settings save/self-recovery
    /// (`SettingsEvent::{Saved,SelfRecovery}`) without emitting any event or
    /// touching the cached FFmpeg state (local unsaved edits stay untouched).
    pub fn sync_settings_revision(&mut self, revision: &str) {
        let revision = revision.trim();
        if !revision.is_empty() {
            self.revision = Some(revision.to_owned());
        }
        // A GET /ffmpeg issued before this settings revision update could
        // return the old revision and overwrite the synchronized baseline.
        self.invalidate_state_requests();
    }

    /// Synchronize the revision and the FFmpeg-settings baseline after a
    /// settings snapshot (`SettingsEvent::{Loaded,Saved}`).
    ///
    /// Only the cached server baseline is updated; the UI's local (possibly
    /// unsaved) edits are not touched and no event is emitted.
    pub fn sync_settings_baseline(&mut self, revision: &str, settings: &FfmpegVersionSettings) {
        self.sync_settings_revision(revision);
        if let Some(state) = self.state.as_mut() {
            state.custom_dirs = trimmed_custom_dirs(settings);
            state.feature_assignments = explicit_assignments(settings);
        }
    }

    /// Record the start of a state (`GET /ffmpeg`) request.
    pub fn begin_state_request(&mut self) -> u64 {
        self.state_request_seq = self.state_request_seq.wrapping_add(1);
        self.state_request_seq
    }

    /// Whether a `GET /ffmpeg` response for `seq` is still current.
    #[must_use]
    pub fn accept_state_request(&self, seq: u64) -> bool {
        self.state_request_seq == seq
    }

    /// Advance the state-request generation, invalidating all in-flight
    /// `GET /ffmpeg` responses.
    pub fn invalidate_state_requests(&mut self) {
        self.state_request_seq = self.state_request_seq.wrapping_add(1);
    }

    /// Advance the state-request generation at the start of a save.
    pub fn begin_save(&mut self) {
        self.invalidate_state_requests();
    }

    /// Plan a save against the cached baseline/revision.
    #[must_use]
    pub fn save_plan(&self, settings: &FfmpegVersionSettings) -> SavePlan {
        let (Some(state), Some(revision)) = (&self.state, &self.revision) else {
            return SavePlan::NotLoaded;
        };
        if trimmed_custom_dirs(settings) == state.custom_dirs
            && explicit_assignments(settings) == state.feature_assignments
        {
            return SavePlan::NoChanges;
        }
        SavePlan::Request(versions_request(revision, settings))
    }

    /// Record the latest requested scan generation.
    pub fn begin_scan(&mut self, generation: u64) {
        self.latest_scan_generation = Some(generation);
    }

    /// Whether a scan result for `generation` is still current.
    #[must_use]
    pub fn accept_scan(&self, generation: u64) -> bool {
        self.latest_scan_generation == Some(generation)
    }

    /// Record the latest requested capability generation.
    pub fn begin_capabilities(&mut self, generation: u64) {
        self.latest_capabilities_generation = Some(generation);
    }

    /// Whether a capability result for `generation` is still current.
    #[must_use]
    pub fn accept_capabilities(&self, generation: u64) -> bool {
        self.latest_capabilities_generation == Some(generation)
    }
}
