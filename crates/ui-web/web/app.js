// Browser boot for the eframe/egui WebUI. The build script rewrites the pkg
// import to the content-hashed wasm-bindgen module and stores this file under
// /assets/app-<hash>.js. There are no inline scripts: CSP only allows
// same-origin files.
import init, { WebHandle } from "./pkg/ffmpegfreeui_rs_ui_web.js";

// `window.__ffmpegfreeuiWeb` exists from the first moment with the stable shape
// `{ has_panicked, panic_message, panic_callstack, e2e? }`: before the wasm
// handle exists these functions report boot failures; `e2e` is added only when
// the compiled handle exposes it (`--e2e` builds).
const BOOT_PENDING = "";
let handle = null;
let bootFailed = false;
let bootMessage = BOOT_PENDING;
let bootCallstack = "";

function hideBootStatus() {
  const node = document.getElementById("boot-status");
  if (node) node.hidden = true;
}

function showError(error) {
  bootFailed = true;
  hideBootStatus();
  if (error instanceof Error) {
    bootMessage = error.message || String(error);
    bootCallstack = error.stack || "";
  } else {
    bootMessage = error === undefined || error === null || error === "" ? "未知错误" : String(error);
    bootCallstack = "";
  }
  console.error(error);
  const node = document.getElementById("boot-error");
  if (!node) return;
  node.textContent = bootCallstack || bootMessage;
  node.hidden = false;
}

function hasPanicked() {
  if (handle && handle.has_panicked()) return true;
  return bootFailed;
}

function panicMessage() {
  if (handle && handle.has_panicked()) return handle.panic_message();
  return bootFailed ? bootMessage : undefined;
}

function panicCallstack() {
  if (handle && handle.has_panicked()) return handle.panic_callstack();
  return bootFailed && bootCallstack ? bootCallstack : undefined;
}

window.__ffmpegfreeuiWeb = {
  has_panicked: hasPanicked,
  panic_message: panicMessage,
  panic_callstack: panicCallstack,
};

// Report uncaught script errors instead of leaving a blank canvas.
window.addEventListener("error", (event) => {
  if (event.error || event.message) showError(event.error ?? event.message);
});
window.addEventListener("unhandledrejection", (event) => showError(event.reason));

try {
  await init();
  const canvas = document.getElementById("the_canvas_id");
  if (!canvas) throw new Error("canvas #the_canvas_id not found");
  handle = new WebHandle();
  if (typeof handle.e2e === "function") {
    window.__ffmpegfreeuiWeb.e2e = handle.e2e.bind(handle);
  }
  await handle.start(canvas);
  // The egui shell paints its own loading/login/app surface from here on.
  hideBootStatus();
  // Surface Rust panics (eframe catches them and paints an error screen).
  setInterval(() => {
    if (hasPanicked()) {
      showError(new Error(`${panicMessage()}\n${panicCallstack()}`));
    }
  }, 1000);
} catch (error) {
  showError(error);
}
