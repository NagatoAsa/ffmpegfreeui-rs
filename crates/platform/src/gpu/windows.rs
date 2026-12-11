//! Windows 原生 GPU 遥测：DXGI 枚举 + PDH 引擎/显存 + 可选 NVML。
//!
//! 数据来源：
//! - **DXGI**：适配器名称、`VendorId`、LUID、专用/共享显存；
//! - **PDH**：`\GPU Engine(*)\Utilization Percentage`（引擎占用）与
//!   `\GPU Adapter Memory(*)\Dedicated Usage` / `Shared Usage`（显存占用）；
//! - **NVML**：仅 NVIDIA 适配器，补温度/功耗/利用率/显存。加载失败或单指标失败只
//!   影响该指标，不影响 DXGI/PDH 主数据；全程不 spawn 子进程。
//!
//! 采样器在构造时只建一次 PDH 查询、只加载一次 NVML；[`GpuSampler::sample`] 每次
//! 只做一次 `PdhCollectQueryData` 再读计数器数组。**不要**每次采样重建查询：实测
//! 重建一次要 2-6 秒。
//!
//! 适配器身份统一用 LUID：DXGI 的 `LUID` 与 PDH 实例名里的
//! `luid_0x<HighPart>_0x<LowPart>` 都按「高 32 位在前、低 32 位在后」组合成 u64，
//! 保证两条来源能按 LUID 对齐。

use std::collections::BTreeMap;
use std::mem::size_of;

use windows::core::PCWSTR;
use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
};
use windows::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterArrayW,
    PdhOpenQueryW, PDH_CSTATUS_NEW_DATA, PDH_CSTATUS_VALID_DATA, PDH_FMT,
    PDH_FMT_COUNTERVALUE_ITEM_W, PDH_FMT_DOUBLE, PDH_FMT_LARGE, PDH_HCOUNTER, PDH_HQUERY,
    PDH_MORE_DATA,
};

use super::nvml::Nvml;
use super::{
    process_engine_utilization, EngineKind, EngineUsage, GpuAdapterId, GpuAdapterInfo, GpuReading,
    GpuVendor, Metric,
};

// ---------------------------------------------------------------------------
// 常量与 LUID
// ---------------------------------------------------------------------------

/// PDH 百分比格式化标志：不把百分比截断到 100。
///
/// `PDH_FMT_NOCAP100`（`0x0000_8000`）没有被 windows 0.62 导出，这里按 PDH 头文件定义。
const PDH_FMT_NOCAP100: u32 = 0x0000_8000;

/// 引擎聚合的固定输出顺序。
///
/// [`EngineKind`] 没有实现 `Ord`，这里用数组下标作为 `BTreeMap` 的键，保证
/// `GpuReading::engines` 的顺序稳定、可单测。
const ENGINE_ORDER: [EngineKind; 7] = [
    EngineKind::ThreeD,
    EngineKind::Copy,
    EngineKind::VideoDecode,
    EngineKind::VideoEncode,
    EngineKind::VideoEnhance,
    EngineKind::Compute,
    EngineKind::Other,
];

/// 引擎槽位数量（`ENGINE_ORDER` 的长度）。
const ENGINE_SLOT_COUNT: usize = ENGINE_ORDER.len();

/// 把 Win32 `LUID` 组合成 u64：高 32 位在前、低 32 位在后。
///
/// `LUID::HighPart` 在 ABI 上是 `i32`，但 LUID 逻辑上是两个无符号 32 位分量；
/// 这里按无符号转换，避免 `HighPart` 为负时符号扩展破坏与 PDH 十六进制实例名的对齐。
fn luid_to_u64(luid: LUID) -> u64 {
    (u64::from(luid.HighPart as u32) << 32) | u64::from(luid.LowPart)
}

/// 从 PDH 实例名里解析 LUID：`luid_0x<HighPart 8 位>_0x<LowPart 8 位>`。
///
/// 高 32 位在前、低 32 位在后，与 [`luid_to_u64`] 的口径一致。
fn parse_pdh_luid(instance: &str) -> Option<u64> {
    let mut rest = instance.split_once("luid_0x")?.1;
    let high = take_hex_u32(&mut rest, 8)?;
    rest = rest.strip_prefix("_0x")?;
    let low = take_hex_u32(&mut rest, 8)?;
    Some((u64::from(high) << 32) | u64::from(low))
}

/// 从 `rest` 头部取 `digits` 个十六进制字符并前移 `rest`；不足或非十六进制返回 `None`。
fn take_hex_u32(rest: &mut &str, digits: usize) -> Option<u32> {
    let current: &str = rest;
    let head = current.get(..digits)?;
    if !head.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let tail = current.get(digits..)?;
    let value = u32::from_str_radix(head, 16).ok()?;
    *rest = tail;
    Some(value)
}

// ---------------------------------------------------------------------------
// PDH 实例名解析与聚合（纯函数，可单测）
// ---------------------------------------------------------------------------

/// 一条 PDH 引擎实例样本（已按 pid 拆开，聚合时跨 pid 求和）。
#[derive(Debug, Clone, Copy, PartialEq)]
struct EngineSample {
    /// 适配器 LUID（u64 组合）。
    luid: u64,
    /// 引擎类型。
    kind: EngineKind,
    /// 该进程该引擎实例的占用百分比。
    percent: f64,
}

/// 引擎槽位：`ENGINE_ORDER` 里的下标；未知类型落到 `Other` 槽位。
fn engine_slot(kind: EngineKind) -> usize {
    ENGINE_ORDER
        .iter()
        .position(|slot| *slot == kind)
        .unwrap_or(ENGINE_SLOT_COUNT - 1)
}

/// 解析 `\GPU Engine(*)` 的实例名，返回 `(pid, luid, 引擎类型)`。
///
/// 实例名形如：
/// `pid_1234_luid_0x00000000_0x0000C4E7_phys_0_eng_0_engtype_3D`。
/// `_Total` 等不含 `luid_0x` 的实例返回 `None`。
fn parse_engine_instance(instance: &str) -> Option<(u32, u64, EngineKind)> {
    let pid = instance
        .strip_prefix("pid_")?
        .split_once('_')?
        .0
        .parse::<u32>()
        .ok()?;
    let luid = parse_pdh_luid(instance)?;
    let engtype = instance.rsplit_once("_engtype_")?.1;
    Some((pid, luid, EngineKind::from_engtype(engtype)))
}

/// 解析 `\GPU Adapter Memory(*)` 的实例名，返回 LUID。
///
/// 实例名形如：`luid_0x00000000_0x0000C4E7_phys_0`。
fn parse_adapter_memory_instance(instance: &str) -> Option<u64> {
    parse_pdh_luid(instance)
}

/// 按 `(luid, engtype)` 聚合各 pid 实例：跨进程求和后 clamp 到 `0..=100`。
///
/// 整卡利用率另由 [`overall_utilization`] 取各引擎聚合值的最大值。
fn aggregate_engine_usage(samples: &[EngineSample]) -> BTreeMap<u64, Vec<EngineUsage>> {
    let mut sums: BTreeMap<u64, [Option<f64>; ENGINE_SLOT_COUNT]> = BTreeMap::new();
    for sample in samples {
        let slot = engine_slot(sample.kind);
        let slots = sums.entry(sample.luid).or_insert([None; ENGINE_SLOT_COUNT]);
        let total = slots[slot].get_or_insert(0.0);
        *total += sample.percent.max(0.0);
    }
    sums.into_iter()
        .map(|(luid, slots)| {
            let engines = ENGINE_ORDER
                .iter()
                .zip(slots.iter())
                .filter_map(|(kind, total)| {
                    let percent = (*total)?;
                    Some(EngineUsage {
                        kind: *kind,
                        utilization_percent: percent.clamp(0.0, 100.0),
                    })
                })
                .collect();
            (luid, engines)
        })
        .collect()
}

/// 整卡利用率 = 各引擎聚合值的最大值；没有任何引擎数据时返回 `None`。
fn overall_utilization(engines: &[EngineUsage]) -> Option<f64> {
    engines
        .iter()
        .map(|engine| engine.utilization_percent)
        .reduce(f64::max)
}

/// 按 LUID 汇总 `Adapter Memory` 的实例值（同一适配器多个 `phys_` 实例时求和）。
fn aggregate_memory_usage(samples: &[(u64, u64)]) -> BTreeMap<u64, u64> {
    let mut totals: BTreeMap<u64, u64> = BTreeMap::new();
    for (luid, bytes) in samples {
        let total = totals.entry(*luid).or_insert(0);
        *total = (*total).saturating_add(*bytes);
    }
    totals
}

// ---------------------------------------------------------------------------
// PDH 查询（构造一次，长期复用）
// ---------------------------------------------------------------------------

/// 计数器格式化方式（决定读取联合体的哪个字段）。
#[derive(Debug, Clone, Copy)]
enum CounterFormat {
    /// 百分比：`PDH_FMT_DOUBLE | PDH_FMT_NOCAP100`。
    Percent,
    /// 字节数：`PDH_FMT_LARGE`（`largeValue`）。
    Bytes,
}

impl CounterFormat {
    /// 对应的 PDH 格式化标志。
    fn pdh_format(self) -> PDH_FMT {
        match self {
            Self::Percent => PDH_FMT(PDH_FMT_DOUBLE.0 | PDH_FMT_NOCAP100),
            Self::Bytes => PDH_FMT_LARGE,
        }
    }
}

/// PDH 格式化后的单个实例值。
#[derive(Debug, Clone, Copy)]
enum CounterValue {
    /// 百分比。
    Percent(f64),
    /// 字节数。
    Bytes(u64),
}

/// 单次采样里某组 PDH 指标的可用性。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum PdhState {
    /// 拿到了本秒数据。
    Ready,
    /// 首次采集只建立基线，还没有百分比。
    Baseline,
    /// 系统没有该计数器（`PdhAddEnglishCounterW` 失败）。
    #[default]
    Missing,
    /// 本次采集/读取失败（PDH 错误码）。
    Failed(u32),
}

/// PDH 一次采样得到的原始聚合数据。
#[derive(Debug, Default)]
struct PdhSnapshot {
    /// 引擎占用（按 LUID，每项已按引擎类型聚合）。
    engines: BTreeMap<u64, Vec<EngineUsage>>,
    /// 专用显存占用（按 LUID）。
    dedicated_used: BTreeMap<u64, u64>,
    /// 共享显存占用（按 LUID）。
    ///
    /// M1 的 [`GpuReading`] 还没有共享显存字段，这里保留采样结果供后续 UI 扩展，
    /// 因此当前没有读取方。
    #[allow(dead_code)]
    shared_used: BTreeMap<u64, u64>,
    /// 引擎指标本次的可用性。
    engine_state: PdhState,
    /// 显存指标本次的可用性。
    memory_state: PdhState,
}

/// 常驻 PDH 查询：引擎占用 + 适配器显存计数器。
///
/// 计数器句柄只在构造时 `PdhAddEnglishCounterW` 一次，[`Self::sample`] 只
/// `PdhCollectQueryData` + `PdhGetFormattedCounterArrayW` 读数组。
#[derive(Debug)]
struct PdhQuery {
    /// 查询句柄（[`Drop`] 里关闭）。
    query: PDH_HQUERY,
    /// `\GPU Engine(*)\Utilization Percentage`。
    engine_utilization: PDH_HCOUNTER,
    /// `\GPU Adapter Memory(*)\Dedicated Usage`（系统可能没有该计数器）。
    adapter_dedicated: Option<PDH_HCOUNTER>,
    /// `\GPU Adapter Memory(*)\Shared Usage`（系统可能没有该计数器）。
    adapter_shared: Option<PDH_HCOUNTER>,
    /// 是否已经有过一次成功采集（速率计数器的基线）。
    has_baseline: bool,
}

// SAFETY: PDH 查询/计数器句柄是进程级资源、无线程亲和性；[`GpuSampler`] 只通过
// `&mut self` 使用这些句柄（实际由 `Monitor` 放在 `Mutex` 后串行访问），跨线程移动
// 是安全的。这里不实现 `Sync`：同一句柄的并发使用不在安全契约内。
unsafe impl Send for PdhQuery {}

impl PdhQuery {
    /// 建立查询并添加计数器；`\GPU Engine` 计数器不可用时返回 `None`。
    ///
    /// `\GPU Adapter Memory` 的计数器是可选增强：缺失时查询仍然可用，只是显存指标
    /// 标为 `Unsupported`。
    fn new() -> Option<Self> {
        let mut query = PDH_HQUERY::default();
        // SAFETY: PdhOpenQueryW 成功时写入有效句柄，句柄所有权归本结构，Drop 里关闭。
        let open_status = unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) };
        if open_status != 0 {
            return None;
        }

        let mut engine_utilization = PDH_HCOUNTER::default();
        // SAFETY: query 由上一行成功创建；计数器路径是静态 NUL 结尾宽字符串；
        // engine_utilization 是只写输出参数。
        let engine_status = unsafe {
            PdhAddEnglishCounterW(
                query,
                windows::core::w!(r"\GPU Engine(*)\Utilization Percentage"),
                0,
                &mut engine_utilization,
            )
        };
        if engine_status != 0 {
            // SAFETY: query 由 PdhOpenQueryW 成功创建，这里只关闭这一次。
            let _ = unsafe { PdhCloseQuery(query) };
            return None;
        }

        let adapter_dedicated = add_optional_counter(
            query,
            windows::core::w!(r"\GPU Adapter Memory(*)\Dedicated Usage"),
        );
        let adapter_shared = add_optional_counter(
            query,
            windows::core::w!(r"\GPU Adapter Memory(*)\Shared Usage"),
        );

        Some(Self {
            query,
            engine_utilization,
            adapter_dedicated,
            adapter_shared,
            has_baseline: false,
        })
    }

    /// 采集一次并读回数据。
    ///
    /// 第一次成功采集只建立速率计数器的基线（`PDH` 的百分比需要两次采集），
    /// 本次不返回引擎百分比；显存是瞬时计数器，首次采集即可读。
    fn sample(&mut self) -> PdhSnapshot {
        let mut snapshot = PdhSnapshot {
            engine_state: PdhState::Baseline,
            ..PdhSnapshot::default()
        };

        // SAFETY: query 由本结构持有且只在 Drop 中关闭。
        let collect_status = unsafe { PdhCollectQueryData(self.query) };
        if collect_status != 0 {
            snapshot.engine_state = PdhState::Failed(collect_status);
            snapshot.memory_state = PdhState::Failed(collect_status);
            return snapshot;
        }

        if self.has_baseline {
            snapshot.engine_state = match collect_engine_usage(self.engine_utilization) {
                Ok(engines) => {
                    snapshot.engines = engines;
                    PdhState::Ready
                }
                Err(status) => PdhState::Failed(status),
            };
        } else {
            // 第一次成功采集只是基线：百分比要等下一次采集。
            self.has_baseline = true;
        }

        snapshot.memory_state = match self.adapter_dedicated {
            None => PdhState::Missing,
            Some(counter) => match collect_memory_usage(counter) {
                Ok(dedicated) => {
                    snapshot.dedicated_used = dedicated;
                    if let Some(shared_counter) = self.adapter_shared {
                        // 共享显存当前只采样、不映射到 `GpuReading`（M1 无该字段）。
                        if let Ok(shared) = collect_memory_usage(shared_counter) {
                            snapshot.shared_used = shared;
                        }
                    }
                    PdhState::Ready
                }
                Err(status) => PdhState::Failed(status),
            },
        };

        snapshot
    }
}

impl Drop for PdhQuery {
    fn drop(&mut self) {
        // SAFETY: query 由 PdhQuery::new 中的 PdhOpenQueryW 成功创建，且只在这里关闭一次；
        // 关闭查询会一并释放其计数器。
        let _ = unsafe { PdhCloseQuery(self.query) };
    }
}

/// 按进程采样 `\GPU Engine(*)\Utilization Percentage` 的常驻 PDH 查询（基准测试 C05）。
///
/// 与 [`GpuSampler`] 用同一个计数器路径，但**保持独立查询**：整卡采样与逐进程采样
/// 的采集节奏互不影响（PDH 百分比依赖两次采集的间隔，混用会互相拉低口径）。
/// 实例名按前缀 `pid_<pid>_` 过滤本进程，同一进程多个引擎取最大值（对齐上游
/// max-engine 口径，不是相加）。
#[derive(Debug)]
pub struct ProcessGpuSampler {
    /// 目标进程号。
    pid: u32,
    /// 查询句柄（[`Drop`] 里关闭）。
    query: PDH_HQUERY,
    /// `\GPU Engine(*)\Utilization Percentage`。
    engine_utilization: PDH_HCOUNTER,
    /// 是否已经有过一次成功采集（速率计数器的基线）。
    has_baseline: bool,
}

// SAFETY: 与 [`PdhQuery`] 相同：PDH 句柄是进程级资源、无线程亲和性；
// [`ProcessGpuSampler`] 只通过 `&mut self` 使用，由调用方串行访问。
unsafe impl Send for ProcessGpuSampler {}

impl ProcessGpuSampler {
    /// 建立按进程查询；系统缺少 GPU 引擎计数器时返回 `None`（展示 N/A）。
    ///
    /// 查询/计数器只在这里建立一次，之后每次采样只做一次 `PdhCollectQueryData`
    /// 与一次实例数组读取，避免每次重建查询的秒级开销。
    #[must_use]
    pub fn new(pid: u32) -> Option<Self> {
        let mut query = PDH_HQUERY::default();
        // SAFETY: PdhOpenQueryW 成功时写入有效句柄，句柄所有权归本结构，Drop 里关闭。
        let open_status = unsafe { PdhOpenQueryW(PCWSTR::null(), 0, &mut query) };
        if open_status != 0 {
            return None;
        }

        let mut engine_utilization = PDH_HCOUNTER::default();
        // SAFETY: query 由上一行成功创建；计数器路径是静态 NUL 结尾宽字符串；
        // engine_utilization 是只写输出参数。
        let counter_status = unsafe {
            PdhAddEnglishCounterW(
                query,
                windows::core::w!(r"\GPU Engine(*)\Utilization Percentage"),
                0,
                &mut engine_utilization,
            )
        };
        if counter_status != 0 {
            // SAFETY: query 由 PdhOpenQueryW 成功创建，这里只关闭这一次。
            let _ = unsafe { PdhCloseQuery(query) };
            return None;
        }

        Some(Self {
            pid,
            query,
            engine_utilization,
            has_baseline: false,
        })
    }

    /// 采集一次并返回本进程 GPU 占用（`0.0..=100.0`，多引擎取最大值）。
    ///
    /// - 首次成功采集只建立速率基线，返回 `None`（上游同样不产生首拍样本）；
    /// - 采集/读取失败或没有任何有效实例返回 `None`（展示 N/A，不记 0）；
    /// - 有有效实例但没有本进程实例时返回 `Some(0.0)`（进程确实没在用 GPU）。
    pub fn sample(&mut self) -> Option<f32> {
        // SAFETY: query 由本结构持有且只在 Drop 中关闭。
        let collect_status = unsafe { PdhCollectQueryData(self.query) };
        if collect_status != 0 {
            return None;
        }
        if !self.has_baseline {
            self.has_baseline = true;
            return None;
        }

        let items = read_counter_array(self.engine_utilization, CounterFormat::Percent).ok()?;
        if items.is_empty() {
            return None;
        }
        let mut samples = Vec::with_capacity(items.len());
        for (name, value) in &items {
            let CounterValue::Percent(percent) = *value else {
                continue;
            };
            let Some((pid, _luid, _kind)) = parse_engine_instance(name) else {
                continue;
            };
            samples.push((pid, percent));
        }
        // 有有效实例时：命中本进程取最大值；没有命中 → 0.0（进程没在用 GPU）。
        Some(process_engine_utilization(&samples, self.pid))
    }
}

impl Drop for ProcessGpuSampler {
    fn drop(&mut self) {
        // SAFETY: query 由 ProcessGpuSampler::new 成功创建，且只在这里关闭一次；
        // 关闭查询会一并释放其计数器。
        let _ = unsafe { PdhCloseQuery(self.query) };
    }
}

/// 添加可选计数器；系统缺少该计数器时返回 `None`，不影响同一查询里的其它计数器。
fn add_optional_counter(query: PDH_HQUERY, path: PCWSTR) -> Option<PDH_HCOUNTER> {
    let mut counter = PDH_HCOUNTER::default();
    // SAFETY: query 是调用方成功创建的查询；path 是静态 NUL 结尾宽字符串；counter 是
    // 只写输出参数。
    let status = unsafe { PdhAddEnglishCounterW(query, path, 0, &mut counter) };
    (status == 0).then_some(counter)
}

/// 读取引擎计数器并聚合（结果按 LUID 分组，组内按 [`ENGINE_ORDER`] 排序）。
fn collect_engine_usage(counter: PDH_HCOUNTER) -> Result<BTreeMap<u64, Vec<EngineUsage>>, u32> {
    let items = read_counter_array(counter, CounterFormat::Percent)?;
    let mut samples = Vec::with_capacity(items.len());
    for (name, value) in &items {
        let CounterValue::Percent(percent) = *value else {
            continue;
        };
        let Some((_pid, luid, kind)) = parse_engine_instance(name) else {
            continue;
        };
        samples.push(EngineSample {
            luid,
            kind,
            percent,
        });
    }
    Ok(aggregate_engine_usage(&samples))
}

/// 读取显存计数器并按 LUID 汇总（多 `phys_` 实例求和）。
fn collect_memory_usage(counter: PDH_HCOUNTER) -> Result<BTreeMap<u64, u64>, u32> {
    let items = read_counter_array(counter, CounterFormat::Bytes)?;
    let mut samples = Vec::with_capacity(items.len());
    for (name, value) in &items {
        let CounterValue::Bytes(bytes) = *value else {
            continue;
        };
        let Some(luid) = parse_adapter_memory_instance(name) else {
            continue;
        };
        samples.push((luid, bytes));
    }
    Ok(aggregate_memory_usage(&samples))
}

/// 读取一次计数器实例数组，只保留 `PDH_CSTATUS_VALID_DATA` / `PDH_CSTATUS_NEW_DATA` 的实例。
///
/// 先传空 buffer 查所需大小（`PDH_MORE_DATA`），再分配 `PDH_FMT_COUNTERVALUE_ITEM_W`
/// 数组读取；实例数量在两次调用之间变多时重试（最多 3 次）。
fn read_counter_array(
    counter: PDH_HCOUNTER,
    format: CounterFormat,
) -> Result<Vec<(String, CounterValue)>, u32> {
    let mut size = 0u32;
    let mut count = 0u32;
    // SAFETY: counter 来自 PdhAddEnglishCounterW；空 buffer 只写 size/count，不读写数据。
    let status = unsafe {
        PdhGetFormattedCounterArrayW(counter, format.pdh_format(), &mut size, &mut count, None)
    };
    if status != PDH_MORE_DATA && status != 0 {
        return Err(status);
    }
    if size == 0 || count == 0 {
        return Ok(Vec::new());
    }

    let item_size = size_of::<PDH_FMT_COUNTERVALUE_ITEM_W>();
    for _attempt in 0..3 {
        // 多留几个元素：两次调用之间实例变多时 PDH 会再返回 PDH_MORE_DATA。
        let capacity = (size as usize / item_size) + 8;
        let mut buffer =
            vec![PDH_FMT_COUNTERVALUE_ITEM_W::default(); capacity.max(count as usize + 8)];
        let mut read_size = size;
        let mut read_count = count;
        // SAFETY: buffer 可写且容量不小于 PDH 要求的大小；read_size/read_count 是
        // 只写输出参数；counter 有效。
        let status = unsafe {
            PdhGetFormattedCounterArrayW(
                counter,
                format.pdh_format(),
                &mut read_size,
                &mut read_count,
                Some(buffer.as_mut_ptr()),
            )
        };
        if status == PDH_MORE_DATA {
            size = read_size;
            count = read_count;
            continue;
        }
        if status != 0 {
            return Err(status);
        }
        buffer.truncate(usize::try_from(read_count).unwrap_or(0));
        return Ok(convert_items(&buffer, format));
    }
    Err(PDH_MORE_DATA)
}

/// 把 PDH 实例数组转换为 `(实例名, 值)`，跳过状态非 VALID/NEW 的实例。
fn convert_items(
    items: &[PDH_FMT_COUNTERVALUE_ITEM_W],
    format: CounterFormat,
) -> Vec<(String, CounterValue)> {
    let mut values = Vec::with_capacity(items.len());
    for item in items {
        if item.FmtValue.CStatus != PDH_CSTATUS_VALID_DATA
            && item.FmtValue.CStatus != PDH_CSTATUS_NEW_DATA
        {
            continue;
        }
        if item.szName.is_null() {
            continue;
        }
        // SAFETY: szName 由 PDH 指向本次 buffer 内的 NUL 结尾宽字符串（buffer 在调用
        // 期间存活）；异常代理对由 from_utf16_lossy 兜底。
        let name = unsafe { String::from_utf16_lossy(item.szName.as_wide()) };
        // SAFETY: 联合体字段由格式化方式决定：Percent 用 PDH_FMT_DOUBLE 写入
        // doubleValue，Bytes 用 PDH_FMT_LARGE 写入 largeValue。
        let value = unsafe {
            match format {
                CounterFormat::Percent => {
                    CounterValue::Percent(item.FmtValue.Anonymous.doubleValue)
                }
                CounterFormat::Bytes => CounterValue::Bytes(
                    u64::try_from(item.FmtValue.Anonymous.largeValue).unwrap_or(0),
                ),
            }
        };
        values.push((name, value));
    }
    values
}

/// 把 PDH 状态与可选值映射为指标：没有值就保留原因，绝不用 0 冒充缺失。
fn metric_from_pdh<T>(state: PdhState, value: Option<T>) -> Metric<T> {
    match state {
        PdhState::Ready => match value {
            Some(value) => Metric::Known(value),
            None => Metric::Unsupported("PDH 未报告该适配器的数据"),
        },
        PdhState::Baseline => Metric::Unsupported("PDH 首次采集仅建立基线"),
        PdhState::Missing => Metric::Unsupported("系统缺少对应的 PDH GPU 计数器"),
        PdhState::Failed(status) => Metric::Error(format!("PDH 采样失败（0x{status:08X}）")),
    }
}

// ---------------------------------------------------------------------------
// DXGI 枚举
// ---------------------------------------------------------------------------

/// DXGI 硬件适配器（过滤软件适配器后的顺序即枚举序号）。
#[derive(Debug)]
struct HardwareAdapter {
    /// 静态信息。
    info: GpuAdapterInfo,
    /// LUID 的 u64 组合（与 `info.id` 一致，便于按 PDH 数据对齐）。
    luid: u64,
    /// 去重身份：`(VendorId, DeviceId, SubSysId, Revision, 名称, 专用显存)`。
    identity: (u32, u32, u32, u32, String, u64),
    /// 是否枚举到显示输出（虚拟显示器适配器通常没有）。
    has_output: bool,
    /// 对应的 NVML 设备索引（仅 NVIDIA 且 NVML 可用时）。
    nvml_index: Option<u32>,
}

/// 把 DXGI 的 UTF-16 定长名称转换为 `String`（按第一个 NUL 截断）。
fn wide_to_string(name: &[u16; 128]) -> String {
    let len = name
        .iter()
        .position(|unit| *unit == 0)
        .unwrap_or(name.len());
    String::from_utf16_lossy(&name[..len])
}

/// 枚举 DXGI 硬件适配器（保持 DXGI 顺序，过滤 `DXGI_ADAPTER_FLAG_SOFTWARE`）。
fn enumerate_hardware_adapters() -> Vec<HardwareAdapter> {
    let mut adapters = Vec::new();
    // SAFETY: 标准 DXGI 调用；返回的工厂对象由 COM 引用计数管理，Rust 侧持有即增加引用。
    let factory = match unsafe { CreateDXGIFactory1::<IDXGIFactory1>() } {
        Ok(factory) => factory,
        Err(error) => {
            eprintln!("DXGI 工厂创建失败：{error}");
            return adapters;
        }
    };

    let mut dxgi_index = 0u32;
    loop {
        // SAFETY: factory 有效；索引越界时 EnumAdapters1 返回 DXGI_ERROR_NOT_FOUND。
        let adapter = match unsafe { factory.EnumAdapters1(dxgi_index) } {
            Ok(adapter) => adapter,
            // DXGI_ERROR_NOT_FOUND 表示枚举结束；其它错误同样停止，避免死循环。
            Err(_) => break,
        };
        dxgi_index += 1;
        // SAFETY: adapter 是刚枚举出的有效 IDXGIAdapter1。
        let desc = match unsafe { adapter.GetDesc1() } {
            Ok(desc) => desc,
            // 单个适配器描述读不到时跳过，但不影响后续适配器。
            Err(_) => continue,
        };
        if desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0 {
            // WARP / Microsoft Basic Render 等软件适配器不是硬件 GPU。
            continue;
        }
        let index = adapters.len();
        let luid = luid_to_u64(desc.AdapterLuid);
        let mut name = wide_to_string(&desc.Description);
        if name.is_empty() {
            name = format!("GPU {index}");
        }
        let has_output = unsafe { adapter.EnumOutputs(0) }.is_ok();
        adapters.push(HardwareAdapter {
            info: GpuAdapterInfo {
                index,
                id: GpuAdapterId::Luid(luid),
                name: name.clone(),
                vendor: GpuVendor::from_pci_vendor_id(desc.VendorId),
                dedicated_vram_bytes: desc.DedicatedVideoMemory as u64,
                shared_vram_bytes: desc.SharedSystemMemory as u64,
            },
            luid,
            identity: (
                desc.VendorId,
                desc.DeviceId,
                desc.SubSysId,
                desc.Revision,
                name,
                desc.DedicatedVideoMemory as u64,
            ),
            has_output,
            nvml_index: None,
        });
    }
    dedupe_hardware_adapters(adapters)
}

/// 合并重复的适配器描述。
///
/// 虚拟机/投屏/模拟器安装的虚拟显示器驱动（GameViewer、MuMu、USB Mobile Monitor 等）
/// 会镜像物理 GPU 的 DXGI 描述（名称、VendorId、显存都相同），但通常没有显示输出。
/// 同一 `(VendorId, DeviceId, SubSysId, Revision, 名称, 专用显存)` 分组内：
/// - 有带输出的适配器时，只保留带输出的（物理 GPU 可能有多个输出，全部保留）；
/// - 全都没有输出时无法区分，保留全部（例如多块无头同型卡）。
fn dedupe_hardware_adapters(adapters: Vec<HardwareAdapter>) -> Vec<HardwareAdapter> {
    let mut result: Vec<HardwareAdapter> = Vec::new();
    for adapter in adapters {
        let exists = result
            .iter()
            .any(|existing| existing.identity == adapter.identity);
        if !exists {
            result.push(adapter);
            continue;
        }
        let any_output = result
            .iter()
            .filter(|existing| existing.identity == adapter.identity)
            .any(|existing| existing.has_output);
        if adapter.has_output {
            // 物理卡优先：丢掉此前同组的无输出虚拟适配器。
            result.retain(|existing| existing.identity != adapter.identity || existing.has_output);
            result.push(adapter);
        } else if !any_output {
            // 无法区分，保留（多块无头同型卡）。
            result.push(adapter);
        }
        // 同组已有带输出的物理卡：丢弃这个无输出的虚拟适配器。
    }
    for (index, adapter) in result.iter_mut().enumerate() {
        adapter.info.index = index;
    }
    result
}

/// 枚举硬件适配器（过滤 WARP/软件适配器）。
#[must_use]
pub fn enumerate_adapters() -> Vec<GpuAdapterInfo> {
    enumerate_hardware_adapters()
        .into_iter()
        .map(|adapter| adapter.info)
        .collect()
}

// ---------------------------------------------------------------------------
// NVML
// ---------------------------------------------------------------------------

/// 一块 NVIDIA 适配器的 NVML 指标；拿不到的指标保持 `None`。
#[derive(Debug)]
struct NvmlMetrics {
    /// GPU 利用率（%）。
    utilization_percent: Option<f64>,
    /// 已用显存（字节）。
    memory_used: Option<u64>,
    /// 显存总量（字节）。
    memory_total: Option<u64>,
    /// 温度（摄氏度）。
    temperature_c: Option<f64>,
    /// 功耗（瓦）。
    power_watts: Option<f64>,
}

/// 从 NVML 读一块 NVIDIA 适配器；任何单指标失败只让该字段为 `None`。
fn read_nvml(nvml: &Nvml, device_index: u32) -> NvmlMetrics {
    let (memory_used, memory_total) = match nvml.memory_used_total(device_index) {
        Some((used, total)) => (Some(used), Some(total)),
        None => (None, None),
    };
    NvmlMetrics {
        utilization_percent: nvml.utilization_percent(device_index),
        memory_used,
        memory_total,
        temperature_c: nvml.temperature_c(device_index),
        power_watts: nvml.power_watts(device_index),
    }
}

/// 按「NVIDIA 适配器出现顺序」映射 NVML 设备索引。
///
/// **M1 近似**：多 N 卡时 DXGI 与 NVML 的枚举顺序一般一致（都按 PCI 拓扑），所以
/// 这里按出现顺序对齐；后续应改用 `Nvml::pci_bus_id` 与 DXGI 的 PCI BDF 精确对齐
/// （需要给 `GpuAdapterInfo` 增加 BDF 字段），避免特殊平台顺序不一致。超出
/// `device_count` 的适配器不映射（相关指标标 `Unsupported`）。
fn assign_nvml_indices(adapters: &mut [HardwareAdapter], device_count: u32) {
    let mut nvidia_seen = 0u32;
    for adapter in adapters.iter_mut() {
        if adapter.info.vendor != GpuVendor::Nvidia {
            continue;
        }
        adapter.nvml_index = (nvidia_seen < device_count).then_some(nvidia_seen);
        nvidia_seen += 1;
    }
}

// ---------------------------------------------------------------------------
// 采样器
// ---------------------------------------------------------------------------

/// 一次采样里把 PDH/ NVML 数据拼成厂商中立的 [`GpuReading`]。
fn build_reading(
    adapter: &HardwareAdapter,
    pdh: Option<&PdhSnapshot>,
    nvml: Option<&Nvml>,
) -> GpuReading {
    let luid = adapter.luid;

    let (engines, mut utilization, mut vram_used) = match pdh {
        Some(snapshot) => {
            let engines = snapshot.engines.get(&luid).cloned().unwrap_or_default();
            let utilization = metric_from_pdh(
                snapshot.engine_state,
                snapshot
                    .engines
                    .get(&luid)
                    .and_then(|engines| overall_utilization(engines)),
            );
            let vram_used = metric_from_pdh(
                snapshot.memory_state,
                snapshot.dedicated_used.get(&luid).copied(),
            );
            (engines, utilization, vram_used)
        }
        None => (
            Vec::new(),
            Metric::Unsupported("PDH 查询不可用"),
            Metric::Unsupported("PDH 查询不可用"),
        ),
    };

    // vram_total 优先用 DXGI 的 DedicatedVideoMemory；为 0 时保留原因而不是报 0。
    let mut vram_total = if adapter.info.dedicated_vram_bytes > 0 {
        Metric::Known(adapter.info.dedicated_vram_bytes)
    } else {
        Metric::Unsupported("DXGI 未报告专用显存总量")
    };

    let mut temperature_c = Metric::Unsupported("温度仅 NVIDIA NVML 提供");
    let mut power_watts = Metric::Unsupported("功耗仅 NVIDIA NVML 提供");

    if let (Some(nvml), Some(device_index)) = (nvml, adapter.nvml_index) {
        let metrics = read_nvml(nvml, device_index);
        if let Some(value) = metrics.temperature_c {
            temperature_c = Metric::Known(value);
        }
        if let Some(value) = metrics.power_watts {
            power_watts = Metric::Known(value);
        }
        // PDH 是利用率主口径；NVML 只在 PDH 拿不到时补位。
        if !utilization.is_known() {
            if let Some(value) = metrics.utilization_percent {
                utilization = Metric::Known(value);
            }
        }
        // NVIDIA 下 NVML 的 used/total 比 PDH 的 Dedicated Usage 更准，成功时优先。
        if let (Some(used), Some(total)) = (metrics.memory_used, metrics.memory_total) {
            vram_used = Metric::Known(used);
            vram_total = Metric::Known(total);
        }
    }

    let source = if adapter.nvml_index.is_some() {
        "DXGI+PDH+NVML"
    } else {
        "DXGI+PDH"
    };

    GpuReading {
        adapter_id: adapter.info.id,
        name: adapter.info.name.clone(),
        vendor: adapter.info.vendor,
        utilization,
        engines,
        vram_used,
        vram_total,
        // PDH 只采集 Dedicated Usage；Windows 侧暂不区分共享显存占用（Linux 才填）。
        shared_vram_used: Metric::Unsupported("PDH 未接入共享显存占用"),
        temperature_c,
        power_watts,
        source,
    }
}

/// Windows 原生 GPU 采样器。
///
/// 构造时枚举一次 DXGI 适配器并建立常驻 PDH 查询；之后每次 [`Self::sample`] 只做
/// 一次 PDH 采集。只要 DXGI 枚举到硬件适配器就返回 `Some`——PDH/NVML 失败只会让
/// 对应指标为 `Unsupported`/`Error`，不会让采样器整体不可用。
#[derive(Debug)]
pub struct GpuSampler {
    /// DXGI 适配器（顺序即 `enumerate_adapters` 的 `index`）。
    adapters: Vec<HardwareAdapter>,
    /// PDH 查询（系统缺少 GPU 计数器时为 `None`）。
    pdh: Option<PdhQuery>,
    /// NVML（没有 NVIDIA 适配器或加载失败时为 `None`）。
    nvml: Option<Nvml>,
}

impl GpuSampler {
    /// 创建采样器；没有硬件适配器时返回 `None`。
    #[must_use]
    pub fn new() -> Option<Self> {
        let mut adapters = enumerate_hardware_adapters();
        if adapters.is_empty() {
            return None;
        }
        // NVML 只在存在 NVIDIA 适配器时尝试加载（加载本身可能失败）。
        let nvml = if adapters
            .iter()
            .any(|adapter| adapter.info.vendor == GpuVendor::Nvidia)
        {
            Nvml::load()
        } else {
            None
        };
        // NVML 设备索引 → NVIDIA 适配器出现顺序（M1 近似，见 `assign_nvml_indices`）。
        if let Some(nvml) = &nvml {
            assign_nvml_indices(&mut adapters, nvml.device_count());
        }
        let pdh = PdhQuery::new();
        Some(Self {
            adapters,
            pdh,
            nvml,
        })
    }

    /// 采样所有适配器（顺序与 [`enumerate_adapters`] 一致）。
    #[must_use]
    pub fn sample(&mut self) -> Vec<GpuReading> {
        let snapshot = self.pdh.as_mut().map(PdhQuery::sample);
        let nvml = self.nvml.as_ref();
        self.adapters
            .iter()
            .map(|adapter| build_reading(adapter, snapshot.as_ref(), nvml))
            .collect()
    }
}

// ---------------------------------------------------------------------------
// 测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    /// 任务给出的真实 PDH 引擎实例名。
    const ENGINE_INSTANCE: &str = "pid_1234_luid_0x00000000_0x0000C4E7_phys_0_eng_0_engtype_3D";

    #[test]
    fn parse_engine_instance_reads_pid_luid_and_engtype() {
        let parsed = parse_engine_instance(ENGINE_INSTANCE);
        assert_eq!(parsed, Some((1234, 0x0000_C4E7, EngineKind::ThreeD)));
    }

    #[test]
    fn parse_engine_instance_rejects_unknown_shapes() {
        // `_Total` 与非法 pid 都不应被当成具体进程的引擎实例。
        assert_eq!(parse_engine_instance("_Total"), None);
        assert_eq!(
            parse_engine_instance("pid_abc_luid_0x00000000_0x0000C4E7_phys_0_eng_0_engtype_3D"),
            None
        );
    }

    #[test]
    fn parse_adapter_memory_instance_reads_luid() {
        assert_eq!(
            parse_adapter_memory_instance("luid_0x00000000_0x0000C4E7_phys_0"),
            Some(0x0000_C4E7)
        );
        // 高 32 位在前：HighPart=1 时 u64 高半部分是 0x0000_0001。
        assert_eq!(
            parse_adapter_memory_instance("luid_0x00000001_0x0000C4E7_phys_0"),
            Some(0x0000_0001_0000_C4E7)
        );
        assert_eq!(parse_adapter_memory_instance("_Total"), None);
    }

    #[test]
    fn luid_to_u64_puts_high_part_first() {
        let high = LUID {
            LowPart: 0x0000_C4E7,
            HighPart: 1,
        };
        assert_eq!(luid_to_u64(high), 0x0000_0001_0000_C4E7);
        let no_high = LUID {
            LowPart: 0x0000_C4E7,
            HighPart: 0,
        };
        assert_eq!(luid_to_u64(no_high), 0x0000_C4E7);
    }

    #[test]
    fn aggregate_engine_usage_sums_pids_and_clamps() {
        let samples = [
            EngineSample {
                luid: 0xC4E7,
                kind: EngineKind::ThreeD,
                percent: 60.0,
            },
            EngineSample {
                luid: 0xC4E7,
                kind: EngineKind::ThreeD,
                percent: 70.0,
            },
            EngineSample {
                luid: 0xC4E7,
                kind: EngineKind::Copy,
                percent: 12.5,
            },
            EngineSample {
                luid: 0xBEEF,
                kind: EngineKind::Compute,
                percent: 33.0,
            },
        ];
        let aggregated = aggregate_engine_usage(&samples);

        let engines = aggregated.get(&0xC4E7).expect("应有该适配器的引擎数据");
        let three_d = engines
            .iter()
            .find(|engine| engine.kind == EngineKind::ThreeD)
            .expect("应有 3D 引擎");
        // 两个 pid 的 3D 实例求和后 clamp 到 100。
        assert_eq!(three_d.utilization_percent, 100.0);
        let copy = engines
            .iter()
            .find(|engine| engine.kind == EngineKind::Copy)
            .expect("应有 Copy 引擎");
        assert_eq!(copy.utilization_percent, 12.5);
        // 整卡 = 各引擎最大值。
        assert_eq!(overall_utilization(engines), Some(100.0));
        assert_eq!(overall_utilization(&aggregated[&0xBEEF]), Some(33.0));
    }

    #[test]
    fn overall_utilization_takes_engine_max() {
        let engines = [
            EngineUsage {
                kind: EngineKind::ThreeD,
                utilization_percent: 40.0,
            },
            EngineUsage {
                kind: EngineKind::Copy,
                utilization_percent: 70.0,
            },
        ];
        assert_eq!(overall_utilization(&engines), Some(70.0));
        assert_eq!(overall_utilization(&[]), None);
    }

    #[test]
    fn aggregate_memory_usage_sums_by_luid() {
        let totals = aggregate_memory_usage(&[(7, 100), (7, 50), (8, 10)]);
        assert_eq!(totals.get(&7).copied(), Some(150));
        assert_eq!(totals.get(&8).copied(), Some(10));
    }

    #[test]
    fn process_sampler_is_best_effort_and_never_panics() {
        // 无 GPU/计数器或缺权限时静默降级 N/A；有计数器时首拍仅建立基线。
        let Some(mut sampler) = ProcessGpuSampler::new(std::process::id()) else {
            eprintln!("PDH GPU Engine 计数器不可用，跳过采样断言");
            return;
        };
        assert_eq!(sampler.sample(), None, "首拍只建立基线，不应产生样本");
        if let Some(value) = sampler.sample() {
            assert!(
                (0.0..=100.0).contains(&value),
                "占用必须在 0..=100（max-engine 口径）：{value}"
            );
        }
    }

    fn fake_adapter(luid: u64, has_output: bool) -> HardwareAdapter {
        HardwareAdapter {
            info: GpuAdapterInfo {
                index: 99,
                id: GpuAdapterId::Luid(luid),
                name: "NVIDIA GeForce RTX 3070".to_owned(),
                vendor: GpuVendor::Nvidia,
                dedicated_vram_bytes: 8 * 1024 * 1024 * 1024,
                shared_vram_bytes: 0,
            },
            luid,
            identity: (
                0x10DE,
                0x2484,
                0x2000_7377,
                0xA1,
                "NVIDIA GeForce RTX 3070".to_owned(),
                8 * 1024 * 1024 * 1024,
            ),
            has_output,
            nvml_index: None,
        }
    }

    #[test]
    fn dedupe_drops_outputless_virtual_duplicates() {
        // 虚拟显示器驱动会镜像物理 GPU 描述但没有输出；保留带输出的物理卡。
        let result = dedupe_hardware_adapters(vec![
            fake_adapter(1, false),
            fake_adapter(2, true),
            fake_adapter(3, false),
        ]);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].luid, 2);
        assert_eq!(result[0].info.index, 0);
    }

    #[test]
    fn dedupe_keeps_identical_physical_and_headless_adapters() {
        // 两块都带输出的同型物理卡必须都保留。
        let result = dedupe_hardware_adapters(vec![fake_adapter(1, true), fake_adapter(2, true)]);
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].info.index, 0);
        assert_eq!(result[1].info.index, 1);

        // 都无输出时无法区分，不能误删（例如多块无头同型卡）。
        let headless =
            dedupe_hardware_adapters(vec![fake_adapter(3, false), fake_adapter(4, false)]);
        assert_eq!(headless.len(), 2);
    }

    #[test]
    fn enumerate_adapters_does_not_panic() {
        let adapters = enumerate_adapters();
        if adapters.is_empty() {
            eprintln!("DXGI 未枚举到硬件适配器（无 GPU / 虚拟机 / 会话隔离），跳过断言");
            return;
        }
        for (position, adapter) in adapters.iter().enumerate() {
            assert_eq!(adapter.index, position, "index 必须与枚举顺序一致");
            assert!(
                matches!(adapter.id, GpuAdapterId::Luid(_)),
                "Windows 适配器身份必须是 LUID"
            );
            assert!(!adapter.name.is_empty());
        }
    }

    #[test]
    fn sampler_returns_reading_for_every_adapter() {
        let adapters = enumerate_adapters();
        if adapters.is_empty() {
            eprintln!("DXGI 未枚举到硬件适配器，跳过采样器断言");
            return;
        }
        let sampler = GpuSampler::new();
        let Some(mut sampler) = sampler else {
            panic!("有硬件适配器时 GpuSampler::new() 必须返回 Some");
        };
        let readings = sampler.sample();
        assert_eq!(readings.len(), adapters.len(), "每个适配器必须有一条采样");
        for (expected, reading) in adapters.iter().zip(&readings) {
            assert_eq!(reading.adapter_id, expected.id);
            assert_eq!(reading.name, expected.name);
            assert_eq!(reading.vendor, expected.vendor);
            assert!(
                reading.source == "DXGI+PDH" || reading.source == "DXGI+PDH+NVML",
                "source 只能是这两种组合"
            );
        }
    }
}
