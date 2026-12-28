//! 系统监控服务（CPU / 内存 / GPU / 磁盘快照）。
//!
//! - [`MonitorSource`]：同步采样端口，`sample(data_dir)` 返回 [`MonitorDto`]；默认
//!   `sample_process(pid)` 供基准测试采样进程资源，返回 `None` 表示无数据。
//! - [`PlatformMonitorSource`]：生产实现，包裹 `platform::monitor::Monitor`（CPU/内存/GPU/
//!   进程）、`detect_gpus`（GPU 枚举，用于采样不可用时仍列出设备名/后端）与 `disk_usage`
//!   （磁盘容量）。无 GPU/无设备时 `gpus` 为空、绝不 panic；某类采样失败时对应字段留空
//!   （默认值）并只记录一次警告（stderr + 内部告警列表）。
//! - [`MonitorService`]：包装 `Arc<dyn MonitorSource>` 并记住数据目录；`snapshot()` 使用
//!   构造时的数据目录，`snapshot_at(data_dir)` 使用调用方给定路径（Web 的 `GET /monitor`
//!   与基准测试均显式传 `<data>`）。
//!
//! 数据口径：CPU 总体/每核百分比 clamp 到 0..=100；内存为 `total - available`；GPU
//! `usage_percent`/内存字段在数据源不可用时省略（`None`）；磁盘 `path` 为被采样路径，失败时
//! 整个 `disk` 字段置空。时间戳为 Unix 毫秒。

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

use ffmpegfreeui_rs_core::settings::DataPaths;
use ffmpegfreeui_rs_platform::gpu::GpuVendor;
use ffmpegfreeui_rs_platform::monitor::{
    CpuSnapshot, CpuTopology, GpuBackend, GpuDevice, GpuSnapshot, MemSnapshot, Monitor,
    SystemSample, detect_gpus, disk_usage,
};

use crate::api::monitor::{
    MonitorCpuDto, MonitorCpuTopologyDto, MonitorDiskDto, MonitorDto, MonitorGpuDto,
    MonitorMemoryDto, MonitorPhysicalCoreDto,
};

/// 进程级资源采样（基准测试用；字段口径与 `platform::monitor::ProcessSnapshot` 一致）。
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProcessSample {
    /// CPU 占用百分比（100% = 占满一个逻辑核心，多线程可超过 100）。
    pub cpu_percent: f64,
    /// 常驻内存工作集（字节）。
    pub rss_bytes: u64,
    /// 进程 GPU 占用百分比（0..=100；仅 Windows 有逐进程采样，其它平台为 `None`）。
    pub gpu_percent: Option<f32>,
}

/// 同步监控采样端口（生产实现见 [`PlatformMonitorSource`]；测试可注入 fake）。
pub trait MonitorSource: Send + Sync {
    /// 采样一次系统状态；`data_dir` 用于磁盘容量（及数据目录所在分区）。
    fn sample(&self, data_dir: &Path) -> MonitorDto;

    /// 采样指定进程的资源（基准测试用）；默认无数据（`None`）。
    fn sample_process(&self, _pid: u32) -> Option<ProcessSample> {
        None
    }
}

/// 监控服务：包装可注入的 [`MonitorSource`] 与默认数据目录。
#[derive(Clone)]
pub struct MonitorService {
    source: Arc<dyn MonitorSource>,
    data_dir: PathBuf,
}

impl MonitorService {
    /// 使用给定采样源构造；默认数据目录取 `DataPaths::resolve(None).root`
    /// （`FFMPEGFREEUI_RS_DATA_DIR` 或程序目录下 `data`）。Web 应改用
    /// [`MonitorService::with_data_dir`] 传入 `--data-dir` 解析出的数据根。
    #[must_use]
    pub fn new(source: Arc<dyn MonitorSource>) -> Self {
        Self::with_data_dir(source, DataPaths::resolve(None).root)
    }

    /// 使用给定采样源与数据目录构造（Web 的 `<data>`；磁盘采样与基准临时目录都基于它）。
    #[must_use]
    pub fn with_data_dir(source: Arc<dyn MonitorSource>, data_dir: impl Into<PathBuf>) -> Self {
        Self {
            source,
            data_dir: data_dir.into(),
        }
    }

    /// 构造时的数据目录。
    #[must_use]
    pub fn data_dir(&self) -> &Path {
        &self.data_dir
    }

    /// 用构造时的数据目录采样一次。
    #[must_use]
    pub fn snapshot(&self) -> MonitorDto {
        self.source.sample(&self.data_dir)
    }

    /// 用指定数据目录采样一次（`GET /monitor` 传 Web 配置的数据根）。
    #[must_use]
    pub fn snapshot_at(&self, data_dir: &Path) -> MonitorDto {
        self.source.sample(data_dir)
    }

    /// 采样指定进程资源（基准测试用；无数据返回 `None`）。
    #[must_use]
    pub fn sample_process(&self, pid: u32) -> Option<ProcessSample> {
        self.source.sample_process(pid)
    }
}

/// 一次性告警类别（同类失败只记录一次，避免周期性采样刷屏）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SampleFailure {
    Cpu,
    Memory,
    Gpu,
    Disk,
}

#[derive(Debug, Default)]
struct WarnState {
    cpu: bool,
    memory: bool,
    gpu: bool,
    disk: bool,
    messages: Vec<String>,
}

/// 生产监控源：包裹 `platform::monitor::Monitor`/`detect_gpus`/`disk_usage`。
///
/// `Monitor` 惰性创建并放在 `Mutex` 后（CPU 差分与逐进程差分需要跨调用状态）；任何采样失败
/// 只降级对应字段并记录一次，不 panic。
pub struct PlatformMonitorSource {
    monitor: Mutex<Option<Monitor>>,
    devices: OnceLock<Vec<GpuDevice>>,
    warnings: Mutex<WarnState>,
}

impl Default for PlatformMonitorSource {
    fn default() -> Self {
        Self::new()
    }
}

impl PlatformMonitorSource {
    /// 新建生产监控源（首次采样时才初始化 `Monitor` 与 GPU 枚举）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            monitor: Mutex::new(None),
            devices: OnceLock::new(),
            warnings: Mutex::new(WarnState::default()),
        }
    }

    fn with_monitor<T>(&self, f: impl FnOnce(&mut Monitor) -> T) -> T {
        let mut guard = self
            .monitor
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let monitor = guard.get_or_insert_with(Monitor::new);
        f(monitor)
    }

    fn warn_once(&self, kind: SampleFailure, message: String) {
        let first = {
            let mut state = self
                .warnings
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let seen = match kind {
                SampleFailure::Cpu => &mut state.cpu,
                SampleFailure::Memory => &mut state.memory,
                SampleFailure::Gpu => &mut state.gpu,
                SampleFailure::Disk => &mut state.disk,
            };
            if *seen {
                false
            } else {
                *seen = true;
                state.messages.push(message.clone());
                true
            }
        };
        if first {
            eprintln!("[ffmpegfreeui-rs][警告] 监控采样失败：{message}");
        }
    }

    /// 已记录的一次性告警（诊断/测试用；相同失败只记录一次）。
    #[must_use]
    pub fn warnings(&self) -> Vec<String> {
        self.warnings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .messages
            .clone()
    }
}

impl MonitorSource for PlatformMonitorSource {
    fn sample(&self, data_dir: &Path) -> MonitorDto {
        let sample = self.with_monitor(Monitor::sample);
        let devices = self.devices.get_or_init(detect_gpus);

        let disk = match disk_usage(data_dir) {
            Ok(disk) => MonitorDiskDto {
                path: data_dir.to_string_lossy().into_owned(),
                total_bytes: disk.total_bytes,
                used_bytes: disk.used_bytes(),
            },
            Err(error) => {
                self.warn_once(
                    SampleFailure::Disk,
                    format!("磁盘容量采样失败（{}）：{error}", data_dir.display()),
                );
                MonitorDiskDto::default()
            }
        };
        if sample.cpu.per_core.is_empty() {
            self.warn_once(
                SampleFailure::Cpu,
                "CPU 采样不可用（未读取到逻辑核心）".to_owned(),
            );
        }
        if sample.mem.total_bytes == 0 {
            self.warn_once(
                SampleFailure::Memory,
                "内存采样不可用（未读取到物理内存总量）".to_owned(),
            );
        }
        let (gpus, gpu_failure) = collect_gpus(&sample.gpus, devices);
        if let Some(message) = gpu_failure {
            self.warn_once(SampleFailure::Gpu, message);
        }
        map_system_sample(&sample, gpus, disk, unix_ms_now())
    }

    fn sample_process(&self, pid: u32) -> Option<ProcessSample> {
        if pid == 0 {
            return None;
        }
        let snapshot = self.with_monitor(|monitor| monitor.sample_process(pid))?;
        Some(ProcessSample {
            cpu_percent: snapshot.cpu_percent,
            rss_bytes: snapshot.rss_bytes,
            gpu_percent: snapshot.gpu_percent,
        })
    }
}

/// 当前 Unix 毫秒（系统时间早于纪元/溢出时回退 0）。
fn unix_ms_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// 百分比 clamp 到 0..=100；NaN/非有限值按 0（字段留空语义）。
fn clamp_percent(value: f64) -> f64 {
    if value.is_finite() {
        value.clamp(0.0, 100.0)
    } else {
        0.0
    }
}

/// CPU 物理核心拓扑 → DTO。
fn map_topology(topology: &CpuTopology) -> MonitorCpuTopologyDto {
    MonitorCpuTopologyDto {
        physical_cores: topology
            .physical_cores
            .iter()
            .map(|core| MonitorPhysicalCoreDto {
                order: core.order,
                logical_cores: core.logical_cores.clone(),
            })
            .collect(),
        detected: topology.detected,
    }
}

/// CPU 采样 → DTO；没有任何逻辑核心时返回空 DTO（调用方记录一次告警）。
///
/// `processor_affinity` 由 Web 路由从当前设置读取后填入（服务层不持有设置）。
fn map_cpu(cpu: &CpuSnapshot, topology: &CpuTopology) -> MonitorCpuDto {
    if cpu.per_core.is_empty() {
        return MonitorCpuDto::default();
    }
    MonitorCpuDto {
        usage_percent: clamp_percent(cpu.total),
        cores: cpu
            .per_core
            .iter()
            .map(|core| clamp_percent(core.usage_percent))
            .collect(),
        topology: map_topology(topology),
        processor_affinity: String::new(),
    }
}

/// 内存采样 → DTO；读不到物理内存总量时返回空 DTO（调用方记录一次告警）。
fn map_memory(mem: &MemSnapshot) -> MonitorMemoryDto {
    if mem.total_bytes == 0 {
        return MonitorMemoryDto::default();
    }
    MonitorMemoryDto {
        used_bytes: mem.used_bytes(),
        total_bytes: mem.total_bytes,
    }
}

/// GPU 采样 → DTO；`Unavailable` 不产生条目（由设备回退/空列表处理）。
fn map_gpu(snapshot: &GpuSnapshot) -> Option<MonitorGpuDto> {
    match snapshot {
        GpuSnapshot::Unavailable => None,
        GpuSnapshot::Nvidia {
            name,
            utilization_percent,
            memory_used_bytes,
            memory_total_bytes,
            ..
        } => {
            // `GpuSnapshot` 的显存字段为非可选 u64（平台读不到时填 0）；total 为 0 视为
            // 未取得显存数据，DTO 省略两个显存字段（不伪造 0 值）。
            let (memory_used_bytes, memory_total_bytes) = if *memory_total_bytes == 0 {
                (None, None)
            } else {
                (Some(*memory_used_bytes), Some(*memory_total_bytes))
            };
            Some(MonitorGpuDto {
                name: name.clone(),
                backend: "nvidia".to_owned(),
                usage_percent: Some(clamp_percent(*utilization_percent)),
                memory_used_bytes,
                memory_total_bytes,
            })
        }
        GpuSnapshot::Amd {
            name,
            busy_percent,
            vram_used_bytes,
            vram_total_bytes,
            ..
        } => Some(MonitorGpuDto {
            name: name.clone(),
            backend: "amd".to_owned(),
            usage_percent: Some(clamp_percent(*busy_percent)),
            memory_used_bytes: *vram_used_bytes,
            memory_total_bytes: *vram_total_bytes,
        }),
        GpuSnapshot::Intel {
            name,
            utilization_percent,
            memory_shared_bytes,
            memory_dedicated_bytes,
            ..
        } => Some(MonitorGpuDto {
            name: name.clone(),
            backend: "intel".to_owned(),
            usage_percent: Some(clamp_percent(*utilization_percent)),
            // 集成显卡以共享内存为主；DTO 只有单一「已用」字段，取共享 + 专用之和；
            // 驱动不提供总量时省略 total（不伪造 0）。
            memory_used_bytes: Some(memory_dedicated_bytes.saturating_add(*memory_shared_bytes)),
            memory_total_bytes: None,
        }),
    }
}

fn vendor_label(vendor: GpuVendor) -> &'static str {
    match vendor {
        GpuVendor::Nvidia => "nvidia",
        GpuVendor::Amd => "amd",
        GpuVendor::Intel => "intel",
        GpuVendor::Other => "other",
    }
}

fn backend_label(backend: &GpuBackend) -> String {
    match backend {
        GpuBackend::Nvidia { .. } => "nvidia".to_owned(),
        GpuBackend::Amd { .. } => "amd".to_owned(),
        GpuBackend::Intel { .. } => "intel".to_owned(),
        GpuBackend::Native { vendor, .. } => vendor_label(*vendor).to_owned(),
        GpuBackend::Unavailable => "unavailable".to_owned(),
    }
}

/// 设备枚举 → 无指标 DTO（采样不可用但设备存在时仍列出名称/后端）。
fn map_gpu_device(device: &GpuDevice) -> MonitorGpuDto {
    MonitorGpuDto {
        name: device.name.clone(),
        backend: backend_label(&device.backend),
        usage_percent: None,
        memory_used_bytes: None,
        memory_total_bytes: None,
    }
}

/// 把 GPU 采样映射为 DTO；采样不可用但枚举到设备时回退列出设备，并返回告警原因。
fn collect_gpus(
    snapshots: &[GpuSnapshot],
    devices: &[GpuDevice],
) -> (Vec<MonitorGpuDto>, Option<String>) {
    let mut gpus: Vec<MonitorGpuDto> = snapshots.iter().filter_map(map_gpu).collect();
    let unavailable = snapshots
        .iter()
        .filter(|snapshot| !snapshot.is_available())
        .count();
    let failure = if gpus.is_empty() && !devices.is_empty() {
        gpus = devices.iter().map(map_gpu_device).collect();
        Some(format!(
            "GPU 资源采样不可用（已枚举到 {} 块 GPU，但未取得采样数据）",
            devices.len()
        ))
    } else if unavailable > 0 && !devices.is_empty() {
        Some(format!(
            "GPU 资源采样部分不可用（{unavailable} 块 GPU 未取得采样数据）"
        ))
    } else {
        None
    };
    (gpus, failure)
}

/// 把平台 `SystemSample` 映射为 DTO（GPU 列表与磁盘由调用方先映射）。
fn map_system_sample(
    sample: &SystemSample,
    gpus: Vec<MonitorGpuDto>,
    disk: MonitorDiskDto,
    timestamp_unix_ms: u64,
) -> MonitorDto {
    MonitorDto {
        timestamp_unix_ms,
        cpu: map_cpu(&sample.cpu, &sample.cpu_topology),
        memory: map_memory(&sample.mem),
        gpus,
        disk,
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::{Instant, SystemTime, UNIX_EPOCH};

    use ffmpegfreeui_rs_platform::gpu::GpuVendor;
    use ffmpegfreeui_rs_platform::monitor::{
        CoreUsage, CpuSnapshot, GpuDevice, GpuSnapshot, MemSnapshot,
    };

    use super::*;
    use crate::api::monitor::{MonitorCpuDto, MonitorDiskDto, MonitorGpuDto, MonitorMemoryDto};

    // ---- 共享测试夹具 ----

    struct FakeMonitorSource {
        snapshot: MonitorDto,
        process: Option<ProcessSample>,
        sampled_path: Mutex<Option<PathBuf>>,
        sampled_pid: Mutex<Option<u32>>,
    }

    impl FakeMonitorSource {
        fn new(snapshot: MonitorDto, process: Option<ProcessSample>) -> Arc<Self> {
            Arc::new(Self {
                snapshot,
                process,
                sampled_path: Mutex::new(None),
                sampled_pid: Mutex::new(None),
            })
        }
    }

    impl MonitorSource for FakeMonitorSource {
        fn sample(&self, data_dir: &Path) -> MonitorDto {
            *self.sampled_path.lock().expect("记录采样路径") = Some(data_dir.to_path_buf());
            self.snapshot.clone()
        }

        fn sample_process(&self, pid: u32) -> Option<ProcessSample> {
            *self.sampled_pid.lock().expect("记录采样 pid") = Some(pid);
            self.process
        }
    }

    fn full_snapshot(gpus: Vec<MonitorGpuDto>) -> MonitorDto {
        MonitorDto {
            timestamp_unix_ms: 1_700_000_000_123,
            cpu: MonitorCpuDto {
                usage_percent: 37.5,
                cores: vec![12.5, 62.5],
                topology: MonitorCpuTopologyDto::default(),
                processor_affinity: String::new(),
            },
            memory: MonitorMemoryDto {
                used_bytes: 300,
                total_bytes: 1000,
            },
            gpus,
            disk: MonitorDiskDto {
                path: "/data".to_owned(),
                total_bytes: 9000,
                used_bytes: 3000,
            },
        }
    }

    fn synthetic_sample(gpus: Vec<GpuSnapshot>) -> SystemSample {
        let gpu = gpus.first().cloned().unwrap_or(GpuSnapshot::Unavailable);
        SystemSample {
            cpu: CpuSnapshot {
                per_core: vec![
                    CoreUsage {
                        index: 0,
                        usage_percent: 12.5,
                    },
                    CoreUsage {
                        index: 1,
                        usage_percent: 37.5,
                    },
                ],
                total: 25.0,
                timestamp: Instant::now(),
            },
            mem: MemSnapshot {
                total_bytes: 1000,
                available_bytes: 400,
                ..MemSnapshot::default()
            },
            gpu,
            gpus,
            gpu_engines: Vec::new(),
            cpu_topology: CpuTopology::default(),
        }
    }

    fn nvidia_snapshot() -> GpuSnapshot {
        GpuSnapshot::Nvidia {
            name: "测试 N 卡".to_owned(),
            utilization_percent: 35.0,
            memory_used_bytes: 1024,
            memory_total_bytes: 4096,
            temperature_c: None,
            power_watts: None,
        }
    }

    fn intel_snapshot() -> GpuSnapshot {
        GpuSnapshot::Intel {
            name: "测试 iGPU".to_owned(),
            utilization_percent: 55.0,
            memory_shared_bytes: 100,
            memory_dedicated_bytes: 200,
            temperature_c: None,
            power_watts: None,
        }
    }

    // ---- 服务层（fake source） ----

    #[test]
    fn monitor_snapshot_maps_cpu_memory_disk_with_fake_source() {
        let gpu = MonitorGpuDto {
            name: "测试 GPU".to_owned(),
            backend: "native".to_owned(),
            usage_percent: Some(42.0),
            memory_used_bytes: Some(256),
            memory_total_bytes: Some(1024),
        };
        let fake = FakeMonitorSource::new(
            full_snapshot(vec![gpu]),
            Some(ProcessSample {
                cpu_percent: 150.0,
                rss_bytes: 2048,
                gpu_percent: Some(30.0),
            }),
        );
        let service = MonitorService::with_data_dir(fake.clone(), "/configured/data");

        let snapshot = service.snapshot_at(Path::new("/requested/data"));
        assert_eq!(snapshot, fake.snapshot);
        assert_eq!(snapshot.timestamp_unix_ms, 1_700_000_000_123);
        assert_eq!(snapshot.cpu.usage_percent, 37.5);
        assert_eq!(snapshot.cpu.cores, vec![12.5, 62.5]);
        assert_eq!(snapshot.memory.used_bytes, 300);
        assert_eq!(snapshot.memory.total_bytes, 1000);
        assert_eq!(snapshot.disk.path, "/data");
        assert_eq!(snapshot.disk.total_bytes, 9000);
        assert_eq!(snapshot.disk.used_bytes, 3000);
        assert_eq!(snapshot.gpus.len(), 1);
        assert_eq!(
            fake.sampled_path.lock().expect("读取采样路径").as_deref(),
            Some(Path::new("/requested/data")),
            "snapshot_at 必须把调用方数据目录传给采样源"
        );

        // snapshot() 使用构造时数据目录；进程采样透传。
        let _ = service.snapshot();
        assert_eq!(
            fake.sampled_path.lock().expect("读取采样路径").as_deref(),
            Some(Path::new("/configured/data")),
            "snapshot() 必须使用构造时数据目录"
        );
        assert_eq!(
            service.sample_process(4321),
            Some(ProcessSample {
                cpu_percent: 150.0,
                rss_bytes: 2048,
                gpu_percent: Some(30.0),
            })
        );
        assert_eq!(*fake.sampled_pid.lock().expect("读取采样 pid"), Some(4321));
    }

    #[test]
    fn monitor_snapshot_without_gpus_does_not_fail() {
        let fake = FakeMonitorSource::new(full_snapshot(Vec::new()), None);
        let service = MonitorService::new(fake.clone());

        let snapshot = service.snapshot_at(Path::new("/data"));
        assert!(snapshot.gpus.is_empty(), "无 GPU 时 gpus 必须为空数组");
        assert_eq!(snapshot.timestamp_unix_ms, 1_700_000_000_123);
        assert_eq!(snapshot.cpu.usage_percent, 37.5);
        assert_eq!(snapshot.memory.total_bytes, 1000);
        assert_eq!(snapshot.disk.total_bytes, 9000);
        assert_eq!(service.sample_process(1), None);
    }

    #[test]
    fn monitor_disk_failure_is_reported_not_panicked() {
        let stamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时间")
            .as_nanos();
        let missing = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-missing-disk-{}-{stamp}",
            std::process::id()
        ));
        assert!(!missing.exists(), "测试路径必须不存在");

        let source = PlatformMonitorSource::new();
        let first = source.sample(&missing);
        assert_eq!(
            first.disk,
            MonitorDiskDto::default(),
            "磁盘采样失败时 disk 字段必须置空"
        );
        assert!(first.timestamp_unix_ms > 0);
        let warnings = source.warnings();
        assert!(
            warnings
                .iter()
                .any(|message| message.contains("磁盘") && message.contains("missing-disk")),
            "磁盘采样失败必须记录一次含路径的告警：{warnings:?}"
        );
        let recorded = warnings.len();

        let second = source.sample(&missing);
        assert_eq!(second.disk, MonitorDiskDto::default());
        assert_eq!(
            source.warnings().len(),
            recorded,
            "相同采样失败只记录一次，不随每次采样重复"
        );
        assert_eq!(
            source
                .warnings()
                .iter()
                .filter(|m| m.contains("磁盘"))
                .count(),
            1
        );
    }

    // ---- 生产映射（纯函数，不依赖真实硬件） ----

    #[test]
    fn platform_mapping_maps_cpu_memory_gpu_and_disk() {
        let sample = synthetic_sample(vec![nvidia_snapshot(), intel_snapshot()]);
        let devices = vec![
            GpuDevice::native(0, "测试 N 卡".to_owned(), GpuVendor::Nvidia),
            GpuDevice::native(1, "测试 iGPU".to_owned(), GpuVendor::Intel),
        ];
        let (gpus, failure) = collect_gpus(&sample.gpus, &devices);
        assert!(failure.is_none(), "{failure:?}");
        assert_eq!(gpus.len(), 2);
        assert_eq!(gpus[0].name, "测试 N 卡");
        assert_eq!(gpus[0].backend, "nvidia");
        assert_eq!(gpus[0].usage_percent, Some(35.0));
        assert_eq!(gpus[0].memory_used_bytes, Some(1024));
        assert_eq!(gpus[0].memory_total_bytes, Some(4096));
        assert_eq!(gpus[1].name, "测试 iGPU");
        assert_eq!(gpus[1].backend, "intel");
        assert_eq!(gpus[1].usage_percent, Some(55.0));
        assert_eq!(
            gpus[1].memory_used_bytes,
            Some(300),
            "Intel 已用显存 = 共享 + 专用"
        );
        assert_eq!(gpus[1].memory_total_bytes, None);

        let disk = MonitorDiskDto {
            path: "/data".to_owned(),
            total_bytes: 9000,
            used_bytes: 3000,
        };
        let dto = map_system_sample(&sample, gpus, disk.clone(), 123_456);
        assert_eq!(dto.timestamp_unix_ms, 123_456);
        assert_eq!(dto.cpu.usage_percent, 25.0);
        assert_eq!(dto.cpu.cores, vec![12.5, 37.5]);
        assert_eq!(dto.memory.used_bytes, 600);
        assert_eq!(dto.memory.total_bytes, 1000);
        assert_eq!(dto.disk, disk);
        assert_eq!(dto.gpus.len(), 2);
    }

    #[test]
    fn platform_mapping_maps_physical_topology_and_leaves_affinity_to_route() {
        let mut sample = synthetic_sample(Vec::new());
        sample.cpu_topology = CpuTopology::from_sibling_groups(&[vec![0, 2], vec![1, 3]], 4, true);
        let dto = map_system_sample(&sample, Vec::new(), MonitorDiskDto::default(), 7);
        assert!(dto.cpu.topology.detected);
        assert_eq!(
            dto.cpu.topology.physical_cores,
            vec![
                MonitorPhysicalCoreDto {
                    order: 0,
                    logical_cores: vec![0, 2],
                },
                MonitorPhysicalCoreDto {
                    order: 1,
                    logical_cores: vec![1, 3],
                },
            ]
        );
        assert_eq!(
            dto.cpu.processor_affinity, "",
            "服务层不持有设置；亲和性由 Web 路由从当前设置填入"
        );

        // 无拓扑/空 CPU 采样时返回空 DTO（不伪造拓扑）。
        let mut empty = synthetic_sample(Vec::new());
        empty.cpu = CpuSnapshot {
            per_core: Vec::new(),
            total: 0.0,
            timestamp: Instant::now(),
        };
        let empty_dto = map_system_sample(&empty, Vec::new(), MonitorDiskDto::default(), 8);
        assert_eq!(empty_dto.cpu, MonitorCpuDto::default());
    }

    #[test]
    fn platform_gpu_mapping_handles_unavailable_and_device_fallback() {
        // 有设备但采样不可用：仍列出设备（无指标）并返回失败原因（记录一次告警）。
        let devices = vec![GpuDevice::native(0, "测试 GPU".to_owned(), GpuVendor::Amd)];
        let (gpus, failure) = collect_gpus(&[GpuSnapshot::Unavailable], &devices);
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].name, "测试 GPU");
        assert_eq!(gpus[0].backend, "amd");
        assert_eq!(gpus[0].usage_percent, None);
        assert_eq!(gpus[0].memory_used_bytes, None);
        assert_eq!(gpus[0].memory_total_bytes, None);
        assert!(failure.as_deref().unwrap_or_default().contains("不可用"));

        // 无设备：gpus 为空且不算失败（不 panic）。
        let (empty, failure) = collect_gpus(&[GpuSnapshot::Unavailable], &[]);
        assert!(empty.is_empty());
        assert!(failure.is_none());

        // 采样可用但枚举为空：仍保留采样结果。
        let (usable, failure) = collect_gpus(&[nvidia_snapshot()], &[]);
        assert_eq!(usable.len(), 1);
        assert_eq!(usable[0].backend, "nvidia");
        assert!(failure.is_none());
    }

    #[test]
    fn platform_mapping_zero_cpu_and_memory_uses_empty_fields() {
        let mut sample = synthetic_sample(Vec::new());
        sample.cpu = CpuSnapshot {
            per_core: Vec::new(),
            total: 0.0,
            timestamp: Instant::now(),
        };
        sample.mem = MemSnapshot::default();
        let dto = map_system_sample(&sample, Vec::new(), MonitorDiskDto::default(), 1);
        assert_eq!(dto.cpu, MonitorCpuDto::default());
        assert_eq!(dto.memory, MonitorMemoryDto::default());
        assert!(dto.gpus.is_empty());

        // NVIDIA 显存总量为 0 表示未取得数据：DTO 省略显存字段（不伪造 0 值）。
        let (gpus, failure) = collect_gpus(
            &[GpuSnapshot::Nvidia {
                name: "无显存数据的 N 卡".to_owned(),
                utilization_percent: 0.0,
                memory_used_bytes: 0,
                memory_total_bytes: 0,
                temperature_c: None,
                power_watts: None,
            }],
            &[],
        );
        assert!(failure.is_none());
        assert_eq!(gpus.len(), 1);
        assert_eq!(gpus[0].memory_used_bytes, None);
        assert_eq!(gpus[0].memory_total_bytes, None);
        assert_eq!(gpus[0].usage_percent, Some(0.0));
    }

    #[test]
    fn platform_sample_process_rejects_pid_zero() {
        let source = PlatformMonitorSource::new();
        assert_eq!(source.sample_process(0), None);
    }
}
