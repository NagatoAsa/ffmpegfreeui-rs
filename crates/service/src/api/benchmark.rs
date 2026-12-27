//! 基准测试 API DTO（接口契约）。
//!
//! 字段镜像 `crates/ui/src/benchmark.rs::{BenchmarkState, BenchmarkResult, ResourceStats}`，
//! 统一 snake_case；`state` 取值 `running`/`completed`/`failed`/`cancelled`。

use serde::{Deserialize, Serialize};

use ffmpegfreeui_rs_core::preset::PresetV6;

/// 基准测试运行 id。
pub type BenchmarkRunId = String;

/// 默认分辨率下标（`ui::benchmark::RESOLUTIONS` 的 1080P，索引 2）。
pub const DEFAULT_RESOLUTION_INDEX: usize = 2;

fn default_resolution_index() -> usize {
    DEFAULT_RESOLUTION_INDEX
}

/// `POST /benchmark/runs` 请求（镜像 UI `BenchmarkState` 的输入）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkRequest {
    /// 用于生成基准命令的预设。
    pub preset: PresetV6,
    /// 分辨率下标（0..6；`ui::benchmark::RESOLUTIONS` 顺序，缺省 2 = 1080P）。
    #[serde(default = "default_resolution_index")]
    pub resolution_index: usize,
}

/// `POST /benchmark/runs` 响应（202）：`{run_id}`。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BenchmarkStartResponse {
    /// 运行 id。
    pub run_id: BenchmarkRunId,
}

/// 基准运行状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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

/// 基准运行进度（`progress`，镜像 UI 运行中状态）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkProgressDto {
    /// 首帧后累计秒数。
    pub seconds: f64,
    /// 是否已收到首帧进度。
    pub first_frame_seen: bool,
}

/// 资源占用统计（镜像 UI `ResourceStats`；`samples == 0` 表示无数据/N/A）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct ResourceStatsDto {
    /// 样本数。
    pub samples: usize,
    /// 算术平均。
    pub average: f64,
    /// 最低值。
    pub min: f64,
    /// 最高值。
    pub max: f64,
}

/// 基准测试结果（镜像 UI `BenchmarkResult`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkResultDto {
    /// 总编码帧数。
    pub total_frames: u64,
    /// 平均 FPS。
    pub average_fps: f64,
    /// 最低 FPS（逐秒桶）。
    pub min_fps: f64,
    /// 最高 FPS（逐秒桶）。
    pub max_fps: f64,
    /// 实测时长（秒；≤10）。
    pub duration_secs: f64,
    /// CPU 占用统计（全核合计 100% 口径）。
    pub cpu: ResourceStatsDto,
    /// 进程 RAM 工作集统计（字节）。
    pub ram: ResourceStatsDto,
    /// GPU 占用统计（0..=100；无数据时 `samples == 0`）。
    pub gpu: ResourceStatsDto,
}

/// `GET /benchmark/runs/{id}` 响应。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BenchmarkRunDto {
    /// 运行 id。
    pub id: BenchmarkRunId,
    /// 状态。
    pub state: BenchmarkRunState,
    /// 运行中进度（完成/失败/取消后可省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<BenchmarkProgressDto>,
    /// 结果（仅完成时提供）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<BenchmarkResultDto>,
    /// 失败原因（仅失败时提供，简体中文）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}
