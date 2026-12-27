//! 探针/裁剪预览后端端口（`/tools/probe`、`/tools/probe/raw`、`/presets/clip-preview`）。
//!
//! 原生未安装时探针页/裁剪弹窗走本机 ffprobe/ffmpeg；wasm 由 `HttpProbeBackend` 实现，
//! 结果经 `poll*` 非阻塞读取。

use std::sync::{Arc, OnceLock};

use ffmpegfreeui_rs_core::probe::MediaInfo;

/// ffprobe 原始 stdout 探测结果（`POST /tools/probe/raw`）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProbeRawData {
    /// ffprobe 原始 stdout（不重排/不格式化）。
    pub raw: String,
    /// 所选功能解析出的 ffprobe 显示路径。
    pub ffprobe: String,
    /// ffprobe 执行耗时（毫秒）。
    pub elapsed_ms: u64,
}

/// 探针后端。
pub trait ProbeBackend: Send + Sync {
    /// 请求探测媒体信息，返回请求号（用于 [`Self::poll`]）。
    fn probe(&self, path: String) -> u64;
    /// 取走探测结果；`None` = 仍在进行。
    fn poll(&self, request_id: u64) -> Option<Result<MediaInfo, String>>;
    /// 请求原始 ffprobe 输出（`POST /tools/probe/raw`），返回请求号。
    ///
    /// 默认实现用于未实现 raw 的旧后端：`poll_probe_raw` 立即返回中性错误
    /// 「原始输出不可用」。
    fn probe_raw(&self, _path: String) -> u64 {
        0
    }
    /// 取走原始 ffprobe 输出结果；`None` = 仍在进行。
    ///
    /// 默认实现立即返回中性错误「原始输出不可用」。
    fn poll_probe_raw(&self, _request_id: u64) -> Option<Result<ProbeRawData, String>> {
        Some(Err("原始输出不可用".to_owned()))
    }
    /// 请求裁剪预览帧（输入路径 + 时间戳文本），返回请求号。
    fn clip_preview(&self, input: String, timestamp: String) -> u64;
    /// 取走裁剪预览 PNG 字节；`None` = 仍在进行。
    fn poll_clip_preview(&self, request_id: u64) -> Option<Result<Vec<u8>, String>>;
    /// 取消裁剪预览请求（可选；默认无操作，兼容既有实现）。
    ///
    /// 取消后该请求的迟到结果应被丢弃且不缓存（也不得再交付给 UI）；用于裁剪弹窗
    /// 关闭/切换预览源时释放资源。新增的默认方法（不改既有方法签名）。
    fn cancel_clip_preview(&self, _request_id: u64) {}
}

static PROBE_BACKEND: OnceLock<Arc<dyn ProbeBackend>> = OnceLock::new();

/// 安装探针后端（全局一次）；已安装时返回传入的 `Arc`。
pub fn install_probe_backend(backend: Arc<dyn ProbeBackend>) -> Result<(), Arc<dyn ProbeBackend>> {
    PROBE_BACKEND.set(backend)
}

/// 当前探针后端（未安装 = `None`）。
#[must_use]
pub fn probe_backend() -> Option<Arc<dyn ProbeBackend>> {
    PROBE_BACKEND.get().cloned()
}
