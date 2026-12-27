//! `HttpPresetBackend`: browser-side [`PresetBackend`] over same-origin
//! `/api/v1/presets`.
//!
//! - list/load/save/overwrite/copy/delete/rename/note/reorder go through the
//!   existing API routes (no local filesystem); request paths/bodies, DTO
//!   parsing and error mapping live in the pure `core::presets` module;
//! - import opens a hidden `<input type=file accept=".json">` through the
//!   installed `BrowserOps` port, reads the file text and POSTs it to
//!   `/api/v1/presets/import?name=<file stem>` (server enforces the 1 MiB limit
//!   and JSON validation);
//! - export triggers a browser download through `BrowserOps::download`
//!   (`GET /api/v1/presets/user/{name}/export`);
//! - duplicate in-flight mutations are blocked by `PendingOps`; list requests
//!   are serialized and coalesced so stale list responses never overwrite a
//!   later refresh; every failure is delivered as a `Failed` event carrying a
//!   Chinese message (action-prefixed by the preset manager);
//! - `take_events()` first polls a pending import file input, then drains the
//!   FIFO event queue.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_ui::remote::browser::browser_ops;
use ffmpegfreeui_rs_ui::remote::presets::{PresetBackend, PresetBackendEvent};
use ffmpegfreeui_rs_ui::state::PresetSource;
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, ApiResponse, WebState};
use crate::core::presets::{self as model, ImportFlow, PendingOps, PresetRequest};

struct HttpState {
    events: VecDeque<PresetBackendEvent>,
    pending: PendingOps,
    import: ImportFlow,
    /// One `/presets` list request at a time; a newer request coalesces into `list_next`.
    list_pending: bool,
    list_next: Option<PresetSource>,
}

struct Shared {
    web: Arc<WebState>,
    inner: Mutex<HttpState>,
}

/// Browser-side preset backend installed by the WebUI shell.
#[derive(Clone)]
pub struct HttpPresetBackend {
    shared: Arc<Shared>,
}

impl HttpPresetBackend {
    /// Create the backend around the shared browser session state.
    #[must_use]
    pub fn new(web: Arc<WebState>) -> Self {
        Self {
            shared: Arc::new(Shared {
                web,
                inner: Mutex::new(HttpState {
                    events: VecDeque::new(),
                    pending: PendingOps::new(),
                    import: ImportFlow::new(),
                    list_pending: false,
                    list_next: None,
                }),
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HttpState> {
        self.shared
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn push(&self, event: PresetBackendEvent) {
        self.lock().events.push_back(event);
    }

    /// Spawn one HTTP request; map its outcome to exactly one backend event.
    fn spawn<F>(&self, action: &'static str, request: PresetRequest, on_ok: F)
    where
        F: FnOnce(&ApiResponse) -> Result<PresetBackendEvent, String> + 'static,
    {
        let shared = Arc::clone(&self.shared);
        spawn_local(async move {
            let event = match api::request(
                &shared.web,
                request.method,
                &request.path,
                request.body.as_deref(),
            )
            .await
            {
                Ok(response) if response.is_success() => match on_ok(&response) {
                    Ok(event) => event,
                    Err(message) => PresetBackendEvent::Failed {
                        action: action.to_owned(),
                        message,
                    },
                },
                Ok(response) => PresetBackendEvent::Failed {
                    action: action.to_owned(),
                    message: model::map_http_error(action, response.status, &response.text),
                },
                Err(error) => PresetBackendEvent::Failed {
                    action: action.to_owned(),
                    message: error,
                },
            };
            let mut inner = shared
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.pending.finish(action);
            inner.events.push_back(event);
        });
    }

    /// Gate a mutating request: a duplicate in-flight action is dropped silently.
    fn begin_mutation<F>(&self, action: &'static str, request: PresetRequest, on_ok: F)
    where
        F: FnOnce(&ApiResponse) -> Result<PresetBackendEvent, String> + 'static,
    {
        if !self.lock().pending.try_begin(action) {
            return;
        }
        self.spawn(action, request, on_ok);
    }

    /// Spawn the actual `/presets` list request for `source`.
    fn spawn_list(shared: Arc<Shared>, source: PresetSource) {
        spawn_local(async move {
            let request = model::list_request();
            let event = match api::request(
                &shared.web,
                request.method,
                &request.path,
                request.body.as_deref(),
            )
            .await
            {
                Ok(response) if response.is_success() => match model::parse_list(&response.text) {
                    Ok(listing) => PresetBackendEvent::Listed {
                        source,
                        entries: listing.entries_for(source),
                    },
                    Err(message) => PresetBackendEvent::Failed {
                        action: "list".to_owned(),
                        message,
                    },
                },
                Ok(response) => PresetBackendEvent::Failed {
                    action: "list".to_owned(),
                    message: model::map_http_error("list", response.status, &response.text),
                },
                Err(error) => PresetBackendEvent::Failed {
                    action: "list".to_owned(),
                    message: error,
                },
            };
            let next = {
                let mut inner = shared
                    .inner
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                inner.events.push_back(event);
                match inner.list_next.take() {
                    Some(next) => Some(next),
                    None => {
                        inner.list_pending = false;
                        None
                    }
                }
            };
            if let Some(next) = next {
                Self::spawn_list(shared, next);
            }
        });
    }

    /// Spawn the POST for an accepted import file input (the `import` op stays pending).
    fn spawn_import(&self, request: PresetRequest) {
        self.spawn("import", request, |response| {
            let name = model::parse_name(&response.text)?;
            Ok(PresetBackendEvent::Imported { name })
        });
    }

    /// Poll the pending browser file input (if any) and start the import POST.
    fn poll_import(&self) {
        let Some(ops) = browser_ops() else {
            return;
        };
        let outcome = {
            let mut inner = self.lock();
            if !inner.import.is_pending() {
                return;
            }
            inner.import.poll(ops.as_ref())
        };
        let Some(outcome) = outcome else {
            return;
        };
        match outcome {
            Ok(request) => self.spawn_import(request),
            Err(message) if message == model::IMPORT_CANCELLED => {
                self.lock().pending.finish("import");
            }
            Err(message) => {
                let mut inner = self.lock();
                inner.pending.finish("import");
                inner.events.push_back(PresetBackendEvent::Failed {
                    action: "import".to_owned(),
                    message,
                });
            }
        }
    }

    /// Overwrite an existing user preset.
    ///
    /// The service `PUT /presets/user/{name}` uses save semantics (it creates a
    /// new preset when the file is missing), so the desktop “selected file no
    /// longer exists” behaviour is preserved by a `GET /presets/user/{name}`
    /// preflight: a 404 maps to the same Chinese missing-file message and the
    /// list refresh instead of silently creating a preset.
    fn begin_overwrite(&self, name: &str, preset: &PresetV6, extra_save_output_location: bool) {
        if !self.lock().pending.try_begin("overwrite") {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let name = name.to_owned();
        let preset = preset.clone();
        spawn_local(async move {
            let event =
                Self::run_overwrite(&shared, &name, preset, extra_save_output_location).await;
            let mut inner = shared
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.pending.finish("overwrite");
            inner.events.push_back(event);
        });
    }

    async fn run_overwrite(
        shared: &Arc<Shared>,
        name: &str,
        preset: PresetV6,
        extra_save_output_location: bool,
    ) -> PresetBackendEvent {
        let check = model::load_request(PresetSource::User, name);
        let detail = match api::request(
            &shared.web,
            check.method,
            &check.path,
            check.body.as_deref(),
        )
        .await
        {
            Ok(response) if response.is_success() => match model::parse_detail(&response.text) {
                Ok(detail) => detail,
                Err(message) => {
                    return PresetBackendEvent::Failed {
                        action: "overwrite".to_owned(),
                        message,
                    };
                }
            },
            Ok(response) => {
                return PresetBackendEvent::Failed {
                    action: "overwrite".to_owned(),
                    message: model::map_http_error("overwrite", response.status, &response.text),
                };
            }
            Err(error) => {
                return PresetBackendEvent::Failed {
                    action: "overwrite".to_owned(),
                    message: error,
                };
            }
        };
        let put = match model::overwrite_request(&detail.name, &preset, extra_save_output_location)
        {
            Ok(request) => request,
            Err(message) => {
                return PresetBackendEvent::Failed {
                    action: "overwrite".to_owned(),
                    message,
                };
            }
        };
        match api::request(&shared.web, put.method, &put.path, put.body.as_deref()).await {
            Ok(response) if response.is_success() => match model::parse_name(&response.text) {
                Ok(saved) => PresetBackendEvent::Saved { name: saved },
                Err(message) => PresetBackendEvent::Failed {
                    action: "overwrite".to_owned(),
                    message,
                },
            },
            Ok(response) => PresetBackendEvent::Failed {
                action: "overwrite".to_owned(),
                message: model::map_http_error("overwrite", response.status, &response.text),
            },
            Err(error) => PresetBackendEvent::Failed {
                action: "overwrite".to_owned(),
                message: error,
            },
        }
    }

    /// Update a user preset note: GET the preset, set the note, PUT it back with
    /// the explicit output-location preserve flag (same rule as desktop `save`).
    fn begin_update_note(&self, name: &str, note: &str) {
        if !self.lock().pending.try_begin("update_note") {
            return;
        }
        let shared = Arc::clone(&self.shared);
        let name = name.to_owned();
        let note = note.trim().to_owned();
        spawn_local(async move {
            let event = Self::run_update_note(&shared, &name, note).await;
            let mut inner = shared
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.pending.finish("update_note");
            inner.events.push_back(event);
        });
    }

    async fn run_update_note(shared: &Arc<Shared>, name: &str, note: String) -> PresetBackendEvent {
        let load = model::load_request(PresetSource::User, name);
        let detail = match api::request(&shared.web, load.method, &load.path, load.body.as_deref())
            .await
        {
            Ok(response) if response.is_success() => match model::parse_detail(&response.text) {
                Ok(detail) => detail,
                Err(message) => {
                    return PresetBackendEvent::Failed {
                        action: "update_note".to_owned(),
                        message,
                    };
                }
            },
            Ok(response) => {
                return PresetBackendEvent::Failed {
                    action: "update_note".to_owned(),
                    message: model::map_http_error("update_note", response.status, &response.text),
                };
            }
            Err(error) => {
                return PresetBackendEvent::Failed {
                    action: "update_note".to_owned(),
                    message: error,
                };
            }
        };
        let mut preset = detail.preset;
        preset.preset_note = note.clone();
        let keep_output_location =
            preset.extra_save_output_location || !preset.output_location.trim().is_empty();
        let put = match model::overwrite_request(&detail.name, &preset, keep_output_location) {
            Ok(request) => request,
            Err(message) => {
                return PresetBackendEvent::Failed {
                    action: "update_note".to_owned(),
                    message,
                };
            }
        };
        match api::request(&shared.web, put.method, &put.path, put.body.as_deref()).await {
            Ok(response) if response.is_success() => match model::parse_name(&response.text) {
                Ok(saved) => PresetBackendEvent::NoteSaved { name: saved, note },
                Err(message) => PresetBackendEvent::Failed {
                    action: "update_note".to_owned(),
                    message,
                },
            },
            Ok(response) => PresetBackendEvent::Failed {
                action: "update_note".to_owned(),
                message: model::map_http_error("update_note", response.status, &response.text),
            },
            Err(error) => PresetBackendEvent::Failed {
                action: "update_note".to_owned(),
                message: error,
            },
        }
    }
}

impl PresetBackend for HttpPresetBackend {
    fn request_list(&self, source: PresetSource) {
        let spawn_source = {
            let mut inner = self.lock();
            if inner.list_pending {
                inner.list_next = Some(source);
                None
            } else {
                inner.list_pending = true;
                Some(source)
            }
        };
        if let Some(source) = spawn_source {
            Self::spawn_list(Arc::clone(&self.shared), source);
        }
    }

    fn request_load(&self, source: PresetSource, name: &str) {
        let request = model::load_request(source, name);
        self.spawn("load", request, move |response| {
            let detail = model::parse_detail(&response.text)?;
            Ok(PresetBackendEvent::Loaded {
                source,
                name: detail.name,
                preset: Box::new(detail.preset),
            })
        });
    }

    fn save_new(&self, name: &str, preset: &PresetV6, extra_save_output_location: bool) {
        let request = match model::save_new_request(name, preset, extra_save_output_location) {
            Ok(request) => request,
            Err(message) => {
                self.push(PresetBackendEvent::Failed {
                    action: "save_new".to_owned(),
                    message,
                });
                return;
            }
        };
        self.begin_mutation("save_new", request, |response| {
            let name = model::parse_name(&response.text)?;
            Ok(PresetBackendEvent::SavedNew { name })
        });
    }

    fn overwrite(&self, name: &str, preset: &PresetV6, extra_save_output_location: bool) {
        self.begin_overwrite(name, preset, extra_save_output_location);
    }

    fn copy(&self, source: PresetSource, name: &str) {
        let request = model::copy_request(name);
        self.begin_mutation("copy", request, move |response| {
            let actual = model::parse_name(&response.text)?;
            Ok(PresetBackendEvent::Copied {
                source,
                name: actual,
            })
        });
    }

    fn delete(&self, name: &str) {
        let request = model::delete_request(name);
        let deleted_name = name.to_owned();
        self.begin_mutation("delete", request, move |_response| {
            Ok(PresetBackendEvent::Deleted { name: deleted_name })
        });
    }

    fn rename(&self, old_name: &str, new_name: &str) {
        let request = model::rename_request(old_name, new_name);
        let old_name = old_name.to_owned();
        self.begin_mutation("rename", request, move |response| {
            let actual = model::parse_name(&response.text)?;
            Ok(PresetBackendEvent::Renamed {
                old_name,
                new_name: actual,
            })
        });
    }

    fn update_note(&self, name: &str, note: &str) {
        self.begin_update_note(name, note);
    }

    fn reorder(&self, source: PresetSource, names: &[String]) {
        if source != PresetSource::User {
            self.push(PresetBackendEvent::Failed {
                action: "reorder".to_owned(),
                message: "只有用户预设可以调整顺序；内置/社区预设只读".to_owned(),
            });
            return;
        }
        let request = model::order_request(names);
        self.begin_mutation("reorder", request, move |_response| {
            Ok(PresetBackendEvent::OrderSaved { source })
        });
    }

    fn begin_import(&self) {
        let mut inner = self.lock();
        // A previous picker whose cancel was never reported (e.g. an engine
        // without the input `cancel` event and a missed focus) must not block
        // the next import: release its stale picker/op state first. An in-flight
        // import POST (`ImportFlow` no longer pending) still blocks duplicates.
        if inner.import.is_pending() {
            inner.import.cancel();
            inner.pending.finish("import");
        }
        if !inner.pending.try_begin("import") {
            return;
        }
        let Some(ops) = browser_ops() else {
            inner.pending.finish("import");
            inner.events.push_back(PresetBackendEvent::Failed {
                action: "import".to_owned(),
                message: "无法打开预设导入：文件输入不可用".to_owned(),
            });
            return;
        };
        if let Err(message) = inner.import.begin(ops.as_ref()) {
            inner.pending.finish("import");
            inner.events.push_back(PresetBackendEvent::Failed {
                action: "import".to_owned(),
                message,
            });
        }
    }

    fn begin_export(&self, source: PresetSource, name: &str) {
        let Some(ops) = browser_ops() else {
            self.push(PresetBackendEvent::Failed {
                action: "export".to_owned(),
                message: "无法导出预设：下载不可用".to_owned(),
            });
            return;
        };
        match model::download_export(ops.as_ref(), source, name) {
            Ok(()) => self.push(PresetBackendEvent::Exported {
                source,
                name: name.to_owned(),
            }),
            Err(message) => self.push(PresetBackendEvent::Failed {
                action: "export".to_owned(),
                message,
            }),
        }
    }

    fn take_events(&self) -> Vec<PresetBackendEvent> {
        self.poll_import();
        self.lock().events.drain(..).collect()
    }

    fn supports_browser_io(&self) -> bool {
        true
    }
}
