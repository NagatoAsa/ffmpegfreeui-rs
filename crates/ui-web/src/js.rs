//! Small browser interop helpers (window/document/history/localStorage/SSE).
//!
//! Kept free of shell state so the production shell, DOM adapters and the e2e
//! hook can share them.

use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use web_sys::{EventSource, Window};

/// `localStorage` key for Web-only UI preferences (theme/scale/font/animations;
/// never password/token/window fields). Mirrors `remote::settings::UiSettings`.
pub const LOCAL_UI_KEY: &str = "ffmpegfreeui.web.ui.v1";

/// Browser window (if available).
#[must_use]
pub fn window() -> Option<Window> {
    web_sys::window()
}

/// `location.search` (with leading `?`), empty when unavailable.
#[must_use]
pub fn current_search() -> String {
    window()
        .and_then(|window| window.location().search().ok())
        .unwrap_or_default()
}

/// Read a `localStorage` string; unavailable storage is treated as absent.
#[must_use]
pub fn local_storage_get(key: &str) -> Option<String> {
    window()
        .and_then(|window| window.local_storage().ok().flatten())
        .and_then(|storage| storage.get_item(key).ok().flatten())
}

/// Write a `localStorage` string (silently ignored when storage is unavailable).
pub fn local_storage_set(key: &str, value: &str) {
    if let Some(storage) = window().and_then(|window| window.local_storage().ok().flatten()) {
        let _ = storage.set_item(key, value);
    }
}

/// Set `document.title` (browser tab title; shows the current page).
pub fn set_document_title(title: &str) {
    if let Some(document) = window().and_then(|window| window.document()) {
        document.set_title(title);
    }
}

/// Replace the current URL query without adding a history entry, so a browser
/// refresh restores the current page/subpage.
pub fn replace_url_query(query: &str) -> Result<(), String> {
    let window = window().ok_or_else(|| "window 不可用".to_owned())?;
    let history = window
        .history()
        .map_err(|error| crate::api::js_error_text(&error))?;
    history
        .replace_state_with_url(&JsValue::NULL, "", Some(query))
        .map_err(|error| crate::api::js_error_text(&error))
}

/// Create `new EventSource(url, { withCredentials: true })`.
///
/// The same-origin cookie is sent even with the default `withCredentials=false`,
/// but the browser shell requests credentials explicitly to match the Web client
/// contract. Constructed through `Reflect` so `web-sys`' `EventSourceInit`
/// feature is not required (Cargo features are fixed).
pub fn open_event_source(url: &str) -> Result<EventSource, String> {
    let window = window().ok_or_else(|| "window 不可用".to_owned())?;
    let constructor = js_sys::Reflect::get(&window, &JsValue::from_str("EventSource"))
        .map_err(|error| crate::api::js_error_text(&error))?
        .dyn_into::<js_sys::Function>()
        .map_err(|_| "缺少 EventSource".to_owned())?;
    let init = js_sys::Object::new();
    js_sys::Reflect::set(&init, &JsValue::from_str("withCredentials"), &JsValue::TRUE)
        .map_err(|error| crate::api::js_error_text(&error))?;
    let arguments = js_sys::Array::of2(&JsValue::from_str(url), &init.into());
    let source = js_sys::Reflect::construct(&constructor, &arguments)
        .map_err(|error| crate::api::js_error_text(&error))?;
    source
        .dyn_into::<EventSource>()
        .map_err(|_| "EventSource 构造结果类型异常".to_owned())
}
