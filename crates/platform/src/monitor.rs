//! 系统监控：CPU / 内存 / 进程 / GPU / 磁盘，Linux `/proc`、`/sys` 数据源。
//!
//! 数据源与采样口径：
//! - CPU：`/proc/stat` 每核 `cpuN` 行差分（user+nice+system+irq+softirq+steal / total）；
//! - 内存：`/proc/meminfo`（MemTotal/MemAvailable/Committed_AS/CommitLimit 等）；
//! - 进程：`/proc/<pid>/stat`（utime/stime/starttime/rss/vsize）+ `/proc/<pid>/status`；
//! - GPU：原生 `gpu::GpuSampler`（Windows：DXGI+PDH+NVML；Linux：NVML `.so` +
//!   amdgpu sysfs + i915/xe fdinfo/rc6），不再 spawn `nvidia-smi`；无硬件/容器环境
//!   降级为 [`GpuSnapshot::Unavailable`]——任何情况下不 panic；
//! - 磁盘：`statvfs(3)`。
//!
//! 所有解析函数都可注入字符串做单测；真实 `/proc` 的 smoke test 见集成测试。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use crate::gpu::{self, GpuReading, GpuVendor};

#[cfg(windows)]
#[path = "monitor_windows.rs"]
mod windows_impl;

// ---------------------------------------------------------------------------
// CPU
// ---------------------------------------------------------------------------

/// 单核占用。
#[derive(Debug, Clone, PartialEq)]
pub struct CoreUsage {
    /// 逻辑核心序号（0 起）。
    pub index: usize,
    /// 占用百分比（0..=100）。
    pub usage_percent: f64,
}

/// 一次 CPU 采样（相对上次采样的增量）。
#[derive(Debug, Clone, PartialEq)]
pub struct CpuSnapshot {
    /// 每逻辑核心占用。
    pub per_core: Vec<CoreUsage>,
    /// 总体占用百分比（0..=100）。
    pub total: f64,
    /// 采样时刻（单调时钟）。
    pub timestamp: Instant,
}

/// 单个 CPU 的累计 tick 计数（/proc/stat 一行）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct CoreTimes {
    /// 非空闲 tick 总和 + 空闲 tick。
    pub total_ticks: u64,
    /// idle + iowait tick。
    pub idle_ticks: u64,
}

/// `/proc/stat` 的解析结果：总体行 + 每核行。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CpuTimes {
    /// `cpu` 汇总行。
    pub total: CoreTimes,
    /// `cpu0`、`cpu1`… 每核行。
    pub cores: Vec<CoreTimes>,
}

/// 解析 `/proc/stat` 的 `cpu` / `cpuN` 行（忽略 ints/ctxt 等其它行）。
///
/// 字段：user nice system idle iowait irq softirq steal [guest guest_nice]；
/// guest 已包含在 user 中，因此总 tick 只累加前 8 个字段。
pub fn parse_proc_stat(text: &str) -> CpuTimes {
    let mut result = CpuTimes::default();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(label) = parts.next() else {
            continue;
        };
        if !label.starts_with("cpu") {
            continue;
        }
        let values: Vec<u64> = parts
            .filter_map(|value| value.parse::<u64>().ok())
            .collect();
        if values.len() < 4 {
            continue;
        }
        let tick = |index: usize| values.get(index).copied().unwrap_or(0);
        let times = CoreTimes {
            total_ticks: tick(0)
                + tick(1)
                + tick(2)
                + tick(3)
                + tick(4)
                + tick(5)
                + tick(6)
                + tick(7),
            idle_ticks: tick(3) + tick(4),
        };
        if label == "cpu" {
            result.total = times;
        } else {
            result.cores.push(times);
        }
    }
    result
}

/// 根据两次 `/proc/stat` 采样计算 CPU 占用快照。
pub fn compute_cpu_usage(previous: &CpuTimes, current: &CpuTimes) -> CpuSnapshot {
    CpuSnapshot {
        per_core: current
            .cores
            .iter()
            .enumerate()
            .map(|(index, current_core)| CoreUsage {
                index,
                usage_percent: previous.cores.get(index).map_or(0.0, |previous_core| {
                    delta_usage(previous_core, current_core)
                }),
            })
            .collect(),
        total: delta_usage(&previous.total, &current.total),
        timestamp: Instant::now(),
    }
}

/// 单核两次采样的占用百分比。
fn delta_usage(previous: &CoreTimes, current: &CoreTimes) -> f64 {
    let total = current.total_ticks.saturating_sub(previous.total_ticks);
    if total == 0 {
        return 0.0;
    }
    let idle = current
        .idle_ticks
        .saturating_sub(previous.idle_ticks)
        .min(total);
    (((total - idle) as f64 / total as f64) * 100.0).clamp(0.0, 100.0)
}

// ---------------------------------------------------------------------------
// CPU 处理器组（3FUI `CpuMonitor.ProcessorGroupCount`）
// ---------------------------------------------------------------------------

/// 一个 CPU 处理器组（Windows 处理器组 / Linux 单调度域）。
///
/// 3FUI 用 `GetProcessorGroupName(i)` 取组内第一个逻辑核心的处理器名称
/// （Windows 注册表）；Linux 没有处理器组概念，按单组处理，名称取
/// `/proc/cpuinfo` 的 `model name`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpuGroup {
    /// 组名称（CPU 型号；无型号时为「处理器组 N」）。
    pub name: String,
    /// 组内第一个逻辑核心的全局序号（0 起）。
    pub start_core: usize,
    /// 组内逻辑核心数。
    pub core_count: usize,
}

/// 解析 `/proc/cpuinfo` 的处理器型号（第一条 `model name`）。
#[must_use]
pub fn parse_cpuinfo_model_name(text: &str) -> Option<String> {
    text.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        if key.trim().eq_ignore_ascii_case("model name") {
            let value = value.trim();
            (!value.is_empty()).then(|| value.to_owned())
        } else {
            None
        }
    })
}

/// 由型号与逻辑核心数构造处理器组（Linux 单组；纯函数，便于单测）。
#[must_use]
pub fn cpu_groups_from_parts(model_name: Option<&str>, core_count: usize) -> Vec<CpuGroup> {
    let core_count = core_count.max(1);
    let name = model_name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map_or_else(|| "处理器组 0".to_owned(), str::to_owned);
    vec![CpuGroup {
        name,
        start_core: 0,
        core_count,
    }]
}

/// 探测本机 CPU 处理器组。
///
/// Linux 内核不暴露 Windows 处理器组，因此返回单组（全部逻辑核心）；
/// 名称取 `/proc/cpuinfo` 的 `model name`，读取失败时降级为「处理器组 0」。
#[must_use]
pub fn detect_cpu_groups() -> Vec<CpuGroup> {
    #[cfg(windows)]
    let (core_count, model_name) = (
        windows_impl::logical_core_count(),
        windows_impl::cpu_model_name(),
    );
    #[cfg(not(windows))]
    let (core_count, model_name) = {
        let core_count = std::fs::read_to_string("/proc/stat")
            .ok()
            .map(|text| parse_proc_stat(&text).cores.len())
            .filter(|count| *count > 0)
            .or_else(|| std::thread::available_parallelism().ok().map(|n| n.get()))
            .unwrap_or(1);
        let model_name = std::fs::read_to_string("/proc/cpuinfo")
            .ok()
            .and_then(|text| parse_cpuinfo_model_name(&text));
        (core_count, model_name)
    };
    cpu_groups_from_parts(model_name.as_deref(), core_count)
}

// ---------------------------------------------------------------------------
// CPU 物理核心拓扑（SMT 兄弟线程分组）
// ---------------------------------------------------------------------------

/// Linux cpulist 允许的最大逻辑核心序号（防止异常输入展开超大范围）。
const CPU_LIST_MAX_INDEX: usize = 65_535;

/// 一个物理核心及其 SMT 兄弟逻辑核心。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PhysicalCore {
    /// 显示顺序（0 起；与 [`CpuTopology::physical_cores`] 下标一致）。
    pub order: usize,
    /// 属于同一物理核心的逻辑核心序号（升序去重）。
    pub logical_cores: Vec<usize>,
}

/// CPU 物理核心拓扑。
///
/// `detected == false` 表示平台未提供/读取失败，[`Self::physical_cores`] 降级为每个
/// 逻辑核心独立一组；UI 仍可按逻辑核操作。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CpuTopology {
    /// 物理核心分组（按 [`PhysicalCore::order`] 升序）。
    pub physical_cores: Vec<PhysicalCore>,
    /// 是否读取到真实硬件拓扑（`false` = 逻辑核心独立组降级）。
    pub detected: bool,
}

impl CpuTopology {
    /// 每个逻辑核心独立一组的降级拓扑（`detected = false`）。
    #[must_use]
    pub fn logical_fallback(logical_count: usize) -> Self {
        Self {
            physical_cores: (0..logical_count)
                .map(|core| PhysicalCore {
                    order: core,
                    logical_cores: vec![core],
                })
                .collect(),
            detected: false,
        }
    }

    /// 从兄弟线程分组构造规范化拓扑。
    ///
    /// - 每组内序号升序去重，只保留 `< logical_count` 的有效逻辑核心；
    /// - 重叠分组按最小核心序号先到先得，避免同一逻辑核心出现在两个物理核心；
    /// - 未覆盖的逻辑核心补为独立单核组；
    /// - 最终按最小逻辑核心序号排序并分配 `order`。
    ///
    /// `logical_count` 为 0 时按分组中的最大核心序号推断；没有分组时返回空降级拓扑。
    /// `detected` 仅在确实有分组被采用时为 `true`。
    #[must_use]
    pub fn from_sibling_groups(
        groups: &[Vec<usize>],
        logical_count: usize,
        detected: bool,
    ) -> Self {
        let inferred = groups
            .iter()
            .flatten()
            .max()
            .map_or(0, |max| max.saturating_add(1));
        let count = logical_count.max(inferred);
        if groups.is_empty() {
            return Self::logical_fallback(count);
        }
        let mut normalized: Vec<Vec<usize>> = groups
            .iter()
            .filter_map(|group| {
                let mut cores: Vec<usize> =
                    group.iter().copied().filter(|core| *core < count).collect();
                cores.sort_unstable();
                cores.dedup();
                (!cores.is_empty()).then_some(cores)
            })
            .collect();
        if normalized.is_empty() {
            return Self::logical_fallback(count);
        }
        normalized.sort_by(|left, right| left[0].cmp(&right[0]).then_with(|| left.cmp(right)));
        let mut assigned = vec![false; count];
        let mut physical_cores: Vec<Vec<usize>> = Vec::new();
        for group in normalized {
            let cores: Vec<usize> = group.into_iter().filter(|core| !assigned[*core]).collect();
            if cores.is_empty() {
                continue;
            }
            for core in &cores {
                assigned[*core] = true;
            }
            physical_cores.push(cores);
        }
        for (core, used) in assigned.iter().enumerate() {
            if !*used {
                physical_cores.push(vec![core]);
            }
        }
        physical_cores.sort_by(|left, right| left[0].cmp(&right[0]));
        let physical_cores = physical_cores
            .into_iter()
            .enumerate()
            .map(|(order, logical_cores)| PhysicalCore {
                order,
                logical_cores,
            })
            .collect();
        Self {
            physical_cores,
            detected,
        }
    }

    /// 逻辑核心所属的物理核心分组（未包含时 `None`）。
    #[must_use]
    pub fn group_of(&self, logical_core: usize) -> Option<&PhysicalCore> {
        self.physical_cores
            .iter()
            .find(|group| group.logical_cores.contains(&logical_core))
    }

    /// 逻辑核心的 SMT 兄弟组（含自身）；不在拓扑中时返回 `None`。
    #[must_use]
    pub fn siblings_of(&self, logical_core: usize) -> Option<&[usize]> {
        self.group_of(logical_core)
            .map(|group| group.logical_cores.as_slice())
    }

    /// 该逻辑核心是否与其它逻辑核心共享物理核心（SMT）。
    #[must_use]
    pub fn has_smt_sibling(&self, logical_core: usize) -> bool {
        self.group_of(logical_core)
            .is_some_and(|group| group.logical_cores.len() > 1)
    }
}

/// 解析 Linux cpulist（`0,6` / `0-3,8-9`）为升序去重的逻辑核心列表。
///
/// 空串、非法 token、逆序范围或超出 [`CPU_LIST_MAX_INDEX`] 时返回 `None`。
#[must_use]
pub fn parse_cpu_list(text: &str) -> Option<Vec<usize>> {
    let mut cores = Vec::new();
    for token in text.trim().split(',') {
        let token = token.trim();
        if token.is_empty() {
            return None;
        }
        let (start, end) = match token.split_once('-') {
            Some((start, end)) => {
                let start = start.trim().parse::<usize>().ok()?;
                let end = end.trim().parse::<usize>().ok()?;
                if end < start {
                    return None;
                }
                (start, end)
            }
            None => {
                let core = token.parse::<usize>().ok()?;
                (core, core)
            }
        };
        if end > CPU_LIST_MAX_INDEX {
            return None;
        }
        cores.extend(start..=end);
    }
    cores.sort_unstable();
    cores.dedup();
    (!cores.is_empty()).then_some(cores)
}

/// 从给定 sysfs CPU 根目录读取 `thread_siblings_list` 分组（测试可注入）。
#[cfg(any(target_os = "linux", test))]
fn read_linux_sibling_groups_in(cpu_root: &Path, logical_count: usize) -> Vec<Vec<usize>> {
    let Ok(entries) = std::fs::read_dir(cpu_root) else {
        return Vec::new();
    };
    let mut groups = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let Some(rest) = name.strip_prefix("cpu") else {
            continue;
        };
        if rest.is_empty() || !rest.chars().all(|ch| ch.is_ascii_digit()) {
            continue;
        }
        let Some(text) =
            std::fs::read_to_string(entry.path().join("topology/thread_siblings_list")).ok()
        else {
            continue;
        };
        let Some(mut siblings) = parse_cpu_list(&text) else {
            continue;
        };
        if logical_count > 0 {
            siblings.retain(|core| *core < logical_count);
        }
        if siblings.is_empty() {
            continue;
        }
        siblings.sort_unstable();
        siblings.dedup();
        if seen.insert(siblings.clone()) {
            groups.push(siblings);
        }
    }
    groups
}

/// 在给定 sysfs CPU 根目录下探测物理核心拓扑（测试可注入）。
#[cfg(any(target_os = "linux", test))]
fn detect_linux_topology_in(cpu_root: &Path, logical_count: usize) -> CpuTopology {
    let groups = read_linux_sibling_groups_in(cpu_root, logical_count);
    CpuTopology::from_sibling_groups(&groups, logical_count, !groups.is_empty())
}

/// `GetLogicalProcessorInformationEx(RelationProcessorCore)` 返回缓冲区的纯解析器。
///
/// 记录布局镜像 `SYSTEM_LOGICAL_PROCESSOR_INFORMATION_EX` + `PROCESSOR_RELATIONSHIP`
/// （`GroupMask` 随 `GroupCount` 变长）。逻辑核心按 Windows 处理器组顺序压缩为连续序号
/// （`(group, bit)` 排序后映射），与监控采样顺序一致。
#[cfg(any(windows, test))]
fn parse_windows_processor_core_info(buffer: &[u8]) -> Vec<Vec<usize>> {
    const RELATION_PROCESSOR_CORE: i32 = 0;
    /// `GROUP_AFFINITY` 中 `Group: u16` + `Reserved: [u16; 3]` 的字节数。
    const GROUP_AFFINITY_TAIL_BYTES: usize = 8;
    let pointer_size = std::mem::size_of::<usize>();
    let affinity_size = pointer_size + GROUP_AFFINITY_TAIL_BYTES;
    let mut core_sets: Vec<Vec<(u16, u8)>> = Vec::new();
    let mut offset = 0usize;
    while offset.saturating_add(8) <= buffer.len() {
        let relationship = i32::from_le_bytes([
            buffer[offset],
            buffer[offset + 1],
            buffer[offset + 2],
            buffer[offset + 3],
        ]);
        let size = u32::from_le_bytes([
            buffer[offset + 4],
            buffer[offset + 5],
            buffer[offset + 6],
            buffer[offset + 7],
        ]) as usize;
        let Some(record_end) = offset.checked_add(size) else {
            break;
        };
        if size < 8 || record_end > buffer.len() {
            break;
        }
        if relationship == RELATION_PROCESSOR_CORE && size >= 32 {
            // 记录头 8 字节 + PROCESSOR_RELATIONSHIP 前 24 字节（Flags/Efficiency/
            // Reserved/GroupCount）后是变长 GroupMask[]。
            let group_count =
                u16::from_le_bytes([buffer[offset + 30], buffer[offset + 31]]) as usize;
            let masks_start = offset + 32;
            let masks_end = masks_start.saturating_add(group_count.saturating_mul(affinity_size));
            if masks_end <= record_end {
                let mut logicals = Vec::new();
                for group_index in 0..group_count {
                    let base = masks_start + group_index * affinity_size;
                    let mask = if pointer_size == 8 {
                        let mut raw = [0u8; 8];
                        raw.copy_from_slice(&buffer[base..base + 8]);
                        u64::from_le_bytes(raw)
                    } else {
                        let mut raw = [0u8; 4];
                        raw.copy_from_slice(&buffer[base..base + 4]);
                        u64::from(u32::from_le_bytes(raw))
                    };
                    let group = u16::from_le_bytes([
                        buffer[base + pointer_size],
                        buffer[base + pointer_size + 1],
                    ]);
                    for bit in 0..(pointer_size * 8) {
                        if mask & (1u64 << bit) != 0 {
                            logicals.push((group, bit as u8));
                        }
                    }
                }
                if !logicals.is_empty() {
                    core_sets.push(logicals);
                }
            }
        }
        offset = record_end;
    }
    let mut all_logicals: Vec<(u16, u8)> = core_sets.iter().flatten().copied().collect();
    all_logicals.sort_unstable();
    all_logicals.dedup();
    core_sets
        .into_iter()
        .map(|logicals| {
            let mut cores: Vec<usize> = logicals
                .iter()
                .filter_map(|logical| all_logicals.binary_search(logical).ok())
                .collect();
            cores.sort_unstable();
            cores.dedup();
            cores
        })
        .filter(|cores| !cores.is_empty())
        .collect()
}

/// 探测本机 CPU 物理核心拓扑（SMT 兄弟线程分组）。
///
/// - Linux：`/sys/devices/system/cpu/cpu*/topology/thread_siblings_list`；
/// - Windows：`GetLogicalProcessorInformationEx(RelationProcessorCore)`；
/// - 其它平台/读取失败：每逻辑核心独立组降级（`detected = false`）。
#[must_use]
pub fn detect_cpu_topology() -> CpuTopology {
    #[cfg(target_os = "linux")]
    {
        let logical_count = std::fs::read_to_string("/proc/stat")
            .ok()
            .map(|text| parse_proc_stat(&text).cores.len())
            .filter(|count| *count > 0)
            .or_else(|| std::thread::available_parallelism().ok().map(|n| n.get()))
            .unwrap_or(1);
        detect_linux_topology_in(Path::new("/sys/devices/system/cpu"), logical_count)
    }
    #[cfg(windows)]
    {
        let logical_count = windows_impl::logical_core_count();
        let groups = windows_impl::physical_core_groups();
        CpuTopology::from_sibling_groups(&groups, logical_count, !groups.is_empty())
    }
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let logical_count = std::thread::available_parallelism()
            .ok()
            .map(|count| count.get())
            .unwrap_or(1);
        CpuTopology::logical_fallback(logical_count)
    }
}

// ---------------------------------------------------------------------------
// 内存
// ---------------------------------------------------------------------------

/// 一次内存采样（字节）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct MemSnapshot {
    /// MemTotal。
    pub total_bytes: u64,
    /// MemFree。
    pub free_bytes: u64,
    /// MemAvailable（无该字段时用 free+buffers+cached 估算）。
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
    pub fn used_bytes(&self) -> u64 {
        self.total_bytes.saturating_sub(self.available_bytes)
    }

    /// 内存占用百分比（0..=100）。
    pub fn usage_percent(&self) -> f64 {
        if self.total_bytes == 0 {
            return 0.0;
        }
        (self.used_bytes() as f64 / self.total_bytes as f64 * 100.0).clamp(0.0, 100.0)
    }

    /// 已用 swap（字节）。
    pub fn swap_used_bytes(&self) -> u64 {
        self.swap_total_bytes.saturating_sub(self.swap_free_bytes)
    }

    /// swap 占用百分比（0..=100）。
    pub fn swap_usage_percent(&self) -> f64 {
        if self.swap_total_bytes == 0 {
            return 0.0;
        }
        (self.swap_used_bytes() as f64 / self.swap_total_bytes as f64 * 100.0).clamp(0.0, 100.0)
    }
}

/// 解析 `/proc/meminfo`（数值单位 kB，换算为字节）。
pub fn parse_meminfo(text: &str) -> MemSnapshot {
    let mut values: HashMap<&str, u64> = HashMap::new();
    for line in text.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let Some(number) = parts.next().and_then(|value| value.parse::<u64>().ok()) else {
            continue;
        };
        // 标准单位是 kB；极少数字段无单位。
        let bytes = if parts.next() == Some("kB") {
            number.saturating_mul(1024)
        } else {
            number
        };
        values.insert(key.trim(), bytes);
    }
    let get = |key: &str| values.get(key).copied().unwrap_or(0);
    let free = get("MemFree");
    let buffers = get("Buffers");
    let cached = get("Cached");
    let sreclaimable = get("SReclaimable");
    let available = values.get("MemAvailable").copied().unwrap_or_else(|| {
        free.saturating_add(buffers)
            .saturating_add(cached)
            .saturating_add(sreclaimable)
    });
    MemSnapshot {
        total_bytes: get("MemTotal"),
        free_bytes: free,
        available_bytes: available,
        buffers_bytes: buffers,
        cached_bytes: cached,
        sreclaimable_bytes: sreclaimable,
        shmem_bytes: get("Shmem"),
        dirty_bytes: get("Dirty"),
        writeback_bytes: get("Writeback"),
        swap_total_bytes: get("SwapTotal"),
        swap_free_bytes: get("SwapFree"),
        committed_bytes: get("Committed_AS"),
        commit_limit_bytes: get("CommitLimit"),
    }
}

// ---------------------------------------------------------------------------
// 进程
// ---------------------------------------------------------------------------

/// `/proc/<pid>/stat` 的关键字段。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcPidStat {
    /// pid。
    pub pid: u32,
    /// 进程名（括号内，可能含空格）。
    pub comm: String,
    /// 状态字符（R/S/D/T/Z…）。
    pub state: char,
    /// 用户态累计 tick。
    pub utime_ticks: u64,
    /// 内核态累计 tick。
    pub stime_ticks: u64,
    /// 启动时间（开机以来的 tick）。
    pub start_time_ticks: u64,
    /// 常驻内存页数。
    pub rss_pages: u64,
    /// 虚拟内存字节数。
    pub vsize_bytes: u64,
}

/// `/proc/<pid>/status` 的关键字段。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ProcStatus {
    /// VmRSS（字节）。
    pub rss_bytes: u64,
    /// VmSize / 虚拟内存（字节）。
    pub vm_size_bytes: u64,
    /// 线程数。
    pub threads: u64,
    /// VmHWM / 峰值常驻内存（字节；字段缺失时为 `None`，Windows 为
    /// `GetProcessMemoryInfo` 的 `PeakWorkingSetSize`）。
    pub peak_rss_bytes: Option<u64>,
}

/// 进程性能快照（队列任务日志/性能监控窗口使用）。
#[derive(Debug, Clone, PartialEq)]
pub struct ProcessSnapshot {
    /// pid。
    pub pid: u32,
    /// CPU 占用百分比（100% = 占满一个逻辑核心，多线程可超过 100）。
    pub cpu_percent: f64,
    /// 常驻内存字节数。
    pub rss_bytes: u64,
    /// 提交/虚拟内存字节数（VmSize）。
    pub commit_bytes: u64,
    /// GPU 占用百分比（0..=100，同一进程多引擎取最大值的口径）。
    ///
    /// 仅 Windows 有逐进程 PDH 采样；其它平台、查询不可用或首拍基线时为 `None`
    /// （界面展示 N/A，不用 0 冒充）。
    pub gpu_percent: Option<f32>,
}

/// 解析 `/proc/<pid>/stat`。
///
/// comm 字段可能包含空格与括号，因此以最后一个 `)` 定位后续字段。
pub fn parse_proc_pid_stat(text: &str) -> Option<ProcPidStat> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    if close <= open {
        return None;
    }
    let pid = text[..open].trim().parse::<u32>().ok()?;
    let comm = text.as_bytes()[open + 1..close].to_vec();
    let rest: Vec<&str> = text[close + 1..].split_whitespace().collect();
    // rest[0] 对应第 3 个字段 state；utime/stime 为第 14/15 个字段。
    let state = rest.first()?.chars().next()?;
    let utime_ticks = rest.get(11)?.parse::<u64>().ok()?;
    let stime_ticks = rest.get(12)?.parse::<u64>().ok()?;
    let start_time_ticks = rest.get(19)?.parse::<u64>().ok()?;
    let vsize_bytes = rest.get(20)?.parse::<u64>().ok()?;
    let rss_pages = rest.get(21)?.parse::<u64>().ok()?;
    Some(ProcPidStat {
        pid,
        comm: String::from_utf8_lossy(&comm).into_owned(),
        state,
        utime_ticks,
        stime_ticks,
        start_time_ticks,
        rss_pages,
        vsize_bytes,
    })
}

/// 解析 `/proc/<pid>/status`（缺失字段为 0）。
pub fn parse_proc_status(text: &str) -> ProcStatus {
    let mut status = ProcStatus::default();
    for line in text.lines() {
        let Some((key, rest)) = line.split_once(':') else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let Some(number) = parts.next().and_then(|value| value.parse::<u64>().ok()) else {
            continue;
        };
        let bytes = if parts.next() == Some("kB") {
            number.saturating_mul(1024)
        } else {
            number
        };
        match key.trim() {
            "VmRSS" => status.rss_bytes = bytes,
            "VmSize" => status.vm_size_bytes = bytes,
            "VmHWM" => status.peak_rss_bytes = Some(bytes),
            "Threads" => status.threads = number,
            _ => {}
        }
    }
    status
}

/// 内存页大小（字节）。
pub fn page_size() -> u64 {
    #[cfg(unix)]
    {
        // SAFETY: sysconf(_SC_PAGESIZE) 无副作用，失败返回 -1。
        let size = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        if size > 0 { size as u64 } else { 4096 }
    }
    #[cfg(windows)]
    {
        windows_impl::page_size()
    }
    #[cfg(not(any(unix, windows)))]
    {
        4096
    }
}

// ---------------------------------------------------------------------------
// GPU
// ---------------------------------------------------------------------------

/// GPU 探测后端（启动时探测一次，每秒 sample）。
///
/// Windows/Linux 产品路径使用原生 [`crate::gpu::GpuSampler`]；本枚举保留旧后端描述，
/// 供兼容 API/测试使用（Linux 已不再通过 `nvidia-smi` 采样）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GpuBackend {
    /// 旧 Linux NVIDIA 后端（`nvidia-smi`）。产品路径不再产生该后端。
    Nvidia {
        /// 旧 nvidia-smi 路径（仅兼容 API/测试保留）。
        executable: PathBuf,
    },
    /// AMD：通过 `/sys/class/drm/cardN/device` 读取。
    Amd {
        /// `/sys/class/drm/cardN` 目录。
        card: PathBuf,
        /// 展示名。
        name: String,
    },
    /// Intel：通过 i915/xe 的 sysfs + fdinfo 读取（无需 root）。
    Intel {
        /// `/sys/class/drm/cardN` 目录。
        card: PathBuf,
        /// 展示名。
        name: String,
        /// 内核驱动名（`i915` / `xe`）。
        driver: String,
    },
    /// Windows：DXGI + PDH 原生采样（厂商中立，无子进程）。
    Native {
        /// 适配器枚举序号（与 [`crate::gpu::enumerate_adapters`] 顺序一致）。
        index: usize,
        /// 厂商。
        vendor: GpuVendor,
    },
    /// 没有可用 GPU 数据源。
    Unavailable,
}

/// 通过 sysfs 枚举到的一块 Intel GPU。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IntelCard {
    /// `/sys/class/drm/cardN` 目录。
    pub card: PathBuf,
    /// 展示名（`pci.ids` 的 device 名称或回退名）。
    pub name: String,
    /// 内核驱动名（`i915` / `xe`）。
    pub driver: String,
}

/// 枚举到的一块 GPU（UI 下拉选项 + 按卡采样）。
///
/// 3FUI 的 `GpuMonitor.Sample()` 每次返回全部 GPU，`MCB_选择显卡` 按名称列出；
/// 这里把「展示名」和「采样后端」放在一起，支持多卡选择。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GpuDevice {
    /// 展示名（GPU 名称）。
    pub name: String,
    /// 采样后端（旧 AMD/Intel sysfs 后端或原生后端）。
    pub backend: GpuBackend,
    /// 旧 NVIDIA 多卡索引（兼容字段；产品路径已不使用）。
    nvidia_index: Option<usize>,
}

impl GpuDevice {
    /// 新建 GPU 设备描述（自定义/测试用；NVIDIA 索引按 0 处理）。
    #[must_use]
    pub fn new(name: impl Into<String>, backend: GpuBackend) -> Self {
        Self {
            name: name.into(),
            backend,
            nvidia_index: None,
        }
    }

    /// 新建旧 Linux NVIDIA 设备描述（兼容 API/测试；产品路径不再使用 nvidia-smi）。
    #[must_use]
    pub fn nvidia(name: impl Into<String>, executable: impl Into<PathBuf>, index: usize) -> Self {
        Self {
            name: name.into(),
            backend: GpuBackend::Nvidia {
                executable: executable.into(),
            },
            nvidia_index: Some(index),
        }
    }

    /// 新建 Intel 设备描述（`card` 为 sysfs `cardN` 目录）。
    #[must_use]
    pub fn intel(
        name: impl Into<String>,
        card: impl Into<PathBuf>,
        driver: impl Into<String>,
    ) -> Self {
        let name = name.into();
        Self {
            name: name.clone(),
            backend: GpuBackend::Intel {
                card: card.into(),
                name,
                driver: driver.into(),
            },
            nvidia_index: None,
        }
    }

    /// 新建 Windows 原生设备描述（`index` 与 `gpu::enumerate_adapters` 顺序一致）。
    #[must_use]
    pub fn native(index: usize, name: impl Into<String>, vendor: GpuVendor) -> Self {
        Self {
            name: name.into(),
            backend: GpuBackend::Native { index, vendor },
            nvidia_index: None,
        }
    }

    /// 是否同一块物理卡：NVIDIA 比较索引，AMD/Intel 比较 sysfs `cardN` 目录。
    ///
    /// 展示名可能重复（两块同名显卡），不能只按名称判断默认卡。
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

    /// 按此设备采样一次；失败时返回 `Unavailable`（不 panic）。
    ///
    /// 原生设备由 [`Monitor`] 每帧统一采样，UI 应从 `SystemSample::gpus` 取数据；
    /// 此方法仅为旧调用方/测试保留。旧 NVIDIA 后端已不 spawn `nvidia-smi`，返回
    /// `Unavailable`。
    #[must_use]
    pub fn sample(&self) -> GpuSnapshot {
        match &self.backend {
            GpuBackend::Nvidia { .. } => GpuSnapshot::Unavailable,
            GpuBackend::Amd { card, name } => {
                sample_amd(card, name).unwrap_or(GpuSnapshot::Unavailable)
            }
            GpuBackend::Intel { card, name, .. } => {
                sample_intel(card, name).unwrap_or(GpuSnapshot::Unavailable)
            }
            GpuBackend::Native { .. } | GpuBackend::Unavailable => GpuSnapshot::Unavailable,
        }
    }
}

/// 一次 GPU 采样。
#[derive(Debug, Clone, PartialEq)]
pub enum GpuSnapshot {
    /// 无 GPU 或数据源不可用（UI 显示"不可用"）。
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
    /// AMD GPU（sysfs 数据源）。
    Amd {
        /// GPU 名称。
        name: String,
        /// 忙碌百分比。
        busy_percent: f64,
        /// 已用显存（字节，sysfs 不提供时为 None）。
        vram_used_bytes: Option<u64>,
        /// 总显存（字节，sysfs 不提供时为 None）。
        vram_total_bytes: Option<u64>,
        /// 温度（摄氏度）。
        temperature_c: Option<f64>,
    },
    /// Intel GPU（i915/xe sysfs + fdinfo 数据源）。
    Intel {
        /// GPU 名称。
        name: String,
        /// 利用率（%）：按两次 rc6 空闲驻留差分估算，首次采样为 0。
        utilization_percent: f64,
        /// 共享内存占用（字节，fdinfo 聚合值；无数据为 0）。
        memory_shared_bytes: u64,
        /// 专用显存占用（字节，iGPU 为 0；dGPU 读 sysfs/fdinfo）。
        memory_dedicated_bytes: u64,
        /// 温度（摄氏度，无 hwmon 数据时 None）。
        temperature_c: Option<f64>,
        /// 功耗（瓦，无 hwmon 数据时 None）。
        power_watts: Option<f64>,
    },
}

impl GpuSnapshot {
    /// 探测本机可用的 GPU 数据源（原生后端优先，其次旧 AMD/Intel sysfs 后端）。
    ///
    /// Linux/Windows 的产品路径由 [`Monitor`] 直接使用 `gpu::GpuSampler`；此方法仅为
    /// 兼容旧调用方/测试保留，不再 spawn `nvidia-smi`。
    pub fn detect() -> GpuBackend {
        let devices = detect_gpus();
        detect_backend(&devices, |_| false)
    }

    /// 按后端采样一次 GPU 状态；失败时返回 `Unavailable`（降级但不报错）。
    pub fn sample(backend: &GpuBackend) -> GpuSnapshot {
        match backend {
            // 产品路径已改用原生 GpuSampler（Linux NVML），不再 spawn nvidia-smi。
            GpuBackend::Nvidia { .. } => GpuSnapshot::Unavailable,
            GpuBackend::Amd { card, name } => {
                sample_amd(card, name).unwrap_or(GpuSnapshot::Unavailable)
            }
            GpuBackend::Intel { card, name, .. } => {
                sample_intel(card, name).unwrap_or(GpuSnapshot::Unavailable)
            }
            GpuBackend::Native { .. } => GpuSnapshot::Unavailable,
            GpuBackend::Unavailable => GpuSnapshot::Unavailable,
        }
    }

    /// 是否拿到了可用数据。
    pub fn is_available(&self) -> bool {
        !matches!(self, Self::Unavailable)
    }
}

/// 从探测到的设备列表选择监控后端。
///
/// 只看第一块 NVIDIA：完整采样成功才用 NVIDIA，否则回退第一块 AMD，再回退第一块
/// Intel（旧 `detect` 语义，避免 N 卡采样失败时把整页判为不可用）。
/// `nvidia_available` 抽成闭包便于无硬件单元测试。
fn detect_backend(
    devices: &[GpuDevice],
    mut nvidia_available: impl FnMut(&Path) -> bool,
) -> GpuBackend {
    // Windows 原生后端优先（DXGI+PDH，不依赖 nvidia-smi）。
    if let Some(device) = devices
        .iter()
        .find(|device| matches!(device.backend, GpuBackend::Native { .. }))
    {
        return device.backend.clone();
    }
    if let Some(device) = devices
        .iter()
        .find(|device| matches!(device.backend, GpuBackend::Nvidia { .. }))
        && let GpuBackend::Nvidia { executable } = &device.backend
        && nvidia_available(executable)
    {
        return device.backend.clone();
    }
    devices
        .iter()
        .find(|device| matches!(device.backend, GpuBackend::Amd { .. }))
        .or_else(|| {
            devices
                .iter()
                .find(|device| matches!(device.backend, GpuBackend::Intel { .. }))
        })
        .map_or(GpuBackend::Unavailable, |device| device.backend.clone())
}

/// 枚举本机所有可用 GPU（原生后端；无 DRM/容器环境返回空）。
///
/// 3FUI `GpuMonitor.Sample()` 返回全部 GPU 供 `MCB_选择显卡` 选择；
/// Windows 走 DXGI、Linux 走 `/sys/class/drm` + PCI BDF，都不再 spawn `nvidia-smi`。
/// UI 按枚举序号从 `SystemSample.gpus`/`gpu_engines` 读取快照。
#[must_use]
pub fn detect_gpus() -> Vec<GpuDevice> {
    #[cfg(any(windows, target_os = "linux"))]
    let devices: Vec<GpuDevice> = gpu::enumerate_adapters()
        .into_iter()
        .map(|adapter| GpuDevice::native(adapter.index, adapter.name, adapter.vendor))
        .collect();
    #[cfg(not(any(windows, target_os = "linux")))]
    let devices: Vec<GpuDevice> = Vec::new();
    devices
}

/// 解析 `nvidia-smi --query-gpu=... --format=csv,noheader,nounits` 输出。
///
/// **仅单测保留**：Linux 产品路径已改用原生 [`crate::gpu::GpuSampler`]（NVML + sysfs），
/// 不再 spawn `nvidia-smi`；这里只固定历史输出格式的解析行为。
///
/// 行格式：`NVIDIA GeForce RTX 3060, 35, 1024, 12288, 55, 110.5`；
/// 显存单位为 MiB（`nounits`），转换为字节；`[N/A]` 视为缺失。
#[cfg(test)]
pub fn parse_nvidia_smi(output: &str) -> Option<GpuSnapshot> {
    let line = output
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    let fields: Vec<&str> = line.split(',').map(str::trim).collect();
    if fields.len() < 4 {
        return None;
    }
    let name = fields[0];
    if name.is_empty() || name == "[N/A]" {
        return None;
    }
    // 个别 GPU/驱动把 utilization 报为 [N/A]，降级为 0 而不是整条丢弃。
    let utilization_percent = parse_metric(fields[1]).unwrap_or(0.0);
    let memory_used_bytes = mib_to_bytes(parse_metric(fields[2])?);
    let memory_total_bytes = mib_to_bytes(parse_metric(fields[3])?);
    Some(GpuSnapshot::Nvidia {
        name: name.to_string(),
        utilization_percent,
        memory_used_bytes,
        memory_total_bytes,
        temperature_c: fields.get(4).and_then(|value| parse_metric(value)),
        power_watts: fields.get(5).and_then(|value| parse_metric(value)),
    })
}

/// 解析 nvidia-smi 的单个数值字段（仅测试用）。
#[cfg(test)]
fn parse_metric(text: &str) -> Option<f64> {
    let value = text.trim().parse::<f64>().ok()?;
    value.is_finite().then_some(value)
}

/// MiB → 字节（仅测试用）。
#[cfg(test)]
fn mib_to_bytes(mib: f64) -> u64 {
    (mib * 1024.0 * 1024.0).round() as u64
}

/// 解析 `nvidia-smi --query-gpu=index,name --format=csv,noheader` 输出（仅单测保留）。
///
/// 每行 `0, NVIDIA GeForce RTX 3060`；空行与 `[N/A]` 名称会被丢弃。
#[cfg(test)]
#[must_use]
pub fn parse_nvidia_smi_gpu_list(output: &str) -> Vec<(usize, String)> {
    output
        .lines()
        .filter_map(|line| {
            let (index, name) = line.split_once(',')?;
            let index = index.trim().parse::<usize>().ok()?;
            let name = name.trim();
            if name.is_empty() || name == "[N/A]" {
                return None;
            }
            Some((index, name.to_owned()))
        })
        .collect()
}

/// `/sys/class/drm` 下只认 `card` + 纯数字（排除 `card1-DP-1` 这类连接器）。
pub(crate) fn is_drm_card_name(name: &str) -> bool {
    name.strip_prefix("card")
        .map(|rest| !rest.is_empty() && rest.chars().all(|ch| ch.is_ascii_digit()))
        .unwrap_or(false)
}

/// 采样 AMD GPU（sysfs 缺失字段降级为 None）。
fn sample_amd(card: &Path, name: &str) -> Option<GpuSnapshot> {
    let busy_percent = read_trimmed(card.join("device/gpu_busy_percent"))?
        .parse::<f64>()
        .ok()?
        .clamp(0.0, 100.0);
    let vram_used_bytes = read_trimmed(card.join("device/mem_info_vram_used"))
        .and_then(|value| value.parse::<u64>().ok());
    let vram_total_bytes = read_trimmed(card.join("device/mem_info_vram_total"))
        .and_then(|value| value.parse::<u64>().ok());
    Some(GpuSnapshot::Amd {
        name: name.to_string(),
        busy_percent,
        vram_used_bytes,
        vram_total_bytes,
        temperature_c: read_hwmon_temperature(card),
    })
}

/// 从 `cardN/device/hwmon/hwmon*/temp1_input` 读取温度（毫摄氏度 → 摄氏度）。
pub(crate) fn read_hwmon_temperature(card: &Path) -> Option<f64> {
    let entries = std::fs::read_dir(card.join("device/hwmon")).ok()?;
    for entry in entries.flatten() {
        let value = read_trimmed(entry.path().join("temp1_input"))?;
        if let Ok(millidegrees) = value.parse::<f64>() {
            return Some(millidegrees / 1000.0);
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Intel GPU（i915 / xe sysfs + fdinfo）
// ---------------------------------------------------------------------------

/// Intel 的 PCI vendor id（`device/vendor` 的文本形式）。
const INTEL_VENDOR_ID: u16 = 0x8086;
/// `pci.ids` 的常见位置（按顺序尝试；缺失时使用回退名称）。
const PCI_IDS_PATHS: &[&str] = &[
    "/usr/share/hwdata/pci.ids",
    "/usr/share/misc/pci.ids",
    "/usr/share/pci.ids",
];

/// 找到系统 `pci.ids` 的路径（按 [`PCI_IDS_PATHS`] 顺序；缺失时 `None`）。
#[must_use]
pub(crate) fn pci_ids_path() -> Option<PathBuf> {
    PCI_IDS_PATHS
        .iter()
        .map(PathBuf::from)
        .find(|path| path.is_file())
}

/// 解析 sysfs 的十六进制 id（`0x8086` / `8086` 均可）。
pub(crate) fn parse_hex_id(text: &str) -> Option<u16> {
    let text = text.trim();
    let text = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    u16::from_str_radix(text, 16).ok()
}

/// 从 `pci.ids` 读取指定 vendor/device 的展示名（纯函数，可注入路径）。
///
/// 只匹配一级设备行（一个制表符缩进），不会把子系统行（两个制表符）误认成设备；
/// 文件不存在、vendor/device 不存在或名称为空时返回 `None`。
#[must_use]
pub fn read_pci_gpu_name(ids_path: &Path, vendor: u16, device: u16) -> Option<String> {
    let text = std::fs::read_to_string(ids_path).ok()?;
    let vendor_hex = format!("{vendor:04x}");
    let device_hex = format!("{device:04x}");
    let mut in_vendor = false;
    for line in text.lines() {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if !line.starts_with('\t') && !line.starts_with(' ') {
            if in_vendor {
                break;
            }
            let mut parts = line.split_whitespace();
            let Some(id) = parts.next() else {
                continue;
            };
            in_vendor = id.eq_ignore_ascii_case(&vendor_hex);
            continue;
        }
        if !in_vendor {
            continue;
        }
        let Some(rest) = line.strip_prefix('\t') else {
            continue;
        };
        // 子系统行（`\t\t...`）不是设备本身。
        if rest.starts_with('\t') || rest.starts_with(' ') {
            continue;
        }
        let mut parts = rest.split_whitespace();
        let Some(id) = parts.next() else {
            continue;
        };
        if !id.eq_ignore_ascii_case(&device_hex) {
            continue;
        }
        let name = parts.collect::<Vec<_>>().join(" ");
        return (!name.is_empty()).then_some(name);
    }
    None
}

/// 读取 GPU 驱动名（`i915` / `xe` / `amdgpu` / `nvidia`）；优先 `device/driver` 符号链接。
pub(crate) fn read_intel_driver(card: &Path) -> Option<String> {
    if let Ok(target) = std::fs::read_link(card.join("device/driver"))
        && let Some(name) = target.file_name().and_then(std::ffi::OsStr::to_str)
    {
        return Some(name.to_ascii_lowercase());
    }
    let uevent = std::fs::read_to_string(card.join("device/uevent")).ok()?;
    uevent.lines().find_map(|line| {
        line.strip_prefix("DRIVER=")
            .map(|driver| driver.trim().to_ascii_lowercase())
    })
}

/// 该卡是否在 sysfs 中挂了 render 节点（`device/drm/renderD*`）。
///
/// 只用于排序：有 render 节点的卡优先，但不会因此丢弃没有 `/dev/dri` 的环境
/// （例如容器/无设备节点的会话仍可读 sysfs）。
pub(crate) fn has_render_node(card: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(card.join("device/drm")) else {
        return false;
    };
    entries
        .flatten()
        .any(|entry| entry.file_name().to_string_lossy().starts_with("renderD"))
}

/// 在给定 sysfs DRM 根目录中探测 Intel 显卡（root 可注入，便于单测）。
///
/// 判定条件：`device/vendor == 0x8086` 且驱动为 `i915` / `xe`；
/// 同一物理卡（`device` 指向同一路径，例如 card0/card1 同时存在）只保留第一块；
/// 结果按「有 render 节点优先」稳定排序。
#[must_use]
pub fn detect_intel_cards_in(drm_root: &Path) -> Vec<IntelCard> {
    let ids_path = pci_ids_path();
    detect_intel_cards_with_ids(drm_root, ids_path.as_deref())
}

/// [`detect_intel_cards_in`] 的可注入 `pci.ids` 版本（单测用）。
fn detect_intel_cards_with_ids(drm_root: &Path, ids_path: Option<&Path>) -> Vec<IntelCard> {
    let Ok(entries) = std::fs::read_dir(drm_root) else {
        return Vec::new();
    };
    let mut cards = Vec::new();
    let mut seen_devices = std::collections::HashSet::new();
    for entry in entries.flatten() {
        let card_name = entry.file_name().to_string_lossy().into_owned();
        if !is_drm_card_name(&card_name) {
            continue;
        }
        let card = entry.path();
        let Some(vendor) =
            read_trimmed(card.join("device/vendor")).and_then(|text| parse_hex_id(&text))
        else {
            continue;
        };
        if vendor != INTEL_VENDOR_ID {
            continue;
        }
        let Some(driver) = read_intel_driver(&card) else {
            continue;
        };
        if driver != "i915" && driver != "xe" {
            continue;
        }
        // 同一 PCI 设备的多个 card 节点只列一次。
        let identity = std::fs::canonicalize(card.join("device")).unwrap_or_else(|_| card.clone());
        if !seen_devices.insert(identity) {
            continue;
        }
        let name = read_trimmed(card.join("device/device"))
            .and_then(|text| parse_hex_id(&text))
            .and_then(|device| ids_path.and_then(|path| read_pci_gpu_name(path, vendor, device)))
            .unwrap_or_else(|| format!("Intel 显卡（{driver}）"));
        cards.push(IntelCard { card, name, driver });
    }
    cards.sort_by_key(|card| !has_render_node(&card.card));
    cards
}

/// i915 的 rc6 驻留毫秒计数（xe 回退到 device/tile0/gt0 布局）。
pub(crate) fn read_intel_rc6(card: &Path) -> Option<u64> {
    [
        card.join("gt/gt0/rc6_residency_ms"),
        card.join("device/tile0/gt0/rc6_residency_ms"),
    ]
    .iter()
    .find_map(|path| read_trimmed(path.clone())?.parse::<u64>().ok())
}

/// 上次 rc6 采样状态（按 `cardN` 目录隔离）。
#[derive(Debug, Clone, Copy)]
struct IntelRc6Sample {
    rc6_ms: u64,
    at: Instant,
}

/// rc6 差分状态：UI 线程可能为非默认卡单独采样，因此按卡路径共享并加锁。
static INTEL_RC6_STATE: OnceLock<Mutex<HashMap<PathBuf, IntelRc6Sample>>> = OnceLock::new();

/// 由两次 rc6 计数与墙钟时间估算 GPU 利用率（0..=100）。
///
/// `busy% = 100 * (1 - Δrc6 / Δwall)`：rc6 是 GPU 空闲驻留时间，Δwall 单位毫秒。
/// 首次采样（无上次状态）、墙钟未前进或计数回绕时返回 `None`，调用方降级为 0。
#[must_use]
pub fn parse_intel_rc6_usage(
    prev_ms: u64,
    cur_ms: u64,
    prev_wall: Instant,
    cur_wall: Instant,
) -> Option<f64> {
    let wall_ms = cur_wall.duration_since(prev_wall).as_secs_f64() * 1000.0;
    if !wall_ms.is_finite() || wall_ms <= 0.0 || cur_ms < prev_ms {
        return None;
    }
    let idle_ms = cur_ms.saturating_sub(prev_ms) as f64;
    Some(((1.0 - idle_ms / wall_ms) * 100.0).clamp(0.0, 100.0))
}

/// 更新并返回该卡的 rc6 利用率（首次采样为 0）。
fn update_intel_rc6(card: &Path, rc6_ms: u64, now: Instant) -> f64 {
    let state = INTEL_RC6_STATE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut state = match state.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    };
    let utilization = state
        .get(card)
        .and_then(|previous| parse_intel_rc6_usage(previous.rc6_ms, rc6_ms, previous.at, now))
        .unwrap_or(0.0);
    state.insert(card.to_path_buf(), IntelRc6Sample { rc6_ms, at: now });
    utilization
}

/// 一个 DRM 客户端 fdinfo 中的显存字段（已换算为字节）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GpuFdinfoMemory {
    /// `drm-client-id`；旧内核没有该字段时为 `None`。
    pub client_id: Option<u64>,
    /// `drm-pdev`（PCI 地址；用于按卡过滤，缺省时不过滤）。
    pub pci_slot: Option<String>,
    /// system 内存（`drm-memory-system` 或 `drm-total-system`）。
    pub system_bytes: u64,
    /// vram（`drm-memory-vram` 或 `drm-total-vram`）。
    pub vram_bytes: u64,
}

/// 一份 DRM fdinfo 的解析结果（显存 + 各引擎累计 busy 纳秒）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ParsedFdinfo {
    client_id: Option<u64>,
    pci_slot: Option<String>,
    system_bytes: Option<u64>,
    vram_bytes: Option<u64>,
    engines_busy_ns: Vec<(gpu::EngineKind, u64)>,
}

/// 解析一份 `/proc/<pid>/fdinfo/<fd>`；没有显存行也没有引擎行时返回 `None`。
///
/// 显存兼容旧字段 `drm-memory-system` / `drm-memory-vram` 与新字段
/// `drm-total-system` / `drm-total-vram`，值单位为 KiB（显式单位也支持）。
pub fn parse_fdinfo_gpu_memory(text: &str) -> Option<GpuFdinfoMemory> {
    let parsed = parse_fdinfo(text)?;
    if parsed.system_bytes.is_none() && parsed.vram_bytes.is_none() {
        return None;
    }
    Some(GpuFdinfoMemory {
        client_id: parsed.client_id,
        pci_slot: parsed.pci_slot,
        system_bytes: parsed.system_bytes.unwrap_or(0),
        vram_bytes: parsed.vram_bytes.unwrap_or(0),
    })
}

/// 解析 fdinfo 全文（显存 + 逐引擎 busy 累计值）。
fn parse_fdinfo(text: &str) -> Option<ParsedFdinfo> {
    let mut parsed = ParsedFdinfo::default();
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim();
        let value = value.trim();
        match key {
            "drm-client-id" => parsed.client_id = value.parse::<u64>().ok(),
            "drm-pdev" => {
                if !value.is_empty() {
                    parsed.pci_slot = Some(value.to_ascii_lowercase());
                }
            }
            "drm-memory-system" | "drm-total-system" => {
                if let Some(bytes) = parse_drm_memory_value(value) {
                    parsed.system_bytes =
                        Some(parsed.system_bytes.map_or(bytes, |old: u64| old.max(bytes)));
                }
            }
            "drm-memory-vram" | "drm-total-vram" => {
                if let Some(bytes) = parse_drm_memory_value(value) {
                    parsed.vram_bytes =
                        Some(parsed.vram_bytes.map_or(bytes, |old: u64| old.max(bytes)));
                }
            }
            _ => {
                let Some(kind) = engine_kind_from_fdinfo_key(key) else {
                    continue;
                };
                let Some(busy_ns) = parse_engine_busy_ns(value) else {
                    continue;
                };
                match parsed
                    .engines_busy_ns
                    .iter_mut()
                    .find(|(existing, _)| *existing == kind)
                {
                    Some((_, total)) => *total = (*total).max(busy_ns),
                    None => parsed.engines_busy_ns.push((kind, busy_ns)),
                }
            }
        }
    }
    if parsed.system_bytes.is_none()
        && parsed.vram_bytes.is_none()
        && parsed.engines_busy_ns.is_empty()
    {
        return None;
    }
    Some(parsed)
}

/// fdinfo 的 `drm-engine-*` 键归一化为 [`gpu::EngineKind`]。
///
/// i915/xe 常见键：`render`（3D）、`copy`、`video`（VCS：**解码与编码共用**）、
/// `video-enhance`（VEBOX：视频增强/后处理，不承担编码）。因此 Intel Linux 上
/// 「视频解码」实际是 VCS 汇总占用，不能据此分列编码/解码；只有驱动显式提供
/// `drm-engine-video-encode` 时才归入 [`gpu::EngineKind::VideoEncode`]。
/// 其余 `drm-engine-*` 归入 `Other`。`drm-engine-capacity-*` 不是忙碌计数，
/// 由 [`parse_engine_busy_ns`] 的单位检查丢弃。
fn engine_kind_from_fdinfo_key(key: &str) -> Option<gpu::EngineKind> {
    match key {
        "drm-engine-render" | "drm-engine-3d" => Some(gpu::EngineKind::ThreeD),
        "drm-engine-copy" | "drm-engine-blt" => Some(gpu::EngineKind::Copy),
        "drm-engine-video" | "drm-engine-video-decode" | "drm-engine-vcs" => {
            Some(gpu::EngineKind::VideoDecode)
        }
        "drm-engine-video-encode" => Some(gpu::EngineKind::VideoEncode),
        "drm-engine-video-enhance"
        | "drm-engine-video-processing"
        | "drm-engine-vebox"
        | "drm-engine-vecs" => Some(gpu::EngineKind::VideoEnhance),
        "drm-engine-compute" | "drm-engine-compute-cs" | "drm-engine-ccs" => {
            Some(gpu::EngineKind::Compute)
        }
        key if key.starts_with("drm-engine-") => Some(gpu::EngineKind::Other),
        _ => None,
    }
}

/// 解析 fdinfo 的引擎忙碌累计值（`12345 ns`）；只有明确 `ns` 单位才接受。
fn parse_engine_busy_ns(value: &str) -> Option<u64> {
    let mut parts = value.split_whitespace();
    let number = parts.next()?.parse::<u64>().ok()?;
    let unit = parts.next()?;
    unit.eq_ignore_ascii_case("ns").then_some(number)
}

/// 解析 fdinfo 的显存值（`1024 KiB`），换算为字节。
fn parse_drm_memory_value(value: &str) -> Option<u64> {
    let mut parts = value.split_whitespace();
    let number = parts.next()?.parse::<u64>().ok()?;
    let unit = parts.next().unwrap_or("KiB");
    let multiplier = if unit.eq_ignore_ascii_case("KiB") {
        1024
    } else if unit.eq_ignore_ascii_case("MiB") {
        1024 * 1024
    } else if unit.eq_ignore_ascii_case("GiB") {
        1024 * 1024 * 1024
    } else if unit.eq_ignore_ascii_case("B") || unit.eq_ignore_ascii_case("bytes") {
        1
    } else {
        return None;
    };
    number.checked_mul(multiplier)
}

/// 读取该卡在 uevent 中的 PCI 地址（`0000:00:02.0`）。
pub(crate) fn read_intel_pci_slot(card: &Path) -> Option<String> {
    if let Ok(uevent) = std::fs::read_to_string(card.join("device/uevent"))
        && let Some(slot) = uevent.lines().find_map(|line| {
            line.strip_prefix("PCI_SLOT_NAME=")
                .map(str::trim)
                .filter(|slot| !slot.is_empty())
        })
    {
        return Some(slot.to_ascii_lowercase());
    }
    std::fs::canonicalize(card.join("device"))
        .ok()?
        .file_name()?
        .to_str()
        .map(str::to_ascii_lowercase)
}

/// 同一 `drm-client-id` 在多个 fd 上的聚合值（显存取 max）。
#[derive(Debug, Clone, Default)]
struct ClientFdinfoAggregate {
    system_bytes: Option<u64>,
    vram_bytes: Option<u64>,
    engines_busy_ns: Vec<(gpu::EngineKind, u64)>,
}

impl ClientFdinfoAggregate {
    /// 合并同一客户端的另一份 fdinfo（显存/引擎均取 max，避免重复计数）。
    fn merge(&mut self, parsed: &ParsedFdinfo) {
        if let Some(bytes) = parsed.system_bytes {
            self.system_bytes = Some(self.system_bytes.map_or(bytes, |old| old.max(bytes)));
        }
        if let Some(bytes) = parsed.vram_bytes {
            self.vram_bytes = Some(self.vram_bytes.map_or(bytes, |old| old.max(bytes)));
        }
        for &(kind, busy_ns) in &parsed.engines_busy_ns {
            match self
                .engines_busy_ns
                .iter_mut()
                .find(|(existing, _)| *existing == kind)
            {
                Some((_, total)) => *total = (*total).max(busy_ns),
                None => self.engines_busy_ns.push((kind, busy_ns)),
            }
        }
    }
}

/// 当前可读的全部 DRM 客户端的聚合结果。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct DrmFdinfoAggregate {
    /// system 内存（字节）。
    pub system_bytes: u64,
    /// vram（字节）。
    pub vram_bytes: u64,
    /// 各引擎累计忙碌纳秒（按客户端求和）。
    pub engines_busy_ns: Vec<(gpu::EngineKind, u64)>,
}

/// 聚合当前用户可读的全部 DRM 客户端（按 `drm-client-id` 去重）。
///
/// 扫描 `<proc_root>/<pid>/fdinfo/*`；权限不足/进程退出/字段缺失全部静默跳过。
/// 同一客户端多个 fd 报告的是同一份累计值（显存与引擎），取 max 后按客户端求和。
pub(crate) fn scan_drm_fdinfo_in(proc_root: &Path, pci_slot: Option<&str>) -> DrmFdinfoAggregate {
    let mut aggregate = DrmFdinfoAggregate::default();
    let mut by_client: HashMap<u64, ClientFdinfoAggregate> = HashMap::new();
    let mut without_client: Vec<ClientFdinfoAggregate> = Vec::new();
    let Ok(processes) = std::fs::read_dir(proc_root) else {
        return aggregate;
    };
    for process in processes.flatten() {
        let pid = process.file_name();
        let Some(pid) = pid.to_str() else {
            continue;
        };
        if pid.is_empty() || !pid.chars().all(|ch| ch.is_ascii_digit()) {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(process.path().join("fdinfo")) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(text) = std::fs::read_to_string(entry.path()) else {
                continue;
            };
            let Some(parsed) = parse_fdinfo(&text) else {
                continue;
            };
            if let (Some(expected), Some(actual)) = (pci_slot, parsed.pci_slot.as_deref())
                && !expected.eq_ignore_ascii_case(actual)
            {
                continue;
            }
            match parsed.client_id {
                Some(client_id) => by_client.entry(client_id).or_default().merge(&parsed),
                None => {
                    without_client.push(ClientFdinfoAggregate::default());
                    if let Some(client) = without_client.last_mut() {
                        client.merge(&parsed);
                    }
                }
            }
        }
    }
    for client in by_client.values().chain(without_client.iter()) {
        aggregate.system_bytes = aggregate
            .system_bytes
            .saturating_add(client.system_bytes.unwrap_or(0));
        aggregate.vram_bytes = aggregate
            .vram_bytes
            .saturating_add(client.vram_bytes.unwrap_or(0));
        for &(kind, busy_ns) in &client.engines_busy_ns {
            match aggregate
                .engines_busy_ns
                .iter_mut()
                .find(|(existing, _)| *existing == kind)
            {
                Some((_, total)) => *total = total.saturating_add(busy_ns),
                None => aggregate.engines_busy_ns.push((kind, busy_ns)),
            }
        }
    }
    aggregate
}

/// 聚合真实 `/proc` 下的全部 DRM 客户端。
pub(crate) fn scan_drm_fdinfo(pci_slot: Option<&str>) -> DrmFdinfoAggregate {
    scan_drm_fdinfo_in(Path::new("/proc"), pci_slot)
}

/// 从 hwmon 读取功耗（`power1_average` / `power1_input`，微瓦 → 瓦）。
pub(crate) fn read_hwmon_power(card: &Path) -> Option<f64> {
    let entries = std::fs::read_dir(card.join("device/hwmon")).ok()?;
    for entry in entries.flatten() {
        for file in ["power1_average", "power1_input"] {
            let Some(value) = read_trimmed(entry.path().join(file)) else {
                continue;
            };
            if let Ok(microwatts) = value.parse::<f64>()
                && microwatts.is_finite()
                && microwatts >= 0.0
            {
                return Some(microwatts / 1_000_000.0);
            }
        }
    }
    None
}

/// 采样 Intel GPU：rc6 不可读时返回 `None`（UI 降级为不可用），不 panic。
///
/// 利用率来自两次 rc6 差分（首次 0）；共享显存来自 fdinfo 聚合，专用显存优先读
/// `device/mem_info_vram_used`（i915 dGPU），否则用 fdinfo 的 vram 汇总；iGPU 为 0。
fn sample_intel(card: &Path, name: &str) -> Option<GpuSnapshot> {
    let rc6_ms = read_intel_rc6(card)?;
    let now = Instant::now();
    let utilization_percent = update_intel_rc6(card, rc6_ms, now);
    let pci_slot = read_intel_pci_slot(card);
    let fdinfo = scan_drm_fdinfo(pci_slot.as_deref());
    let sysfs_vram_bytes = read_trimmed(card.join("device/mem_info_vram_used"))
        .and_then(|value| value.parse::<u64>().ok());
    Some(GpuSnapshot::Intel {
        name: name.to_owned(),
        utilization_percent,
        memory_shared_bytes: fdinfo.system_bytes,
        memory_dedicated_bytes: sysfs_vram_bytes.unwrap_or(fdinfo.vram_bytes),
        temperature_c: read_hwmon_temperature(card),
        power_watts: read_hwmon_power(card),
    })
}

pub(crate) fn read_trimmed(path: PathBuf) -> Option<String> {
    std::fs::read_to_string(path)
        .ok()
        .map(|text| text.trim().to_string())
}

// ---------------------------------------------------------------------------
// 磁盘
// ---------------------------------------------------------------------------

/// 磁盘容量快照（statvfs）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiskSnapshot {
    /// 总容量（字节）。
    pub total_bytes: u64,
    /// 全部可用块（含 root 保留，字节）。
    pub free_bytes: u64,
    /// 非特权用户可用（字节）。
    pub available_bytes: u64,
}

impl DiskSnapshot {
    /// 已用容量（`total - free`）。
    pub fn used_bytes(&self) -> u64 {
        self.total_bytes.saturating_sub(self.free_bytes)
    }

    /// 使用百分比（按已用/free 口径，0..=100）。
    pub fn usage_percent(&self) -> f64 {
        if self.total_bytes == 0 {
            return 0.0;
        }
        (self.used_bytes() as f64 / self.total_bytes as f64 * 100.0).clamp(0.0, 100.0)
    }
}

/// 读取指定路径所在分区的容量信息（`statvfs`）。
#[cfg(unix)]
pub fn disk_usage(path: impl AsRef<Path>) -> Result<DiskSnapshot, std::io::Error> {
    use std::os::unix::ffi::OsStrExt;

    let path = path.as_ref();
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "路径包含 NUL 字节"))?;
    // SAFETY: statvfs 写入由我们提供的、已初始化的缓冲区；C 字符串在调用期间存活。
    let mut buffer: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: 参数有效（c_path 以 NUL 结尾，buffer 可写）。
    let result = unsafe { libc::statvfs(c_path.as_ptr(), &mut buffer) };
    if result != 0 {
        return Err(std::io::Error::last_os_error());
    }
    let block_size = buffer.f_frsize as u64;
    Ok(DiskSnapshot {
        total_bytes: (buffer.f_blocks as u64).saturating_mul(block_size),
        free_bytes: (buffer.f_bfree as u64).saturating_mul(block_size),
        available_bytes: (buffer.f_bavail as u64).saturating_mul(block_size),
    })
}

/// Windows：`GetDiskFreeSpaceExW`。
#[cfg(windows)]
pub fn disk_usage(path: impl AsRef<Path>) -> Result<DiskSnapshot, std::io::Error> {
    windows_impl::disk_usage(path.as_ref())
}

/// 其它平台暂无容量查询实现。
#[cfg(not(any(unix, windows)))]
pub fn disk_usage(_path: impl AsRef<Path>) -> Result<DiskSnapshot, std::io::Error> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "当前平台未实现磁盘容量查询",
    ))
}

// ---------------------------------------------------------------------------
// 监控器
// ---------------------------------------------------------------------------

/// 把厂商中立的原生采样映射为 UI 现有的 [`GpuSnapshot`]。
///
/// 只映射性能监控页已展示的字段；`Metric` 的「不可用原因」暂不进入 UI
/// （后续统一数据模型时再展示）。Intel 的共享/专用显存分别来自
/// `shared_vram_used`（Linux fdinfo）与 `vram_used`（sysfs 专用显存）。
fn snapshot_from_reading(reading: &GpuReading) -> GpuSnapshot {
    let name = reading.name.clone();
    match reading.vendor {
        GpuVendor::Nvidia => GpuSnapshot::Nvidia {
            name,
            utilization_percent: reading.utilization.copied().unwrap_or(0.0),
            memory_used_bytes: reading.vram_used.copied().unwrap_or(0),
            memory_total_bytes: reading.vram_total.copied().unwrap_or(0),
            temperature_c: reading.temperature_c.copied(),
            power_watts: reading.power_watts.copied(),
        },
        GpuVendor::Amd => GpuSnapshot::Amd {
            name,
            busy_percent: reading.utilization.copied().unwrap_or(0.0),
            vram_used_bytes: reading.vram_used.copied(),
            vram_total_bytes: reading.vram_total.copied(),
            temperature_c: reading.temperature_c.copied(),
        },
        GpuVendor::Intel => GpuSnapshot::Intel {
            name,
            utilization_percent: reading.utilization.copied().unwrap_or(0.0),
            // Linux fdinfo 提供共享内存占用；Windows PDH 未接入该指标（Unsupported → 0）。
            memory_shared_bytes: reading.shared_vram_used.copied().unwrap_or(0),
            memory_dedicated_bytes: reading.vram_used.copied().unwrap_or(0),
            temperature_c: reading.temperature_c.copied(),
            power_watts: reading.power_watts.copied(),
        },
        // 其它厂商暂不进入 UI 的 GPU 卡片（保留位置以对齐枚举序号）。
        GpuVendor::Other => GpuSnapshot::Unavailable,
    }
}

/// 从原生采样提取逐引擎占用（与 `gpus` 一一对应；无数据时为空的内部列表）。
///
/// Windows PDH 与 Linux fdinfo 按固定顺序填充 `EngineKind`；空列表让 UI 隐藏该区块。
fn engine_rows(readings: &[GpuReading]) -> Vec<Vec<gpu::EngineUsage>> {
    readings
        .iter()
        .map(|reading| reading.engines.clone())
        .collect()
}

/// 一次系统采样（标题栏/性能监控页每秒刷新）。
#[derive(Debug, Clone, PartialEq)]
pub struct SystemSample {
    /// CPU。
    pub cpu: CpuSnapshot,
    /// 内存。
    pub mem: MemSnapshot,
    /// 默认 GPU（等于 `gpus` 第一项；不可用时为 Unavailable）。
    pub gpu: GpuSnapshot,
    /// 全部 GPU 的本次采样（原生平台按枚举顺序；无原生实现时为单元素）。
    pub gpus: Vec<GpuSnapshot>,
    /// 与 `gpus` 一一对应的逐引擎占用；空 = 当前平台/本次采样无逐引擎数据。
    pub gpu_engines: Vec<Vec<crate::gpu::EngineUsage>>,
    /// CPU 物理核心拓扑（SMT 兄弟线程分组；无拓扑时每逻辑核心独立一组）。
    pub cpu_topology: CpuTopology,
}

/// 进程 CPU 差分用的上次状态。
#[derive(Debug, Clone, Copy)]
struct ProcessCpuState {
    ticks: u64,
    total_ticks: u64,
}

/// 系统监控器：持有上次 CPU 采样做差分，并缓存 GPU 后端/原生采样器。
#[derive(Debug)]
pub struct Monitor {
    previous_cpu: Option<CpuTimes>,
    gpu_backend: GpuBackend,
    gpu_sampler: Option<gpu::GpuSampler>,
    previous_process: HashMap<u32, ProcessCpuState>,
    /// 逐进程 GPU 采样器（Windows PDH；其它平台构造返回 `None`）。
    process_gpu: Option<(u32, gpu::ProcessGpuSampler)>,
    /// 构造时探测并缓存的 CPU 物理核心拓扑（每 tick 只克隆，不重读 sysfs/Win32）。
    cpu_topology: CpuTopology,
}

impl Default for Monitor {
    fn default() -> Self {
        Self::new()
    }
}

impl Monitor {
    /// 新建监控器（Windows/Linux 初始化原生 GPU 采样器；其它平台探测旧后端）。
    pub fn new() -> Self {
        let gpu_sampler = gpu::GpuSampler::new();
        // 原生采样器可用时不再探测旧 nvidia-smi/sysfs 后端。
        let gpu_backend = if gpu_sampler.is_some() {
            GpuBackend::Unavailable
        } else {
            GpuSnapshot::detect()
        };
        Self {
            previous_cpu: None,
            gpu_backend,
            gpu_sampler,
            previous_process: HashMap::new(),
            process_gpu: None,
            cpu_topology: detect_cpu_topology(),
        }
    }

    /// 已探测到的 GPU 后端（UI 可显示"不可用"原因）。
    pub fn gpu_backend(&self) -> &GpuBackend {
        &self.gpu_backend
    }

    /// 采样一次系统状态（首次调用 CPU 占用为 0，第二次起为真实差分）。
    pub fn sample(&mut self) -> SystemSample {
        let current = read_proc_stat();
        let cpu = match self.previous_cpu.as_ref() {
            Some(previous) => compute_cpu_usage(previous, &current),
            None => CpuSnapshot {
                per_core: current
                    .cores
                    .iter()
                    .enumerate()
                    .map(|(index, _)| CoreUsage {
                        index,
                        usage_percent: 0.0,
                    })
                    .collect(),
                total: 0.0,
                timestamp: Instant::now(),
            },
        };
        self.previous_cpu = Some(current);
        // 原生采样器按枚举顺序一次采全部卡；仅无原生实现的平台走旧单卡后端。
        let (gpus, gpu_engines): (Vec<GpuSnapshot>, Vec<Vec<gpu::EngineUsage>>) =
            match self.gpu_sampler.as_mut() {
                Some(sampler) => {
                    let readings = sampler.sample();
                    (
                        readings.iter().map(snapshot_from_reading).collect(),
                        engine_rows(&readings),
                    )
                }
                None => (
                    vec![GpuSnapshot::sample(&self.gpu_backend)],
                    vec![Vec::new()],
                ),
            };
        let gpu = gpus.first().cloned().unwrap_or(GpuSnapshot::Unavailable);
        SystemSample {
            cpu,
            mem: read_meminfo(),
            gpu,
            gpus,
            gpu_engines,
            cpu_topology: self.cpu_topology.clone(),
        }
    }

    /// 采样指定进程；进程不存在返回 `None`。
    ///
    /// 首次采样该 pid 的 CPU 为 0；之后按「进程 tick 增量 / 系统 tick 增量」计算，
    /// 乘以逻辑核心数使单核满载 ≈ 100%（与 top 口径一致）。
    pub fn sample_process(&mut self, pid: u32) -> Option<ProcessSnapshot> {
        let stat = read_proc_pid_stat(pid)?;
        let status = read_proc_status(pid).unwrap_or_default();
        let system = read_proc_stat();
        let ticks = stat.utime_ticks + stat.stime_ticks;
        let total_ticks = system.total.total_ticks;
        let core_count = system.cores.len().max(1) as f64;
        let cpu_percent = match self.previous_process.get(&pid) {
            Some(previous) => {
                let delta_total = total_ticks.saturating_sub(previous.total_ticks);
                let delta_process = ticks.saturating_sub(previous.ticks);
                if delta_total == 0 {
                    0.0
                } else {
                    (delta_process as f64 / delta_total as f64) * 100.0 * core_count
                }
            }
            None => 0.0,
        };
        self.previous_process
            .insert(pid, ProcessCpuState { ticks, total_ticks });
        // 清理已退出进程的差分状态，避免长期运行内存增长。
        self.previous_process.retain(|existing_pid, _| {
            *existing_pid == pid || read_proc_pid_stat(*existing_pid).is_some()
        });
        Some(ProcessSnapshot {
            pid,
            cpu_percent,
            rss_bytes: if status.rss_bytes > 0 {
                status.rss_bytes
            } else {
                stat.rss_pages.saturating_mul(page_size())
            },
            commit_bytes: if status.vm_size_bytes > 0 {
                status.vm_size_bytes
            } else {
                stat.vsize_bytes
            },
            gpu_percent: self.sample_process_gpu(pid),
        })
    }

    /// 采样指定 pid 的 GPU 占用。
    ///
    /// Windows 用常驻的 per-pid PDH 查询（首次调用建立查询，首拍只建立速率基线）；
    /// 其它平台 [`gpu::ProcessGpuSampler::new`] 返回 `None`，即始终无样本 → N/A。
    /// 同一 `Monitor` 换 pid 时重建查询，避免把旧查询的基线算到新进程上。
    fn sample_process_gpu(&mut self, pid: u32) -> Option<f32> {
        if let Some((sampled_pid, sampler)) = self.process_gpu.as_mut()
            && *sampled_pid == pid
        {
            return sampler.sample();
        }
        let mut sampler = gpu::ProcessGpuSampler::new(pid)?;
        let first = sampler.sample();
        self.process_gpu = Some((pid, sampler));
        first
    }

    /// 读取指定路径所在分区容量（失败返回 None，不阻塞监控循环）。
    pub fn sample_disk(&self, path: impl AsRef<Path>) -> Option<DiskSnapshot> {
        disk_usage(path).ok()
    }
}

fn read_proc_stat() -> CpuTimes {
    #[cfg(windows)]
    {
        windows_impl::cpu_times()
    }
    #[cfg(not(windows))]
    {
        std::fs::read_to_string("/proc/stat")
            .map(|text| parse_proc_stat(&text))
            .unwrap_or_default()
    }
}

pub(crate) fn read_meminfo() -> MemSnapshot {
    #[cfg(windows)]
    {
        windows_impl::mem_snapshot()
    }
    #[cfg(not(windows))]
    {
        std::fs::read_to_string("/proc/meminfo")
            .map(|text| parse_meminfo(&text))
            .unwrap_or_default()
    }
}

fn read_proc_pid_stat(pid: u32) -> Option<ProcPidStat> {
    #[cfg(windows)]
    {
        windows_impl::process_stat(pid)
    }
    #[cfg(not(windows))]
    {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .ok()
            .and_then(|text| parse_proc_pid_stat(&text))
    }
}

pub(crate) fn read_proc_status(pid: u32) -> Option<ProcStatus> {
    #[cfg(windows)]
    {
        windows_impl::process_status(pid)
    }
    #[cfg(not(windows))]
    {
        std::fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()
            .map(|text| parse_proc_status(&text))
    }
}

// ---------------------------------------------------------------------------
// 单元测试（纯解析，不依赖真实硬件）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nvidia_smi_parses_normal_and_na_lines() {
        let snapshot = parse_nvidia_smi("NVIDIA GeForce RTX 3060, 35, 1024, 12288, 55, 110.5\n")
            .expect("应解析 NVIDIA 行");
        match snapshot {
            GpuSnapshot::Nvidia {
                name,
                utilization_percent,
                memory_used_bytes,
                memory_total_bytes,
                temperature_c,
                power_watts,
            } => {
                assert_eq!(name, "NVIDIA GeForce RTX 3060");
                assert!((utilization_percent - 35.0).abs() < 1e-9);
                assert_eq!(memory_used_bytes, 1024 * 1024 * 1024);
                assert_eq!(memory_total_bytes, 12288 * 1024 * 1024);
                assert_eq!(temperature_c, Some(55.0));
                assert_eq!(power_watts, Some(110.5));
            }
            other => panic!("应为 Nvidia 快照，实际 {other:?}"),
        }

        let snapshot =
            parse_nvidia_smi("NVIDIA A100, [N/A], 0, 40960, [N/A], [N/A]").expect("未知指标降级");
        match snapshot {
            GpuSnapshot::Nvidia {
                temperature_c,
                power_watts,
                ..
            } => {
                assert_eq!(temperature_c, None);
                assert_eq!(power_watts, None);
            }
            other => panic!("应为 Nvidia 快照，实际 {other:?}"),
        }

        assert!(parse_nvidia_smi("").is_none());
        assert!(parse_nvidia_smi("垃圾输出").is_none());
        assert!(!GpuSnapshot::Unavailable.is_available());
    }

    #[test]
    fn nvidia_gpu_list_parses_indices_and_skips_invalid_rows() {
        let devices = parse_nvidia_smi_gpu_list(
            "0, NVIDIA GeForce RTX 3060\n\
             1, NVIDIA GeForce RTX 4090\n\
             \n\
             x, bad index\n\
             2, [N/A]\n",
        );
        assert_eq!(
            devices,
            vec![
                (0, "NVIDIA GeForce RTX 3060".to_owned()),
                (1, "NVIDIA GeForce RTX 4090".to_owned()),
            ]
        );
        assert!(parse_nvidia_smi_gpu_list("").is_empty());
    }

    #[test]
    fn gpu_device_identity_uses_index_and_sysfs_card() {
        let first = GpuDevice::nvidia("NVIDIA GeForce RTX 3060", "/usr/bin/nvidia-smi", 0);
        let second = GpuDevice::nvidia("NVIDIA GeForce RTX 3060", "/usr/bin/nvidia-smi", 1);
        assert!(!first.same_device(&second), "同名不同索引不能视为同一块卡");
        assert!(first.same_device(&first));

        let card0 = GpuDevice {
            name: "AMD Radeon RX 7900 XTX".to_owned(),
            backend: GpuBackend::Amd {
                card: PathBuf::from("/sys/class/drm/card0"),
                name: "AMD Radeon RX 7900 XTX".to_owned(),
            },
            nvidia_index: None,
        };
        let card1 = GpuDevice {
            name: "AMD Radeon RX 7900 XTX".to_owned(),
            backend: GpuBackend::Amd {
                card: PathBuf::from("/sys/class/drm/card1"),
                name: "AMD Radeon RX 7900 XTX".to_owned(),
            },
            nvidia_index: None,
        };
        assert!(
            !card0.same_device(&card1),
            "同名不同 sysfs card 不能视为同一块卡"
        );
        assert!(card0.same_device(&card0));
        assert!(!card0.same_device(&first), "不同后端不能视为同一块卡");
    }

    #[test]
    fn detect_falls_back_to_amd_when_nvidia_sampling_fails() {
        let nvidia = GpuDevice::nvidia("NVIDIA GeForce RTX 3060", "/missing/nvidia-smi", 0);
        let amd_backend = GpuBackend::Amd {
            card: PathBuf::from("/sys/class/drm/card0"),
            name: "AMD Radeon RX 7900 XTX".to_owned(),
        };
        let amd = GpuDevice {
            name: "AMD Radeon RX 7900 XTX".to_owned(),
            backend: amd_backend.clone(),
            nvidia_index: None,
        };
        let devices = vec![nvidia.clone(), amd];

        // N 卡列表能列出（设备在列表里）但完整采样失败 → 回退 AMD。
        assert_eq!(detect_backend(&devices, |_| false), amd_backend);
        // 完整采样成功 → NVIDIA 优先。
        assert_eq!(detect_backend(&devices, |_| true), nvidia.backend);
        // 只有 N 卡且采样失败 → 不可用。
        assert_eq!(
            detect_backend(std::slice::from_ref(&nvidia), |_| false),
            GpuBackend::Unavailable
        );
        assert_eq!(detect_backend(&[], |_| true), GpuBackend::Unavailable);
    }

    #[test]
    fn cpuinfo_model_name_and_single_linux_group() {
        let cpuinfo = "\
processor\t: 0
model name\t: Intel(R) Core(TM) Ultra 5 125H
processor\t: 1
model name\t: Intel(R) Core(TM) Ultra 5 125H
";
        assert_eq!(
            parse_cpuinfo_model_name(cpuinfo).as_deref(),
            Some("Intel(R) Core(TM) Ultra 5 125H")
        );
        let groups = cpu_groups_from_parts(Some("Intel(R) Core(TM) Ultra 5 125H"), 18);
        assert_eq!(groups.len(), 1);
        assert_eq!(groups[0].name, "Intel(R) Core(TM) Ultra 5 125H");
        assert_eq!(groups[0].start_core, 0);
        assert_eq!(groups[0].core_count, 18);

        // 无型号/0 核时仍有单组，名称与核心数使用安全回退。
        let fallback = cpu_groups_from_parts(None, 0);
        assert_eq!(fallback[0].name, "处理器组 0");
        assert_eq!(fallback[0].core_count, 1);
    }

    #[test]
    fn cpulist_parser_handles_single_ranges_and_rejects_garbage() {
        assert_eq!(parse_cpu_list("0"), Some(vec![0]));
        assert_eq!(parse_cpu_list("0,6"), Some(vec![0, 6]));
        assert_eq!(parse_cpu_list("0-3,8-9"), Some(vec![0, 1, 2, 3, 8, 9]));
        assert_eq!(parse_cpu_list(" 6 , 0, 0-1 "), Some(vec![0, 1, 6]));
        assert_eq!(parse_cpu_list(""), None);
        assert_eq!(parse_cpu_list("0,,1"), None);
        assert_eq!(parse_cpu_list("3-1"), None);
        assert_eq!(parse_cpu_list("abc"), None);
        assert_eq!(parse_cpu_list("0-999999"), None);
    }

    #[test]
    fn topology_from_sibling_groups_normalizes_overlaps_and_fills_missing_cores() {
        let topology =
            CpuTopology::from_sibling_groups(&[vec![6, 0], vec![1, 7], vec![0, 6]], 8, true);
        assert!(topology.detected);
        let groups: Vec<Vec<usize>> = topology
            .physical_cores
            .iter()
            .map(|core| core.logical_cores.clone())
            .collect();
        assert_eq!(
            groups,
            vec![vec![0, 6], vec![1, 7], vec![2], vec![3], vec![4], vec![5]]
        );
        for (order, core) in topology.physical_cores.iter().enumerate() {
            assert_eq!(core.order, order);
        }
        assert_eq!(topology.siblings_of(6), Some([0, 6].as_slice()));
        assert!(topology.has_smt_sibling(0));
        assert!(!topology.has_smt_sibling(2));
        assert_eq!(topology.group_of(99), None);

        // 重叠分组：先到先得，同一逻辑核心不会出现在两个物理核心。
        let overlap = CpuTopology::from_sibling_groups(&[vec![2, 0], vec![1, 2]], 3, true);
        assert_eq!(
            overlap
                .physical_cores
                .iter()
                .map(|core| core.logical_cores.clone())
                .collect::<Vec<_>>(),
            vec![vec![0, 2], vec![1]]
        );

        // 空分组 → 逻辑核心独立降级拓扑。
        let fallback = CpuTopology::from_sibling_groups(&[], 4, true);
        assert!(!fallback.detected);
        assert_eq!(fallback.physical_cores.len(), 4);
        assert!(
            fallback
                .physical_cores
                .iter()
                .all(|core| core.logical_cores.len() == 1)
        );
        assert!(!CpuTopology::logical_fallback(2).detected);
    }

    #[test]
    fn linux_topology_reads_thread_siblings_from_fake_sysfs() {
        let root = unique_temp_dir("topology");
        write_file(&root.join("cpu0/topology/thread_siblings_list"), "0,6\n");
        write_file(&root.join("cpu6/topology/thread_siblings_list"), "0,6\n");
        write_file(&root.join("cpu1/topology/thread_siblings_list"), "1,7\n");
        write_file(&root.join("cpu7/topology/thread_siblings_list"), "1,7\n");
        write_file(&root.join("cpu2/topology/thread_siblings_list"), "2\n");
        // 非 CPU 目录与坏内容应被忽略。
        std::fs::create_dir_all(root.join("cpufreq")).expect("cpufreq 目录");
        write_file(&root.join("cpu3/topology/thread_siblings_list"), "bad\n");

        let topology = detect_linux_topology_in(&root, 4);
        assert!(topology.detected);
        assert_eq!(
            topology
                .physical_cores
                .iter()
                .map(|core| core.logical_cores.clone())
                .collect::<Vec<_>>(),
            vec![vec![0], vec![1], vec![2], vec![3]],
            "超出逻辑核数的兄弟线程被过滤；未覆盖核心补单核组"
        );

        let full = detect_linux_topology_in(&root, 8);
        assert!(full.detected);
        assert_eq!(full.siblings_of(0), Some([0, 6].as_slice()));
        assert_eq!(full.siblings_of(1), Some([1, 7].as_slice()));
        assert_eq!(full.siblings_of(2), Some([2].as_slice()));
        assert_eq!(full.physical_cores.len(), 6);

        // 缺 topology 文件 → 逻辑核独立组降级。
        let empty = unique_temp_dir("topology-empty");
        let fallback = detect_linux_topology_in(&empty, 4);
        assert!(!fallback.detected);
        assert_eq!(fallback.physical_cores.len(), 4);
        let _ = std::fs::remove_dir_all(root);
        let _ = std::fs::remove_dir_all(empty);
    }

    #[cfg(any(windows, test))]
    fn windows_core_record(masks: &[(u16, u64)]) -> Vec<u8> {
        let affinity_size = std::mem::size_of::<usize>() + 8;
        let size = 32 + masks.len() * affinity_size;
        let mut record = vec![0u8; size];
        record[0..4].copy_from_slice(&0i32.to_le_bytes());
        record[4..8].copy_from_slice(&(size as u32).to_le_bytes());
        record[30..32].copy_from_slice(&(masks.len() as u16).to_le_bytes());
        for (index, (group, mask)) in masks.iter().enumerate() {
            let base = 32 + index * affinity_size;
            if std::mem::size_of::<usize>() == 8 {
                record[base..base + 8].copy_from_slice(&mask.to_le_bytes());
            } else {
                record[base..base + 4].copy_from_slice(&(*mask as u32).to_le_bytes());
            }
            let group_base = base + std::mem::size_of::<usize>();
            record[group_base..group_base + 2].copy_from_slice(&group.to_le_bytes());
        }
        record
    }

    #[test]
    fn windows_processor_core_info_parser_groups_smt_siblings() {
        let mut buffer = windows_core_record(&[(0, 0b101)]);
        buffer.extend(windows_core_record(&[(0, 0b010)]));
        assert_eq!(
            parse_windows_processor_core_info(&buffer),
            vec![vec![0, 2], vec![1]]
        );

        // 多处理器组按 (group, bit) 压缩为连续逻辑序号。
        let mut multi = windows_core_record(&[(0, 0b1), (1, 0b1)]);
        multi.extend(windows_core_record(&[(0, 0b10)]));
        assert_eq!(
            parse_windows_processor_core_info(&multi),
            vec![vec![0, 2], vec![1]]
        );

        // 截断/垃圾缓冲区不 panic，返回能解析的部分或空。
        assert!(parse_windows_processor_core_info(&[]).is_empty());
        assert!(parse_windows_processor_core_info(&[0u8; 7]).is_empty());
        assert!(
            parse_windows_processor_core_info(&[0u8; 32])
                .iter()
                .all(Vec::is_empty)
        );
        let mut truncated = windows_core_record(&[(0, 0b1)]);
        truncated.truncate(40);
        assert!(parse_windows_processor_core_info(&truncated).is_empty());
    }

    #[test]
    fn monitor_sample_includes_topology_covering_every_logical_core() {
        let mut monitor = Monitor::new();
        let sample = monitor.sample();
        let core_count = sample.cpu.per_core.len();
        if sample.cpu_topology.detected {
            assert!(
                sample
                    .cpu_topology
                    .physical_cores
                    .iter()
                    .any(|core| core.logical_cores.len() > 1)
                    || core_count <= 1
                    || sample.cpu_topology.physical_cores.len() == core_count,
                "真实拓扑应规范化：{sample:?}"
            );
        } else {
            assert_eq!(sample.cpu_topology.physical_cores.len(), core_count);
        }
        let mut seen = vec![false; core_count];
        for group in &sample.cpu_topology.physical_cores {
            assert!(!group.logical_cores.is_empty());
            for logical in &group.logical_cores {
                if let Some(slot) = seen.get_mut(*logical) {
                    assert!(!*slot, "逻辑核心 {logical} 不应出现在多个物理核心组");
                    *slot = true;
                }
            }
        }
        assert!(
            seen.iter().all(|covered| *covered),
            "topology 应覆盖全部逻辑核心: {sample:?}"
        );
    }

    #[test]
    fn drm_card_names_exclude_connectors() {
        assert!(is_drm_card_name("card0"));
        assert!(is_drm_card_name("card12"));
        assert!(!is_drm_card_name("card1-DP-1"));
        assert!(!is_drm_card_name("renderD128"));
        assert!(!is_drm_card_name("card"));
    }

    #[test]
    fn meminfo_without_available_estimates_it() {
        let text = "\
MemTotal: 1000 kB
MemFree: 200 kB
Buffers: 50 kB
Cached: 250 kB
SReclaimable: 100 kB
";
        let mem = parse_meminfo(text);
        assert_eq!(mem.total_bytes, 1000 * 1024);
        assert_eq!(mem.available_bytes, (200 + 50 + 250 + 100) * 1024);
    }

    #[test]
    fn proc_status_parses_vm_hwm_and_missing_field_is_none() {
        let status = parse_proc_status("VmHWM:\t  2048 kB\nVmRSS:\t  1024 kB\n");
        assert_eq!(status.peak_rss_bytes, Some(2048 * 1024));
        assert_eq!(status.rss_bytes, 1024 * 1024);
        // 字段缺失时不把 0 当作已知峰值。
        assert_eq!(parse_proc_status("VmRSS:\t100 kB\n").peak_rss_bytes, None);
        // 畸形行跳过，不 panic 也不产生伪值。
        assert_eq!(
            parse_proc_status("VmHWM: not-a-number kB\n").peak_rss_bytes,
            None
        );
        // 极大值按 saturating_mul 饱和，不溢出。
        assert_eq!(
            parse_proc_status("VmHWM: 18446744073709551615 kB\n").peak_rss_bytes,
            Some(u64::MAX)
        );
    }

    #[test]
    fn proc_stat_ignores_other_lines() {
        let times =
            parse_proc_stat("cpu 1 2 3 4 5 6 7 8 9 10\ncpu0 1 2 3 4 5 6 7 8\nintr 1 2 3\nctxt 4\n");
        assert_eq!(times.total.total_ticks, 36);
        assert_eq!(times.total.idle_ticks, 9);
        assert_eq!(times.cores.len(), 1);
    }

    #[test]
    fn disk_snapshot_math() {
        let disk = DiskSnapshot {
            total_bytes: 1000,
            free_bytes: 400,
            available_bytes: 300,
        };
        assert_eq!(disk.used_bytes(), 600);
        assert!((disk.usage_percent() - 60.0).abs() < 1e-9);
        assert_eq!(DiskSnapshot::default().usage_percent(), 0.0);
    }

    // -- Intel GPU ---------------------------------------------------------

    fn unique_temp_dir(label: &str) -> PathBuf {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-intel-{label}-{}-{stamp}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).expect("创建临时目录");
        root
    }

    fn write_file(path: &Path, contents: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("创建父目录");
        }
        std::fs::write(path, contents).expect("写入测试文件");
    }

    fn fake_intel_card(
        root: &Path,
        name: &str,
        vendor: &str,
        device_id: &str,
        driver: &str,
        rc6_ms: Option<u64>,
        render_node: bool,
    ) -> PathBuf {
        let card = root.join(name);
        write_file(&card.join("device/vendor"), vendor);
        write_file(&card.join("device/device"), device_id);
        write_file(
            &card.join("device/uevent"),
            &format!("DRIVER={driver}\nPCI_SLOT_NAME=0000:00:02.0\n"),
        );
        if render_node {
            std::fs::create_dir_all(card.join("device/drm/renderD128"))
                .expect("创建 render 节点目录");
        }
        if let Some(rc6_ms) = rc6_ms {
            write_file(&card.join("gt/gt0/rc6_residency_ms"), &rc6_ms.to_string());
        }
        card
    }

    #[test]
    fn pci_ids_reads_device_name_and_ignores_subsystems() {
        let root = unique_temp_dir("pci-ids");
        let ids = root.join("pci.ids");
        write_file(
            &ids,
            "8086  Intel Corporation\n\
             \t7d55  Meteor Lake-P [Intel Arc Graphics]\n\
             \t\t1ee7 204d  Subsystem for 7d55\n\
             \t7d60  Another Intel GPU\n\
             1002  Advanced Micro Devices, Inc.\n\
             \t744c  Navi 31 [Radeon RX 7900 XT]\n",
        );
        assert_eq!(
            read_pci_gpu_name(&ids, 0x8086, 0x7d55).as_deref(),
            Some("Meteor Lake-P [Intel Arc Graphics]")
        );
        assert_eq!(
            read_pci_gpu_name(&ids, 0x8086, 0x7d60).as_deref(),
            Some("Another Intel GPU")
        );
        assert!(read_pci_gpu_name(&ids, 0x1002, 0x7d55).is_none());
        assert!(read_pci_gpu_name(&ids, 0x8086, 0x744c).is_none());
        assert!(read_pci_gpu_name(&root.join("missing.ids"), 0x8086, 0x7d55).is_none());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn detect_intel_cards_in_fake_sysfs_prefers_render_and_skips_other_vendors() {
        let root = unique_temp_dir("detect");
        let ids = root.join("pci.ids");
        write_file(
            &ids,
            "8086  Intel Corporation\n\
             \t7d55  Meteor Lake-P [Intel Arc Graphics]\n\
             \t7d60  Another Intel GPU\n\
             1002  Advanced Micro Devices, Inc.\n\
             \t744c  Navi 31\n",
        );
        // 没有 render 节点的 i915 卡排在后面。
        fake_intel_card(&root, "card0", "0x8086", "0x7d55", "i915", Some(1), false);
        // 有 render 节点的 xe 卡应排第一。
        fake_intel_card(&root, "card2", "0x8086", "0x7d60", "xe", Some(2), true);
        // 非 Intel 卡与连接器目录应被忽略。
        fake_intel_card(&root, "card3", "0x1002", "0x744c", "amdgpu", None, true);
        std::fs::create_dir_all(root.join("card2-DP-1")).expect("连接器目录");

        let cards = detect_intel_cards_with_ids(&root, Some(&ids));
        assert_eq!(cards.len(), 2, "{cards:?}");
        assert_eq!(cards[0].card, root.join("card2"));
        assert_eq!(cards[0].driver, "xe");
        assert_eq!(cards[0].name, "Another Intel GPU");
        assert_eq!(cards[1].card, root.join("card0"));
        assert_eq!(cards[1].name, "Meteor Lake-P [Intel Arc Graphics]");

        // pci.ids 缺失 → 明确回退，不编造型号。
        let fallback = detect_intel_cards_with_ids(&root, None);
        assert!(
            fallback
                .iter()
                .all(|card| card.name.starts_with("Intel 显卡（"))
        );
        assert!(
            fallback
                .iter()
                .any(|card| card.name == "Intel 显卡（i915）")
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[cfg(unix)]
    #[test]
    fn detect_intel_deduplicates_multiple_card_nodes_for_same_device() {
        let root = unique_temp_dir("dedupe");
        let ids = root.join("pci.ids");
        write_file(
            &ids,
            "8086  Intel Corporation\n\t7d55  Meteor Lake-P [Intel Arc Graphics]\n",
        );
        let card0 = fake_intel_card(&root, "card0", "0x8086", "0x7d55", "i915", Some(1), true);
        std::os::unix::fs::symlink(&card0, root.join("card1")).expect("创建 card1 符号链接");
        let cards = detect_intel_cards_with_ids(&root, Some(&ids));
        assert_eq!(cards.len(), 1, "同一 PCI 设备的 card0/card1 只应列一次");
        assert_eq!(
            std::fs::canonicalize(&cards[0].card).expect("canonicalize card"),
            std::fs::canonicalize(&card0).expect("canonicalize card0")
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn intel_rc6_usage_math_clamps_and_degrades() {
        let start = Instant::now();
        let second = start + std::time::Duration::from_secs(1);
        assert_eq!(
            parse_intel_rc6_usage(1_000, 1_250, start, second),
            Some(75.0)
        );
        assert_eq!(
            parse_intel_rc6_usage(1_000, 1_000, start, second),
            Some(100.0)
        );
        assert_eq!(
            parse_intel_rc6_usage(1_000, 2_000, start, second),
            Some(0.0)
        );
        // 计数回绕/未前进/墙钟没走 → None，调用方降级为 0。
        assert_eq!(parse_intel_rc6_usage(2_000, 1_000, start, second), None);
        assert_eq!(parse_intel_rc6_usage(1_000, 1_250, start, start), None);
        assert_eq!(
            parse_intel_rc6_usage(1_000, 3_000, start, second),
            Some(0.0)
        );
    }

    #[test]
    fn fdinfo_memory_parses_old_and_new_fields_in_bytes() {
        let old = "\
drm-driver:\ti915
drm-client-id:\t42
drm-pdev:\t0000:00:02.0
drm-memory-system:\t1024 KiB
drm-memory-vram:\t512 KiB
";
        let memory = parse_fdinfo_gpu_memory(old).expect("应解析旧字段");
        assert_eq!(memory.client_id, Some(42));
        assert_eq!(memory.pci_slot.as_deref(), Some("0000:00:02.0"));
        assert_eq!(memory.system_bytes, 1024 * 1024);
        assert_eq!(memory.vram_bytes, 512 * 1024);

        let new = "\
drm-client-id: 7
drm-total-system: 2 MiB
drm-total-vram: 1 GiB
";
        let memory = parse_fdinfo_gpu_memory(new).expect("应解析新字段");
        assert_eq!(memory.system_bytes, 2 * 1024 * 1024);
        assert_eq!(memory.vram_bytes, 1024 * 1024 * 1024);

        // 没有显存行 → 不参与聚合；有 0 值显存行 → 有效客户端。
        assert!(parse_fdinfo_gpu_memory("drm-driver:\ti915\n").is_none());
        let zero = parse_fdinfo_gpu_memory("drm-memory-system: 0 KiB\n").expect("0 值有效");
        assert_eq!(zero.system_bytes, 0);
        assert_eq!(zero.vram_bytes, 0);
    }

    #[test]
    fn fdinfo_engine_busy_is_parsed_and_unknown_engines_kept_as_other() {
        let text = "\
drm-client-id: 9
drm-pdev: 0000:00:02.0
drm-engine-render: 123 ns
drm-engine-copy: 0 ns
drm-engine-video: 5 ns
drm-engine-video-enhance: 6 ns
drm-engine-video-encode: 8 ns
drm-engine-compute: 7 ns
drm-engine-capacity-render: 1
drm-engine-foo: 42 ns
drm-memory-system: 1 KiB
";
        let parsed = parse_fdinfo(text).expect("应解析 fdinfo");
        assert_eq!(parsed.client_id, Some(9));
        assert_eq!(parsed.pci_slot.as_deref(), Some("0000:00:02.0"));
        let busy = |kind| {
            parsed
                .engines_busy_ns
                .iter()
                .find(|(existing, _)| *existing == kind)
                .map(|(_, value)| *value)
        };
        assert_eq!(busy(gpu::EngineKind::ThreeD), Some(123));
        assert_eq!(busy(gpu::EngineKind::Copy), Some(0));
        assert_eq!(busy(gpu::EngineKind::VideoDecode), Some(5));
        // i915/xe 的 video-enhance 是 VEBOX（视频增强），不是编码引擎。
        assert_eq!(busy(gpu::EngineKind::VideoEnhance), Some(6));
        // 只有显式 video-encode 键才算独立编码引擎。
        assert_eq!(busy(gpu::EngineKind::VideoEncode), Some(8));
        assert_eq!(busy(gpu::EngineKind::Compute), Some(7));
        assert_eq!(busy(gpu::EngineKind::Other), Some(42));
        // `drm-engine-capacity-*` 没有 ns 单位，不应被当成忙碌计数。
        assert!(
            !parsed
                .engines_busy_ns
                .iter()
                .any(|(kind, value)| *kind == gpu::EngineKind::Other && *value == 1)
        );
        // 只有引擎行的 fdinfo 不满足旧显存 API 的语义。
        assert!(parse_fdinfo_gpu_memory("drm-engine-render: 1 ns\n").is_none());
    }

    #[test]
    fn drm_fdinfo_scan_dedupes_clients_and_filters_pci_slot() {
        let root = unique_temp_dir("fdinfo-scan");
        // 同一客户端两个 fd 报告同一份总量 → 取 max 后只算一次。
        write_file(
            &root.join("100/fdinfo/3"),
            "drm-client-id: 1\ndrm-pdev: 0000:00:02.0\ndrm-memory-system: 1 MiB\ndrm-engine-render: 100 ns\n",
        );
        write_file(
            &root.join("100/fdinfo/4"),
            "drm-client-id: 1\ndrm-pdev: 0000:00:02.0\ndrm-memory-system: 1 MiB\ndrm-engine-render: 100 ns\n",
        );
        write_file(
            &root.join("200/fdinfo/5"),
            "drm-client-id: 2\ndrm-pdev: 0000:00:02.0\ndrm-memory-system: 2 MiB\ndrm-engine-render: 50 ns\n",
        );
        // 另一块 GPU 的客户端：按 drm-pdev 过滤时不计入。
        write_file(
            &root.join("300/fdinfo/6"),
            "drm-client-id: 3\ndrm-pdev: 0000:01:00.0\ndrm-memory-system: 4 MiB\n",
        );
        // 非数字 pid 目录应跳过。
        write_file(
            &root.join("not-a-pid/fdinfo/7"),
            "drm-client-id: 4\ndrm-memory-system: 8 MiB\n",
        );

        let filtered = scan_drm_fdinfo_in(&root, Some("0000:00:02.0"));
        assert_eq!(filtered.system_bytes, 3 * 1024 * 1024);
        assert!(
            filtered
                .engines_busy_ns
                .contains(&(gpu::EngineKind::ThreeD, 150))
        );

        let all = scan_drm_fdinfo_in(&root, None);
        assert_eq!(all.system_bytes, 7 * 1024 * 1024);
        // 不存在/不可读的根目录降级为空，不 panic。
        assert_eq!(
            scan_drm_fdinfo_in(&root.join("missing"), None),
            DrmFdinfoAggregate::default()
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn snapshot_from_reading_maps_intel_shared_and_dedicated_memory() {
        let mut reading = reading_with_engines(Vec::new());
        reading.vendor = GpuVendor::Intel;
        reading.vram_used = gpu::Metric::Known(100);
        reading.shared_vram_used = gpu::Metric::Known(900);
        reading.vram_total = gpu::Metric::Unsupported("iGPU 无专用显存总量");
        match snapshot_from_reading(&reading) {
            GpuSnapshot::Intel {
                memory_shared_bytes,
                memory_dedicated_bytes,
                ..
            } => {
                assert_eq!(memory_shared_bytes, 900);
                assert_eq!(memory_dedicated_bytes, 100);
            }
            other => panic!("应为 Intel 快照：{other:?}"),
        }

        // AMD / NVIDIA 的共享字段不参与 UI 映射（保持原有行为）。
        let mut reading = reading_with_engines(Vec::new());
        reading.vendor = GpuVendor::Amd;
        reading.vram_used = gpu::Metric::Known(2048);
        reading.temperature_c = gpu::Metric::Known(50.0);
        match snapshot_from_reading(&reading) {
            GpuSnapshot::Amd {
                vram_used_bytes,
                temperature_c,
                ..
            } => {
                assert_eq!(vram_used_bytes, Some(2048));
                assert_eq!(temperature_c, Some(50.0));
            }
            other => panic!("应为 AMD 快照：{other:?}"),
        }

        let mut reading = reading_with_engines(Vec::new());
        reading.vendor = GpuVendor::Other;
        assert_eq!(snapshot_from_reading(&reading), GpuSnapshot::Unavailable);
    }

    #[test]
    fn detect_gpus_matches_native_adapter_enumeration() {
        let devices = detect_gpus();
        let adapters = gpu::enumerate_adapters();
        assert_eq!(devices.len(), adapters.len());
        for (device, adapter) in devices.iter().zip(adapters.iter()) {
            assert_eq!(device.name, adapter.name);
            match &device.backend {
                GpuBackend::Native { index, .. } => assert_eq!(*index, adapter.index),
                other => panic!("探测结果应为原生后端：{other:?}"),
            }
        }
    }

    #[test]
    fn intel_sample_uses_rc6_delta_and_first_sample_is_zero() {
        let root = unique_temp_dir("sample");
        let card = fake_intel_card(
            &root,
            "card9",
            "0x8086",
            "0x7d55",
            "i915",
            Some(5_000),
            true,
        );
        let backend = GpuBackend::Intel {
            card: card.clone(),
            name: "Fake Intel GPU".to_owned(),
            driver: "i915".to_owned(),
        };
        let first = GpuSnapshot::sample(&backend);
        let GpuSnapshot::Intel {
            utilization_percent,
            memory_shared_bytes,
            memory_dedicated_bytes,
            ..
        } = first
        else {
            panic!("fake rc6 存在时应返回 Intel 快照：{first:?}");
        };
        assert_eq!(utilization_percent, 0.0, "首次采样没有差分，应为 0");
        assert_eq!(memory_dedicated_bytes, 0, "iGPU 没有专用显存");
        // 共享显存只可能是真实 fdinfo 的非负聚合值（此处不断言具体值）。
        let _ = memory_shared_bytes;

        // rc6 不前进 → 第二次采样应为 100%（两次采样之间 GPU 未空闲）。
        std::thread::sleep(std::time::Duration::from_millis(30));
        let second = GpuSnapshot::sample(&backend);
        match second {
            GpuSnapshot::Intel {
                utilization_percent,
                ..
            } => assert!((0.0..=100.0).contains(&utilization_percent)),
            other => panic!("第二次采样应仍为 Intel 快照：{other:?}"),
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn intel_sample_without_rc6_degrades_to_unavailable() {
        let root = unique_temp_dir("no-rc6");
        let card = fake_intel_card(&root, "card8", "0x8086", "0x7d55", "i915", None, true);
        let backend = GpuBackend::Intel {
            card: card.clone(),
            name: "Fake Intel GPU".to_owned(),
            driver: "i915".to_owned(),
        };
        let snapshot = GpuSnapshot::sample(&backend);
        assert!(
            matches!(snapshot, GpuSnapshot::Unavailable),
            "rc6 不可读时应降级为 Unavailable：{snapshot:?}"
        );
        assert!(!snapshot.is_available());
        // card 目录不存在同样只降级，不 panic。
        let missing = GpuBackend::Intel {
            card: root.join("card99"),
            name: "Missing Intel GPU".to_owned(),
            driver: "i915".to_owned(),
        };
        assert_eq!(GpuSnapshot::sample(&missing), GpuSnapshot::Unavailable);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn intel_real_sysfs_smoke_if_present() {
        let cards = detect_intel_cards_in(Path::new("/sys/class/drm"));
        let Some(card) = cards.first() else {
            eprintln!("[Intel] 本机未检测到 Intel GPU，跳过真实 sysfs smoke");
            return;
        };
        let backend = GpuBackend::Intel {
            card: card.card.clone(),
            name: card.name.clone(),
            driver: card.driver.clone(),
        };
        let first = GpuSnapshot::sample(&backend);
        std::thread::sleep(std::time::Duration::from_millis(120));
        let second = GpuSnapshot::sample(&backend);
        for snapshot in [&first, &second] {
            if let GpuSnapshot::Intel {
                utilization_percent,
                ..
            } = snapshot
            {
                assert!((0.0..=100.0).contains(utilization_percent));
            }
        }
        eprintln!(
            "[Intel] 真实 sysfs smoke：card={:?} name={:?} first={first:?} second={second:?}",
            card.card, card.name
        );
    }

    #[test]
    #[ignore = "需要本机 Intel i915/xe GPU 且 rc6 sysfs 可读"]
    fn intel_gpu_real_sample_two_samples() {
        // Linux 已统一走原生 GpuSampler（不再按旧 GpuBackend::Intel 采样）。
        let mut sampler = gpu::GpuSampler::new().expect("本机应能创建原生 GPU 采样器");
        let first = sampler.sample();
        std::thread::sleep(std::time::Duration::from_millis(200));
        let second = sampler.sample();
        assert_eq!(first.len(), second.len());
        let intel = second
            .iter()
            .find(|reading| reading.vendor == GpuVendor::Intel)
            .expect("本机应检测到 Intel GPU");
        if let gpu::Metric::Known(utilization) = intel.utilization {
            assert!((0.0..=100.0).contains(&utilization));
        }
        eprintln!("first = {first:#?}\nsecond = {second:#?}");
    }

    #[cfg(not(windows))]
    #[test]
    fn process_snapshot_has_no_gpu_on_non_windows() {
        let mut monitor = Monitor::new();
        let snapshot = monitor
            .sample_process(std::process::id())
            .expect("应能采样本进程");
        assert_eq!(
            snapshot.gpu_percent, None,
            "非 Windows 平台没有逐进程 GPU 采样，应为 N/A（None）"
        );
    }

    fn reading_with_engines(engines: Vec<gpu::EngineUsage>) -> GpuReading {
        GpuReading {
            adapter_id: gpu::GpuAdapterId::Fallback(0),
            name: "GPU".to_owned(),
            vendor: GpuVendor::Nvidia,
            utilization: gpu::Metric::known(10.0),
            engines,
            vram_used: gpu::Metric::known(1024),
            vram_total: gpu::Metric::known(2048),
            shared_vram_used: gpu::Metric::Unsupported("测试无共享显存"),
            temperature_c: gpu::Metric::Unsupported("测试无温度"),
            power_watts: gpu::Metric::Unsupported("测试无功耗"),
            source: "测试",
        }
    }

    #[test]
    fn engine_rows_stay_aligned_with_gpu_readings() {
        let readings = vec![
            reading_with_engines(vec![
                gpu::EngineUsage {
                    kind: gpu::EngineKind::ThreeD,
                    utilization_percent: 12.4,
                },
                gpu::EngineUsage {
                    kind: gpu::EngineKind::Other,
                    utilization_percent: 0.0,
                },
            ]),
            reading_with_engines(Vec::new()),
        ];
        let rows = engine_rows(&readings);
        assert_eq!(
            rows.len(),
            readings.len(),
            "gpu_engines 必须与 gpus 一一对应"
        );
        assert_eq!(rows[0], readings[0].engines);
        assert!(rows[1].is_empty(), "无逐引擎数据的卡保留空列表");
        assert!(engine_rows(&[]).is_empty());
    }
}

/// Windows 真实系统计数器冒烟测试：验证 `NtQuerySystemInformation` / `GlobalMemoryStatusEx` /
/// `GetDiskFreeSpaceExW` / `GetProcessMemoryInfo` 在实机上可用（不依赖 GPU）。
#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn windows_monitor_reads_real_system_counters() {
        let cpu = read_proc_stat();
        assert!(!cpu.cores.is_empty(), "应读到每个逻辑核心的累计时间");
        assert!(cpu.total.total_ticks > 0, "CPU 累计时间应非 0");

        let mem = read_meminfo();
        assert!(mem.total_bytes > 0, "应读到物理内存总量");
        assert!(mem.available_bytes > 0, "应读到可用内存");

        let disk = disk_usage(std::env::temp_dir()).expect("应读到临时目录所在卷容量");
        assert!(disk.total_bytes > 0);
        assert!(disk.available_bytes <= disk.total_bytes);

        let mut monitor = Monitor::new();
        let first = monitor.sample();
        assert!(first.mem.total_bytes > 0);
        assert_eq!(first.cpu.per_core.len(), cpu.cores.len());
        std::thread::sleep(std::time::Duration::from_millis(60));
        let second = monitor.sample();
        assert!(
            (0.0..=100.0).contains(&second.cpu.total),
            "CPU 占用应在 0..=100：{}",
            second.cpu.total
        );

        let pid = std::process::id();
        let process = monitor.sample_process(pid).expect("应能采样本进程");
        assert_eq!(process.pid, pid);
        assert!(process.rss_bytes > 0, "本进程工作集应大于 0");
        assert!(
            process.gpu_percent.is_none(),
            "首次采样只建立 GPU 速率基线，不应有值：{:?}",
            process.gpu_percent
        );

        // 第二次采样起 GPU 是 best-effort（无计数器/无权限 → None，不 panic）。
        std::thread::sleep(std::time::Duration::from_millis(80));
        let process = monitor.sample_process(pid).expect("第二次进程采样应成功");
        assert!(
            process
                .gpu_percent
                .is_none_or(|value| (0.0..=100.0).contains(&value)),
            "逐进程 GPU 占用应在 0..=100（max-engine 口径）：{:?}",
            process.gpu_percent
        );
    }
}
