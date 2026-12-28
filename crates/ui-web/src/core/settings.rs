//! Pure settings-backend model for the browser WebUI (`/api/v1/settings`,
//! `/api/v1/queue/recovery`).
//!
//! The browser settings backend never writes local `Settings.json`:
//! - `ui.*` preferences live only in `localStorage` (`ffmpegfreeui.web.ui.v1`);
//! - queue fields (except `self_recovery_enabled`, which uses
//!   `/queue/recovery`) and Web-effective behavior fields are submitted with a
//!   whitelist-only diff + `If-Match` revision;
//! - desktop-only behavior fields (`play_finished_sound`,
//!   `system_state_while_running`) are read-only on the Web and never
//!   submitted; removed dead behavior settings are not part of the model;
//! - the Web has no "delete to recycle bin" option: a legacy
//!   `failed_output_delete = recycle_bin` (0) is treated as `permanently` (1)
//!   on load/display/save and a PATCH never submits 0;
//! - `409` reports the server's current revision and triggers a `GET /settings`
//!   reload (the local baseline/revision follow the reload; unsaved edits are
//!   not auto-submitted); `422` maps the field + Chinese message;
//! - network/500 failures leave the last good baseline/revision untouched.
//!
//! `crates/ui-web/src/settings.rs` (wasm-only `HttpSettingsBackend`) is a thin
//! transport wrapper around this module; `tests/settings_model.rs` covers it.

use ffmpegfreeui_rs_core::settings::Settings;
use ffmpegfreeui_rs_ui::remote::settings::SettingsEvent;
use serde::Deserialize;
use serde_json::{Map, Value, json};

use crate::core::queue::{HttpRequest, self_recovery_request};

/// `GET/PATCH /settings` endpoint.
pub const SETTINGS_PATH: &str = "/api/v1/settings";
/// `GET/PUT /queue/recovery` endpoint.
pub const QUEUE_RECOVERY_PATH: &str = "/api/v1/queue/recovery";
/// `localStorage` key for browser-local UI preferences (never secrets).
pub const LOCAL_UI_PREFS_KEY: &str = "ffmpegfreeui.web.ui.v1";

/// Fixed Chinese message shown when a save hits HTTP 409: the settings were
/// changed by another session; the server settings are reloaded and unsaved
/// local edits are lost (never auto-overwritten).
pub const SETTINGS_CONFLICT_MESSAGE: &str =
    "设置已被其他会话修改，已重新加载设置；未保存的修改已丢失";

/// Writable `queue.*` fields (PATCH whitelist minus `self_recovery_enabled`).
pub const QUEUE_PATCH_FIELDS: [&str; 8] = [
    "concurrency",
    "auto_start",
    "refresh_interval_ms",
    "log_keep",
    "progress_log_keep",
    "show_latest_log",
    "log_performance",
    "processor_affinity",
];

/// Behavior fields that take effect on the Web (and are on the PATCH whitelist).
pub const WEB_BEHAVIOR_PATCH_FIELDS: [&str; 2] = ["failed_output_delete", "task_name_obfuscation"];

/// Desktop-only behavior fields: read-only on the Web, never submitted.
pub const DESKTOP_ONLY_BEHAVIOR_FIELDS: [&str; 2] =
    ["play_finished_sound", "system_state_while_running"];

/// Parsed `GET/PATCH /settings` response (`{settings, revision}`).
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsSnapshot {
    /// Server settings (full core `Settings` JSON).
    pub settings: Settings,
    /// Settings revision (lowercase SHA-256 hex from `Settings.json`).
    pub revision: String,
}

/// Parsed `/queue/recovery` response (`{enabled, revision}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecoverySnapshot {
    /// Whether queue self-recovery is enabled.
    pub enabled: bool,
    /// Settings revision after the operation.
    pub revision: String,
}

#[derive(Debug, Deserialize)]
struct SettingsResponseDto {
    settings: Settings,
    #[serde(default)]
    revision: String,
}

#[derive(Debug, Deserialize)]
struct RecoveryResponseDto {
    #[serde(default)]
    enabled: bool,
    #[serde(default)]
    revision: String,
}

/// Parse a `GET/PATCH /settings` body; missing revision is rejected.
pub fn parse_settings_response(text: &str) -> Result<SettingsSnapshot, String> {
    let dto: SettingsResponseDto =
        serde_json::from_str(text).map_err(|error| format!("设置响应解析失败：{error}"))?;
    if dto.revision.trim().is_empty() {
        return Err("设置响应缺少 revision".to_owned());
    }
    Ok(SettingsSnapshot {
        settings: web_effective_settings(dto.settings),
        revision: dto.revision,
    })
}

/// Project server settings to Web-effective semantics: the Web has no
/// recycle-bin option, so a legacy `recycle_bin` failed-output value is
/// displayed/handled as `permanently` (does not touch the stored JSON).
fn web_effective_settings(mut settings: Settings) -> Settings {
    settings.behavior.failed_output_delete = settings.behavior.failed_output_delete.web_effective();
    settings
}

/// Parse a `GET/PUT /queue/recovery` body; missing revision is rejected.
pub fn parse_recovery_response(text: &str) -> Result<RecoverySnapshot, String> {
    let dto: RecoveryResponseDto =
        serde_json::from_str(text).map_err(|error| format!("自恢复响应解析失败：{error}"))?;
    if dto.revision.trim().is_empty() {
        return Err("编码队列自恢复响应缺少 revision".to_owned());
    }
    Ok(RecoverySnapshot {
        enabled: dto.enabled,
        revision: dto.revision,
    })
}

/// Parsed fields of the unified API error envelope
/// `{"error":{"code","message","details"?}}`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApiErrorInfo {
    /// HTTP status code of the response.
    pub status: u16,
    /// Stable snake_case error code (empty when the body is not an envelope).
    pub code: String,
    /// Chinese server message (fallback `HTTP <status>: <body>`).
    pub message: String,
    /// `details.current_revision` (409 settings/recovery conflict).
    pub current_revision: Option<String>,
    /// `details.field` (422).
    pub field: Option<String>,
    /// `details.reason` (422 invalid value).
    pub reason: Option<String>,
}

fn truncate_chars(text: &str, limit: usize) -> String {
    let mut out: String = text.chars().take(limit).collect();
    if text.chars().count() > limit {
        out.push('…');
    }
    out
}

/// Extract the error envelope fields; a non-JSON body falls back to
/// `HTTP <status>: <trimmed body>`.
#[must_use]
pub fn parse_api_error(status: u16, text: &str) -> ApiErrorInfo {
    let parsed = serde_json::from_str::<Value>(text).ok();
    let error = parsed.as_ref().and_then(|value| value.get("error"));
    let code = error
        .and_then(|error| error.get("code"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let message = error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("");
    let details = error.and_then(|error| error.get("details"));
    let current_revision = details
        .and_then(|details| details.get("current_revision"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let field = details
        .and_then(|details| details.get("field"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let reason = details
        .and_then(|details| details.get("reason"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let message = if message.is_empty() {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            format!("HTTP {status}")
        } else {
            format!("HTTP {status}: {}", truncate_chars(trimmed, 180))
        }
    } else {
        message.to_owned()
    };
    ApiErrorInfo {
        status,
        code,
        message,
        current_revision,
        field,
        reason,
    }
}

/// Settings save failure mapping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SaveFailure {
    /// HTTP 409: another session changed the settings.
    Conflict {
        /// `details.current_revision` from the server.
        current_revision: String,
    },
    /// HTTP 422: field-level validation/writability error.
    FieldError {
        /// `details.field`.
        field: String,
        /// Chinese message (server message or a fallback including field/reason).
        message: String,
    },
    /// Any other failure (network handled separately by the adapter).
    Failed {
        /// Chinese error message.
        message: String,
    },
}

impl SaveFailure {
    /// Convert to the `SettingsBackend` event for `op` (`save`/`self_recovery`).
    #[must_use]
    pub fn into_event(self, op: &str) -> SettingsEvent {
        match self {
            Self::Conflict { current_revision } => SettingsEvent::Conflict { current_revision },
            Self::FieldError { field, message } => SettingsEvent::FieldError { field, message },
            Self::Failed { message } => SettingsEvent::Failed {
                op: op.to_owned(),
                message,
            },
        }
    }
}

/// Map a non-2xx settings/recovery response to a failure (`409` conflict,
/// `422` field error with Chinese message, everything else `Failed`).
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

/// Compute the whitelist-only PATCH body from the server baseline to `next`.
///
/// Returns `None` when no Web-effective queue/behavior field changed (UI
/// preferences, desktop-only behavior fields, FFmpeg versions, notices and
/// custom encoders are never submitted).
#[must_use]
pub fn diff_patch(baseline: &Settings, next: &Settings) -> Option<Value> {
    let mut queue = Map::new();
    if baseline.queue.concurrency != next.queue.concurrency {
        queue.insert("concurrency".to_owned(), json!(next.queue.concurrency));
    }
    if baseline.queue.auto_start != next.queue.auto_start {
        queue.insert("auto_start".to_owned(), json!(next.queue.auto_start));
    }
    if baseline.queue.refresh_interval_ms != next.queue.refresh_interval_ms {
        queue.insert(
            "refresh_interval_ms".to_owned(),
            json!(next.queue.refresh_interval_ms),
        );
    }
    if baseline.queue.log_keep != next.queue.log_keep {
        queue.insert("log_keep".to_owned(), json!(next.queue.log_keep));
    }
    if baseline.queue.progress_log_keep != next.queue.progress_log_keep {
        queue.insert(
            "progress_log_keep".to_owned(),
            json!(next.queue.progress_log_keep),
        );
    }
    if baseline.queue.show_latest_log != next.queue.show_latest_log {
        queue.insert(
            "show_latest_log".to_owned(),
            json!(next.queue.show_latest_log),
        );
    }
    if baseline.queue.log_performance != next.queue.log_performance {
        queue.insert(
            "log_performance".to_owned(),
            json!(next.queue.log_performance),
        );
    }
    if baseline.queue.processor_affinity != next.queue.processor_affinity {
        queue.insert(
            "processor_affinity".to_owned(),
            json!(next.queue.processor_affinity),
        );
    }

    let mut behavior = Map::new();
    // Compare Web-effective values: legacy `recycle_bin` and `permanently`
    // are the same setting on the Web (never submit 0).
    let baseline_delete = baseline.behavior.failed_output_delete.web_effective();
    let next_delete = next.behavior.failed_output_delete.web_effective();
    if baseline_delete != next_delete {
        behavior.insert(
            "failed_output_delete".to_owned(),
            json!(next_delete.as_i32()),
        );
    }
    if baseline.behavior.task_name_obfuscation != next.behavior.task_name_obfuscation {
        behavior.insert(
            "task_name_obfuscation".to_owned(),
            json!(next.behavior.task_name_obfuscation.as_i32()),
        );
    }

    let mut patch = Map::new();
    if !queue.is_empty() {
        patch.insert("queue".to_owned(), Value::Object(queue));
    }
    if !behavior.is_empty() {
        patch.insert("behavior".to_owned(), Value::Object(behavior));
    }
    if patch.is_empty() {
        None
    } else {
        Some(Value::Object(patch))
    }
}

/// Result of planning a `save_queue_and_behavior` PATCH.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatchPlan {
    /// Send this PATCH request (whitelist diff + `If-Match`).
    Request(HttpRequest),
    /// Nothing Web-effective changed (or only local-only settings changed):
    /// send no request.
    NoChanges,
    /// The baseline/revision has not been loaded yet: the adapter reports an
    /// explicit failure instead of guessing `If-Match`.
    NotLoaded,
}

/// Client-side baseline/revision state for `/settings` and `/queue/recovery`.
#[derive(Debug, Clone, Default)]
pub struct SettingsCache {
    baseline: Option<Settings>,
    revision: Option<String>,
}

impl SettingsCache {
    /// Empty cache (no baseline yet).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Last server settings used as the PATCH diff baseline.
    #[must_use]
    pub fn baseline(&self) -> Option<&Settings> {
        self.baseline.as_ref()
    }

    /// Current server revision (`None` before the first load).
    #[must_use]
    pub fn revision(&self) -> Option<&str> {
        self.revision.as_deref()
    }

    /// Whether a baseline + revision are available.
    #[must_use]
    pub fn is_loaded(&self) -> bool {
        self.baseline.is_some() && self.revision.is_some()
    }

    /// Apply a successful `GET /settings` load (initial load or 409 reload).
    pub fn apply_loaded(&mut self, mut snapshot: SettingsSnapshot) -> SettingsEvent {
        snapshot.settings = web_effective_settings(snapshot.settings);
        self.baseline = Some(snapshot.settings.clone());
        self.revision = Some(snapshot.revision.clone());
        SettingsEvent::Loaded {
            settings: snapshot.settings,
            revision: snapshot.revision,
        }
    }

    /// Apply a successful `PATCH /settings` response as the new baseline.
    pub fn apply_saved(&mut self, mut snapshot: SettingsSnapshot) -> SettingsEvent {
        snapshot.settings = web_effective_settings(snapshot.settings);
        self.baseline = Some(snapshot.settings.clone());
        self.revision = Some(snapshot.revision.clone());
        SettingsEvent::Saved {
            settings: snapshot.settings,
            revision: snapshot.revision,
        }
    }

    /// Apply a successful `PUT /queue/recovery` response: update the revision
    /// and the baseline's `queue.self_recovery_enabled` value.
    pub fn apply_self_recovery(&mut self, enabled: bool, revision: String) -> SettingsEvent {
        if let Some(baseline) = self.baseline.as_mut() {
            baseline.queue.self_recovery_enabled = enabled;
        }
        self.revision = Some(revision.clone());
        SettingsEvent::SelfRecovery { enabled, revision }
    }

    /// Plan the PATCH for `next` against the stored baseline/revision.
    #[must_use]
    pub fn patch_plan(&self, next: &Settings) -> PatchPlan {
        let (Some(baseline), Some(revision)) = (&self.baseline, &self.revision) else {
            return PatchPlan::NotLoaded;
        };
        let Some(body) = diff_patch(baseline, next) else {
            return PatchPlan::NoChanges;
        };
        PatchPlan::Request(HttpRequest {
            method: "PATCH",
            path: SETTINGS_PATH.to_owned(),
            body: Some(body.to_string()),
            csrf: true,
            if_match: Some(revision.clone()),
        })
    }

    /// Plan `PUT /queue/recovery {enabled}` with `If-Match`; `None` when no
    /// revision is loaded yet (the adapter falls back to `GET /queue/recovery`).
    #[must_use]
    pub fn recovery_plan(&self, enabled: bool) -> Option<HttpRequest> {
        let revision = self.revision.as_deref()?;
        Some(self_recovery_request(enabled, Some(revision)))
    }

    /// Build a `Failed` event without changing the baseline/revision (network
    /// or unexpected transport failure).
    #[must_use]
    pub fn failure_event(&self, op: &str, message: impl Into<String>) -> SettingsEvent {
        SettingsEvent::Failed {
            op: op.to_owned(),
            message: message.into(),
        }
    }
}
