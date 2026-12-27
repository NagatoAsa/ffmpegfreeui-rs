//! 基准测试后端端口（`POST/GET/DELETE /benchmark/runs`）。
//!
//! 原生未安装时 `ui::benchmark` 在本机运行；wasm 由 `HttpBenchmarkBackend` 实现，
//! 不启本地线程/进程。

use std::sync::{Arc, OnceLock};

use ffmpegfreeui_rs_core::preset::PresetV6;

use crate::benchmark::BenchmarkResult;

/// 基准运行状态（与 `/benchmark/runs/{id}` 的 `state` 对应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BenchmarkRunState {
    /// 正在测试。
    Running,
    /// 已完成（`result` 可用）。
    Completed,
    /// 失败（`error` 可用）。
    Failed,
    /// 已取消。
    Cancelled,
}

/// 基准运行进度（镜像 `/benchmark/runs/{id}` 的 `progress`）。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct BenchmarkProgress {
    /// 首帧后累计秒数。
    pub seconds: f64,
    /// 是否已收到首帧进度。
    pub first_frame_seen: bool,
}

/// `poll` 返回的运行数据（`/benchmark/runs/{id}` 的 UI 侧映射）。
#[derive(Debug, Clone, PartialEq)]
pub struct BenchmarkRunData {
    /// 运行 id。
    pub id: String,
    /// 状态。
    pub state: BenchmarkRunState,
    /// 运行中进度（完成/失败/取消后可为 `None`）。
    pub progress: Option<BenchmarkProgress>,
    /// 结果（仅完成时提供）。
    pub result: Option<BenchmarkResult>,
    /// 失败原因（仅失败时提供，简体中文）。
    pub error: Option<String>,
}

/// 基准后端 → UI 事件（`take_events()` 按产生顺序 FIFO 返回并清空）。
#[derive(Debug, Clone, PartialEq)]
pub enum BenchmarkEvent {
    /// 运行已创建。
    Started {
        /// 运行 id。
        run_id: String,
    },
    /// 运行状态更新（进度/完成/失败/取消）。
    State {
        /// 运行数据。
        data: BenchmarkRunData,
    },
    /// 请求级失败（`op` 为操作名：`start`/`poll`/`cancel`）。
    Failed {
        /// 失败的操作名。
        op: String,
        /// 中文错误消息。
        message: String,
    },
}

/// 基准测试后端。
pub trait BenchmarkBackend: Send + Sync {
    /// 启动基准运行，成功返回 `run_id`；错误返回中文原因。
    fn start(&self, preset: PresetV6, resolution_index: usize) -> Result<String, String>;
    /// 轮询运行状态；`None` = 未请求/仍在等待（或 run 未知），`Some(Err)` = 请求失败。
    fn poll(&self, run_id: &str) -> Option<Result<BenchmarkRunData, String>>;
    /// 请求取消运行。
    fn cancel(&self, run_id: &str);
    /// 取走全部待处理事件（FIFO）。
    fn take_events(&self) -> Vec<BenchmarkEvent>;
}

static BENCHMARK_BACKEND: OnceLock<Arc<dyn BenchmarkBackend>> = OnceLock::new();

/// 安装基准后端（全局一次）；已安装时返回传入的 `Arc`。
pub fn install_benchmark_backend(
    backend: Arc<dyn BenchmarkBackend>,
) -> Result<(), Arc<dyn BenchmarkBackend>> {
    BENCHMARK_BACKEND.set(backend)
}

/// 当前基准后端（未安装 = `None`）。
#[must_use]
pub fn benchmark_backend() -> Option<Arc<dyn BenchmarkBackend>> {
    BENCHMARK_BACKEND.get().cloned()
}
