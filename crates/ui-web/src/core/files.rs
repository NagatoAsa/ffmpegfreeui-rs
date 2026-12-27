//! Pure file-browser model for the browser WebUI (`/fs/roots` + `/fs/list`).
//!
//! Mirrors the server DTOs (`FsRootsDto`/`FsListDto`/`FsEntryDto`), URL-encodes
//! `?path=`, maps entries to [`DirEntryData`] (name/path/kind/size/modified plus the
//! server's `is_media` flag), tracks list requests with in-flight de-duplication and
//! stale-result suppression (`ListRequests`) and maps API failures to Chinese messages.
//!
//! `crates/ui-web/src/files.rs` (wasm-only `HttpFileSource`) is a thin transport
//! wrapper around this module; the native tests in `tests/files_model.rs` cover it.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

use ffmpegfreeui_rs_ui::remote::files::DirEntryData;
use serde::Deserialize;

/// `/fs/roots` endpoint (media roots, configuration order, canonical paths).
pub const FS_ROOTS_PATH: &str = "/api/v1/fs/roots";
/// `/fs/list?path=` endpoint (media-root directory listing).
pub const FS_LIST_PATH: &str = "/api/v1/fs/list";

#[derive(Debug, Clone, Default, Deserialize)]
struct FsRootsDto {
    #[serde(default)]
    roots: Vec<String>,
}

/// Entry kind in the `/fs/list` DTO (`"dir"` / `"file"`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FsEntryKind {
    /// Directory.
    Dir,
    /// Regular file.
    File,
}

#[derive(Debug, Clone, Deserialize)]
struct FsEntryDto {
    #[serde(default)]
    name: String,
    #[serde(default)]
    path: String,
    kind: FsEntryKind,
    #[serde(default)]
    is_media: bool,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    modified_unix_ms: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
struct FsListDto {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    entries: Vec<FsEntryDto>,
}

/// One mapped list entry: port data plus the server's `is_media` marker.
///
/// `FileSource`/`DirEntryData` (frozen) has no `is_media` field, so the
/// picker keeps its local extension filter (`FileFilter::matches_path`, whose
/// `CommonMedia` set is identical to the server's `MEDIA_EXTENSIONS`); the marker is
/// preserved here for model parity and tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListedFile {
    /// Entry mapped for the UI file-source port.
    pub data: DirEntryData,
    /// Server `is_media` flag (false for directories and non-media extensions).
    pub is_media: bool,
}

/// Parsed `/fs/list` response.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FileListing {
    /// Canonical listed directory (`None` for the media-root listing).
    pub path: Option<PathBuf>,
    /// Entries in server order (directories first, then files; hidden entries included).
    pub entries: Vec<ListedFile>,
}

/// Parse `GET /fs/roots` JSON into media roots (order preserved, duplicates and
/// blank entries dropped).
pub fn parse_roots(text: &str) -> Result<Vec<PathBuf>, String> {
    let dto: FsRootsDto =
        serde_json::from_str(text).map_err(|error| format!("媒体根响应解析失败：{error}"))?;
    let mut roots: Vec<PathBuf> = Vec::new();
    for root in dto.roots {
        if root.trim().is_empty() {
            continue;
        }
        let path = PathBuf::from(root);
        if !roots.contains(&path) {
            roots.push(path);
        }
    }
    Ok(roots)
}

/// Parse `GET /fs/list` JSON into the UI entry mapping (name/path/kind/size/modified
/// plus `is_media`). Directory sizes are dropped (`None`) even if a server ever sends one.
pub fn parse_list(text: &str) -> Result<FileListing, String> {
    let dto: FsListDto =
        serde_json::from_str(text).map_err(|error| format!("目录列表响应解析失败：{error}"))?;
    let entries = dto
        .entries
        .into_iter()
        .map(|entry| {
            let is_dir = entry.kind == FsEntryKind::Dir;
            let path = PathBuf::from(entry.path);
            let name = if entry.name.is_empty() {
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_default()
            } else {
                entry.name
            };
            ListedFile {
                data: DirEntryData {
                    name,
                    path,
                    is_dir,
                    size_bytes: if is_dir { None } else { entry.size },
                    modified_unix_ms: entry.modified_unix_ms,
                },
                is_media: entry.is_media && !is_dir,
            }
        })
        .collect();
    Ok(FileListing {
        path: dto.path.filter(|path| !path.is_empty()).map(PathBuf::from),
        entries,
    })
}

/// Percent-encode one query-string value (UTF-8 bytes; unreserved `A-Z a-z 0-9 - _ . ~`
/// stay literal, everything else including `/` becomes `%XX`).
#[must_use]
pub fn encode_query_value(text: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut encoded = String::with_capacity(text.len());
    for byte in text.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                encoded.push(char::from(*byte));
            }
            _ => {
                encoded.push('%');
                encoded.push(char::from(HEX[usize::from(byte >> 4)]));
                encoded.push(char::from(HEX[usize::from(byte & 0x0f)]));
            }
        }
    }
    encoded
}

/// `/fs/list` URL for a directory path (query value fully URL-encoded).
#[must_use]
pub fn list_url(path: &Path) -> String {
    format!(
        "{FS_LIST_PATH}?path={}",
        encode_query_value(&path.to_string_lossy())
    )
}

/// Map a non-2xx `/fs/list` response to a Chinese message consistent with the
/// desktop picker (`无法读取文件夹 …` / `文件夹不存在 …`); 401 becomes the session notice.
#[must_use]
pub fn map_list_error(status: u16, body: &str, path: &Path) -> String {
    let parsed = serde_json::from_str::<serde_json::Value>(body).ok();
    let code = parsed
        .as_ref()
        .and_then(|value| value["error"]["code"].as_str())
        .unwrap_or("");
    let message = parsed
        .as_ref()
        .and_then(|value| value["error"]["message"].as_str())
        .unwrap_or("")
        .trim();
    let display = path.to_string_lossy();
    match code {
        "path_outside_root" => format!("路径不在允许的媒体根内：{display}"),
        "invalid_path" => format!("无效路径：{display}"),
        "not_found" => format!("文件夹不存在：{display}"),
        "unauthenticated" => "登录已过期，请重新登录".to_owned(),
        _ if status == 401 => "登录已过期，请重新登录".to_owned(),
        _ if status == 404 => format!("文件夹不存在：{display}"),
        _ => {
            let detail = if message.is_empty() {
                format!("HTTP {status}")
            } else {
                message.to_owned()
            };
            format!("无法读取文件夹 {display}：{detail}")
        }
    }
}

/// In-flight list request state (per-caller request ids, fetch de-duplication).
///
/// Multiple UI contexts (the file picker, the prepare-page folder collector, ...)
/// share one `FileSource`, so requests must be isolated per caller: every
/// [`ListRequests::begin`] returns a fresh request id that is delivered its own
/// result by [`ListRequests::poll`], and a newer request never invalidates an older
/// pending one. Concurrent requests for the same path still share a single fetch
/// (`should_start_fetch = false`); when that fetch completes, every waiting request
/// id receives the same result (or error) exactly once. A late/duplicate completion
/// for an already-finished request is ignored, and a completed result is never
/// handed to a later request for the same path (that request starts a new fetch).
#[derive(Debug, Default)]
pub struct ListRequests {
    next_id: u64,
    /// In-flight subscriptions `(request_id, path)`; several ids may share one path.
    pending: Vec<(u64, PathBuf)>,
    /// Completed results waiting for their owning caller to poll them.
    ready: VecDeque<(u64, Result<Vec<DirEntryData>, String>)>,
}

impl ListRequests {
    /// Empty request state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Begin a request for `path`.
    ///
    /// Returns `(request_id, should_start_fetch)`: `should_start_fetch` is `true`
    /// only when no in-flight fetch exists for the same path. The returned request
    /// id is unique to this caller even when it shares another caller's fetch.
    pub fn begin(&mut self, path: &Path) -> (u64, bool) {
        let start = !self
            .pending
            .iter()
            .any(|(_, pending_path)| pending_path == path);
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let id = self.next_id;
        self.pending.push((id, path.to_path_buf()));
        (id, start)
    }

    /// Complete the in-flight fetch that `id` belongs to.
    ///
    /// Every request id waiting on the same path receives a copy of `result`.
    /// Returns `false` (and ignores the result) when `id` is unknown or the fetch
    /// already completed (late/duplicate completion).
    pub fn complete(&mut self, id: u64, result: Result<Vec<DirEntryData>, String>) -> bool {
        let Some(path) = self
            .pending
            .iter()
            .find(|(pending_id, _)| *pending_id == id)
            .map(|(_, path)| path.clone())
        else {
            return false;
        };
        let mut waiters = Vec::new();
        self.pending.retain(|(pending_id, pending_path)| {
            if *pending_path == path {
                waiters.push(*pending_id);
                false
            } else {
                true
            }
        });
        for waiter in waiters {
            self.ready.push_back((waiter, result.clone()));
        }
        true
    }

    /// Take the completed result for `id`; `None` = still pending, unknown or already
    /// taken. Each request id's result is delivered exactly once.
    pub fn poll(&mut self, id: u64) -> Option<Result<Vec<DirEntryData>, String>> {
        let position = self
            .ready
            .iter()
            .position(|(ready_id, _)| *ready_id == id)?;
        self.ready.remove(position).map(|(_, result)| result)
    }

    /// Whether `id` is still waiting for its fetch to complete.
    #[must_use]
    pub fn is_pending(&self, id: u64) -> bool {
        self.pending.iter().any(|(pending_id, _)| *pending_id == id)
    }

    /// Path of the oldest still-pending request, if any (diagnostics/tests).
    #[must_use]
    pub fn pending_path(&self) -> Option<&Path> {
        self.pending.first().map(|(_, path)| path.as_path())
    }
}

/// Media-root cache state (`/fs/roots`) with explicit retry after a failure.
///
/// The first [`RootsCache::begin_auto`] (triggered by a picker/root access) starts
/// the initial fetch; a failed or empty response is **not** retried implicitly by
/// every frame (no request storm). An explicit user retry calls
/// [`RootsCache::begin_retry`], which starts a fresh fetch even after a previous
/// failure; an in-flight fetch is never duplicated.
#[derive(Debug, Default)]
pub struct RootsCache {
    roots: Vec<PathBuf>,
    in_flight: bool,
    attempted: bool,
}

impl RootsCache {
    /// Empty cache (first access may start the initial fetch).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Cached media roots (empty until a fetch succeeds or the shell status seeds it).
    #[must_use]
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// Seed the cache from an already-fetched `/fs/roots` response (shell status).
    /// Empty seeds and non-empty existing caches are left unchanged.
    pub fn seed(&mut self, roots: Vec<PathBuf>) {
        if !roots.is_empty() && self.roots.is_empty() {
            self.roots = roots;
        }
    }

    /// Start the first automatic fetch after the cache was found empty.
    ///
    /// Only one automatic attempt per cache lifetime is made; after a failure the
    /// caller must use [`RootsCache::begin_retry`] (or the shell status may seed it).
    pub fn begin_auto(&mut self) -> bool {
        if self.in_flight || self.attempted || !self.roots.is_empty() {
            return false;
        }
        self.attempted = true;
        self.in_flight = true;
        true
    }

    /// Start an explicit retry fetch (e.g. the picker's retry button when no root
    /// is available). Refuses while another fetch is in flight or when roots are
    /// already cached; allowed after any previous failure/empty response.
    pub fn begin_retry(&mut self) -> bool {
        if self.in_flight || !self.roots.is_empty() {
            return false;
        }
        self.attempted = true;
        self.in_flight = true;
        true
    }

    /// Fetch completed: store the roots. An empty list is treated as a failure
    /// (clears the in-flight marker without replacing the cache) and returns `false`.
    pub fn complete(&mut self, roots: Vec<PathBuf>) -> bool {
        self.in_flight = false;
        if roots.is_empty() {
            return false;
        }
        self.roots = roots;
        true
    }

    /// Fetch failed (network/HTTP/parse error): clear the in-flight marker so an
    /// explicit retry can start again.
    pub fn fail(&mut self) {
        self.in_flight = false;
    }

    /// Whether a `/fs/roots` fetch is currently in flight.
    #[must_use]
    pub fn is_in_flight(&self) -> bool {
        self.in_flight
    }
}
