//! Linux 原生 GPU provider（L1）。
//!
//! 数据来源：
//! - 适配器枚举：`/sys/class/drm/card*` 的 `device/{vendor,device,uevent}` + PCI BDF
//!   （`PCI_SLOT_NAME` 或 canonical path），名称优先 `device/product_name`，其次
//!   `pci.ids`，最后厂商回退名；同一 PCI 设备的多张 `cardN` 只列一次；
//! - NVIDIA：动态加载的 NVML（`libnvidia-ml.so.1`），按 PCI BDF 与 sysfs 精确对齐；
//!   利用率/显存/温度/功耗；NVML 不提供逐引擎数据（`engines` 留空）；
//! - AMD：amdgpu sysfs（`gpu_busy_percent`、`mem_info_vram_*`、`mem_info_gtt_*`、
//!   hwmon 温度/功耗）；`gpu_busy_percent` 作为 3D 引擎占用（无逐引擎数据源）；
//! - Intel：i915/xe sysfs（`rc6_residency_ms` 差分）+ `/proc/<pid>/fdinfo`
//!   `drm-engine-*` 忙碌纳秒差分 + hwmon；共用 [`crate::monitor`] 现有解析器。
//!   注意：i915/xe 的 `video`（VCS）是**解码与编码共用**，`video-enhance`（VEBOX）
//!   是视频增强/后处理而不是编码引擎；驱动不暴露独立编码计数，UI 按「视频编解码」
//!   +「视频增强」口径展示，不伪造编码占用。
//!
//! 采样器在构造时只枚举一次适配器、只加载一次 NVML；每次 [`GpuSampler::sample`]
//! 只读 sysfs/proc，不重新枚举、不重建句柄，也不 spawn 子进程。容器/无 DRM/权限
//! 不足时返回空或 `Metric::Unsupported`/`Metric::Error`，绝不 panic。

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use super::nvml::Nvml;
use super::{EngineKind, EngineUsage, GpuAdapterId, GpuAdapterInfo, GpuReading, GpuVendor, Metric};
use crate::monitor;

/// sysfs DRM 根目录。
const DRM_ROOT: &str = "/sys/class/drm";

/// 没有真实 GPU 遥测数据源的虚拟 DRM 驱动，直接跳过（避免监控页出现空虚拟卡）。
const VIRTUAL_DRIVERS: &[&str] = &[
    "vkms",
    "simpledrm",
    "virtio_gpu",
    "vmwgfx",
    "vboxvideo",
    "qxl",
    "cirrus",
];

// ---------------------------------------------------------------------------
// PCI BDF
// ---------------------------------------------------------------------------

/// PCI 地址（`[domain:]bus:device.function`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
struct PciBdf {
    /// PCI 域（`0000` / NVML 的 `00000000`）。
    domain: u32,
    /// 总线号。
    bus: u8,
    /// 设备号。
    device: u8,
    /// 功能号。
    function: u8,
}

impl PciBdf {
    /// 解析 sysfs/NVML 的 PCI 地址；兼容 4 位域与 NVML 的 8 位域。
    fn parse(text: &str) -> Option<Self> {
        let text = text.trim().to_ascii_lowercase();
        let fields: Vec<&str> = text.split(':').collect();
        let (domain_text, bus_text, device_function_text) = match fields.as_slice() {
            [domain, bus, device_function] => (*domain, *bus, *device_function),
            [bus, device_function] => ("0", *bus, *device_function),
            _ => return None,
        };
        let domain = u32::from_str_radix(domain_text, 16).ok()?;
        let bus = u8::from_str_radix(bus_text, 16).ok()?;
        let (device_text, function_text) = device_function_text.split_once('.')?;
        let device = u8::from_str_radix(device_text, 16).ok()?;
        let function = u8::from_str_radix(function_text, 16).ok()?;
        Some(Self {
            domain,
            bus,
            device,
            function,
        })
    }

    /// 转为 `GpuAdapterId::Pci`。
    fn to_adapter_id(self) -> GpuAdapterId {
        GpuAdapterId::Pci {
            domain: self.domain,
            bus: self.bus,
            device: self.device,
            function: self.function,
        }
    }

    /// 排序键（无 BDF 的适配器排在最后）。
    fn sort_key(self) -> (u32, u8, u8, u8) {
        (self.domain, self.bus, self.device, self.function)
    }
}

/// 一块 Linux DRM 适配器的内部信息。
#[derive(Debug)]
struct LinuxAdapter {
    /// 对外静态信息。
    info: GpuAdapterInfo,
    /// `/sys/class/drm/cardN` 目录。
    card: PathBuf,
    /// 小写 PCI 地址文本（用于 `drm-pdev` 过滤）。
    pci_slot: Option<String>,
    /// 解析后的 PCI BDF。
    bdf: Option<PciBdf>,
    /// 内核驱动名（`amdgpu`/`i915`/`xe`/`nvidia`）。
    driver: Option<String>,
    /// NVML 设备索引（仅 NVIDIA 且 NVML 可用时）。
    nvml_index: Option<u32>,
}

// ---------------------------------------------------------------------------
// 适配器枚举
// ---------------------------------------------------------------------------

/// 枚举本机 DRM GPU 适配器（顺序即 [`GpuSampler::sample`] 的返回顺序）。
///
/// 无 `/sys/class/drm`（容器/容器化 NVIDIA 无 DRM）时返回空，不 panic。
#[must_use]
pub fn enumerate_adapters() -> Vec<GpuAdapterInfo> {
    enumerate_adapters_in(Path::new(DRM_ROOT), monitor::pci_ids_path().as_deref())
        .into_iter()
        .map(|adapter| adapter.info)
        .collect()
}

/// 在给定 sysfs DRM 根目录/`pci.ids` 路径下枚举适配器（测试可注入）。
fn enumerate_adapters_in(drm_root: &Path, ids_path: Option<&Path>) -> Vec<LinuxAdapter> {
    let Ok(entries) = std::fs::read_dir(drm_root) else {
        return Vec::new();
    };
    let mut cards: Vec<(u32, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| {
            let file_name = entry.file_name();
            let name = file_name.to_string_lossy();
            let index = drm_card_index(&name)?;
            Some((index, entry.path()))
        })
        .collect();
    // sysfs readdir 顺序不保证；按 cardN 序号排序，保证多次枚举/UI 选择稳定。
    cards.sort_by_key(|(index, _)| *index);

    let mut seen_devices = HashSet::new();
    let mut adapters = Vec::with_capacity(cards.len());
    for (_, card) in cards {
        let Some(adapter) = inspect_card(&card, ids_path) else {
            continue;
        };
        // 同一 PCI 设备的多个 cardN（含符号链接）只保留第一个。
        let identity = std::fs::canonicalize(card.join("device")).unwrap_or_else(|_| card.clone());
        if !seen_devices.insert(identity) {
            continue;
        }
        adapters.push(adapter);
    }
    sort_adapters(&mut adapters);
    for (index, adapter) in adapters.iter_mut().enumerate() {
        adapter.info.index = index;
        adapter.info.id = adapter.bdf.map_or_else(
            // 没有可解析 PCI BDF 时用回退序号（本次枚举内稳定）。
            || GpuAdapterId::Fallback(index as u32),
            PciBdf::to_adapter_id,
        );
    }
    adapters
}

/// `/sys/class/drm` 下只认 `card` + 纯数字（排除 `card1-DP-1` 这类连接器）。
fn drm_card_index(name: &str) -> Option<u32> {
    if !monitor::is_drm_card_name(name) {
        return None;
    }
    name.strip_prefix("card")?.parse::<u32>().ok()
}

/// 读取单个 `cardN` 的厂商/名称/显存信息；缺少 `device/vendor` 时跳过。
fn inspect_card(card: &Path, ids_path: Option<&Path>) -> Option<LinuxAdapter> {
    let device = card.join("device");
    let vendor_id = monitor::read_trimmed(device.join("vendor"))
        .and_then(|text| monitor::parse_hex_id(&text))?;
    let device_id = monitor::read_trimmed(device.join("device"))
        .and_then(|text| monitor::parse_hex_id(&text))
        .unwrap_or(0);
    let driver = monitor::read_intel_driver(card);
    if driver
        .as_deref()
        .is_some_and(|driver| VIRTUAL_DRIVERS.contains(&driver))
    {
        return None;
    }
    let pci_slot = monitor::read_intel_pci_slot(card);
    let bdf = pci_slot.as_deref().and_then(PciBdf::parse);
    let name = monitor::read_trimmed(device.join("product_name"))
        .filter(|name| !name.is_empty())
        .or_else(|| {
            ids_path
                .and_then(|path| monitor::read_pci_gpu_name(path, vendor_id, device_id))
                .filter(|name| !name.is_empty())
        })
        .unwrap_or_else(|| fallback_name(card, vendor_id, driver.as_deref()));
    let vendor = GpuVendor::from_pci_vendor_id(u32::from(vendor_id));
    Some(LinuxAdapter {
        info: GpuAdapterInfo {
            index: 0,
            id: GpuAdapterId::Fallback(0),
            name,
            vendor,
            dedicated_vram_bytes: read_sysfs_u64(device.join("mem_info_vram_total")),
            shared_vram_bytes: read_sysfs_u64(device.join("mem_info_gtt_total")),
        },
        card: card.to_path_buf(),
        pci_slot: pci_slot.map(|slot| slot.to_ascii_lowercase()),
        bdf,
        driver,
        nvml_index: None,
    })
}

/// 读取 sysfs 中的 `u64`（缺失/不可解析时返回 0，用于静态信息）。
fn read_sysfs_u64(path: PathBuf) -> u64 {
    monitor::read_trimmed(path)
        .and_then(|text| text.parse::<u64>().ok())
        .unwrap_or(0)
}

/// 无 `pci.ids`/`product_name` 时的回退展示名。
fn fallback_name(card: &Path, vendor_id: u16, driver: Option<&str>) -> String {
    let card_name = card.file_name().map_or_else(
        || "card".to_owned(),
        |name| name.to_string_lossy().into_owned(),
    );
    match GpuVendor::from_pci_vendor_id(u32::from(vendor_id)) {
        GpuVendor::Nvidia => format!("NVIDIA 显卡（{card_name}）"),
        GpuVendor::Amd => format!("AMD GPU ({card_name})"),
        GpuVendor::Intel => format!("Intel 显卡（{}）", driver.unwrap_or("drm")),
        GpuVendor::Other => format!("GPU ({card_name})"),
    }
}

/// 排序：独显优先（有专用显存或 NVIDIA），其次 AMD→Intel→其它，再按 PCI BDF。
///
/// 与 Windows 的 DXGI 顺序不同，Linux 的 `cardN` 顺序不可靠（iGPU 常在 `card0`），
/// 因此显式把独显排到前面，作为监控页默认卡。
fn sort_adapters(adapters: &mut [LinuxAdapter]) {
    adapters.sort_by(|a, b| {
        adapter_sort_key(a)
            .cmp(&adapter_sort_key(b))
            .then_with(|| a.card.cmp(&b.card))
    });
}

/// [`sort_adapters`] 的排序键。
fn adapter_sort_key(adapter: &LinuxAdapter) -> (u8, u8, (u32, u8, u8, u8)) {
    let vendor_rank = match adapter.info.vendor {
        GpuVendor::Nvidia | GpuVendor::Amd => 0,
        GpuVendor::Intel => 1,
        GpuVendor::Other => 2,
    };
    let discrete =
        adapter.info.vendor == GpuVendor::Nvidia || adapter.info.dedicated_vram_bytes > 0;
    let bdf = adapter
        .bdf
        .map_or((u32::MAX, u8::MAX, u8::MAX, u8::MAX), PciBdf::sort_key);
    (u8::from(!discrete), vendor_rank, bdf)
}

/// 用 NVML 的 PCI busId 把设备索引对齐到 sysfs 适配器；拿不到时按枚举顺序回退。
///
/// `pci_bus_id` 抽成闭包便于无 NVML 硬件时单测对齐逻辑。
fn assign_nvml_indices(
    adapters: &mut [LinuxAdapter],
    device_count: u32,
    mut pci_bus_id: impl FnMut(u32) -> Option<String>,
) {
    let mut nvml_bdf = HashMap::new();
    let mut paired = HashSet::new();
    for index in 0..device_count {
        if let Some(bdf) = pci_bus_id(index).as_deref().and_then(PciBdf::parse) {
            nvml_bdf.insert(index, bdf);
        }
    }
    // 第一轮：PCI BDF 精确对齐。
    for adapter in adapters
        .iter_mut()
        .filter(|adapter| adapter.info.vendor == GpuVendor::Nvidia)
    {
        let Some(bdf) = adapter.bdf else {
            continue;
        };
        let matched = nvml_bdf
            .iter()
            .find(|(index, candidate)| **candidate == bdf && !paired.contains(*index))
            .map(|(index, _)| *index);
        if let Some(index) = matched {
            paired.insert(index);
            adapter.nvml_index = Some(index);
        }
    }
    // 第二轮：没有 BDF（或 BDF 对不上）的 NVIDIA 适配器按顺序占用剩余 NVML 设备。
    let mut spare: Vec<u32> = (0..device_count)
        .filter(|index| !paired.contains(index))
        .collect();
    for adapter in adapters
        .iter_mut()
        .filter(|adapter| adapter.info.vendor == GpuVendor::Nvidia && adapter.nvml_index.is_none())
    {
        adapter.nvml_index = spare.first().copied();
        if !spare.is_empty() {
            spare.remove(0);
        }
    }
}

// ---------------------------------------------------------------------------
// 采样器
// ---------------------------------------------------------------------------

/// 单块适配器的差分状态（每 tick 只读/差分，不重新枚举）。
#[derive(Debug, Default)]
struct SampleState {
    /// 上次 rc6 驻留计数（Intel）。
    rc6: Option<Rc6State>,
    /// 上次 fdinfo 引擎忙碌累计值（Intel）。
    fdinfo: Option<FdinfoState>,
}

/// rc6 差分状态。
#[derive(Debug, Clone, Copy)]
struct Rc6State {
    /// 驻留毫秒数。
    value: u64,
    /// 采样时刻。
    at: Instant,
}

/// fdinfo 引擎忙碌累计值差分状态。
#[derive(Debug)]
struct FdinfoState {
    /// 各引擎累计忙碌纳秒。
    busy_ns: Vec<(EngineKind, u64)>,
    /// 采样时刻。
    at: Instant,
}

/// Linux 原生 GPU 采样器。
///
/// 构造时枚举一次适配器并（仅在存在 NVIDIA 适配器时）加载一次 NVML；之后每次
/// [`Self::sample`] 只读 sysfs/`/proc`。没有 DRM 适配器（容器/无 GPU）时返回 `None`。
#[derive(Debug)]
pub struct GpuSampler {
    /// 适配器（顺序与 [`enumerate_adapters`] 一致）。
    adapters: Vec<LinuxAdapter>,
    /// NVML（没有 NVIDIA 适配器或加载失败时为 `None`）。
    nvml: Option<Nvml>,
    /// 每块适配器的差分状态（与 `adapters` 等长）。
    states: Vec<SampleState>,
    /// fdinfo 扫描根（产品路径为 `/proc`；测试可注入临时目录）。
    proc_root: PathBuf,
}

impl GpuSampler {
    /// 创建采样器；没有 DRM 适配器时返回 `None`。
    #[must_use]
    pub fn new() -> Option<Self> {
        Self::new_with(
            Path::new(DRM_ROOT),
            monitor::pci_ids_path().as_deref(),
            true,
            Path::new("/proc"),
        )
    }

    /// 可注入 sysfs/`pci.ids`/`proc` 根与 NVML 加载开关的构造器（测试用）。
    fn new_with(
        drm_root: &Path,
        ids_path: Option<&Path>,
        load_nvml: bool,
        proc_root: &Path,
    ) -> Option<Self> {
        let mut adapters = enumerate_adapters_in(drm_root, ids_path);
        if adapters.is_empty() {
            return None;
        }
        let nvml = if load_nvml
            && adapters
                .iter()
                .any(|adapter| adapter.info.vendor == GpuVendor::Nvidia)
        {
            Nvml::load()
        } else {
            None
        };
        if let Some(nvml) = nvml.as_ref() {
            assign_nvml_indices(&mut adapters, nvml.device_count(), |index| {
                nvml.pci_bus_id(index)
            });
        }
        let states = adapters.iter().map(|_| SampleState::default()).collect();
        Some(Self {
            adapters,
            nvml,
            states,
            proc_root: proc_root.to_path_buf(),
        })
    }

    /// 采样所有适配器（顺序与 [`enumerate_adapters`] 一致）。
    #[must_use]
    pub fn sample(&mut self) -> Vec<GpuReading> {
        let now = Instant::now();
        let Self {
            adapters,
            nvml,
            states,
            proc_root,
        } = self;
        let nvml = nvml.as_ref();
        adapters
            .iter()
            .enumerate()
            .map(|(index, adapter)| {
                build_reading(adapter, nvml, &mut states[index], now, proc_root)
            })
            .collect()
    }
}

/// 按厂商分发一次采样。
fn build_reading(
    adapter: &LinuxAdapter,
    nvml: Option<&Nvml>,
    state: &mut SampleState,
    now: Instant,
    proc_root: &Path,
) -> GpuReading {
    match adapter.info.vendor {
        GpuVendor::Nvidia => sample_nvidia(adapter, nvml),
        GpuVendor::Amd => sample_amd(adapter),
        GpuVendor::Intel => sample_intel(adapter, state, now, proc_root),
        GpuVendor::Other => empty_reading(adapter, "DRM sysfs"),
    }
}

/// 厂商中立空读数：所有指标先标 `Unsupported`，由具体厂商填充。
fn empty_reading(adapter: &LinuxAdapter, source: &'static str) -> GpuReading {
    GpuReading {
        adapter_id: adapter.info.id,
        name: adapter.info.name.clone(),
        vendor: adapter.info.vendor,
        utilization: Metric::Unsupported("该厂商暂无利用率数据源"),
        engines: Vec::new(),
        vram_used: Metric::Unsupported("该厂商暂无显存占用数据源"),
        vram_total: Metric::Unsupported("该厂商暂无显存总量数据源"),
        shared_vram_used: Metric::Unsupported("该厂商暂无共享显存数据源"),
        temperature_c: Metric::Unsupported("该厂商暂无温度数据源"),
        power_watts: Metric::Unsupported("该厂商暂无功耗数据源"),
        source,
    }
}

/// NVIDIA：NVML 利用率/显存/温度/功耗；NVML 不提供逐引擎数据。
fn sample_nvidia(adapter: &LinuxAdapter, nvml: Option<&Nvml>) -> GpuReading {
    let mut reading = empty_reading(adapter, "NVML");
    let Some(nvml) = nvml else {
        reading.utilization = Metric::Unsupported("NVML 不可用（未安装 NVIDIA 驱动库）");
        reading.vram_used = Metric::Unsupported("NVML 不可用（未安装 NVIDIA 驱动库）");
        reading.vram_total = fallback_vram_total(adapter, "NVML 不可用（未安装 NVIDIA 驱动库）");
        reading.temperature_c = Metric::Unsupported("NVML 不可用（未安装 NVIDIA 驱动库）");
        reading.power_watts = Metric::Unsupported("NVML 不可用（未安装 NVIDIA 驱动库）");
        reading.shared_vram_used = Metric::Unsupported("NVML 不提供共享显存占用");
        return reading;
    };
    let Some(index) = adapter.nvml_index else {
        reading.utilization = Metric::Unsupported("NVML 设备未对齐到 sysfs 适配器");
        reading.vram_used = Metric::Unsupported("NVML 设备未对齐到 sysfs 适配器");
        reading.vram_total = fallback_vram_total(adapter, "NVML 设备未对齐到 sysfs 适配器");
        reading.temperature_c = Metric::Unsupported("NVML 设备未对齐到 sysfs 适配器");
        reading.power_watts = Metric::Unsupported("NVML 设备未对齐到 sysfs 适配器");
        reading.shared_vram_used = Metric::Unsupported("NVML 不提供共享显存占用");
        return reading;
    };

    reading.utilization =
        metric_from_option(nvml.utilization_percent(index), "NVML 未报告 GPU 利用率");
    match nvml.memory_used_total(index) {
        Some((used, total)) => {
            reading.vram_used = Metric::Known(used);
            reading.vram_total = Metric::Known(total);
        }
        None => {
            reading.vram_used = Metric::Unsupported("NVML 未报告显存占用");
            reading.vram_total = fallback_vram_total(adapter, "NVML 未报告显存总量");
        }
    }
    reading.temperature_c = metric_from_option(nvml.temperature_c(index), "NVML 未报告温度");
    reading.power_watts = metric_from_option(nvml.power_watts(index), "NVML 未报告功耗");
    reading.shared_vram_used = Metric::Unsupported("NVML 不提供共享显存占用");
    reading
}

/// NVML 失败时尝试用 sysfs 的 `mem_info_vram_total` 补齐显存总量（有则用）。
fn fallback_vram_total(adapter: &LinuxAdapter, reason: &'static str) -> Metric<u64> {
    if adapter.info.dedicated_vram_bytes > 0 {
        Metric::Known(adapter.info.dedicated_vram_bytes)
    } else {
        Metric::Unsupported(reason)
    }
}

/// AMD：amdgpu sysfs；`gpu_busy_percent` 作为 3D 引擎占用。
fn sample_amd(adapter: &LinuxAdapter) -> GpuReading {
    let card = &adapter.card;
    let mut reading = empty_reading(adapter, "amdgpu sysfs");
    let busy = read_u64_metric(
        &card.join("device/gpu_busy_percent"),
        "amdgpu 未提供 gpu_busy_percent",
    );
    reading.utilization = match &busy {
        Metric::Known(value) => Metric::Known((*value).min(100) as f64),
        Metric::Unsupported(reason) => Metric::Unsupported(reason),
        Metric::Error(error) => Metric::Error(error.clone()),
    };
    reading.engines = busy.value().map_or_else(Vec::new, |value| {
        vec![EngineUsage {
            kind: EngineKind::ThreeD,
            utilization_percent: (*value).min(100) as f64,
        }]
    });
    reading.vram_used = read_u64_metric(
        &card.join("device/mem_info_vram_used"),
        "amdgpu 未提供 mem_info_vram_used",
    );
    reading.vram_total = read_u64_metric(
        &card.join("device/mem_info_vram_total"),
        "amdgpu 未提供 mem_info_vram_total",
    );
    // GTT 是 AMD 的共享系统内存占用（APU 上尤其有意义）。
    reading.shared_vram_used = read_u64_metric(
        &card.join("device/mem_info_gtt_used"),
        "amdgpu 未提供 GTT 共享显存占用",
    );
    reading.temperature_c = hwmon_metric(
        monitor::read_hwmon_temperature(card),
        "amdgpu 未提供 hwmon 温度",
    );
    reading.power_watts = hwmon_metric(monitor::read_hwmon_power(card), "amdgpu 未提供 hwmon 功耗");
    reading
}

/// Intel：fdinfo 逐引擎差分优先，rc6 回退；共享显存来自 fdinfo，专用显存来自 sysfs。
fn sample_intel(
    adapter: &LinuxAdapter,
    state: &mut SampleState,
    now: Instant,
    proc_root: &Path,
) -> GpuReading {
    let card = &adapter.card;
    let driver = adapter.driver.as_deref().unwrap_or("drm");
    let source = if driver == "xe" {
        "xe fdinfo+rc6"
    } else {
        "i915 fdinfo+rc6"
    };
    let mut reading = empty_reading(adapter, source);

    let fdinfo = monitor::scan_drm_fdinfo_in(proc_root, adapter.pci_slot.as_deref());
    let engines = update_fdinfo_engines(state, &fdinfo.engines_busy_ns, now);
    // rc6 状态始终更新，保证 fdinfo 无数据时下一 tick 有 rc6 差分可用。
    let rc6_ms = monitor::read_intel_rc6(card);
    let rc6_utilization = rc6_ms.and_then(|rc6_ms| update_rc6(state, rc6_ms, now));
    if engines.is_empty() {
        reading.utilization = match (rc6_ms.is_some(), rc6_utilization) {
            (false, _) => Metric::Unsupported("i915/xe rc6 不可读"),
            (true, Some(value)) => Metric::Known(value),
            (true, None) => Metric::Unsupported("rc6 首采无差分基线"),
        };
    } else {
        let overall = engines
            .iter()
            .map(|engine| engine.utilization_percent)
            .fold(0.0_f64, f64::max);
        reading.utilization = Metric::Known(overall);
        reading.engines = engines;
    }

    reading.vram_used = read_u64_metric(
        &card.join("device/mem_info_vram_used"),
        "i915/xe 未提供专用显存占用",
    );
    reading.vram_total = read_u64_metric(
        &card.join("device/mem_info_vram_total"),
        "i915/xe 未提供专用显存总量",
    );
    reading.shared_vram_used = Metric::Known(fdinfo.system_bytes);
    reading.temperature_c = hwmon_metric(
        monitor::read_hwmon_temperature(card),
        "i915/xe 未提供 hwmon 温度",
    );
    reading.power_watts =
        hwmon_metric(monitor::read_hwmon_power(card), "i915/xe 未提供 hwmon 功耗");
    reading
}

/// 用两次 fdinfo 引擎累计值差分计算本 tick 的各引擎占用（首采返回空列表）。
fn update_fdinfo_engines(
    state: &mut SampleState,
    current: &[(EngineKind, u64)],
    now: Instant,
) -> Vec<EngineUsage> {
    let previous = state.fdinfo.replace(FdinfoState {
        busy_ns: current.to_vec(),
        at: now,
    });
    let Some(previous) = previous else {
        return Vec::new();
    };
    let elapsed_ns = now.saturating_duration_since(previous.at).as_nanos();
    if elapsed_ns == 0 {
        return Vec::new();
    }
    current
        .iter()
        .map(|&(kind, busy_ns)| {
            let previous_busy = previous
                .busy_ns
                .iter()
                .find(|(existing, _)| *existing == kind)
                .map_or(0, |(_, value)| *value);
            let delta = busy_ns.saturating_sub(previous_busy) as f64;
            EngineUsage {
                kind,
                utilization_percent: (delta / elapsed_ns as f64 * 100.0).clamp(0.0, 100.0),
            }
        })
        .collect()
}

/// 用两次 rc6 计数与墙钟差分估算利用率（首采返回 `None`）。
fn update_rc6(state: &mut SampleState, rc6_ms: u64, now: Instant) -> Option<f64> {
    let previous = state.rc6.replace(Rc6State {
        value: rc6_ms,
        at: now,
    });
    previous.and_then(|previous| {
        monitor::parse_intel_rc6_usage(previous.value, rc6_ms, previous.at, now)
    })
}

// ---------------------------------------------------------------------------
// 指标读取
// ---------------------------------------------------------------------------

/// 读取 sysfs 中的 `u64` 并映射为 [`Metric`]：缺失为 `Unsupported`，解析/IO 错误为
/// `Error`（保留路径与错误原因）。
fn read_u64_metric(path: &Path, missing_reason: &'static str) -> Metric<u64> {
    match std::fs::read_to_string(path) {
        Ok(text) => match text.trim().parse::<u64>() {
            Ok(value) => Metric::Known(value),
            Err(error) => Metric::Error(format!("解析 {} 失败：{error}", path.display())),
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            Metric::Unsupported(missing_reason)
        }
        Err(error) => Metric::Error(format!("读取 {} 失败：{error}", path.display())),
    }
}

/// `Option<T>` → [`Metric`]（`None` 视为厂商/驱动未提供）。
fn metric_from_option<T>(value: Option<T>, reason: &'static str) -> Metric<T> {
    value.map_or(Metric::Unsupported(reason), Metric::Known)
}

/// hwmon 读取结果 → [`Metric`]。
fn hwmon_metric(value: Option<f64>, missing_reason: &'static str) -> Metric<f64> {
    value.map_or(Metric::Unsupported(missing_reason), Metric::Known)
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// 带自动清理的临时目录。
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(label: &str) -> Self {
            let stamp = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "ffmpegfreeui-rs-linux-gpu-{label}-{}-{stamp}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("创建临时目录");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn write_file(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("创建父目录");
        }
        std::fs::write(path, contents).expect("写入测试文件");
    }

    /// 构造一张假的 `cardN`：vendor/device/uevent + 任意额外文件。
    fn fake_card(
        root: &Path,
        name: &str,
        vendor: &str,
        device_id: &str,
        driver: &str,
        pci_slot: Option<&str>,
        files: &[(&str, &str)],
    ) -> PathBuf {
        let card = root.join(name);
        write_file(&card.join("device/vendor"), vendor);
        write_file(&card.join("device/device"), device_id);
        if let Some(slot) = pci_slot {
            write_file(
                &card.join("device/uevent"),
                &format!("DRIVER={driver}\nPCI_SLOT_NAME={slot}\n"),
            );
        } else {
            write_file(&card.join("device/uevent"), &format!("DRIVER={driver}\n"));
        }
        for (relative, contents) in files {
            write_file(&card.join(relative), contents);
        }
        card
    }

    fn fake_pci_ids(root: &Path) -> PathBuf {
        let ids = root.join("pci.ids");
        write_file(
            &ids,
            "10de  NVIDIA Corporation\n\
             \t2504  GA106 [GeForce RTX 3060]\n\
             1002  Advanced Micro Devices, Inc.\n\
             \t744c  Navi 31 [Radeon RX 7900 XT]\n\
             8086  Intel Corporation\n\
             \t7d55  Meteor Lake-P [Intel Arc Graphics]\n",
        );
        ids
    }

    #[test]
    fn pci_bdf_parses_sysfs_and_nvml_forms() {
        let sysfs = PciBdf::parse("0000:01:00.0").expect("sysfs BDF");
        assert_eq!(
            sysfs,
            PciBdf {
                domain: 0,
                bus: 1,
                device: 0,
                function: 0
            }
        );
        // NVML 的 domain 是 8 位，但数值相同。
        assert_eq!(PciBdf::parse("00000000:01:00.0"), Some(sysfs));
        assert_eq!(
            PciBdf::parse("01:02.3"),
            Some(PciBdf {
                domain: 0,
                bus: 1,
                device: 2,
                function: 3
            })
        );
        assert!(PciBdf::parse("garbage").is_none());
        assert!(PciBdf::parse("").is_none());
        assert!(PciBdf::parse("0000:01:00").is_none());
        assert_eq!(
            sysfs.to_adapter_id(),
            GpuAdapterId::Pci {
                domain: 0,
                bus: 1,
                device: 0,
                function: 0
            }
        );
    }

    #[test]
    fn enumerate_fake_sysfs_three_vendors_names_and_bdf() {
        let root = TempDir::new("enumerate");
        let ids = fake_pci_ids(root.path());
        fake_card(
            root.path(),
            "card0",
            "0x8086",
            "0x7d55",
            "i915",
            Some("0000:00:02.0"),
            &[
                ("gt/gt0/rc6_residency_ms", "1000"),
                ("device/drm/renderD128/uevent", ""),
            ],
        );
        fake_card(
            root.path(),
            "card1",
            "0x1002",
            "0x744c",
            "amdgpu",
            Some("0000:01:00.0"),
            &[
                ("device/gpu_busy_percent", "37"),
                ("device/mem_info_vram_total", "8589934592"),
                ("device/mem_info_gtt_total", "17179869184"),
            ],
        );
        fake_card(
            root.path(),
            "card2",
            "0x10de",
            "0x2504",
            "nvidia",
            Some("0000:02:00.0"),
            &[],
        );
        // 连接器目录和无 vendor 的虚拟卡应被忽略。
        std::fs::create_dir_all(root.path().join("card1-DP-1")).expect("连接器目录");
        write_file(&root.path().join("card9/device/uevent"), "DRIVER=vkms\n");
        fake_card(
            root.path(),
            "card10",
            "0x1af4",
            "0x0000",
            "virtio_gpu",
            Some("0000:00:03.0"),
            &[],
        );

        let adapters = enumerate_adapters_in(root.path(), Some(&ids));
        assert_eq!(adapters.len(), 3, "{adapters:#?}");
        // 独显优先：AMD 有专用显存、NVIDIA 视为独显；Intel iGPU 最后。
        assert_eq!(adapters[0].info.vendor, GpuVendor::Amd);
        assert_eq!(adapters[0].info.name, "Navi 31 [Radeon RX 7900 XT]");
        assert_eq!(adapters[0].info.dedicated_vram_bytes, 8_589_934_592);
        assert_eq!(adapters[0].info.shared_vram_bytes, 17_179_869_184);
        assert_eq!(
            adapters[0].info.id,
            GpuAdapterId::Pci {
                domain: 0,
                bus: 1,
                device: 0,
                function: 0
            }
        );
        assert_eq!(adapters[1].info.vendor, GpuVendor::Nvidia);
        assert_eq!(adapters[1].info.name, "GA106 [GeForce RTX 3060]");
        assert_eq!(
            adapters[1].info.id,
            GpuAdapterId::Pci {
                domain: 0,
                bus: 2,
                device: 0,
                function: 0
            }
        );
        assert_eq!(adapters[2].info.vendor, GpuVendor::Intel);
        assert_eq!(adapters[2].info.name, "Meteor Lake-P [Intel Arc Graphics]");
        assert_eq!(adapters[2].driver.as_deref(), Some("i915"));
        // 枚举序号必须连续。
        for (index, adapter) in adapters.iter().enumerate() {
            assert_eq!(adapter.info.index, index);
        }
    }

    #[test]
    fn enumerate_deduplicates_card_nodes_for_same_pci_device() {
        let root = TempDir::new("dedupe");
        let card0 = fake_card(
            root.path(),
            "card0",
            "0x8086",
            "0x7d55",
            "i915",
            Some("0000:00:02.0"),
            &[("device/drm/renderD128/uevent", "")],
        );
        std::os::unix::fs::symlink(&card0, root.path().join("card1")).expect("创建 card1 符号链接");
        let adapters = enumerate_adapters_in(root.path(), None);
        assert_eq!(adapters.len(), 1, "同一 PCI 设备多张 cardN 只应列一次");
        assert_eq!(adapters[0].card, card0);
    }

    #[test]
    fn enumerate_empty_missing_and_vendorless_roots_return_empty() {
        let root = TempDir::new("empty");
        assert!(enumerate_adapters_in(root.path(), None).is_empty());
        assert!(enumerate_adapters_in(&root.path().join("missing"), None).is_empty());
        // 没有 device/vendor 的 card 不算硬件 GPU。
        std::fs::create_dir_all(root.path().join("card0/device/drm")).expect("空 card");
        assert!(enumerate_adapters_in(root.path(), None).is_empty());
        // 有 vendor 但驱动是 vkms 的虚拟卡跳过。
        fake_card(
            root.path(),
            "card1",
            "0x1af4",
            "0x0000",
            "vkms",
            Some("0000:00:03.0"),
            &[],
        );
        assert!(enumerate_adapters_in(root.path(), None).is_empty());
    }

    #[test]
    fn enumerate_without_uevent_uses_canonical_pci_name_and_fallback_id() {
        let root = TempDir::new("fallback");
        // device 目录名就是 PCI 地址 → canonical path 可解析（真实 sysfs 的符号链接形态）。
        let card0 = root.path().join("card0");
        let pci_dir = card0.join("pci/0000:03:00.5");
        write_file(&pci_dir.join("vendor"), "0x8086\n");
        write_file(&pci_dir.join("device"), "0x7d55\n");
        std::os::unix::fs::symlink(&pci_dir, card0.join("device")).expect("符号链接 device");
        // 无法解析 BDF 的卡 → Fallback 序号。
        let weird = root.path().join("card1/device");
        write_file(&weird.join("vendor"), "0x1002\n");
        write_file(&weird.join("device"), "0x744c\n");
        write_file(&weird.join("uevent"), "DRIVER=amdgpu\n");

        let adapters = enumerate_adapters_in(root.path(), None);
        assert_eq!(adapters.len(), 2, "{adapters:#?}");
        let with_pci = adapters
            .iter()
            .find(|adapter| adapter.info.vendor == GpuVendor::Intel)
            .expect("应枚举到 Intel 卡");
        assert_eq!(with_pci.bdf, PciBdf::parse("0000:03:00.5"));
        assert!(matches!(with_pci.info.id, GpuAdapterId::Pci { .. }));
        let fallback = adapters
            .iter()
            .find(|adapter| adapter.info.vendor == GpuVendor::Amd)
            .expect("应枚举到 AMD 卡");
        assert_eq!(fallback.bdf, None);
        assert_eq!(fallback.info.id, GpuAdapterId::Fallback(0));
        assert_eq!(fallback.info.name, "AMD GPU (card1)");
    }

    #[test]
    fn enumerate_uses_product_name_before_pci_ids() {
        let root = TempDir::new("product-name");
        fake_card(
            root.path(),
            "card0",
            "0x1002",
            "0x744c",
            "amdgpu",
            Some("0000:01:00.0"),
            &[("device/product_name", "Custom AMD Name\n")],
        );
        let adapters = enumerate_adapters_in(root.path(), None);
        assert_eq!(adapters.len(), 1);
        assert_eq!(adapters[0].info.name, "Custom AMD Name");
    }

    #[test]
    fn assign_nvml_indices_aligns_by_pci_bdf_and_falls_back_in_order() {
        let root = TempDir::new("nvml-align");
        fake_card(
            root.path(),
            "card0",
            "0x10de",
            "0x2504",
            "nvidia",
            Some("0000:01:00.0"),
            &[],
        );
        fake_card(
            root.path(),
            "card1",
            "0x10de",
            "0x2504",
            "nvidia",
            Some("0000:02:00.0"),
            &[],
        );
        let mut adapters = enumerate_adapters_in(root.path(), None);
        assert_eq!(adapters.len(), 2);
        // NVML 枚举顺序与 sysfs 相反：设备 0 = bus 02，设备 1 = bus 01。
        assign_nvml_indices(&mut adapters, 2, |index| {
            Some(match index {
                0 => "00000000:02:00.0".to_owned(),
                1 => "00000000:01:00.0".to_owned(),
                _ => return None,
            })
        });
        let bus1 = adapters
            .iter()
            .find(|adapter| adapter.bdf == PciBdf::parse("0000:01:00.0"))
            .expect("bus1");
        let bus2 = adapters
            .iter()
            .find(|adapter| adapter.bdf == PciBdf::parse("0000:02:00.0"))
            .expect("bus2");
        assert_eq!(bus1.nvml_index, Some(1));
        assert_eq!(bus2.nvml_index, Some(0));

        // 拿不到 busId 时按顺序回退：先匹配到的占用索引 0，其余按枚举顺序拿剩余。
        let mut adapters = enumerate_adapters_in(root.path(), None);
        assign_nvml_indices(&mut adapters, 2, |index| match index {
            0 => Some("00000000:01:00.0".to_owned()),
            _ => None,
        });
        let bus1 = adapters
            .iter()
            .find(|adapter| adapter.bdf == PciBdf::parse("0000:01:00.0"))
            .expect("bus1");
        let bus2 = adapters
            .iter()
            .find(|adapter| adapter.bdf == PciBdf::parse("0000:02:00.0"))
            .expect("bus2");
        assert_eq!(bus1.nvml_index, Some(0));
        assert_eq!(bus2.nvml_index, Some(1));

        // NVML 设备不够时，多出来的适配器保持 None。
        let mut adapters = enumerate_adapters_in(root.path(), None);
        assign_nvml_indices(&mut adapters, 1, |_| None);
        let assigned: Vec<Option<u32>> =
            adapters.iter().map(|adapter| adapter.nvml_index).collect();
        assert_eq!(assigned.iter().filter(|index| index.is_some()).count(), 1);
    }

    #[test]
    fn sampler_fake_amd_reads_sysfs_metrics() {
        let root = TempDir::new("amd");
        fake_card(
            root.path(),
            "card0",
            "0x1002",
            "0x744c",
            "amdgpu",
            Some("0000:01:00.0"),
            &[
                ("device/gpu_busy_percent", "37\n"),
                ("device/mem_info_vram_used", "1048576\n"),
                ("device/mem_info_vram_total", "8589934592\n"),
                ("device/mem_info_gtt_used", "4096\n"),
                ("device/hwmon/hwmon0/temp1_input", "45000\n"),
                ("device/hwmon/hwmon0/power1_average", "12000000\n"),
            ],
        );
        let proc_root = TempDir::new("amd-proc");
        let mut sampler =
            GpuSampler::new_with(root.path(), None, false, proc_root.path()).expect("应创建采样器");
        let readings = sampler.sample();
        assert_eq!(readings.len(), 1);
        let reading = &readings[0];
        assert_eq!(reading.vendor, GpuVendor::Amd);
        assert_eq!(reading.utilization, Metric::Known(37.0));
        assert_eq!(reading.engines.len(), 1);
        assert_eq!(reading.engines[0].kind, EngineKind::ThreeD);
        assert_eq!(reading.engines[0].utilization_percent, 37.0);
        assert_eq!(reading.vram_used, Metric::Known(1_048_576));
        assert_eq!(reading.vram_total, Metric::Known(8_589_934_592));
        assert_eq!(reading.shared_vram_used, Metric::Known(4096));
        assert_eq!(reading.temperature_c, Metric::Known(45.0));
        assert_eq!(reading.power_watts, Metric::Known(12.0));
        assert_eq!(reading.source, "amdgpu sysfs");
        // 第二次采样不重建任何句柄，同样应有数据。
        assert_eq!(sampler.sample().len(), 1);
    }

    #[test]
    fn sampler_fake_nvidia_without_nvml_degrades_without_panic() {
        let root = TempDir::new("nvidia-no-nvml");
        fake_card(
            root.path(),
            "card0",
            "0x10de",
            "0x2504",
            "nvidia",
            Some("0000:02:00.0"),
            &[("device/mem_info_vram_total", "8589934592\n")],
        );
        let proc_root = TempDir::new("nvidia-proc");
        let mut sampler =
            GpuSampler::new_with(root.path(), None, false, proc_root.path()).expect("应创建采样器");
        let readings = sampler.sample();
        assert_eq!(readings.len(), 1);
        let reading = &readings[0];
        assert!(
            matches!(reading.utilization, Metric::Unsupported(_)),
            "{reading:?}"
        );
        assert!(reading.engines.is_empty(), "NVML 无逐引擎数据");
        // sysfs 的显存总量可作为回退，其余指标降级但不 panic。
        assert_eq!(reading.vram_total, Metric::Known(8_589_934_592));
        assert!(matches!(reading.vram_used, Metric::Unsupported(_)));
        assert!(matches!(reading.temperature_c, Metric::Unsupported(_)));
        assert_eq!(reading.source, "NVML");
    }

    #[test]
    fn sampler_fake_intel_uses_fdinfo_engines_and_shared_memory() {
        let root = TempDir::new("intel");
        fake_card(
            root.path(),
            "card0",
            "0x8086",
            "0x7d55",
            "i915",
            Some("0000:00:02.0"),
            &[("gt/gt0/rc6_residency_ms", "1000\n")],
        );
        let proc_root = TempDir::new("intel-proc");
        let fdinfo = proc_root.path().join("42/fdinfo/3");
        write_file(
            &fdinfo,
            "drm-driver: i915\n\
             drm-client-id: 7\n\
             drm-pdev: 0000:00:02.0\n\
             drm-engine-render: 1000000 ns\n\
             drm-memory-system: 2048 KiB\n",
        );
        let mut sampler =
            GpuSampler::new_with(root.path(), None, false, proc_root.path()).expect("应创建采样器");
        // 首采：引擎差分没有基线 → engines 为空，共享显存可用。
        let first = sampler.sample();
        assert_eq!(first.len(), 1);
        assert!(first[0].engines.is_empty(), "{first:?}");
        assert_eq!(first[0].shared_vram_used, Metric::Known(2 * 1024 * 1024));
        assert!(matches!(first[0].utilization, Metric::Unsupported(_)));
        assert_eq!(first[0].source, "i915 fdinfo+rc6");

        // 第二次：render 忙碌累计值大幅增长 → 3D 占用 clamp 到 100。
        write_file(
            &fdinfo,
            "drm-client-id: 7\n\
             drm-pdev: 0000:00:02.0\n\
             drm-engine-render: 100000000000 ns\n\
             drm-memory-system: 2048 KiB\n",
        );
        std::thread::sleep(Duration::from_millis(2));
        let second = sampler.sample();
        assert_eq!(second.len(), 1);
        let reading = &second[0];
        assert_eq!(reading.utilization, Metric::Known(100.0));
        assert_eq!(reading.engines.len(), 1);
        assert_eq!(reading.engines[0].kind, EngineKind::ThreeD);
        assert_eq!(reading.engines[0].utilization_percent, 100.0);
        assert_eq!(reading.shared_vram_used, Metric::Known(2 * 1024 * 1024));
    }

    #[test]
    fn sampler_fake_intel_falls_back_to_rc6_without_fdinfo_engines() {
        let root = TempDir::new("intel-rc6");
        let card = fake_card(
            root.path(),
            "card0",
            "0x8086",
            "0x7d55",
            "i915",
            Some("0000:00:02.0"),
            &[("gt/gt0/rc6_residency_ms", "1000\n")],
        );
        let proc_root = TempDir::new("intel-rc6-proc");
        let mut sampler =
            GpuSampler::new_with(root.path(), None, false, proc_root.path()).expect("应创建采样器");
        assert!(matches!(
            sampler.sample()[0].utilization,
            Metric::Unsupported(_)
        ));
        // rc6 前进 1000ms（远超实际墙钟）→ 空闲时间大于墙钟，利用率 clamp 到 0。
        write_file(&card.join("gt/gt0/rc6_residency_ms"), "2000\n");
        std::thread::sleep(Duration::from_millis(5));
        let second = sampler.sample();
        match second[0].utilization {
            Metric::Known(value) => assert!((0.0..=100.0).contains(&value), "{value}"),
            ref other => panic!("rc6 差分应得到 Known 利用率：{other:?}"),
        }
    }

    #[test]
    fn sampler_returns_none_without_drm_adapters() {
        let root = TempDir::new("none");
        let proc_root = TempDir::new("none-proc");
        assert!(GpuSampler::new_with(root.path(), None, false, proc_root.path()).is_none());
        assert!(
            GpuSampler::new_with(&root.path().join("missing"), None, false, proc_root.path())
                .is_none()
        );
    }

    /// 真实 sysfs 冒烟：无 GPU 的 CI 上打印原因并跳过；不依赖 NVIDIA。
    #[test]
    fn real_sysfs_enumeration_and_sampler_smoke_if_present() {
        let adapters = enumerate_adapters();
        if adapters.is_empty() {
            eprintln!(
                "[Linux GPU] 本机无 DRM GPU（或容器无 /sys/class/drm），跳过真实 sysfs smoke"
            );
            return;
        }
        let mut sampler = GpuSampler::new().expect("枚举到适配器时应能创建采样器");
        let first = sampler.sample();
        assert_eq!(first.len(), adapters.len(), "采样顺序应与枚举一致");
        std::thread::sleep(Duration::from_millis(150));
        let second = sampler.sample();
        assert_eq!(second.len(), adapters.len());
        for (reading, adapter) in second.iter().zip(adapters.iter()) {
            assert_eq!(reading.adapter_id, adapter.id);
            if let Metric::Known(utilization) = reading.utilization {
                assert!(
                    (0.0..=100.0).contains(&utilization),
                    "利用率应在 0..=100：{utilization}"
                );
            }
            for engine in &reading.engines {
                assert!(
                    (0.0..=100.0).contains(&engine.utilization_percent),
                    "引擎占用应在 0..=100：{engine:?}"
                );
            }
        }
        eprintln!(
            "[Linux GPU] 真实 sysfs smoke：adapters={adapters:#?}\nfirst={first:#?}\nsecond={second:#?}"
        );
    }
}
