//! Browser DOM adapter for the `BrowserOps` port (download / clipboard / dirty
//! guard / file input) plus the shared DOM-player cleanup hook.
//!
//! The Web shell installs [`BrowserBrowserOps`] once at startup so `ui` pages
//! can trigger browser-native downloads, copies, leave prompts and file inputs
//! without knowing about `web-sys`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use ffmpegfreeui_rs_ui::events::{AppUiEvent, UiNoticeLevel};
use ffmpegfreeui_rs_ui::remote::browser::{
    BrowserOps, CopyRequest, FileInputData, download_failure_notice,
    install_browser_ops as install_browser_ops_port,
};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{Event, HtmlInputElement};

use crate::api::{WebState, js_error_text};
use crate::js;

/// DOM-backed [`BrowserOps`] implementation for the browser shell.
pub struct BrowserBrowserOps {
    web: Arc<WebState>,
    inputs: Arc<Mutex<HashMap<u64, Result<FileInputData, String>>>>,
    /// Async clipboard results keyed by ticket (read by `poll_copy_result`).
    copy_results: Arc<Mutex<HashMap<u64, Result<(), String>>>>,
}

// `Closure` is `!Send`, while the `BrowserOps` port is `Send + Sync` (the browser
// is single-threaded). The hidden file inputs therefore live in a thread-local
// registry instead of a struct field; the beforeunload guard lives in
// `crate::browser`.
thread_local! {
    /// Open hidden file inputs waiting for a selection/cancel result. The input
    /// stays attached (hidden) until resolved so the browser can deliver its
    /// `cancel` event and window-focus fallback can clean it up.
    static PENDING_INPUTS: RefCell<HashMap<u64, PendingInput>> = RefCell::new(HashMap::new());
    /// Whether the one-shot window focus fallback listener was installed.
    static FILE_INPUT_FOCUS_HOOK: Cell<bool> = const { Cell::new(false) };
}

/// One open hidden `<input type=file>` waiting for the user to pick or cancel.
struct PendingInput {
    input: HtmlInputElement,
    results: Arc<Mutex<HashMap<u64, Result<FileInputData, String>>>>,
    /// Set by the change/cancel/focus paths so a result is delivered at most once.
    claimed: Arc<AtomicBool>,
}

/// Remove a resolved file input from the DOM and the pending registry.
fn remove_pending_input(callback_id: u64, input: &HtmlInputElement) {
    PENDING_INPUTS.with(|cell| {
        cell.borrow_mut().remove(&callback_id);
    });
    if let Some(parent) = input.parent_node() {
        let _ = parent.remove_child(input);
    }
}

/// Deliver a file-input result once (first result wins; later ones are ignored).
fn store_file_input_result(
    results: &Arc<Mutex<HashMap<u64, Result<FileInputData, String>>>>,
    callback_id: u64,
    result: Result<FileInputData, String>,
) {
    results
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .entry(callback_id)
        .or_insert(result);
}

/// Resolve an open file input as cancelled (`未选择文件`) unless a selection
/// already claimed it. Used by the input `cancel` event and the focus fallback.
fn cancel_file_input(
    callback_id: u64,
    input: &HtmlInputElement,
    results: &Arc<Mutex<HashMap<u64, Result<FileInputData, String>>>>,
    claimed: &Arc<AtomicBool>,
) {
    if claimed.swap(true, Ordering::AcqRel) {
        return;
    }
    remove_pending_input(callback_id, input);
    store_file_input_result(results, callback_id, Err("未选择文件".to_owned()));
}

/// Resolve every still-unclaimed open file input as cancelled.
///
/// Called shortly after the window regains focus: closing the browser file
/// dialog without choosing a file returns focus to the window. Modern browsers
/// also fire the input `cancel` event; this fallback covers older engines and
/// the case where the cancel event is not delivered.
fn settle_unclaimed_file_inputs() {
    let stale: Vec<(u64, PendingInput)> = PENDING_INPUTS.with(|cell| {
        let mut map = cell.borrow_mut();
        let ids: Vec<u64> = map
            .iter()
            .filter(|(_, pending)| !pending.claimed.load(Ordering::Acquire))
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter()
            .filter_map(|id| map.remove(&id).map(|pending| (id, pending)))
            .collect()
    });
    for (callback_id, pending) in stale {
        if pending.claimed.swap(true, Ordering::AcqRel) {
            // A change event claimed it while settling; its handler delivers the result.
            continue;
        }
        if let Some(parent) = pending.input.parent_node() {
            let _ = parent.remove_child(&pending.input);
        }
        store_file_input_result(&pending.results, callback_id, Err("未选择文件".to_owned()));
    }
}

/// Defer the unclaimed-input settle until pending change/read events ran.
fn schedule_settle_unclaimed_file_inputs() {
    let has_pending = PENDING_INPUTS.with(|cell| !cell.borrow().is_empty());
    if !has_pending {
        return;
    }
    let Some(window) = js::window() else {
        return;
    };
    let callback = Closure::<dyn FnMut()>::once(Box::new(settle_unclaimed_file_inputs));
    let _ = window.set_timeout_with_callback_and_timeout_and_arguments_0(
        callback.as_ref().unchecked_ref(),
        250,
    );
    callback.forget();
}

/// Install the window focus fallback once.
fn install_file_input_focus_hook() {
    if FILE_INPUT_FOCUS_HOOK.with(|flag| flag.replace(true)) {
        return;
    }
    let Some(window) = js::window() else {
        return;
    };
    let on_focus = Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
        schedule_settle_unclaimed_file_inputs();
    });
    if window
        .add_event_listener_with_callback("focus", on_focus.as_ref().unchecked_ref())
        .is_ok()
    {
        on_focus.forget();
    }
}

impl BrowserBrowserOps {
    /// Create the adapter around the shared browser state (for error notices).
    #[must_use]
    pub fn new(web: Arc<WebState>) -> Self {
        Self {
            web,
            inputs: Arc::new(Mutex::new(HashMap::new())),
            copy_results: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    fn notify_error(&self, text: String) {
        self.web.push_event(AppUiEvent::Notice {
            level: UiNoticeLevel::Error,
            text,
        });
    }
}

impl BrowserOps for BrowserBrowserOps {
    fn download(&self, url: &str, filename: &str) {
        if let Err(error) = crate::browser::trigger_download(url, filename) {
            self.notify_error(download_failure_notice(&error));
        }
    }

    fn copy_text(&self, text: &str) -> bool {
        // Synchronous compatibility entry: a pending async clipboard write is
        // accepted; shared UI callers use `begin_copy`/`poll_copy_result` so
        // success notices wait for confirmation.
        match self.begin_copy(text) {
            CopyRequest::Done(result) => result.is_ok(),
            CopyRequest::Pending(_) => true,
        }
    }

    fn begin_copy(&self, text: &str) -> CopyRequest {
        crate::browser::begin_copy(text, Arc::clone(&self.copy_results))
    }

    fn poll_copy_result(&self, ticket: u64) -> Option<Result<(), String>> {
        self.copy_results
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&ticket)
    }

    fn set_dirty_guard(&self, enabled: bool) {
        crate::browser::set_dirty_guard(enabled);
    }

    fn open_file_input(&self, accept: &str, callback_id: u64) {
        let Some(document) = js::window().and_then(|window| window.document()) else {
            self.inputs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(callback_id, Err("文件选择失败：document 不可用".to_owned()));
            return;
        };
        let Ok(input) = document.create_element("input").and_then(|element| {
            element
                .dyn_into::<HtmlInputElement>()
                .map_err(|_| JsValue::NULL)
        }) else {
            self.inputs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(callback_id, Err("文件选择失败：无法创建 input".to_owned()));
            return;
        };
        input.set_type("file");
        if !accept.is_empty() {
            input.set_accept(accept);
        }
        let _ = input.set_attribute("style", "display:none");
        let claimed = Arc::new(AtomicBool::new(false));
        let results = Arc::clone(&self.inputs);

        let input_for_change = input.clone();
        let claimed_for_change = Arc::clone(&claimed);
        let results_for_change = Arc::clone(&results);
        let on_change = Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
            if claimed_for_change.swap(true, Ordering::AcqRel) {
                return;
            }
            remove_pending_input(callback_id, &input_for_change);
            let selected = input_for_change
                .files()
                .and_then(|files| files.get(0))
                .map(|file| (file.name(), file));
            let Some((name, file)) = selected else {
                store_file_input_result(
                    &results_for_change,
                    callback_id,
                    Err("未选择文件".to_owned()),
                );
                return;
            };
            let results = Arc::clone(&results_for_change);
            spawn_local(async move {
                let read = JsFuture::from(file.text()).await;
                let outcome = match read {
                    Ok(value) => Ok(FileInputData {
                        name,
                        text: value.as_string().unwrap_or_default(),
                    }),
                    Err(error) => Err(format!("读取文件失败：{}", js_error_text(&error))),
                };
                store_file_input_result(&results, callback_id, outcome);
            });
        });
        input.set_onchange(Some(on_change.as_ref().unchecked_ref()));
        on_change.forget();

        // Cancel event (modern browsers) resolves the input without a change event.
        let input_for_cancel = input.clone();
        let claimed_for_cancel = Arc::clone(&claimed);
        let results_for_cancel = Arc::clone(&results);
        let on_cancel = Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
            cancel_file_input(
                callback_id,
                &input_for_cancel,
                &results_for_cancel,
                &claimed_for_cancel,
            );
        });
        let _ =
            input.add_event_listener_with_callback("cancel", on_cancel.as_ref().unchecked_ref());
        on_cancel.forget();

        // Keep the (hidden) input attached until resolved; removed on change/cancel/settle.
        PENDING_INPUTS.with(|cell| {
            cell.borrow_mut().insert(
                callback_id,
                PendingInput {
                    input: input.clone(),
                    results: Arc::clone(&results),
                    claimed: Arc::clone(&claimed),
                },
            );
        });
        if let Some(body) = document.body() {
            let _ = body.append_child(&input);
        }
        input.click();
    }

    fn poll_file_input(&self, callback_id: u64) -> Option<Result<FileInputData, String>> {
        self.inputs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&callback_id)
    }
}

/// Install the DOM-backed `BrowserOps` once at shell startup.
pub fn install_browser_ops(web: Arc<WebState>) {
    let ops = Arc::new(BrowserBrowserOps::new(web));
    // Re-installing is a no-op; keep the already installed adapter.
    let _ = install_browser_ops_port(ops);
    install_file_input_focus_hook();
}

/// Close the DOM player if an `HtmlPlayer` port is installed (route leave,
/// logout/401 and page hide). Safe when the player is not yet implemented.
pub fn close_player() {
    if let Some(player) = ffmpegfreeui_rs_ui::remote::player::html_player() {
        player.close();
    }
}

static PAGEHIDE_HOOK: AtomicBool = AtomicBool::new(false);

/// Install the `pagehide` listener that stops the DOM player when the browser
/// refreshes/closes the tab (P42: refresh cleanup point).
pub fn install_player_cleanup() {
    if PAGEHIDE_HOOK.swap(true, Ordering::AcqRel) {
        return;
    }
    let Some(window) = js::window() else {
        return;
    };
    let closure = Closure::<dyn FnMut(Event)>::new(move |_event: Event| close_player());
    if window
        .add_event_listener_with_callback("pagehide", closure.as_ref().unchecked_ref())
        .is_ok()
    {
        closure.forget();
    }
}
