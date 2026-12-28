//! 监控 API DTO（接口契约）。

use serde::{Deserialize, Serialize};

/// 一个物理核心分组（`cpu.topology.physical_cores[]`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorPhysicalCoreDto {
    /// 显示顺序（0 起）。
    #[serde(default)]
    pub order: usize,
    /// 属于同一物理核心的逻辑核心序号（升序）。
    #[serde(default)]
    pub logical_cores: Vec<usize>,
}

/// CPU 物理核心拓扑（`cpu.topology`）。
///
/// `detected == false` 表示无真实硬件拓扑：`physical_cores` 为每逻辑核心独立一组的
/// 降级数据（或为空），客户端应降级为逻辑核心操作。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorCpuTopologyDto {
    /// 物理核心分组（按显示顺序）。
    #[serde(default)]
    pub physical_cores: Vec<MonitorPhysicalCoreDto>,
    /// 是否来自真实硬件拓扑。
    #[serde(default)]
    pub detected: bool,
}

/// CPU 采样（`cpu`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MonitorCpuDto {
    /// 总体占用百分比（0..=100）。
    pub usage_percent: f64,
    /// 每个逻辑核心的占用百分比（0..=100）。
    #[serde(default)]
    pub cores: Vec<f64>,
    /// 物理核心拓扑（无拓扑时降级为逻辑核心独立组）。
    #[serde(default)]
    pub topology: MonitorCpuTopologyDto,
    /// 当前处理器亲和性（`queue.processor_affinity` 原始字符串；空 = 不限制）。
    ///
    /// Web 路由从当前设置读取并填入；`MonitorSource` 默认留空。UI 的权威来源仍是
    /// 设置接口的 `queue.processor_affinity`，该字段供 API 客户端/诊断使用。
    #[serde(default)]
    pub processor_affinity: String,
}

/// 内存采样（`memory`）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorMemoryDto {
    /// 已用内存（字节）。
    pub used_bytes: u64,
    /// 总内存（字节）。
    pub total_bytes: u64,
}

/// 一块 GPU 的采样（`gpus[]`）。
///
/// `backend` 为采样后端/厂商标识（字符串，如 `nvidia`/`amd`/`intel`/`native`/`unavailable`）。
/// 无 GPU 时 `gpus` 为空数组（不报错、不 panic）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MonitorGpuDto {
    /// GPU 展示名。
    pub name: String,
    /// 采样后端/厂商标识。
    pub backend: String,
    /// 利用率（%，不可用时省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usage_percent: Option<f64>,
    /// 已用显存/专用内存（字节，不可用时省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_used_bytes: Option<u64>,
    /// 总显存/专用内存（字节，不可用时省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub memory_total_bytes: Option<u64>,
}

/// 磁盘采样（`disk`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorDiskDto {
    /// 被采样的路径（数据目录/媒体根所在分区）。
    pub path: String,
    /// 总容量（字节）。
    pub total_bytes: u64,
    /// 已用容量（字节）。
    pub used_bytes: u64,
}

/// `GET /monitor` 响应。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MonitorDto {
    /// 采样时间（Unix 毫秒）。
    pub timestamp_unix_ms: u64,
    /// CPU。
    pub cpu: MonitorCpuDto,
    /// 内存。
    pub memory: MonitorMemoryDto,
    /// GPU 列表（无可用 GPU 时为空）。
    #[serde(default)]
    pub gpus: Vec<MonitorGpuDto>,
    /// 磁盘。
    pub disk: MonitorDiskDto,
}
