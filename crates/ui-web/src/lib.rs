//! Browser WebUI shell for the existing egui UI.
//!
//! This crate is the wasm-only browser entry for `ffmpegfreeui-rs`:
//! - eframe web runner (Glow/WebGL2) hosting the production `crates/ui` pages;
//! - production shell (`shell.rs`): login page only while unauthenticated,
//!   top bar (product/version, service/SSE status, refresh/reconnect/logout),
//!   shared `ui::shell` navigation/overlays, SSE and session lifecycle;
//! - same-origin `/api/v1` login/session/CSRF + remote status (`api.rs`);
//! - DOM adapters (`dom.rs`/`js.rs`), SSE feeding `QueueBridgeHttp`;
//! - e2e hook (`e2e.rs`) compiled only with the `e2e` feature.
//!
//! Web UI rule: no native title bar/window buttons, no drag/double-click
//! maximize, and no app-exit/service-stop controls. Service lifecycle belongs
//! to the container/orchestrator; the browser only logs out of its session.

// Native targets compile the target-independent `core` model plus an empty stub;
// the browser shell below is compiled for wasm32 only (this crate is the
// wasm-only WebUI entry). Keeping `core` target-independent lets
// `cargo test -p ffmpegfreeui-rs-ui-web --lib` run on native targets.
pub mod core;

#[cfg(not(target_arch = "wasm32"))]
#[allow(dead_code)]
mod native_stub {
    //! Empty native stub: the real shell (`WebHandle`/`WebApp`) is wasm32-only.
    //! Pure model helpers live in [`crate::core`] and are unit-tested natively.
}

#[cfg(target_arch = "wasm32")]
mod api;
#[cfg(target_arch = "wasm32")]
mod benchmark;
#[cfg(target_arch = "wasm32")]
mod browser;
#[cfg(target_arch = "wasm32")]
mod dom;
#[cfg(all(feature = "e2e", target_arch = "wasm32"))]
mod e2e;
#[cfg(target_arch = "wasm32")]
mod ffmpeg;
#[cfg(target_arch = "wasm32")]
mod files;
#[cfg(target_arch = "wasm32")]
mod js;
#[cfg(target_arch = "wasm32")]
mod monitor;
#[cfg(target_arch = "wasm32")]
mod player;
#[cfg(target_arch = "wasm32")]
mod presets;
#[cfg(target_arch = "wasm32")]
mod probe;
#[cfg(target_arch = "wasm32")]
mod queue_bridge;
#[cfg(target_arch = "wasm32")]
mod settings;
#[cfg(target_arch = "wasm32")]
mod shell;
#[cfg(target_arch = "wasm32")]
mod tools;

#[cfg(target_arch = "wasm32")]
use wasm_bindgen::prelude::*;
#[cfg(target_arch = "wasm32")]
use web_sys::HtmlCanvasElement;

/// JS handle for the eframe web app (matches the eframe web template).
#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
pub struct WebHandle {
    runner: eframe::WebRunner,
}

#[cfg(target_arch = "wasm32")]
#[wasm_bindgen]
impl WebHandle {
    /// Install panic/log hooks and create the runner.
    #[wasm_bindgen(constructor)]
    pub fn new() -> Self {
        eframe::WebLogger::init(log::LevelFilter::Info).ok();
        #[cfg(feature = "e2e")]
        e2e::install();
        Self {
            runner: eframe::WebRunner::new(),
        }
    }

    /// Start the egui app on a canvas. Uses eframe's glow (WebGL2) renderer on
    /// the web, which gives the broadest browser support for the reused UI.
    pub async fn start(&self, canvas: HtmlCanvasElement) -> Result<(), JsValue> {
        let options = eframe::WebOptions {
            renderer: eframe::Renderer::Glow,
            ..Default::default()
        };
        self.runner
            .start(
                canvas,
                options,
                Box::new(|cc| Ok(Box::new(shell::WebApp::new(cc)))),
            )
            .await
    }

    /// Stop the app and release browser resources.
    pub fn destroy(&self) {
        self.runner.destroy();
    }

    /// Whether the Rust app panicked.
    pub fn has_panicked(&self) -> bool {
        self.runner.has_panicked()
    }

    /// Panic message, if any.
    pub fn panic_message(&self) -> Option<String> {
        self.runner.panic_summary().map(|summary| summary.message())
    }

    /// Panic callstack, if any.
    pub fn panic_callstack(&self) -> Option<String> {
        self.runner
            .panic_summary()
            .map(|summary| summary.callstack())
    }

    /// E2E hook object (`window.__ffmpegfreeuiE2E`) for `e2e` builds only.
    #[cfg(feature = "e2e")]
    pub fn e2e(&self) -> JsValue {
        e2e::hook_object()
    }
}

#[cfg(target_arch = "wasm32")]
impl Default for WebHandle {
    fn default() -> Self {
        Self::new()
    }
}
