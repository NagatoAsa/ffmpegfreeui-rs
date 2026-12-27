//! Browser `HtmlPlayer` implementation: overlays a native
//! `<video controls>` / `<audio controls>` element on the egui canvas content
//! area and streams the same-origin `/api/v1/media?path=` endpoint (Cookie
//! session, Range/206).
//!
//! - no ffplay/background audio/custom decoding and no local process/thread:
//!   the browser owns decoding and playback controls;
//! - no autoplay: the element has `controls` and is never played from code;
//! - the pure decisions (URL encoding, element kind, state machine, error
//!   mapping, rect/CSS conversion) live in [`crate::core::player`] and are
//!   unit-tested natively;
//! - listeners (`loadedmetadata`/`durationchange`/`play`/`pause`/`timeupdate`/
//!   `ended`/`error`) update the shared model; an element `error` is refined by
//!   a HEAD preflight to distinguish 404/outside-root from format/decode errors;
//! - `close()` stops/removes the element, drops listeners, resets the model and
//!   resets the player page state; the shell calls it on route leave, logout,
//!   401/session expiry and `pagehide` (refresh/close tab). The root `Drop`
//!   implementation is a final defensive cleanup.

use std::cell::{Cell, RefCell};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};

use ffmpegfreeui_rs_ui::remote::player::{HtmlPlayer, PlayerStatusView, install_html_player};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::{JsFuture, spawn_local};
use web_sys::{Document, Event, HtmlElement, HtmlMediaElement};

use crate::api::{self, WebState};
use crate::core::player::{
    CssRect, ErrorSource, MediaElementKind, PLAYER_ELEMENT_ID, PlayerEvent, PlayerModel,
    element_kind, element_style, error_message, media_url, place_rect, scale_rect,
};

thread_local! {
    /// Mounted overlay element (DOM handles are `!Send`; the browser is
    /// single-threaded, like `dom.rs`).
    static PLAYER_DOM: RefCell<PlayerDom> = RefCell::new(PlayerDom::default());
    /// Event listeners of the current element: `(event name, closure)`. Removed
    /// from the element before the closures are dropped (a dropped web-sys
    /// closure that is still registered as a listener would throw "closure
    /// invoked recursively or after being dropped" on the next media event).
    static PLAYER_LISTENERS: RefCell<Vec<(&'static str, Closure<dyn FnMut(Event)>)>> =
        const { RefCell::new(Vec::new()) };
    /// Last rect passed to `set_rect` (already CSS pixels); positions a newly
    /// opened element before the next egui frame.
    static LAST_RECT: RefCell<Option<CssRect>> = const { RefCell::new(None) };
    /// Latest desired visibility (`true` while the element is mounted/visible).
    static LAST_VISIBLE: Cell<bool> = const { Cell::new(true) };
    /// Temporarily hidden by the page (e.g. a modal FilePicker is open over the canvas).
    static OVERLAY_HIDDEN: Cell<bool> = const { Cell::new(false) };
    /// One scheduled `requestAnimationFrame` callback (kept alive until it runs).
    static STYLE_FRAME: RefCell<Option<Closure<dyn FnMut()>>> = const { RefCell::new(None) };
    /// Whether a style animation-frame update is already scheduled.
    static STYLE_SCHEDULED: Cell<bool> = const { Cell::new(false) };
}

#[derive(Default)]
struct PlayerDom {
    element: Option<HtmlElement>,
    /// Last style written to the element (skip redundant DOM writes each frame).
    applied: Option<(CssRect, bool)>,
}

/// DOM-backed `HtmlPlayer` (installed once by the browser shell).
pub struct DomPlayer {
    web: Arc<WebState>,
    model: Arc<Mutex<PlayerModel>>,
}

impl DomPlayer {
    /// Create and install the browser player (idempotent for the shell).
    #[must_use]
    pub fn install(web: Arc<WebState>) -> Arc<Self> {
        let player = Arc::new(Self {
            web,
            model: Arc::new(Mutex::new(PlayerModel::new())),
        });
        let _ = install_html_player(player.clone());
        player
    }

    fn model(&self) -> MutexGuard<'_, PlayerModel> {
        lock_model(&self.model)
    }

    /// Create/append/listen/load the overlay element. Any failure cleans up the
    /// DOM and resets the model so the page reports a coherent error.
    fn mount_element(
        &self,
        kind: MediaElementKind,
        generation: u64,
        url: &str,
    ) -> Result<(), String> {
        let document = document().ok_or_else(|| "窗口不可用".to_owned())?;
        let body = document.body().ok_or_else(|| "页面不可用".to_owned())?;
        let element = document
            .create_element(kind.tag())
            .map_err(|error| api::js_error_text(&error))?;
        let element: HtmlElement = element
            .dyn_into()
            .map_err(|_| "无法创建播放器元素".to_owned())?;
        let _ = element.set_attribute("id", PLAYER_ELEMENT_ID);
        let _ = element.set_attribute("controls", "");
        let _ = element.set_attribute("preload", "metadata");
        let rect = LAST_RECT.with(|cell| *cell.borrow()).unwrap_or_default();
        let visible = !OVERLAY_HIDDEN.with(Cell::get);
        let _ = element.set_attribute("style", &element_style(&rect, visible));
        body.append_child(&element)
            .map_err(|error| api::js_error_text(&error))?;
        PLAYER_DOM.with(|cell| {
            let mut dom = cell.borrow_mut();
            dom.element = Some(element.clone());
            dom.applied = Some((rect, visible));
        });
        LAST_VISIBLE.with(|cell| cell.set(visible));
        let media: HtmlMediaElement = element
            .clone()
            .dyn_into()
            .map_err(|_| "播放器元素类型异常".to_owned())?;
        attach_listeners(
            &element,
            &media,
            Arc::clone(&self.model),
            Arc::clone(&self.web),
            generation,
            url.to_owned(),
        )?;
        // Start loading only after listeners are attached so an immediate
        // error is observed. No `play()` call: playback starts from the native
        // browser controls (autoplay policy).
        let _ = element.set_attribute("src", url);
        let _ = media.load();
        Ok(())
    }
}

fn lock_model(model: &Mutex<PlayerModel>) -> MutexGuard<'_, PlayerModel> {
    model
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn document() -> Option<Document> {
    web_sys::window()?.document()
}

/// CSS pixels per physical pixel + canvas origin.
///
/// eframe's `pixels_per_point` includes the browser DPR; CSS layout pixels are
/// `1 / devicePixelRatio` per physical pixel (the static shell's canvas is the
/// full viewport at origin 0,0). Reading `window.devicePixelRatio` instead of
/// `getBoundingClientRect`/`clientWidth` avoids forced layout reads inside egui
/// paints that eframe may run from its ResizeObserver callback (which otherwise
/// makes Chromium emit benign "ResizeObserver loop completed" errors during a
/// window resize).
fn canvas_metrics() -> (f64, f64, f64, f64) {
    let dpr = web_sys::window().map_or(1.0, |window| window.device_pixel_ratio());
    let scale = if dpr.is_finite() && dpr > 0.0 {
        1.0 / dpr
    } else {
        1.0
    };
    (scale, scale, 0.0, 0.0)
}

fn apply_style(
    element: &HtmlElement,
    applied: &mut Option<(CssRect, bool)>,
    rect: &CssRect,
    visible: bool,
) {
    if *applied == Some((*rect, visible)) {
        return;
    }
    let _ = element.set_attribute("style", &element_style(rect, visible));
    *applied = Some((*rect, visible));
}

/// Apply the latest rect/visibility on the next animation frame.
///
/// Resize updates from egui can run inside eframe's ResizeObserver callback;
/// mutating the overlay element there makes Chromium report a benign
/// "ResizeObserver loop completed with undelivered notifications" error while
/// the window is being resized (which the static shell's global error handler
/// would surface as a boot error). Deferring the DOM write to the next frame
/// keeps the same visual result and avoids the observer loop.
fn schedule_style_update() {
    if STYLE_SCHEDULED.replace(true) {
        return;
    }
    let Some(window) = web_sys::window() else {
        STYLE_SCHEDULED.set(false);
        return;
    };
    let closure = Closure::<dyn FnMut()>::new(move || {
        STYLE_SCHEDULED.set(false);
        let rect = LAST_RECT.with(|cell| *cell.borrow()).unwrap_or_default();
        let visible = LAST_VISIBLE.with(Cell::get);
        PLAYER_DOM.with(|cell| {
            let mut dom = cell.borrow_mut();
            let PlayerDom { element, applied } = &mut *dom;
            if let Some(element) = element.as_ref() {
                apply_style(element, applied, &rect, visible);
            }
        });
    });
    if window
        .request_animation_frame(closure.as_ref().unchecked_ref())
        .is_ok()
    {
        STYLE_FRAME.with(|cell| *cell.borrow_mut() = Some(closure));
    } else {
        STYLE_SCHEDULED.set(false);
    }
}

/// Apply `visible` to the current element immediately (`display:none` hides it so
/// the egui canvas — error message or the shared FilePicker modal — is usable).
fn apply_overlay_visibility(visible: bool) {
    LAST_VISIBLE.with(|cell| cell.set(visible));
    let rect = LAST_RECT.with(|cell| *cell.borrow()).unwrap_or_default();
    PLAYER_DOM.with(|cell| {
        let mut dom = cell.borrow_mut();
        let PlayerDom { element, applied } = &mut *dom;
        if let Some(element) = element.as_ref() {
            apply_style(element, applied, &rect, visible);
        }
    });
}

/// Hide/show the element for an error state (the egui page then paints the
/// Chinese error message in the viewport).
fn set_element_visible(visible: bool) {
    apply_overlay_visibility(visible);
}

/// Stop and remove the current element + listeners; safe when nothing is mounted.
fn detach_element() {
    // Detach the listeners first (while the closures are still alive), then
    // stop/remove the element, then drop the closures.
    let listeners = PLAYER_LISTENERS.with(|cell| std::mem::take(&mut *cell.borrow_mut()));
    PLAYER_DOM.with(|cell| {
        let mut dom = cell.borrow_mut();
        if let Some(element) = dom.element.take() {
            for (event, closure) in &listeners {
                let _ = element
                    .remove_event_listener_with_callback(event, closure.as_ref().unchecked_ref());
            }
            if let Ok(media) = element.clone().dyn_into::<HtmlMediaElement>() {
                let _ = media.pause();
                let _ = media.remove_attribute("src");
                let _ = media.load();
            }
            if let Some(parent) = element.parent_node() {
                let _ = parent.remove_child(&element);
            }
        }
        dom.applied = None;
    });
    drop(listeners);
}

fn current_media() -> Option<HtmlMediaElement> {
    PLAYER_DOM.with(|cell| {
        cell.borrow()
            .element
            .as_ref()
            .and_then(|element| element.clone().dyn_into::<HtmlMediaElement>().ok())
    })
}

fn finite_positive(value: f64) -> Option<f64> {
    (value.is_finite() && value > 0.0).then_some(value)
}

fn add_listener<F>(element: &HtmlElement, event: &'static str, handler: F) -> Result<(), String>
where
    F: FnMut(Event) + 'static,
{
    let closure = Closure::<dyn FnMut(Event)>::new(handler);
    element
        .add_event_listener_with_callback(event, closure.as_ref().unchecked_ref())
        .map_err(|error| api::js_error_text(&error))?;
    PLAYER_LISTENERS.with(|cell| cell.borrow_mut().push((event, closure)));
    Ok(())
}

fn attach_listeners(
    element: &HtmlElement,
    media: &HtmlMediaElement,
    model: Arc<Mutex<PlayerModel>>,
    web: Arc<WebState>,
    generation: u64,
    url: String,
) -> Result<(), String> {
    {
        let model = Arc::clone(&model);
        let media = media.clone();
        add_listener(element, "loadedmetadata", move |_event: Event| {
            let duration = finite_positive(media.duration());
            let mut model = lock_model(&model);
            if model.generation() == generation {
                model.apply_event(PlayerEvent::LoadedMetadata { duration });
            }
        })?;
    }
    {
        let model = Arc::clone(&model);
        let media = media.clone();
        add_listener(element, "durationchange", move |_event: Event| {
            let duration = finite_positive(media.duration());
            let mut model = lock_model(&model);
            if model.generation() == generation {
                model.apply_event(PlayerEvent::DurationChanged { duration });
            }
        })?;
    }
    {
        let model = Arc::clone(&model);
        add_listener(element, "play", move |_event: Event| {
            let mut model = lock_model(&model);
            if model.generation() == generation {
                model.apply_event(PlayerEvent::Play);
            }
        })?;
    }
    {
        let model = Arc::clone(&model);
        add_listener(element, "pause", move |_event: Event| {
            let mut model = lock_model(&model);
            if model.generation() == generation {
                model.apply_event(PlayerEvent::Pause);
            }
        })?;
    }
    {
        let model = Arc::clone(&model);
        let media = media.clone();
        add_listener(element, "timeupdate", move |_event: Event| {
            let position = media.current_time();
            let mut model = lock_model(&model);
            if model.generation() == generation {
                model.apply_event(PlayerEvent::TimeUpdate { position });
            }
        })?;
    }
    {
        let model = Arc::clone(&model);
        add_listener(element, "ended", move |_event: Event| {
            let mut model = lock_model(&model);
            if model.generation() == generation {
                model.apply_event(PlayerEvent::Ended);
            }
        })?;
    }
    {
        let model = Arc::clone(&model);
        let web = Arc::clone(&web);
        let media = media.clone();
        add_listener(element, "error", move |_event: Event| {
            let code = media.error().map(|error| error.code());
            if lock_model(&model).generation() != generation {
                return;
            }
            let model = Arc::clone(&model);
            let web = Arc::clone(&web);
            let url = url.clone();
            spawn_local(async move {
                // Refine the media error with a HEAD preflight: the same route
                // answers 404 for missing/outside-root files, while a 200 means
                // the browser rejected the format or failed to decode.
                let message = match api::request(&web, "HEAD", &url, None).await {
                    Ok(response) => match response.status {
                        200..=299 => error_message(ErrorSource::Media(code)),
                        // Session expiry: `api::request` already marked the
                        // session expired; the shell closes the player.
                        401 => return,
                        status => error_message(ErrorSource::Http(status)),
                    },
                    Err(_) => error_message(ErrorSource::Network),
                };
                let applied = lock_model(&model).fail_if_current(generation, message);
                if applied {
                    set_element_visible(false);
                }
            });
        })?;
    }
    Ok(())
}

impl HtmlPlayer for DomPlayer {
    fn open(&self, path: &Path) -> Result<(), String> {
        detach_element();
        let url = media_url(path);
        let kind = element_kind(path);
        let generation = {
            let mut model = self.model();
            model.open(path);
            model.generation()
        };
        if let Err(message) = self.mount_element(kind, generation, &url) {
            detach_element();
            self.model().close();
            return Err(message);
        }
        Ok(())
    }

    fn close(&self) {
        detach_element();
        self.model().close();
        OVERLAY_HIDDEN.with(|cell| cell.set(false));
        ffmpegfreeui_rs_ui::pages::player_web::reset();
    }

    fn set_rect(&self, rect: egui::Rect, ppp: f32) {
        let physical = scale_rect(rect.min.x, rect.min.y, rect.max.x, rect.max.y, ppp);
        let (scale_x, scale_y, origin_x, origin_y) = canvas_metrics();
        let css = place_rect(physical, scale_x, scale_y, origin_x, origin_y);
        LAST_RECT.with(|cell| *cell.borrow_mut() = Some(css));
        let visible = self.model().element_active() && !OVERLAY_HIDDEN.with(Cell::get);
        LAST_VISIBLE.with(|cell| cell.set(visible));
        let has_element = PLAYER_DOM.with(|cell| cell.borrow().element.is_some());
        if has_element {
            schedule_style_update();
        }
    }

    fn set_overlay_hidden(&self, hidden: bool) {
        if OVERLAY_HIDDEN.replace(hidden) == hidden {
            return;
        }
        let visible = self.model().element_active() && !hidden;
        apply_overlay_visibility(visible);
    }

    fn status(&self) -> PlayerStatusView {
        self.model().status()
    }

    fn seek(&self, position_secs: f64) {
        if !position_secs.is_finite() || position_secs < 0.0 {
            return;
        }
        let Some(media) = current_media() else {
            return;
        };
        let duration = media.duration();
        let target = if duration.is_finite() && duration > 0.0 {
            position_secs.min(duration)
        } else {
            position_secs
        };
        let _ = media.set_current_time(target);
    }

    fn play(&self) {
        if let Some(media) = current_media()
            && let Ok(promise) = media.play()
        {
            // Swallow a rejection (e.g. autoplay policy) so an ignored play()
            // never becomes an unhandled promise rejection in the page. The
            // player page never calls this; playback starts from the native
            // browser controls.
            spawn_local(async move {
                let _ = JsFuture::from(promise).await;
            });
        }
    }

    fn pause(&self) {
        if let Some(media) = current_media() {
            let _ = media.pause();
        }
    }
}

impl Drop for DomPlayer {
    fn drop(&mut self) {
        detach_element();
        self.model().close();
        OVERLAY_HIDDEN.with(|cell| cell.set(false));
    }
}
