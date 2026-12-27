//! 系统监控后端端口（`GET /monitor` 轮询）。
//!
//! 原生未安装时 `app.rs` 的监控线程把采样写入 `UiEvent::SystemSample`；wasm 由
//! `HttpMonitorBackend` 在页面激活且浏览器可见时轮询并映射为 `SystemSample`。

use std::sync::{Arc, OnceLock};

use ffmpegfreeui_rs_platform::monitor::SystemSample;

/// 系统监控后端。
pub trait MonitorBackend: Send + Sync {
    /// 请求一次采样（实现可内部节流/缓存）。
    fn request_sample(&self);
    /// 最近一次采样（尚无数据时 `None`）。
    fn latest_sample(&self) -> Option<SystemSample>;
    /// 页面激活/可见性变化（仅激活且可见时轮询）。
    fn set_active(&self, active: bool);
}

static MONITOR_BACKEND: OnceLock<Arc<dyn MonitorBackend>> = OnceLock::new();

/// 安装监控后端（全局一次）；已安装时返回传入的 `Arc`。
pub fn install_monitor_backend(
    backend: Arc<dyn MonitorBackend>,
) -> Result<(), Arc<dyn MonitorBackend>> {
    MONITOR_BACKEND.set(backend)
}

/// 当前监控后端（未安装 = `None`）。
#[must_use]
pub fn monitor_backend() -> Option<Arc<dyn MonitorBackend>> {
    MONITOR_BACKEND.get().cloned()
}
