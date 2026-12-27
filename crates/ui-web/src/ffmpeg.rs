//! `HttpFfmpegBackend`: browser-side [`FfmpegBackend`] over the same-origin
//! `/api/v1/ffmpeg`, `/ffmpeg/scan`, `/ffmpeg/versions` and
//! `/ffmpeg/capabilities` endpoints.
//!
//! - `request_state` -> `GET /ffmpeg` (maps `resolved`/`custom_dirs`/
//!   `feature_assignments`/revision; a newer load supersedes an older one);
//!   failures emit `Failed{op:"state"}`;
//! - `scan(generation, dirs)` -> `POST /ffmpeg/scan {directories}`; only the
//!   latest requested generation is emitted (stale results are dropped);
//!   failures emit `ScanFinished{Failed}`;
//! - `save_versions` -> `PUT /ffmpeg/versions {custom_dirs,
//!   feature_assignments}` with `If-Match`; writes are serialized and pending
//!   saves are coalesced, unchanged settings send no request (`SavePlan::
//!   NoChanges`); success emits `VersionsSaved` and updates the cached state +
//!   revision; `409`/`422`/transport failures emit `Failed{op:"save_versions"}`
//!   without touching the cached server state;
//! - `request_capabilities` -> `GET /ffmpeg/capabilities?feature=<id>`; only
//!   the latest requested generation is emitted; failures emit
//!   `Capabilities{result: Err(reason)}` so the UI disables tools/probe/queue
//!   with a Chinese reason.
//!
//! The browser never scans local directories or probes local executables;
//! request/response DTO mapping and revision planning live in the pure
//! `core::ffmpeg` module (`tests/ffmpeg_model.rs`).

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard};

use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::settings::FfmpegVersionSettings;
use ffmpegfreeui_rs_platform_wasm::ffmpeg::{FfmpegCapabilities, FfmpegVersion};
use ffmpegfreeui_rs_platform_wasm::ffmpeg_versions::{FfmpegVersionEntry, VersionGroup};
use ffmpegfreeui_rs_ui::events::FfmpegVersionScanResult;
use ffmpegfreeui_rs_ui::remote::ffmpeg::{FfmpegBackend, FfmpegEvent, FfmpegStateData};
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, WebState};
use crate::core::ffmpeg::{
    self as model, CapabilitiesSnapshot, FfmpegModel, FfmpegStateSnapshot, SavePlan, ScanEntry,
    ScanGroup,
};
use crate::core::settings::parse_api_error;

struct Inner {
    model: FfmpegModel,
    events: VecDeque<FfmpegEvent>,
    /// One save request at a time so `If-Match` is serialized.
    save_in_flight: bool,
    /// Latest unsaved version settings waiting for the in-flight save.
    pending_save: Option<FfmpegVersionSettings>,
}

struct Shared {
    web: Arc<WebState>,
    inner: Mutex<Inner>,
}

/// Browser-side FFmpeg backend installed by the WebUI shell.
pub struct HttpFfmpegBackend {
    shared: Arc<Shared>,
}

enum SaveOutcome {
    Saved(FfmpegStateSnapshot),
    Failed(FfmpegEvent),
}

impl HttpFfmpegBackend {
    /// Create the backend around the shared browser session state.
    #[must_use]
    pub fn new(web: Arc<WebState>) -> Self {
        Self {
            shared: Arc::new(Shared {
                web,
                inner: Mutex::new(Inner {
                    model: FfmpegModel::new(),
                    events: VecDeque::new(),
                    save_in_flight: false,
                    pending_save: None,
                }),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.shared
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_shared(shared: &Shared) -> MutexGuard<'_, Inner> {
        shared
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn start_save(shared: Arc<Shared>) {
        let request = {
            let mut inner = Self::lock_shared(&shared);
            if inner.save_in_flight {
                return;
            }
            let Some(settings) = inner.pending_save.take() else {
                return;
            };
            match inner.model.save_plan(&settings) {
                SavePlan::Request(request) => {
                    // Advancing the state-load generation drops any GET /ffmpeg
                    // issued before this save; the PUT response becomes the
                    // authoritative new baseline.
                    inner.model.begin_save();
                    inner.save_in_flight = true;
                    request
                }
                SavePlan::NoChanges => return,
                SavePlan::NotLoaded => {
                    inner.events.push_back(FfmpegEvent::Failed {
                        op: "save_versions".to_owned(),
                        message: "保存 FFmpeg 版本设置失败：FFmpeg 状态尚未加载完成，请稍后重试"
                            .to_owned(),
                    });
                    return;
                }
            }
        };
        spawn_local(async move {
            let outcome = Self::run_save(Arc::clone(&shared), request).await;
            Self::apply_save_outcome(shared, outcome);
        });
    }

    async fn run_save(
        shared: Arc<Shared>,
        request: crate::core::queue::HttpRequest,
    ) -> Option<SaveOutcome> {
        let headers: Vec<(&str, &str)> = request
            .if_match
            .as_deref()
            .map(|value| vec![("If-Match", value)])
            .unwrap_or_default();
        let result = api::request_with_headers(
            &shared.web,
            request.method,
            &request.path,
            request.body.as_deref(),
            &headers,
        )
        .await;
        if !shared.web.is_authenticated() {
            return None;
        }
        Some(match result {
            Ok(response) if response.is_success() => {
                match model::parse_state_response(&response.text) {
                    Ok(snapshot) => SaveOutcome::Saved(snapshot),
                    Err(message) => SaveOutcome::Failed(FfmpegEvent::Failed {
                        op: "save_versions".to_owned(),
                        message: ffmpegfreeui_rs_ui::components::notice::ffmpeg_save_failure(
                            &message,
                        ),
                    }),
                }
            }
            Ok(response) => SaveOutcome::Failed(
                model::map_save_failure(response.status, &response.text)
                    .into_event("save_versions"),
            ),
            Err(error) => SaveOutcome::Failed(FfmpegEvent::Failed {
                op: "save_versions".to_owned(),
                message: format!("保存 FFmpeg 版本设置失败：{error}"),
            }),
        })
    }

    fn apply_save_outcome(shared: Arc<Shared>, outcome: Option<SaveOutcome>) {
        let mut retry_pending = false;
        {
            let mut inner = Self::lock_shared(&shared);
            inner.save_in_flight = false;
            match outcome {
                Some(SaveOutcome::Saved(snapshot)) => {
                    let event = inner.model.apply_saved(snapshot);
                    inner.events.push_back(event);
                    retry_pending = true;
                }
                Some(SaveOutcome::Failed(event)) => {
                    // Do not auto-retry a failed save (409/422/network): the
                    // user sees the Chinese error and can refresh/retry.
                    inner.pending_save = None;
                    inner.events.push_back(event);
                }
                None => {
                    // Session expired: drop queued edits; the shell returns to
                    // login and reloads FFmpeg state after re-authentication.
                    inner.pending_save = None;
                }
            }
        }
        if retry_pending && shared.web.is_authenticated() {
            Self::start_save(shared);
        }
    }
}

fn to_platform_entry(entry: ScanEntry) -> FfmpegVersionEntry {
    FfmpegVersionEntry {
        folder: entry.folder,
        group: match entry.group {
            ScanGroup::CurrentDir => VersionGroup::CurrentDir,
            ScanGroup::Environment => VersionGroup::Environment,
            ScanGroup::Custom => VersionGroup::Custom,
        },
        version: entry.version,
        components: entry.components,
        shared: entry.shared,
        available: entry.available,
    }
}

fn parse_version_line(line: &str) -> FfmpegVersion {
    let token: String = line
        .chars()
        .skip_while(|ch| !ch.is_ascii_digit())
        .take_while(|ch| ch.is_ascii_digit() || *ch == '.')
        .collect();
    if token.is_empty() {
        return FfmpegVersion::nightly(line.trim().to_owned());
    }
    let mut numbers = token
        .split('.')
        .map(|part| part.parse::<u32>().unwrap_or(0));
    FfmpegVersion::new(
        numbers.next().unwrap_or(0),
        numbers.next().unwrap_or(0),
        numbers.next().unwrap_or(0),
    )
}

fn to_platform_capabilities(snapshot: CapabilitiesSnapshot) -> FfmpegCapabilities {
    let raw_version = if snapshot.version.trim().is_empty() {
        String::new()
    } else if snapshot.version.trim_start().starts_with("ffmpeg version") {
        snapshot.version.trim().to_owned()
    } else {
        format!("ffmpeg version {}", snapshot.version.trim())
    };
    FfmpegCapabilities {
        version: parse_version_line(&snapshot.version),
        raw_version,
        encoders: snapshot.encoders.into_iter().collect::<HashSet<_>>(),
        filters: snapshot.filters.into_iter().collect::<HashSet<_>>(),
        hwaccels: snapshot.hwaccels.into_iter().collect::<HashSet<_>>(),
        formats: snapshot.formats.into_iter().collect::<HashSet<_>>(),
        // The server does not expose a probe timestamp in `/ffmpeg/capabilities`;
        // 0 means "unknown" in the UI.
        probed_at: 0,
        executable: PathBuf::from(snapshot.ffmpeg),
    }
}

impl FfmpegBackend for HttpFfmpegBackend {
    fn request_state(&self) {
        if !self.shared.web.is_authenticated() {
            return;
        }
        let seq = {
            let mut inner = self.lock();
            inner.model.begin_state_request()
        };
        let request = model::state_request();
        let shared = Arc::clone(&self.shared);
        spawn_local(async move {
            let result = api::request(
                &shared.web,
                request.method,
                &request.path,
                request.body.as_deref(),
            )
            .await;
            if !shared.web.is_authenticated() {
                return;
            }
            let event = match result {
                Ok(response) if response.is_success() => {
                    match model::parse_state_response(&response.text) {
                        Ok(snapshot) => {
                            let mut inner = Self::lock_shared(&shared);
                            if !inner.model.accept_state_request(seq) {
                                return;
                            }
                            let event = inner.model.apply_state(snapshot);
                            inner.events.push_back(event);
                            return;
                        }
                        Err(message) => FfmpegEvent::Failed {
                            op: "state".to_owned(),
                            message: format!("加载 FFmpeg 状态失败：{message}"),
                        },
                    }
                }
                Ok(response) => {
                    let message = parse_api_error(response.status, &response.text).message;
                    FfmpegEvent::Failed {
                        op: "state".to_owned(),
                        message: format!("加载 FFmpeg 状态失败：{message}"),
                    }
                }
                Err(error) => FfmpegEvent::Failed {
                    op: "state".to_owned(),
                    message: format!("加载 FFmpeg 状态失败：{error}"),
                },
            };
            let mut inner = Self::lock_shared(&shared);
            if !inner.model.accept_state_request(seq) {
                return;
            }
            inner.events.push_back(event);
        });
    }

    fn scan(&self, generation: u64, dirs: &[String]) {
        if !self.shared.web.is_authenticated() {
            return;
        }
        {
            let mut inner = self.lock();
            inner.model.begin_scan(generation);
        }
        let request = model::scan_request(dirs);
        let shared = Arc::clone(&self.shared);
        spawn_local(async move {
            let result = api::request(
                &shared.web,
                request.method,
                &request.path,
                request.body.as_deref(),
            )
            .await;
            if !shared.web.is_authenticated() {
                return;
            }
            let scan_result = match result {
                Ok(response) if response.is_success() => {
                    match model::parse_scan_response(&response.text) {
                        Ok(entries) => FfmpegVersionScanResult::Entries(
                            entries.into_iter().map(to_platform_entry).collect(),
                        ),
                        Err(message) => FfmpegVersionScanResult::Failed(
                            model::strip_scan_error_prefix(&message),
                        ),
                    }
                }
                Ok(response) => {
                    let message = parse_api_error(response.status, &response.text).message;
                    FfmpegVersionScanResult::Failed(model::strip_scan_error_prefix(&message))
                }
                Err(error) => {
                    FfmpegVersionScanResult::Failed(model::strip_scan_error_prefix(&error))
                }
            };
            let mut inner = Self::lock_shared(&shared);
            if !inner.model.accept_scan(generation) {
                return;
            }
            inner.events.push_back(FfmpegEvent::ScanFinished {
                generation,
                result: scan_result,
            });
        });
    }

    fn save_versions(&self, settings: &FfmpegVersionSettings) {
        if !self.shared.web.is_authenticated() {
            return;
        }
        {
            let mut inner = self.lock();
            inner.pending_save = Some(settings.clone());
        }
        Self::start_save(Arc::clone(&self.shared));
    }

    fn request_capabilities(&self, feature: FfmpegFeature, generation: u64) {
        if !self.shared.web.is_authenticated() {
            return;
        }
        {
            let mut inner = self.lock();
            inner.model.begin_capabilities(generation);
        }
        let request = model::capabilities_request(feature);
        let shared = Arc::clone(&self.shared);
        spawn_local(async move {
            let result = api::request(
                &shared.web,
                request.method,
                &request.path,
                request.body.as_deref(),
            )
            .await;
            if !shared.web.is_authenticated() {
                return;
            }
            let outcome: Result<FfmpegCapabilities, String> = match result {
                Ok(response) if response.is_success() => {
                    match model::parse_capabilities_response(&response.text) {
                        Ok(snapshot) => Ok(to_platform_capabilities(snapshot)),
                        Err(message) => Err(message),
                    }
                }
                Ok(response) => Err(parse_api_error(response.status, &response.text).message),
                Err(error) => Err(format!("探测 FFmpeg 能力失败：{error}")),
            };
            let mut inner = Self::lock_shared(&shared);
            if !inner.model.accept_capabilities(generation) {
                return;
            }
            inner.events.push_back(FfmpegEvent::Capabilities {
                generation,
                result: outcome,
            });
        });
    }

    fn state(&self) -> Option<FfmpegStateData> {
        self.lock().model.state().cloned()
    }

    fn take_events(&self) -> Vec<FfmpegEvent> {
        self.lock().events.drain(..).collect()
    }

    fn sync_settings_revision(&self, revision: &str) {
        self.sync_settings_model(|model| model.sync_settings_revision(revision));
    }

    fn sync_settings_baseline(&self, revision: &str, settings: &FfmpegVersionSettings) {
        self.sync_settings_model(|model| model.sync_settings_baseline(revision, settings));
    }
}

impl HttpFfmpegBackend {
    /// Apply a settings-revision synchronization to the model. Synchronization
    /// invalidates in-flight `GET /ffmpeg` responses; if no server state is
    /// loaded yet, immediately start a fresh state load so the UI still gets a
    /// state (and the latest revision) instead of being left unloaded.
    fn sync_settings_model(&self, update: impl FnOnce(&mut FfmpegModel)) {
        let need_fresh_state = {
            let mut inner = self.lock();
            let need_fresh_state = inner.model.state().is_none();
            update(&mut inner.model);
            need_fresh_state
        };
        if need_fresh_state {
            self.request_state();
        }
    }
}
