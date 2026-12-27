//! E2E hook (`window.__ffmpegfreeuiE2E`) compiled only with the `e2e` feature.
//!
//! Shape: `{ controls(): [{ name, rect: [minX, minY, maxX, maxY] }],
//! state(): {...}, clear() }`. `rect` is in egui logical points (callers apply
//! `pixels_per_point`, also exposed in `state()`). The production bundle never
//! contains this module or the `__ffmpegfreeuiE2E` string.

use std::sync::{Mutex, OnceLock};

use js_sys::{Array, JSON, Object, Reflect};
use wasm_bindgen::JsValue;
use wasm_bindgen::prelude::*;

/// Latest shell state snapshot as a JSON string (set by the shell each frame).
static STATE_JSON: OnceLock<Mutex<String>> = OnceLock::new();

fn state_cell() -> &'static Mutex<String> {
    STATE_JSON.get_or_init(|| Mutex::new("{}".to_owned()))
}

/// Publish the current shell state snapshot for `state()`.
pub fn set_state(json: String) {
    *state_cell()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = json;
}

/// Record a control rectangle under `name` (egui logical points).
pub fn anchor(name: &str, rect: egui::Rect) {
    ffmpegfreeui_rs_ui::e2e::record_control(name, rect);
}

/// Build a fresh hook object.
pub fn hook_object() -> JsValue {
    let hook = Object::new();
    let controls = Closure::<dyn Fn() -> JsValue>::new(controls_js);
    let _ = Reflect::set(&hook, &JsValue::from_str("controls"), controls.as_ref());
    controls.forget();
    let state = Closure::<dyn Fn() -> JsValue>::new(state_js);
    let _ = Reflect::set(&hook, &JsValue::from_str("state"), state.as_ref());
    state.forget();
    let clear = Closure::<dyn Fn()>::new(ffmpegfreeui_rs_ui::e2e::clear);
    let _ = Reflect::set(&hook, &JsValue::from_str("clear"), clear.as_ref());
    clear.forget();
    hook.into()
}

/// Install `window.__ffmpegfreeuiE2E` when the wasm handle is created.
pub fn install() {
    if let Some(window) = web_sys::window() {
        let _ = Reflect::set(
            &window,
            &JsValue::from_str("__ffmpegfreeuiE2E"),
            &hook_object(),
        );
    }
}

fn controls_js() -> JsValue {
    let controls = Array::new();
    for (name, [min_x, min_y, max_x, max_y]) in ffmpegfreeui_rs_ui::e2e::controls() {
        let entry = Object::new();
        let _ = Reflect::set(
            &entry,
            &JsValue::from_str("name"),
            &JsValue::from_str(&name),
        );
        let rect = Array::new();
        rect.push(&JsValue::from_f64(f64::from(min_x)));
        rect.push(&JsValue::from_f64(f64::from(min_y)));
        rect.push(&JsValue::from_f64(f64::from(max_x)));
        rect.push(&JsValue::from_f64(f64::from(max_y)));
        let _ = Reflect::set(&entry, &JsValue::from_str("rect"), &rect);
        controls.push(&entry);
    }
    controls.into()
}

fn state_js() -> JsValue {
    let json = state_cell()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    JSON::parse(&json).unwrap_or(JsValue::NULL)
}
