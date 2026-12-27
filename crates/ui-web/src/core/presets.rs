//! Pure preset-backend model for the browser WebUI (`/api/v1/presets`).
//!
//! Mirrors the server DTOs (`PresetListDto`/`PresetDetailDto`/`PresetNameDto`),
//! builds the same-origin request URLs/bodies (including the explicit
//! `extra_save_output_location` flag), maps HTTP errors to Chinese messages,
//! gates duplicate in-flight operations, and models the browser import
//! (`<input type=file>` via `BrowserOps`) and export (`<a download>`) flows.
//!
//! `crates/ui-web/src/presets.rs` (wasm-only `HttpPresetBackend`) is a thin
//! transport wrapper around this module; `tests/presets_model.rs` covers it.

use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_ui::remote::browser::{BrowserOps, FileInputData};
use ffmpegfreeui_rs_ui::state::{PresetListEntry, PresetSource, preset_serialization_error};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::core::files::encode_query_value;

/// `GET /presets` endpoint (builtin + user + community + user order).
pub const PRESETS_PATH: &str = "/api/v1/presets";
/// `POST /presets/import` endpoint (raw 3FUI preset JSON body).
pub const PRESETS_IMPORT_PATH: &str = "/api/v1/presets/import";
/// User-preset collection (`POST /presets/user`).
pub const PRESETS_USER_PATH: &str = "/api/v1/presets/user";
/// `PUT /presets/order` endpoint (user preset order).
pub const PRESETS_ORDER_PATH: &str = "/api/v1/presets/order";

/// `accept` value for the hidden import `<input type=file>`.
pub const IMPORT_ACCEPT: &str = ".json";
/// Message the DOM file input reports when the user closes the picker without
/// selecting a file (treated as a silent cancel by the backend).
pub const IMPORT_CANCELLED: &str = "未选择文件";

// ---------------------------------------------------------------------------
// Server DTO mirror (only the fields the UI consumes)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize)]
struct PresetSummaryDto {
    #[serde(default)]
    name: String,
    #[serde(default)]
    note: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct PresetListDto {
    #[serde(default)]
    builtin: Vec<PresetSummaryDto>,
    #[serde(default)]
    user: Vec<PresetSummaryDto>,
    #[serde(default)]
    community: Vec<PresetSummaryDto>,
    #[serde(default)]
    order: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct PresetDetailDto {
    #[serde(default)]
    name: String,
    preset: PresetV6,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct PresetNameDto {
    name: String,
}

/// Parsed `GET /presets` listing mapped to `PresetListEntry`s per source.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PresetListing {
    /// Built-in (read-only) presets.
    pub builtin: Vec<PresetListEntry>,
    /// User presets (already in `.preset-order.txt` order).
    pub user: Vec<PresetListEntry>,
    /// Community (read-only) presets.
    pub community: Vec<PresetListEntry>,
    /// Raw user preset order file entries (names with `.json`).
    pub order: Vec<String>,
}

impl PresetListing {
    /// Entries for one source (cloned; order preserved).
    #[must_use]
    pub fn entries_for(&self, source: PresetSource) -> Vec<PresetListEntry> {
        match source {
            PresetSource::Builtin => self.builtin.clone(),
            PresetSource::User => self.user.clone(),
            PresetSource::Community => self.community.clone(),
        }
    }
}

/// Parsed `GET /presets/{source}/{name}` detail.
#[derive(Debug, Clone, PartialEq)]
pub struct PresetDetail {
    /// Canonical preset name returned by the server.
    pub name: String,
    /// Preset content.
    pub preset: PresetV6,
}

fn summaries_to_entries(
    summaries: Vec<PresetSummaryDto>,
    source: PresetSource,
) -> Vec<PresetListEntry> {
    summaries
        .into_iter()
        .map(|summary| PresetListEntry {
            name: summary.name,
            note: summary.note,
            source,
        })
        .collect()
}

/// Parse `GET /presets` JSON into entries for all sources.
pub fn parse_list(text: &str) -> Result<PresetListing, String> {
    let dto: PresetListDto =
        serde_json::from_str(text).map_err(|error| format!("预设列表响应解析失败：{error}"))?;
    Ok(PresetListing {
        builtin: summaries_to_entries(dto.builtin, PresetSource::Builtin),
        user: summaries_to_entries(dto.user, PresetSource::User),
        community: summaries_to_entries(dto.community, PresetSource::Community),
        order: dto.order,
    })
}

/// Parse `GET /presets/{source}/{name}` JSON into the canonical name + preset.
pub fn parse_detail(text: &str) -> Result<PresetDetail, String> {
    let dto: PresetDetailDto =
        serde_json::from_str(text).map_err(|error| format!("预设详情响应解析失败：{error}"))?;
    Ok(PresetDetail {
        name: dto.name,
        preset: dto.preset,
    })
}

/// Parse a `{name}` response (save_new/import/copy/rename) into the actual name.
pub fn parse_name(text: &str) -> Result<String, String> {
    let dto: PresetNameDto =
        serde_json::from_str(text).map_err(|error| format!("预设名称响应解析失败：{error}"))?;
    Ok(dto.name)
}

// ---------------------------------------------------------------------------
// Request builders
// ---------------------------------------------------------------------------

/// One same-origin API request produced by the preset backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetRequest {
    /// HTTP method (`GET`/`POST`/`PUT`/`DELETE`).
    pub method: &'static str,
    /// Same-origin API path (already percent-encoded, query included).
    pub path: String,
    /// Optional JSON/text body.
    pub body: Option<String>,
}

/// URL path segment for a preset source (`builtin`/`user`/`community`).
#[must_use]
pub fn source_segment(source: PresetSource) -> &'static str {
    match source {
        PresetSource::Builtin => "builtin",
        PresetSource::User => "user",
        PresetSource::Community => "community",
    }
}

fn encode_name(name: &str) -> String {
    encode_query_value(name)
}

fn user_item_path(name: &str, suffix: &str) -> String {
    format!("{PRESETS_USER_PATH}/{}{suffix}", encode_name(name))
}

/// `GET /api/v1/presets`.
#[must_use]
pub fn list_request() -> PresetRequest {
    PresetRequest {
        method: "GET",
        path: PRESETS_PATH.to_owned(),
        body: None,
    }
}

/// `GET /api/v1/presets/{builtin|user|community}/{name}`.
#[must_use]
pub fn load_request(source: PresetSource, name: &str) -> PresetRequest {
    PresetRequest {
        method: "GET",
        path: format!(
            "{PRESETS_PATH}/{}/{}",
            source_segment(source),
            encode_name(name)
        ),
        body: None,
    }
}

#[derive(Serialize)]
struct SaveNewBody<'a> {
    name: &'a str,
    preset: &'a PresetV6,
    extra_save_output_location: bool,
}

#[derive(Serialize)]
struct SaveBody<'a> {
    preset: &'a PresetV6,
    extra_save_output_location: bool,
}

/// `POST /api/v1/presets/user` (`{name, preset, extra_save_output_location}`).
///
/// The explicit `extra_save_output_location` flag is carried in the wrapper body
/// core `PresetV6::extra_save_output_location` is `#[serde(skip)]` and
/// must never be inferred from the preset JSON by the server.
pub fn save_new_request(
    name: &str,
    preset: &PresetV6,
    extra_save_output_location: bool,
) -> Result<PresetRequest, String> {
    let body = serde_json::to_value(SaveNewBody {
        name,
        preset,
        extra_save_output_location,
    })
    .map_err(preset_serialization_error)?
    .to_string();
    Ok(PresetRequest {
        method: "POST",
        path: PRESETS_USER_PATH.to_owned(),
        body: Some(body),
    })
}

/// `PUT /api/v1/presets/user/{name}` (`{preset, extra_save_output_location}`).
pub fn overwrite_request(
    name: &str,
    preset: &PresetV6,
    extra_save_output_location: bool,
) -> Result<PresetRequest, String> {
    let body = serde_json::to_value(SaveBody {
        preset,
        extra_save_output_location,
    })
    .map_err(preset_serialization_error)?
    .to_string();
    Ok(PresetRequest {
        method: "PUT",
        path: user_item_path(name, ""),
        body: Some(body),
    })
}

/// `POST /api/v1/presets/user/{name}/copy` (`{}`; the server derives the new name).
#[must_use]
pub fn copy_request(name: &str) -> PresetRequest {
    PresetRequest {
        method: "POST",
        path: user_item_path(name, "/copy"),
        body: Some("{}".to_owned()),
    }
}

/// `DELETE /api/v1/presets/user/{name}` (204).
#[must_use]
pub fn delete_request(name: &str) -> PresetRequest {
    PresetRequest {
        method: "DELETE",
        path: user_item_path(name, ""),
        body: None,
    }
}

/// `POST /api/v1/presets/user/{name}/rename` (`{new_name}`).
#[must_use]
pub fn rename_request(old_name: &str, new_name: &str) -> PresetRequest {
    let body = serde_json::json!({ "new_name": new_name }).to_string();
    PresetRequest {
        method: "POST",
        path: user_item_path(old_name, "/rename"),
        body: Some(body),
    }
}

/// `PUT /api/v1/presets/order` (`{names}`).
#[must_use]
pub fn order_request(names: &[String]) -> PresetRequest {
    let body = serde_json::json!({ "names": names }).to_string();
    PresetRequest {
        method: "PUT",
        path: PRESETS_ORDER_PATH.to_owned(),
        body: Some(body),
    }
}

/// Import target name derived from the selected file name (`.json` stripped),
/// matching the desktop `import_file` stem behaviour. `None` when empty.
#[must_use]
pub fn import_name_from_file_name(file_name: &str) -> Option<String> {
    let trimmed = file_name.trim();
    let lower = trimmed.to_ascii_lowercase();
    let stem = if lower.ends_with(".json") && trimmed.len() >= 5 {
        &trimmed[..trimmed.len() - 5]
    } else {
        trimmed
    };
    let stem = stem.trim();
    (!stem.is_empty()).then(|| stem.to_owned())
}

/// `POST /api/v1/presets/import?name=...` with the raw file text as the body.
#[must_use]
pub fn import_request(file_name: &str, text: &str) -> PresetRequest {
    let mut path = PRESETS_IMPORT_PATH.to_owned();
    if let Some(name) = import_name_from_file_name(file_name) {
        path.push_str("?name=");
        path.push_str(&encode_name(&name));
    }
    PresetRequest {
        method: "POST",
        path,
        body: Some(text.to_owned()),
    }
}

/// Import request for a browser file-input result.
#[must_use]
pub fn import_request_for_file(file: &FileInputData) -> PresetRequest {
    import_request(&file.name, &file.text)
}

/// `GET /api/v1/presets/user/{name}/export`.
#[must_use]
pub fn export_url(name: &str) -> String {
    user_item_path(name, "/export")
}

/// Download filename for a user preset (`{name}.json`).
#[must_use]
pub fn export_filename(name: &str) -> String {
    format!("{name}.json")
}

/// Trigger a browser download of a user preset export through `BrowserOps`.
///
/// Only user presets are exportable through the server endpoint (built-in and
/// community presets are read-only; copy them to the user list first).
pub fn download_export(
    ops: &dyn BrowserOps,
    source: PresetSource,
    name: &str,
) -> Result<(), String> {
    if source != PresetSource::User {
        return Err(
            "仅“用户自定义”预设可以导出；内置/社区预设只读，请先复制到用户自定义".to_owned(),
        );
    }
    let name = name.trim();
    if name.is_empty() {
        return Err("请先在列表中选择预设".to_owned());
    }
    ops.download(&export_url(name), &export_filename(name));
    Ok(())
}

// ---------------------------------------------------------------------------
// Error mapping
// ---------------------------------------------------------------------------

fn error_envelope(body: &str) -> (String, String) {
    let parsed = serde_json::from_str::<Value>(body).ok();
    let code = parsed
        .as_ref()
        .and_then(|value| value["error"]["code"].as_str())
        .unwrap_or("")
        .to_owned();
    let message = parsed
        .as_ref()
        .and_then(|value| value["error"]["message"].as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    (code, message)
}

/// Map a non-2xx `/presets` API response to a Chinese, actionable message.
///
/// The message is the "reason" part: the preset manager prefixes the operation
/// (`读取预设失败：`/`新建预设失败：`/…) so both native and Web failures read the
/// same way. 404/409/413/422 carry explicit guidance; 401 is the shared session
/// expiry notice (the HTTP client already expires the browser session).
#[must_use]
pub fn map_http_error(action: &str, status: u16, body: &str) -> String {
    let (code, message) = error_envelope(body);
    if status == 401 || code == "unauthenticated" {
        return "登录已过期，请重新登录".to_owned();
    }
    if action == "overwrite" && (status == 404 || code == "preset_not_found") {
        return "选中的预设文件已不存在，列表已刷新".to_owned();
    }
    match status {
        404 if code == "preset_not_found" || code.is_empty() => {
            if message.is_empty() {
                "找不到预设（请确认名称或来源）".to_owned()
            } else {
                message
            }
        }
        409 if code == "preset_exists" || code.is_empty() => {
            let base = if message.is_empty() {
                "预设名称冲突".to_owned()
            } else {
                message
            };
            if base.contains("重试") {
                base
            } else {
                format!("{base}（请更换名称后重试）")
            }
        }
        413 if code == "json_too_large" || code.is_empty() => {
            "预设 JSON 过大（超过 1 MiB 上限），请精简后重试".to_owned()
        }
        422 if matches!(
            code.as_str(),
            "" | "invalid_preset" | "invalid_request" | "invalid_path"
        ) =>
        {
            if message.is_empty() {
                "请求内容无效（请检查预设名称与 JSON 内容）".to_owned()
            } else {
                message
            }
        }
        _ if !message.is_empty() => message,
        _ if !code.is_empty() => format!("请求失败（{code}）"),
        _ => format!("请求失败（HTTP {status}）"),
    }
}

// ---------------------------------------------------------------------------
// Duplicate-operation gate
// ---------------------------------------------------------------------------

/// Pending-operation state for the HTTP preset backend.
///
/// A duplicate request for the same action while the previous one is still in
/// flight is dropped (`try_begin` returns `false`), so double clicks cannot
/// send duplicate POST/PUT/DELETE requests; independent actions (e.g. delete
/// while a save is pending) remain allowed. `finish` is idempotent.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct PendingOps {
    active: Vec<String>,
}

impl PendingOps {
    /// Empty pending set.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Mark `action` as in flight; returns `false` when it is already pending.
    pub fn try_begin(&mut self, action: &str) -> bool {
        if self.is_pending(action) {
            return false;
        }
        self.active.push(action.to_owned());
        true
    }

    /// Clear `action`; returns `false` when it was not pending.
    pub fn finish(&mut self, action: &str) -> bool {
        if let Some(position) = self.active.iter().position(|item| item == action) {
            self.active.remove(position);
            true
        } else {
            false
        }
    }

    /// Whether `action` is currently in flight.
    #[must_use]
    pub fn is_pending(&self, action: &str) -> bool {
        self.active.iter().any(|item| item == action)
    }

    /// Whether no action is in flight.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.active.is_empty()
    }

    /// Currently pending action names (insertion order; diagnostics/tests).
    #[must_use]
    pub fn active(&self) -> &[String] {
        &self.active
    }
}

// ---------------------------------------------------------------------------
// Browser import flow
// ---------------------------------------------------------------------------

/// Browser import flow: opens a hidden `<input type=file accept=".json">` via
/// `BrowserOps`, waits for its text, and turns it into a
/// `POST /presets/import?name=` request.
#[derive(Debug, Default)]
pub struct ImportFlow {
    pending: Option<u64>,
    next_id: u64,
}

impl ImportFlow {
    /// Empty flow.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Open the browser file input. Fails when a file input is already open
    /// (the callback id is allocated monotonically starting from 1).
    pub fn begin(&mut self, ops: &dyn BrowserOps) -> Result<(), String> {
        if self.pending.is_some() {
            return Err("已有导入选择正在进行，请稍候".to_owned());
        }
        self.next_id = self.next_id.wrapping_add(1).max(1);
        ops.open_file_input(IMPORT_ACCEPT, self.next_id);
        self.pending = Some(self.next_id);
        Ok(())
    }

    /// Whether the file input is still waiting for the user/reader.
    #[must_use]
    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }

    /// Callback id of the open file input, if any.
    #[must_use]
    pub fn callback_id(&self) -> Option<u64> {
        self.pending
    }

    /// Drop the pending file input (e.g. the user cancelled or session ended).
    pub fn cancel(&mut self) {
        self.pending = None;
    }

    /// Poll the pending file input: `None` while waiting, otherwise `Some(Ok(request))`
    /// with the raw file text as the request body, or `Some(Err(message))`
    /// (e.g. [`IMPORT_CANCELLED`] or a read error). The result is delivered once.
    pub fn poll(&mut self, ops: &dyn BrowserOps) -> Option<Result<PresetRequest, String>> {
        let id = self.pending?;
        let result = ops.poll_file_input(id)?;
        self.pending = None;
        Some(result.map(|file| import_request_for_file(&file)))
    }
}
