//! GPU 数据模型与“不可用”shim；真实遥测由远端服务 `/api/v1/monitor` 提供。
//!
//! 与原生 `ffmpegfreeui-rs-platform::gpu` 保持同名类型/方法（`Metric`、`GpuReading`、
//! `GpuSampler` 等），但浏览器不能读取宿主 GPU：枚举恒为空、采样器构造恒返回 `None`
//! （显式不可用，不伪造数据）。GPU 数据由 `HttpMonitorBackend` 映射到
//! [`crate::monitor::GpuSnapshot`]。

/// GPU 厂商（按 PCI VendorId 识别，不解析名称）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GpuVendor {
    /// NVIDIA。
    Nvidia,
    /// AMD。
    Amd,
    /// Intel。
    Intel,
    /// 其它厂商。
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

    /// 展示名（与原生 platform 文案一致）。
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

    /// 成功时返回拷贝值（数字指标用）。
    #[must_use]
    pub fn copied(&self) -> Option<T>
    where
        T: Copy,
    {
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
    /// 视频增强/后处理。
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

/// 适配器稳定身份（Windows LUID / Linux PCI 地址 / 回退序号）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GpuAdapterId {
    /// Windows LUID。
    Luid(u64),
    /// Linux PCI 地址。
    Pci {
        /// 域。
        domain: u32,
        /// 总线。
        bus: u8,
        /// 设备。
        device: u8,
        /// 功能。
        function: u8,
    },
    /// 无稳定身份时的回退序号。
    Fallback(u32),
}

/// 一块适配器的静态信息。
#[derive(Debug, Clone, PartialEq)]
pub struct GpuAdapterInfo {
    /// 枚举序号。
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

/// 一次厂商中立的 GPU 采样（与原生 platform 同名同字段；浏览器侧仅作类型兼容）。
#[derive(Debug, Clone, PartialEq)]
pub struct GpuReading {
    /// 适配器身份。
    pub adapter_id: GpuAdapterId,
    /// 展示名。
    pub name: String,
    /// 厂商。
    pub vendor: GpuVendor,
    /// 整卡利用率。
    pub utilization: Metric<f64>,
    /// 各引擎占用。
    pub engines: Vec<EngineUsage>,
    /// 已用专用显存（字节）。
    pub vram_used: Metric<u64>,
    /// 显存总量（字节）。
    pub vram_total: Metric<u64>,
    /// 已用共享内存/显存（字节）。
    pub shared_vram_used: Metric<u64>,
    /// 温度（摄氏度）。
    pub temperature_c: Metric<f64>,
    /// 功耗（瓦）。
    pub power_watts: Metric<f64>,
    /// 数据来源标签。
    pub source: &'static str,
}

/// 浏览器无法枚举宿主 GPU；真实数据由 `/api/v1/monitor` 提供。
#[must_use]
pub fn enumerate_adapters() -> Vec<GpuAdapterInfo> {
    Vec::new()
}

/// 浏览器没有本机 GPU 采样器：构造恒返回 `None`（显式不可用）。
#[derive(Debug, Default)]
pub struct GpuSampler;

impl GpuSampler {
    /// 构造采样器；浏览器端恒不可用。
    #[must_use]
    pub fn new() -> Option<Self> {
        None
    }

    /// 采样一次；不可用时不返回任何伪造读数。
    #[must_use]
    pub fn sample(&mut self) -> Vec<GpuReading> {
        Vec::new()
    }
}

/// 逐进程 GPU 采样器（Windows PDH 专属）；浏览器端恒不可用。
#[derive(Debug)]
pub struct ProcessGpuSampler;

impl ProcessGpuSampler {
    /// 构造逐进程采样器；浏览器端恒不可用。
    #[must_use]
    pub fn new(_pid: u32) -> Option<Self> {
        None
    }

    /// 采样一次；不可用时不返回任何伪造读数。
    pub fn sample(&mut self) -> Option<f32> {
        None
    }
}
