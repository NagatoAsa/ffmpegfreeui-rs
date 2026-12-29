//! 质量评测引擎的平台资源探针（可用内存/可用显存/进程峰值内存）。
//!
//! 所有查询都以 `Option` 表达“读不到”，由调用方（core 预算与服务调度）决定回退：
//! 读不到不等于 0 可用。探针不 panic、不记录日志，也不接触用户路径。
//!
//! 数据源与复用：
//! - Linux：`monitor::read_meminfo`（`/proc/meminfo`）、`gpu::GpuSampler`
//!   （DRM sysfs + NVML），以及 `monitor::read_proc_status`（`/proc/<pid>/status`
//!   的 `VmHWM`）；
//! - Windows：`monitor::read_meminfo`（`GlobalMemoryStatusEx`）、`gpu::GpuSampler`
//!   （DXGI + PDH + NVML），以及 `monitor::read_proc_status`
//!   （`GetProcessMemoryInfo` 的 `PeakWorkingSetSize`）；
//! - 其它平台（含 macOS）：没有数据源，统一返回 `None`，由上层保守回退；
//!   不引入未实机验证的 Mach/IOKit 探测代码。
//!
//! GPU 采样器构造昂贵（Windows 上还要建立 PDH 查询），因此本模块在进程内共享一个
//! [`crate::gpu::GpuSampler`] 并以互斥锁保护，首次查询显存时才惰性创建。

use crate::gpu::{GpuReading, GpuVendor};
use crate::monitor::MemSnapshot;

/// 资源探针：质量评测引擎在预算与运行中监控阶段查询宿主资源。
///
/// 所有方法返回 `Option`：`None` 表示当前平台没有数据源或本次读取失败，调用方必须
/// 按“未知”保守处理，不能当作 0；实现不得 panic，也不得在返回值之外暴露错误细节。
pub trait QualityResourceProbe: Send {
    /// 当前可用内存（字节，`min(可用物理内存, 可用提交额度)` 语义）。
    fn memory_available(&mut self) -> Option<u64>;

    /// 当前可用显存（字节）：恰好一张符合筛选条件的显卡时返回 `总量 - 已用`。
    ///
    /// `cuda_only = true` 时只考虑 NVIDIA 显卡（用于 CUDA 评分模型）；`false` 时考虑
    /// 所有能读到专用显存总量的显卡。无卡、多卡、总量或已用量未知均返回 `None`。
    fn vram_available(&mut self, cuda_only: bool) -> Option<u64>;

    /// 进程峰值常驻内存（字节；Linux `VmHWM` / Windows `PeakWorkingSetSize`）。
    fn process_peak_memory(&mut self, pid: u32) -> Option<u64>;
}

/// 资源探针工厂：每次引擎运行创建一个探针；系统实现共享底层 GPU 采样器。
pub trait QualityResourceFactory: Send + Sync {
    /// 创建一个新的探针实例。
    fn create(&self) -> Box<dyn QualityResourceProbe>;
}

/// 系统资源工厂：Linux/Windows 读取真实数据；其它平台全部返回 `None`。
///
/// 单元结构体，可直接作为值或 trait object 注入服务；构造不触发 GPU 初始化。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemQualityResources;

impl QualityResourceFactory for SystemQualityResources {
    fn create(&self) -> Box<dyn QualityResourceProbe> {
        Box::new(SystemQualityProbe)
    }
}

/// 系统探针：自身不保存状态，GPU 采样器在进程内共享。
#[derive(Debug)]
struct SystemQualityProbe;

impl QualityResourceProbe for SystemQualityProbe {
    fn memory_available(&mut self) -> Option<u64> {
        #[cfg(any(target_os = "linux", windows))]
        {
            memory_available_from_snapshot(&crate::monitor::read_meminfo())
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            None
        }
    }

    fn vram_available(&mut self, cuda_only: bool) -> Option<u64> {
        #[cfg(any(target_os = "linux", windows))]
        {
            vram_available_from_readings(&sample_gpu_readings(), cuda_only)
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = cuda_only;
            None
        }
    }

    fn process_peak_memory(&mut self, pid: u32) -> Option<u64> {
        #[cfg(any(target_os = "linux", windows))]
        {
            crate::monitor::read_proc_status(pid).and_then(|status| status.peak_rss_bytes)
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            let _ = pid;
            None
        }
    }
}

/// 进程内共享 GPU 采样器；没有可用适配器时采样结果为空列表（上层得到 `None`）。
#[cfg(any(target_os = "linux", windows))]
fn sample_gpu_readings() -> Vec<GpuReading> {
    use std::sync::{Mutex, OnceLock};

    use crate::gpu::GpuSampler;

    static GPU_SAMPLER: OnceLock<Mutex<Option<GpuSampler>>> = OnceLock::new();
    let sampler = GPU_SAMPLER.get_or_init(|| Mutex::new(GpuSampler::new()));
    let mut guard = sampler
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match guard.as_mut() {
        Some(sampler) => sampler.sample(),
        None => Vec::new(),
    }
}

/// 从内存快照推导可用内存。
///
/// 口径与上游 `可用内存()` 一致：`min(可用物理内存, CommitLimit - Committed_AS)`；
/// 未提供提交额度（`CommitLimit == 0`，如旧内核或字段缺失）时只取可用物理内存。
/// `MemTotal == 0` 表示没有读到有效快照（Linux 文件缺失、Windows API 失败），返回
/// `None` 而不是“0 可用”；快照有效时 0 是已知值，返回 `Some(0)`。
#[must_use]
pub fn memory_available_from_snapshot(snapshot: &MemSnapshot) -> Option<u64> {
    if snapshot.total_bytes == 0 {
        return None;
    }
    let physical = snapshot.available_bytes;
    if snapshot.commit_limit_bytes == 0 {
        return Some(physical);
    }
    let commit_free = snapshot
        .commit_limit_bytes
        .saturating_sub(snapshot.committed_bytes);
    Some(physical.min(commit_free))
}

/// 从一次 GPU 采样推导可用显存。
///
/// 只考虑能读到正数专用显存总量的适配器；`cuda_only` 时只保留 NVIDIA（按 PCI 厂商
/// 识别，名称包含 `NVIDIA` 作为兜底，忽略大小写）。恰好剩一张卡且已用显存可读时
/// 返回 `total - used`（饱和到 0）；无卡、多卡、总量为零或任一字段未知都返回 `None`。
/// 与上游 `可用显存(cuda)` 的“恰好一张卡”语义一致。
#[must_use]
pub fn vram_available_from_readings(readings: &[GpuReading], cuda_only: bool) -> Option<u64> {
    let mut candidates = readings.iter().filter(|reading| {
        let total_known = reading.vram_total.copied().is_some_and(|total| total > 0);
        total_known && (!cuda_only || is_nvidia(reading))
    });
    let reading = candidates.next()?;
    if candidates.next().is_some() {
        return None;
    }
    let total = reading.vram_total.copied()?;
    let used = reading.vram_used.copied()?;
    Some(total.saturating_sub(used))
}

/// CUDA 显卡筛选：优先 PCI 厂商，名称包含 `NVIDIA`（忽略大小写）作为兜底。
fn is_nvidia(reading: &GpuReading) -> bool {
    reading.vendor == GpuVendor::Nvidia || reading.name.to_ascii_lowercase().contains("nvidia")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gpu::{GpuAdapterId, GpuReading, GpuVendor, Metric};
    use crate::monitor::{MemSnapshot, parse_meminfo};

    const MIB: u64 = 1024 * 1024;

    fn mem_snapshot(total: u64, available: u64, commit_limit: u64, committed: u64) -> MemSnapshot {
        MemSnapshot {
            total_bytes: total,
            available_bytes: available,
            commit_limit_bytes: commit_limit,
            committed_bytes: committed,
            ..MemSnapshot::default()
        }
    }

    fn gpu_reading(
        name: &str,
        vendor: GpuVendor,
        vram_total: Metric<u64>,
        vram_used: Metric<u64>,
    ) -> GpuReading {
        GpuReading {
            adapter_id: GpuAdapterId::Fallback(0),
            name: name.to_owned(),
            vendor,
            utilization: Metric::Unsupported("test"),
            engines: Vec::new(),
            vram_used,
            vram_total,
            shared_vram_used: Metric::Unsupported("test"),
            temperature_c: Metric::Unsupported("test"),
            power_watts: Metric::Unsupported("test"),
            source: "test",
        }
    }

    #[test]
    fn memory_available_uses_commit_headroom_when_smaller() {
        let snapshot = mem_snapshot(16 * MIB, 8 * MIB, 10 * MIB, 4 * MIB);
        assert_eq!(memory_available_from_snapshot(&snapshot), Some(6 * MIB));

        let snapshot = mem_snapshot(16 * MIB, 8 * MIB, 5 * MIB, MIB);
        assert_eq!(memory_available_from_snapshot(&snapshot), Some(4 * MIB));
    }

    #[test]
    fn memory_available_falls_back_to_physical_without_commit_limit() {
        // 仿造缺少 CommitLimit 的 /proc/meminfo：只取可用物理内存。
        let snapshot = parse_meminfo("MemTotal: 8388608 kB\nMemAvailable: 4194304 kB\n");
        assert_eq!(snapshot.commit_limit_bytes, 0);
        assert_eq!(
            memory_available_from_snapshot(&snapshot),
            Some(4 * 1024 * MIB)
        );
    }

    #[test]
    fn memory_available_is_none_when_total_is_unknown() {
        // /proc/meminfo 缺失或 Windows API 失败时快照为全 0：应表达不可得，而不是 0 可用。
        assert_eq!(
            memory_available_from_snapshot(&MemSnapshot::default()),
            None
        );
        assert_eq!(memory_available_from_snapshot(&parse_meminfo("")), None);
        assert_eq!(
            memory_available_from_snapshot(&parse_meminfo("MemAvailable: 1024 kB\n")),
            None
        );
        assert_eq!(
            memory_available_from_snapshot(&mem_snapshot(0, 8 * MIB, 16 * MIB, 0)),
            None
        );
    }

    #[test]
    fn memory_available_keeps_known_zero_and_clamps_commit_underflow() {
        // 快照有效时 0 是已知值。
        assert_eq!(
            memory_available_from_snapshot(&mem_snapshot(MIB, 0, 2 * MIB, 0)),
            Some(0)
        );
        // Committed_AS 超过 CommitLimit：提交余量饱和到 0，不 panic。
        assert_eq!(
            memory_available_from_snapshot(&mem_snapshot(MIB, MIB, MIB, 2 * MIB)),
            Some(0)
        );
        // 提交余量比可用物理内存大时取物理可用量。
        assert_eq!(
            memory_available_from_snapshot(&mem_snapshot(MIB, MIB, 8 * MIB, 0)),
            Some(MIB)
        );
    }

    #[test]
    fn vram_available_requires_exactly_one_card_with_known_total() {
        assert_eq!(vram_available_from_readings(&[], false), None);

        let one = gpu_reading(
            "RTX 4090",
            GpuVendor::Nvidia,
            Metric::Known(8 * MIB),
            Metric::Known(2 * MIB),
        );
        assert_eq!(
            vram_available_from_readings(std::slice::from_ref(&one), false),
            Some(6 * MIB)
        );

        let two = [
            one,
            gpu_reading(
                "RX 7900",
                GpuVendor::Amd,
                Metric::Known(16 * MIB),
                Metric::Known(4 * MIB),
            ),
        ];
        assert_eq!(vram_available_from_readings(&two, false), None);

        // 总量为 0 或未知的适配器不算候选卡。
        let zero = gpu_reading("iGPU", GpuVendor::Intel, Metric::Known(0), Metric::Known(0));
        assert_eq!(vram_available_from_readings(&[zero], false), None);
        let unknown_total = gpu_reading(
            "Unknown",
            GpuVendor::Other,
            Metric::Unsupported("test"),
            Metric::Known(MIB),
        );
        assert_eq!(vram_available_from_readings(&[unknown_total], false), None);
    }

    #[test]
    fn vram_available_requires_known_used_and_saturates_at_zero() {
        let used_unknown = gpu_reading(
            "RTX 4090",
            GpuVendor::Nvidia,
            Metric::Known(8 * MIB),
            Metric::Unsupported("test"),
        );
        assert_eq!(vram_available_from_readings(&[used_unknown], false), None);

        let used_error = gpu_reading(
            "RTX 4090",
            GpuVendor::Nvidia,
            Metric::Known(8 * MIB),
            Metric::Error("read failed".to_owned()),
        );
        assert_eq!(vram_available_from_readings(&[used_error], false), None);

        // 已用大于总量：饱和到 0，不 panic、不下溢。
        let oversubscribed = gpu_reading(
            "RTX 4090",
            GpuVendor::Nvidia,
            Metric::Known(8 * MIB),
            Metric::Known(10 * MIB),
        );
        assert_eq!(
            vram_available_from_readings(&[oversubscribed], false),
            Some(0)
        );

        let exact = gpu_reading(
            "RTX 4090",
            GpuVendor::Nvidia,
            Metric::Known(8 * MIB),
            Metric::Known(8 * MIB),
        );
        assert_eq!(vram_available_from_readings(&[exact], false), Some(0));
    }

    #[test]
    fn vram_available_cuda_only_filters_to_one_nvidia_card() {
        let amd = gpu_reading(
            "RX 7900",
            GpuVendor::Amd,
            Metric::Known(16 * MIB),
            Metric::Known(4 * MIB),
        );
        assert_eq!(
            vram_available_from_readings(std::slice::from_ref(&amd), false),
            Some(12 * MIB)
        );
        assert_eq!(
            vram_available_from_readings(std::slice::from_ref(&amd), true),
            None
        );

        let nvidia = gpu_reading(
            "GeForce RTX 4090",
            GpuVendor::Nvidia,
            Metric::Known(8 * MIB),
            Metric::Known(2 * MIB),
        );
        assert_eq!(
            vram_available_from_readings(&[nvidia.clone(), amd], true),
            Some(6 * MIB)
        );
        // 多卡且不限定 CUDA：仍不明确。
        let nvidia2 = gpu_reading(
            "GeForce RTX 4090",
            GpuVendor::Nvidia,
            Metric::Known(8 * MIB),
            Metric::Known(2 * MIB),
        );
        assert_eq!(
            vram_available_from_readings(&[nvidia, nvidia2], false),
            None
        );

        // 厂商字段不可靠时按名称兜底（忽略大小写）。
        let by_name = gpu_reading(
            "nvidia GeForce RTX 4080",
            GpuVendor::Other,
            Metric::Known(16 * MIB),
            Metric::Known(6 * MIB),
        );
        assert_eq!(
            vram_available_from_readings(&[by_name], true),
            Some(10 * MIB)
        );
    }

    struct UnknownProbe;

    impl QualityResourceProbe for UnknownProbe {
        fn memory_available(&mut self) -> Option<u64> {
            None
        }

        fn vram_available(&mut self, _cuda_only: bool) -> Option<u64> {
            None
        }

        fn process_peak_memory(&mut self, _pid: u32) -> Option<u64> {
            None
        }
    }

    struct UnknownFactory;

    impl QualityResourceFactory for UnknownFactory {
        fn create(&self) -> Box<dyn QualityResourceProbe> {
            Box::new(UnknownProbe)
        }
    }

    #[test]
    fn quality_resource_traits_are_object_safe_and_injectable() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SystemQualityResources>();

        let factory: Box<dyn QualityResourceFactory> = Box::new(UnknownFactory);
        let mut probe = factory.create();
        assert_eq!(probe.memory_available(), None);
        assert_eq!(probe.vram_available(true), None);
        assert_eq!(probe.process_peak_memory(42), None);

        // 系统工厂支持 trait object 注入；构造探针本身不触发 GPU 采样器初始化。
        let system: Box<dyn QualityResourceFactory> = Box::new(SystemQualityResources);
        let _probe: Box<dyn QualityResourceProbe> = system.create();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn system_probe_reads_linux_proc_memory_and_process_peak() {
        let mut probe = SystemQualityResources.create();
        assert!(
            probe.memory_available().is_some(),
            "Linux /proc/meminfo 应可读"
        );
        let peak = probe
            .process_peak_memory(std::process::id())
            .expect("Linux /proc/<pid>/status 应提供 VmHWM");
        assert!(peak > 0, "本进程峰值常驻内存应大于 0");
        assert_eq!(
            probe.process_peak_memory(u32::MAX),
            None,
            "不存在的 pid 应返回 None"
        );
    }
}
