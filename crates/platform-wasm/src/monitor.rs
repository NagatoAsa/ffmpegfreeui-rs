//! 浏览器端监控数据模型与“空数据”shim。
//!
//! 宿主 CPU/RAM/GPU/进程/磁盘采样发生在服务端（`GET /api/v1/monitor`）。本模块只保留与
//! 原生 `ffmpegfreeui-rs-platform::monitor` 同名的数据类型/方法，供现有 UI 状态与监控页
//! 编译；所有采样入口返回空数据/`Unavailable`，**绝不伪造**读数。`HttpMonitorBackend`
//! 负责把服务端 DTO 映射为 [`SystemSample`]。

use std::io;
use std::path::{Path, PathBuf};

use ffmpegfreeui_rs_core::time::Instant;

use crate::gpu::{EngineUsage, GpuVendor};

/// CPU 分组信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuGroup {
    /// 型号名。
    pub name: String,
    /// 首个逻辑核心。
    pub start_core: usize,
    /// 核心数。
    pub core_count: usize,
}

/// 浏览器无法读取宿主 CPU 分组；真实数据来自服务端监控。
#[must_use]
pub fn detect_cpu_groups() -> Vec<CpuGroup> {
    Vec::new()
}

/// 一个物理核心及其 SMT 兄弟逻辑核心（与原生 platform 同名同字段）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalCore {
    /// 显示顺序（0 起）。
    pub order: usize,
    /// 属于同一物理核心的逻辑核心序号。
    pub logical_cores: Vec<usize>,
}

/// CPU 物理核心拓扑（浏览器端来自服务端监控 DTO；缺失时为空降级）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CpuTopology {
    /// 物理核心分组。
    pub physical_cores: Vec<PhysicalCore>,
    /// 是否来自真实硬件拓扑。
    pub detected: bool,
}

/// 单核占用。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CoreUsage {
    /// 逻辑核心序号（0 起）。
    pub index: usize,
    /// 占用百分比（0..=100）。
    pub usage_percent: f64,
}

/// 一次 CPU 采样。
///
/// `timestamp` 使用 shared core 的时间入口（`ffmpegfreeui-rs-core::time`：native=std，
/// wasm=web-time，与 UI 的 `crate::time::Instant` 为同一类型），不读取宿主时钟。
#[derive(Debug, Clone, PartialEq)]
pub struct CpuSnapshot {
    /// 每逻辑核心占用。
    pub per_core: Vec<CoreUsage>,
    /// 总体占用百分比（0..=100）。
    pub total: f64,
    /// 采样时刻（单调时钟；空采样也记录本次请求时刻，不伪造 CPU 数据）。
    pub timestamp: Instant,
}

impl Default for CpuSnapshot {
    fn default() -> Self {
        Self {
            per_core: Vec::new(),
            total: 0.0,
            timestamp: Instant::now(),
        }
    }
}

/// 一次内存采样（字节）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct MemSnapshot {
    /// MemTotal。
    pub total_bytes: u64,
    /// MemFree。
    pub free_bytes: u64,
    /// MemAvailable。
    pub available_bytes: u64,
    /// Buffers。
    pub buffers_bytes: u64,
    /// Cached（不含 SReclaimable）。
    pub cached_bytes: u64,
    /// SReclaimable。
    pub sreclaimable_bytes: u64,
    /// Shmem。
    pub shmem_bytes: u64,
    /// Dirty。
    pub dirty_bytes: u64,
    /// Writeback。
    pub writeback_bytes: u64,
    /// SwapTotal。
    pub swap_total_bytes: u64,
    /// SwapFree。
    pub swap_free_bytes: u64,
    /// Committed_AS。
    pub committed_bytes: u64,
    /// CommitLimit。
    pub commit_limit_bytes: u64,
}

impl MemSnapshot {
    /// 已用内存（`total - available`）。
    #[must_use]
    pub fn used_bytes(&self) -> u64 {
        self.total_bytes.saturating_sub(self.available_bytes)
    }

    /// 内存使用百分比（0..=100）。
    #[must_use]
    pub fn usage_percent(&self) -> f64 {
        if self.total_bytes == 0 {
            return 0.0;
        }
        (self.used_bytes() as f64 / self.total_bytes as f64 * 100.0).clamp(0.0, 100.0)
    }

    /// 已用 swap（字节）。
    #[must_use]
    pub fn swap_used_bytes(&self) -> u64 {
        self.swap_total_bytes.saturating_sub(self.swap_free_bytes)
    }

    /// swap 占用百分比（0..=100）。
    #[must_use]
    pub fn swap_usage_percent(&self) -> f64 {
        if self.swap_total_bytes == 0 {
            return 0.0;
        }
        (self.swap_used_bytes() as f64 / self.swap_total_bytes as f64 * 100.0).clamp(0.0, 100.0)
    }
}

/// 进程快照（与原生同字段；浏览器端 `sample_process` 恒为 `None`）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ProcessSnapshot {
    /// pid。
    pub pid: u32,
    /// CPU 占用百分比（100% = 占满一个逻辑核心）。
    pub cpu_percent: f64,
    /// 常驻内存字节数。
    pub rss_bytes: u64,
    /// 提交/虚拟内存字节数。
    pub commit_bytes: u64,
    /// GPU 占用百分比（0..=100）；浏览器端不可用。
    pub gpu_percent: Option<f32>,
}

/// GPU 探测后端（与原生 platform 同名同变体，供监控页/基准配置编译）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuBackend {
    /// 旧 Linux NVIDIA 后端。
    Nvidia {
        /// 旧 nvidia-smi 路径。
        executable: PathBuf,
    },
    /// AMD sysfs 后端。
    Amd {
        /// `/sys/class/drm/cardN` 目录。
        card: PathBuf,
        /// 展示名。
        name: String,
    },
    /// Intel sysfs/fdinfo 后端。
    Intel {
        /// `/sys/class/drm/cardN` 目录。
        card: PathBuf,
        /// 展示名。
        name: String,
        /// 内核驱动名。
        driver: String,
    },
    /// Windows 原生后端。
    Native {
        /// 适配器枚举序号。
        index: usize,
        /// 厂商。
        vendor: GpuVendor,
    },
    /// 没有可用 GPU 数据源。
    Unavailable,
}

/// 枚举到的一块 GPU（展示名 + 采样后端）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuDevice {
    /// 展示名。
    pub name: String,
    /// 采样后端。
    pub backend: GpuBackend,
    /// 旧 NVIDIA 多卡索引（兼容字段）。
    nvidia_index: Option<usize>,
}

impl GpuDevice {
    /// 新建 GPU 设备描述。
    #[must_use]
    pub fn new(name: impl Into<String>, backend: GpuBackend) -> Self {
        Self {
            name: name.into(),
            backend,
            nvidia_index: None,
        }
    }

    /// 新建 Windows 原生设备描述。
    #[must_use]
    pub fn native(index: usize, name: impl Into<String>, vendor: GpuVendor) -> Self {
        Self {
            name: name.into(),
            backend: GpuBackend::Native { index, vendor },
            nvidia_index: None,
        }
    }

    /// 是否同一块物理卡（与原生判定一致）。
    #[must_use]
    pub fn same_device(&self, other: &Self) -> bool {
        match (&self.backend, &other.backend) {
            (GpuBackend::Nvidia { executable: a }, GpuBackend::Nvidia { executable: b }) => {
                a == b && self.nvidia_index == other.nvidia_index
            }
            (GpuBackend::Amd { card: a, .. }, GpuBackend::Amd { card: b, .. }) => a == b,
            (GpuBackend::Intel { card: a, .. }, GpuBackend::Intel { card: b, .. }) => a == b,
            (GpuBackend::Native { index: a, .. }, GpuBackend::Native { index: b, .. }) => a == b,
            _ => false,
        }
    }

    /// 浏览器端不能采样本机 GPU：恒为 `Unavailable`。
    #[must_use]
    pub fn sample(&self) -> GpuSnapshot {
        GpuSnapshot::Unavailable
    }
}

/// 一次 GPU 采样。
#[derive(Debug, Clone, PartialEq, Default)]
pub enum GpuSnapshot {
    /// 无 GPU 或数据源不可用（UI 显示“不可用”）。
    #[default]
    Unavailable,
    /// NVIDIA GPU。
    Nvidia {
        /// GPU 名称。
        name: String,
        /// 利用率（%）。
        utilization_percent: f64,
        /// 已用显存（字节）。
        memory_used_bytes: u64,
        /// 总显存（字节）。
        memory_total_bytes: u64,
        /// 温度（摄氏度）。
        temperature_c: Option<f64>,
        /// 功耗（瓦）。
        power_watts: Option<f64>,
    },
    /// AMD GPU。
    Amd {
        /// GPU 名称。
        name: String,
        /// 忙碌百分比。
        busy_percent: f64,
        /// 已用显存（字节）。
        vram_used_bytes: Option<u64>,
        /// 总显存（字节）。
        vram_total_bytes: Option<u64>,
        /// 温度（摄氏度）。
        temperature_c: Option<f64>,
    },
    /// Intel GPU。
    Intel {
        /// GPU 名称。
        name: String,
        /// 利用率（%）。
        utilization_percent: f64,
        /// 共享内存占用（字节）。
        memory_shared_bytes: u64,
        /// 专用显存占用（字节）。
        memory_dedicated_bytes: u64,
        /// 温度（摄氏度）。
        temperature_c: Option<f64>,
        /// 功耗（瓦）。
        power_watts: Option<f64>,
    },
}

impl GpuSnapshot {
    /// 浏览器没有本机 GPU 数据源。
    pub fn detect() -> GpuBackend {
        GpuBackend::Unavailable
    }

    /// 浏览器端不能采样本机 GPU：恒为 `Unavailable`。
    pub fn sample(_backend: &GpuBackend) -> GpuSnapshot {
        GpuSnapshot::Unavailable
    }

    /// 是否拿到了可用数据。
    pub fn is_available(&self) -> bool {
        !matches!(self, Self::Unavailable)
    }
}

/// 浏览器无法枚举宿主 GPU；真实列表由服务端监控 API 提供。
#[must_use]
pub fn detect_gpus() -> Vec<GpuDevice> {
    Vec::new()
}

/// 磁盘容量快照（与原生同字段）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiskSnapshot {
    /// 总容量（字节）。
    pub total_bytes: u64,
    /// 全部可用块（字节）。
    pub free_bytes: u64,
    /// 非特权用户可用（字节）。
    pub available_bytes: u64,
}

impl DiskSnapshot {
    /// 已用容量（`total - free`）。
    pub fn used_bytes(&self) -> u64 {
        self.total_bytes.saturating_sub(self.free_bytes)
    }

    /// 使用百分比（0..=100）。
    pub fn usage_percent(&self) -> f64 {
        if self.total_bytes == 0 {
            return 0.0;
        }
        (self.used_bytes() as f64 / self.total_bytes as f64 * 100.0).clamp(0.0, 100.0)
    }
}

/// 浏览器不能读取宿主磁盘容量；返回明确错误（磁盘信息来自服务端 `/api/v1/monitor`）。
pub fn disk_usage(_path: impl AsRef<Path>) -> Result<DiskSnapshot, io::Error> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "无法读取本机磁盘容量",
    ))
}

/// 一次系统采样（与原生 platform 同名字段；浏览器端由服务端监控填充）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SystemSample {
    /// CPU。
    pub cpu: CpuSnapshot,
    /// 内存。
    pub mem: MemSnapshot,
    /// 默认 GPU（等于 `gpus` 第一项；不可用时为 `Unavailable`）。
    pub gpu: GpuSnapshot,
    /// 全部 GPU 的本次采样。
    pub gpus: Vec<GpuSnapshot>,
    /// 与 `gpus` 一一对应的逐引擎占用。
    pub gpu_engines: Vec<Vec<EngineUsage>>,
    /// CPU 物理核心拓扑（服务端 DTO 提供；缺省为空，UI 降级为逻辑核心独立组）。
    pub cpu_topology: CpuTopology,
}

/// 浏览器监控 shim：所有采样返回空数据/不可用，真实数据从 `/api/v1/monitor` 获取。
#[derive(Debug)]
pub struct Monitor {
    gpu_backend: GpuBackend,
}

impl Default for Monitor {
    fn default() -> Self {
        Self::new()
    }
}

impl Monitor {
    /// 新建监控器（浏览器端无任何本机数据源）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            gpu_backend: GpuBackend::Unavailable,
        }
    }

    /// 已探测到的 GPU 后端；浏览器端恒不可用。
    #[must_use]
    pub fn gpu_backend(&self) -> &GpuBackend {
        &self.gpu_backend
    }

    /// 空采样：CPU/内存为零值、无 GPU、无逐引擎数据（不伪造读数）。
    #[must_use]
    pub fn sample(&mut self) -> SystemSample {
        SystemSample::default()
    }

    /// 浏览器端不采样本机进程。
    #[must_use]
    pub fn sample_process(&mut self, _pid: u32) -> Option<ProcessSnapshot> {
        None
    }
}
