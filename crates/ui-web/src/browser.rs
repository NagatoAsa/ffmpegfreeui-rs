//! Browser DOM primitives for the `BrowserOps` port: anchor
//! download, clipboard write (async Clipboard API with a synchronous
//! `execCommand('copy')` fallback for non-secure contexts) and the
//! `beforeunload` dirty guard.
//!
//! The `BrowserOps` adapter in `dom.rs` owns file inputs and delegates these
//! primitives here. Pure state transitions (failure notices, fallback element,
//! dirty-guard switching) live in `ffmpegfreeui_rs_ui::remote::browser` /
//! `crate::core::browser` so they are unit-tested natively.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use ffmpegfreeui_rs_ui::remote::browser::{COPY_FAILED_PREFIX, CopyRequest, copy_failure_notice};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{Event, HtmlAnchorElement, HtmlTextAreaElement, Window};

use crate::core::browser::{DirtyGuardSwitch, fallback_copy_element};
use crate::js;

/// Trigger a same-origin download with `<a download>`; returns a neutral
/// failure detail (the adapter prefixes it with 「下载失败：」).
pub fn trigger_download(url: &str, filename: &str) -> Result<(), String> {
    let Some(document) = js::window().and_then(|window| window.document()) else {
        return Err("窗口不可用".to_owned());
    };
    let anchor = document
        .create_element("a")
        .and_then(|element| {
            element
                .dyn_into::<HtmlAnchorElement>()
                .map_err(|_| JsValue::from_str("anchor"))
        })
        .map_err(|_| "无法创建下载链接".to_owned())?;
    anchor.set_href(url);
    anchor.set_download(filename);
    let Some(body) = document.body() else {
        return Err("document.body 不可用".to_owned());
    };
    let _ = body.append_child(&anchor);
    anchor.click();
    let _ = body.remove_child(&anchor);
    Ok(())
}

/// 下一个异步复制 ticket（单调递增；一次消费）。
static NEXT_COPY_TICKET: AtomicU64 = AtomicU64::new(1);

/// Begin copying `text` to the clipboard.
///
/// - Secure contexts with the Clipboard API use `navigator.clipboard.writeText`
///   and return [`CopyRequest::Pending`]; the promise result is stored under a
///   ticket and read by `BrowserOps::poll_copy_result`. The adapter never shows
///   a notice itself and never reports success before the promise resolves.
/// - Non-secure contexts (plain HTTP LAN origins) fall back to a hidden
///   `<textarea>` + `document.execCommand('copy')` and return the synchronous
///   result ([`CopyRequest::Done`]); the `<textarea>` keeps multi-line paths,
///   command lines and logs intact.
/// - A missing window/API is an immediate neutral failure.
pub fn begin_copy(
    text: &str,
    results: Arc<Mutex<HashMap<u64, Result<(), String>>>>,
) -> CopyRequest {
    let Some(window) = js::window() else {
        return CopyRequest::Done(Err(COPY_FAILED_PREFIX.to_owned()));
    };
    let has_clipboard = window.is_secure_context() && {
        let navigator = window.navigator();
        let target: &JsValue = navigator.as_ref();
        js_sys::Reflect::has(target, &JsValue::from_str("clipboard")).unwrap_or(false)
    };
    if !has_clipboard {
        return match fallback_copy(&window, text) {
            Ok(()) => CopyRequest::Done(Ok(())),
            Err(error) => CopyRequest::Done(Err(error)),
        };
    }
    let ticket = NEXT_COPY_TICKET.fetch_add(1, Ordering::Relaxed);
    let promise = window.navigator().clipboard().write_text(text);
    spawn_local(async move {
        let result = match JsFuture::from(promise).await {
            Ok(_) => Ok(()),
            // Keep the user-visible reason neutral (never leak raw JS error/stack text).
            Err(_) => Err(copy_failure_notice("剪贴板不可用")),
        };
        results
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(ticket, result);
    });
    CopyRequest::Pending(ticket)
}

/// `document.execCommand('copy')` fallback for non-secure contexts.
///
/// Uses a hidden `<textarea>` (not `<input type=text>`) so multi-line text is
/// copied verbatim; failure is returned as a neutral notice.
fn fallback_copy(window: &Window, text: &str) -> Result<(), String> {
    let Some(document) = window.document() else {
        return Err(COPY_FAILED_PREFIX.to_owned());
    };
    let fallback = fallback_copy_element(text);
    let Ok(element) = document.create_element(fallback.tag) else {
        return Err(COPY_FAILED_PREFIX.to_owned());
    };
    let Ok(textarea) = element.dyn_into::<HtmlTextAreaElement>() else {
        return Err(COPY_FAILED_PREFIX.to_owned());
    };
    textarea.set_value(&fallback.value);
    let _ = textarea.set_attribute(
        "style",
        "position:fixed;left:-9999px;top:0;opacity:0;pointer-events:none",
    );
    let Some(body) = document.body() else {
        return Err(COPY_FAILED_PREFIX.to_owned());
    };
    let _ = body.append_child(&textarea);
    let _ = textarea.focus();
    textarea.select();
    let exec = {
        let target: &JsValue = document.as_ref();
        js_sys::Reflect::get(target, &JsValue::from_str("execCommand"))
            .ok()
            .and_then(|function| function.dyn_into::<js_sys::Function>().ok())
    };
    let copied = exec
        .and_then(|function| {
            let target: &JsValue = document.as_ref();
            function.call1(target, &JsValue::from_str("copy")).ok()
        })
        .and_then(|value| value.as_bool())
        .unwrap_or(false);
    let _ = body.remove_child(&textarea);
    if copied {
        Ok(())
    } else {
        Err(COPY_FAILED_PREFIX.to_owned())
    }
}

/// `beforeunload` guard state: pure switch + the `!Send` DOM closure.
struct DirtyGuardState {
    switch: DirtyGuardSwitch,
    listener: Option<Closure<dyn FnMut(Event)>>,
}

thread_local! {
    static DIRTY_GUARD: RefCell<DirtyGuardState> = RefCell::new(DirtyGuardState {
        switch: DirtyGuardSwitch::default(),
        listener: None,
    });
}

/// Install/remove the `beforeunload` prompt; duplicate states are no-ops.
pub fn set_dirty_guard(enabled: bool) {
    DIRTY_GUARD.with(|cell| {
        let mut state = cell.borrow_mut();
        let Some(enabled) = state.switch.set(enabled) else {
            return;
        };
        if enabled {
            let Some(window) = js::window() else {
                return;
            };
            let closure = Closure::<dyn FnMut(Event)>::new(move |event: Event| {
                event.prevent_default();
                let _ = js_sys::Reflect::set(
                    &event,
                    &JsValue::from_str("returnValue"),
                    &JsValue::from_str(""),
                );
            });
            if window
                .add_event_listener_with_callback("beforeunload", closure.as_ref().unchecked_ref())
                .is_ok()
            {
                state.listener = Some(closure);
            }
        } else if let Some(closure) = state.listener.take() {
            if let Some(window) = js::window() {
                let _ = window.remove_event_listener_with_callback(
                    "beforeunload",
                    closure.as_ref().unchecked_ref(),
                );
            }
        }
    });
}
