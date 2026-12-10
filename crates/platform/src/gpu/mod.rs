//! 原生 GPU 遥测（方案 B）。
//!
//! 目标：性能监控不再 spawn `nvidia-smi`。Windows 用 DXGI + PDH（三厂通用），
//! NVIDIA 的温度/功耗可选走动态加载的 NVML；Linux 用 sysfs（DRM/amdgpu/i915/xe +
//! `/proc/<pid>/fdinfo`）并配合 NVML `.so`，与 Windows 共用同一套数据模型与 UI。
//!
//! 设计要点：
//! - [`Metric<T>`] 区分「读不到」与「值就是 0」；
//! - [`GpuReading`] 是厂商中立的一次采样，UI 侧再按厂商映射为现有 `GpuSnapshot`；
//! - 适配器身份用 LUID（Windows）/ PCI 地址（Linux），不依赖枚举顺序做持久化。

/// GPU 厂商（按 PCI VendorId 识别，不解析名称）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GpuVendor {
    /// NVIDIA（0x10DE）。
    Nvidia,
    /// AMD（0x1002）。
    Amd,
    /// Intel（0x8086）。
    Intel,
    /// 其它厂商（如 Microsoft Basic Render 之外的硬件）。
    Other,
}

impl GpuVendor {
    /// 从 PCI VendorId 识别厂商。
    #[must_use]
    pub fn from_pci_vendor_id(id: u32) -> Self {
        match id {
            0x10DE => Self::Nvidia,
            0x1002 => Self::Amd,
            0x8086 => Self::Intel,
            _ => Self::Other,
        }
    }

    /// 展示名。
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::Nvidia => "NVIDIA",
            Self::Amd => "AMD",
            Self::Intel => "Intel",
            Self::Other => "其它",
        }
    }
}

/// 单个指标的可用性：取不到值时保留原因，UI 显示「—」而不是 0。
#[derive(Debug, Clone, PartialEq)]
pub enum Metric<T> {
    /// 读取成功。
    Known(T),
    /// 平台/驱动不支持该指标。
    Unsupported(&'static str),
    /// 本次读取失败。
    Error(String),
}

impl<T> Metric<T> {
    /// 构造成功值。
    #[must_use]
    pub fn known(value: T) -> Self {
        Self::Known(value)
    }

    /// 成功时返回值。
    #[must_use]
    pub fn value(&self) -> Option<&T> {
        match self {
            Self::Known(value) => Some(value),
            Self::Unsupported(_) | Self::Error(_) => None,
        }
    }

    /// 是否拿到了数据。
    #[must_use]
    pub fn is_known(&self) -> bool {
        matches!(self, Self::Known(_))
    }
}

impl<T: Copy> Metric<T> {
    /// 成功时返回拷贝值（数字指标用）。
    #[must_use]
    pub fn copied(&self) -> Option<T> {
        self.value().copied()
    }
}

/// GPU 引擎类型（PDH `engtype_*` 归一化）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EngineKind {
    /// 3D。
    ThreeD,
    /// 复制引擎。
    Copy,
    /// 视频解码。
    VideoDecode,
    /// 视频编码。
    VideoEncode,
    /// 视频增强/后处理（Intel VEBOX 等：去隔行、降噪、色彩转换等，不是编码引擎）。
    VideoEnhance,
    /// 计算。
    Compute,
    /// 其它/未知引擎。
    Other,
}

impl EngineKind {
    /// 从 PDH 实例名里的 `engtype_` 后缀解析（大小写不敏感）。
    #[must_use]
    pub fn from_engtype(engtype: &str) -> Self {
        match engtype.trim().to_ascii_lowercase().as_str() {
            "3d" | "3drender" => Self::ThreeD,
            "copy" => Self::Copy,
            "videodecode" => Self::VideoDecode,
            "videoencode" => Self::VideoEncode,
            "videoenhance" | "videoprocessing" => Self::VideoEnhance,
            "compute" => Self::Compute,
            _ => Self::Other,
        }
    }

    /// 展示名。
    #[must_use]
    pub fn label(self) -> &'static str {
        match self {
            Self::ThreeD => "3D",
            Self::Copy => "复制",
            Self::VideoDecode => "视频解码",
            Self::VideoEncode => "视频编码",
            Self::VideoEnhance => "视频增强",
            Self::Compute => "计算",
            Self::Other => "其它",
        }
    }
}

/// 单个引擎的整卡占用（跨进程聚合后）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EngineUsage {
    /// 引擎类型。
    pub kind: EngineKind,
    /// 占用百分比（0..=100）。
    pub utilization_percent: f64,
}

/// 适配器稳定身份（Windows 用 LUID；Linux 后续用 PCI 地址）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GpuAdapterId {
    /// Windows LUID（本次启动内稳定）。
    Luid(u64),
    /// Linux PCI 地址。
    Pci {
        /// PCI 域。
        domain: u32,
        /// 总线号。
        bus: u8,
        /// 设备号。
        device: u8,
        /// 功能号。
        function: u8,
    },
    /// 无稳定身份时的回退序号。
    Fallback(u32),
}

/// 枚举到的一块适配器（静态信息）。
#[derive(Debug, Clone, PartialEq)]
pub struct GpuAdapterInfo {
    /// 枚举序号（与 [`GpuSampler::sample`] 返回顺序一致）。
    pub index: usize,
    /// 稳定身份。
    pub id: GpuAdapterId,
    /// 展示名。
    pub name: String,
    /// 厂商。
    pub vendor: GpuVendor,
    /// 专用显存总量（字节；未知为 0）。
    pub dedicated_vram_bytes: u64,
    /// 共享内存上限（字节；未知为 0）。
    pub shared_vram_bytes: u64,
}

/// 一次厂商中立的 GPU 采样。
#[derive(Debug, Clone, PartialEq)]
pub struct GpuReading {
    /// 适配器身份（与 [`GpuAdapterInfo::id`] 对应）。
    pub adapter_id: GpuAdapterId,
    /// 展示名。
    pub name: String,
    /// 厂商。
    pub vendor: GpuVendor,
    /// 整卡利用率（各引擎最大值的口径）。
    pub utilization: Metric<f64>,
    /// 各引擎占用。
    pub engines: Vec<EngineUsage>,
    /// 已用专用显存（字节）。
    pub vram_used: Metric<u64>,
    /// 显存总量（字节）。
    pub vram_total: Metric<u64>,
    /// 已用共享内存/显存（字节；Linux Intel fdinfo、AMD GTT；其它平台未接入）。
    pub shared_vram_used: Metric<u64>,
    /// 温度（摄氏度）。
    pub temperature_c: Metric<f64>,
    /// 功耗（瓦）。
    pub power_watts: Metric<f64>,
    /// 数据来源标签（UI/日志诊断用）。
    pub source: &'static str,
}

#[cfg(target_os = "linux")]
mod linux;
#[cfg(any(windows, target_os = "linux"))]
mod nvml;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
pub use linux::{enumerate_adapters, GpuSampler};
#[cfg(windows)]
pub use windows::{enumerate_adapters, GpuSampler};

/// 其它平台暂不启用原生 GPU 采样（调用方回退旧路径/显示不可用）。
#[cfg(not(any(windows, target_os = "linux")))]
#[derive(Debug)]
pub struct GpuSampler;

#[cfg(not(any(windows, target_os = "linux")))]
impl GpuSampler {
    /// 当前平台暂无原生实现。
    #[must_use]
    pub fn new() -> Option<Self> {
        None
    }

    /// 返回空列表（调用方回退旧路径）。
    pub fn sample(&mut self) -> Vec<GpuReading> {
        Vec::new()
    }
}

/// 其它平台暂不枚举原生适配器（调用方回退旧路径）。
#[cfg(not(any(windows, target_os = "linux")))]
#[must_use]
pub fn enumerate_adapters() -> Vec<GpuAdapterInfo> {
    Vec::new()
}
