//! `HttpFileSource`: browser-side `FileSource` over `/fs/roots` + `/fs/list?path=`.
//!
//! - `roots()` returns the cached media-root list (seeded from the shell's `/fs/roots`
//!   status, or fetched on demand when the picker opens before that response);
//!   after a failed/empty fetch an explicit `request_roots()` retries;
//! - `request_list`/`poll_list` are asynchronous (no blocking fetch): requests are
//!   de-duplicated per path, each caller gets its own request id/result (the picker
//!   and the prepare-page folder collector may be in flight concurrently), and every
//!   result is delivered through the pure `core::files` state machine;
//! - API failures are mapped to Chinese messages (`core::files::map_list_error`), 401
//!   expires the shared browser session through `api::request`;
//! - `save_supported()` is always `false` (no save dialog in the browser).

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use ffmpegfreeui_rs_ui::file_picker::resolve_remote_target;
use ffmpegfreeui_rs_ui::remote::files::{DirEntryData, FileSource};
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, WebState};
use crate::core::files::{
    FS_ROOTS_PATH, ListRequests, RootsCache, list_url, map_list_error, parse_list, parse_roots,
};

/// HTTP/JSON media-root file source installed in the browser shell.
pub struct HttpFileSource {
    web: Arc<WebState>,
    /// `/fs/roots` cache + retry state (auto fetch once, explicit retry allowed).
    roots: Arc<Mutex<RootsCache>>,
    /// Pure request state: per-caller ids + per-path fetch de-duplication.
    requests: Arc<Mutex<ListRequests>>,
}

impl HttpFileSource {
    /// Create the source around the shared browser session state.
    #[must_use]
    pub fn new(web: Arc<WebState>) -> Self {
        Self {
            web,
            roots: Arc::new(Mutex::new(RootsCache::new())),
            requests: Arc::new(Mutex::new(ListRequests::new())),
        }
    }

    /// Start an actual `/fs/roots` fetch (caller already claimed the in-flight slot).
    fn spawn_roots_fetch(&self) {
        let web = Arc::clone(&self.web);
        let cache = Arc::clone(&self.roots);
        spawn_local(async move {
            let fetched = match api::request(&web, "GET", FS_ROOTS_PATH, None).await {
                Ok(response) if response.is_success() => match parse_roots(&response.text) {
                    Ok(roots) if !roots.is_empty() => Some(roots),
                    _ => None,
                },
                _ => None,
            };
            let mut cache = cache
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match fetched {
                Some(roots) => {
                    cache.complete(roots);
                }
                None => cache.fail(),
            }
        });
    }

    /// Start the actual `/fs/list` fetch for a validated request id/path.
    fn spawn_list(&self, id: u64, path: PathBuf) {
        let web = Arc::clone(&self.web);
        let requests = Arc::clone(&self.requests);
        spawn_local(async move {
            let url = list_url(&path);
            let result = match api::request(&web, "GET", &url, None).await {
                Ok(response) if response.is_success() => parse_list(&response.text)
                    .map(|listing| {
                        listing
                            .entries
                            .into_iter()
                            .map(|entry| entry.data)
                            .collect::<Vec<DirEntryData>>()
                    })
                    .map_err(|error| format!("无法读取文件夹 {}：{error}", path.to_string_lossy())),
                Ok(response) => Err(map_list_error(response.status, &response.text, &path)),
                Err(error) => Err(format!(
                    "无法读取文件夹 {}：{error}",
                    path.to_string_lossy()
                )),
            };
            requests
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .complete(id, result);
        });
    }
}

impl FileSource for HttpFileSource {
    fn roots(&self) -> Vec<PathBuf> {
        {
            let cache = self
                .roots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if !cache.roots().is_empty() {
                return cache.roots().to_vec();
            }
        }
        // Seed from the shell's already-fetched `/fs/roots` cache when available.
        let from_status: Vec<PathBuf> = self
            .web
            .status_view()
            .fs_roots
            .iter()
            .map(PathBuf::from)
            .collect();
        if !from_status.is_empty() {
            let mut cache = self
                .roots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            cache.seed(from_status.clone());
            return from_status;
        }
        let start = {
            let mut cache = self
                .roots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            cache.begin_auto()
        };
        if start {
            self.spawn_roots_fetch();
        }
        Vec::new()
    }

    fn is_remote(&self) -> bool {
        true
    }

    fn request_list(&self, path: &Path) -> u64 {
        let roots = self.roots();
        let (id, start) = self
            .requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .begin(path);
        if start {
            let current = roots
                .first()
                .map_or_else(|| Path::new("/"), PathBuf::as_path);
            match resolve_remote_target(&roots, current, path) {
                Ok(target) => self.spawn_list(id, target),
                Err(error) => {
                    self.requests
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .complete(id, Err(error));
                }
            }
        }
        id
    }

    fn poll_list(&self, request_id: u64) -> Option<Result<Vec<DirEntryData>, String>> {
        self.requests
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .poll(request_id)
    }

    fn save_supported(&self) -> bool {
        false
    }

    fn request_roots(&self) -> bool {
        let start = {
            let mut cache = self
                .roots
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            cache.begin_retry()
        };
        if start {
            self.spawn_roots_fetch();
        }
        start
    }
}
