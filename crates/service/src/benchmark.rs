//! 编码器基准测试服务（无 UI 依赖的 headless 实现）。
//!
//! 行为对齐桌面 `crates/ui/src/benchmark.rs`（`service` 不得依赖 `ui`，故在 service
//! 内保留等价纯函数并加等价测试）：
//! - 分辨率表与桌面 `RESOLUTIONS` 一致（6 档，默认 1080P）；
//! - 命令由 `core::command::benchmark::generate_benchmark_stage` 生成（10 秒合成 `testsrc2`
//!   片源、仅视频、丢弃输出），不修改请求预设；预设校验/错误直接来自 core；
//! - 后台线程通过注入的 `core::queue::engine::{ProcessRunner, PlanProvider}`
//!   （生产为 `platform::engine_adapter::platform_runner`/`platform_feature_planner`）执行；
//!   ffmpeg 路径从共享 `FeatureProgramsTable` 的 `PrimaryEncode` 功能实时读取；
//! - 帧进度解析（`frame=` 行）、首帧后 10 秒窗口、15 秒无首帧超时、逐秒桶汇总、
//!   资源样本聚合与桌面等价；
//! - 资源采样经注入的 [`MonitorService::sample_process`]（生产包裹
//!   `platform::monitor::Monitor::sample_process`）：CPU 换算为全核合计 100% 口径、RAM 为
//!   进程工作集、GPU 仅 Windows 有逐进程样本（其它平台 `samples == 0`，不伪造 0 值）；
//! - 临时目录为 `<data>/tmp/benchmark-*`（`<data>` 取 [`MonitorService::data_dir`]），
//!   子进程工作目录指向该临时目录；完成/失败/取消/线程创建失败均清理，不写用户预设、
//!   `Settings.json` 或其它用户数据；
//! - 运行记录仅内存保存（重启丢失）；`status` 返回完成/失败/取消终态；`cancel` 终止子进程
//!   并等待工作线程收尾（取消后状态立即为 `cancelled`，临时目录已清理）；
//! - 失败时向 `ServiceEventBus` 发布一次 `ServiceEvent::Error`（标题「基准测试失败」），
//!   完成/取消不发布通知（与桌面基准页无 toast 一致）。
//!
//! 与桌面的已知差异：桌面在用户取消且已有样本时保留部分结果并在 UI 展示；Web DTO 的
//! `result` 仅完成时提供，故取消状态不返回 `result`（`state = cancelled`）。

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crossbeam_channel::Receiver;
use ffmpegfreeui_rs_core::command::benchmark::generate_benchmark_stage;
use ffmpegfreeui_rs_core::ffmpeg::{FeatureProgramsTable, FfmpegFeature};
use ffmpegfreeui_rs_core::queue::engine::{
    ChildHandle, ExitInfo, LineEvent, PlanProvider, ProcessRunner, SpawnSpec,
};
use ffmpegfreeui_rs_platform::monitor::detect_cpu_groups;

use crate::api::benchmark::{
    BenchmarkProgressDto, BenchmarkResultDto, BenchmarkRunDto, BenchmarkRunState, ResourceStatsDto,
};
use crate::events::{ServiceEvent, ServiceEventBus};
use crate::monitor::MonitorService;

pub use crate::api::benchmark::{BenchmarkRequest, BenchmarkRunId, DEFAULT_RESOLUTION_INDEX};

/// 基准测试窗口（秒）：首帧后 10 秒截止（对齐桌面 `ui::benchmark::TEST_SECONDS`）。
pub const TEST_SECONDS: f64 = 10.0;
/// 无首帧超时（对齐桌面 `ui::benchmark::FIRST_FRAME_TIMEOUT`）。
pub const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(15);
/// CPU/RAM/GPU 采样周期（对齐桌面 `ui::benchmark::SAMPLE_INTERVAL`）。
pub const SAMPLE_INTERVAL: Duration = Duration::from_millis(500);
/// 终止进程树宽限期（对齐桌面 `ui::benchmark::TERMINATE_GRACE`）。
pub const TERMINATE_GRACE: Duration = Duration::from_secs(2);
/// stderr 尾部保留上限（对齐桌面 `STDERR_TAIL_LIMIT`）。
const STDERR_TAIL_LIMIT: usize = 8192;
/// 输出 EOF 后等待子进程自然退出的上限（对齐桌面行为）。
const EARLY_EXIT_WAIT: Duration = Duration::from_millis(1000);
/// 收尾时等待 stderr 读取线程送行的上限（对齐桌面行为）。
const STDERR_TAIL_WAIT: Duration = Duration::from_millis(300);
/// 主循环无输出时的轮询间隔（用于检查取消/超时）。
const LOOP_POLL: Duration = Duration::from_millis(50);

/// 一个分辨率档位（字段与桌面 `ui::benchmark::BenchmarkResolution` 一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BenchmarkResolution {
    /// 档位显示名（720P/900P/…）。
    pub label: &'static str,
    /// 宽。
    pub width: u32,
    /// 高。
    pub height: u32,
}

/// 分辨率档位表（顺序与桌面 `RESOLUTIONS` 一致）。
pub const RESOLUTIONS: [BenchmarkResolution; 6] = [
    BenchmarkResolution {
        label: "720P",
        width: 1280,
        height: 720,
    },
    BenchmarkResolution {
        label: "900P",
        width: 1600,
        height: 900,
    },
    BenchmarkResolution {
        label: "1080P",
        width: 1920,
        height: 1080,
    },
    BenchmarkResolution {
        label: "1440P",
        width: 2560,
        height: 1440,
    },
    BenchmarkResolution {
        label: "2160P",
        width: 3840,
        height: 2160,
    },
    BenchmarkResolution {
        label: "4320P",
        width: 7680,
        height: 4320,
    },
];

/// 帧数统计结果（与桌面 `ui::benchmark::FrameSummary` 一致）。
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct FrameSummary {
    /// 总编码帧数（最后样本）。
    pub total_frames: u64,
    /// 平均 FPS（总帧数 / 实测时长）。
    pub average_fps: f64,
    /// 逐秒桶最低 FPS。
    pub min_fps: f64,
    /// 逐秒桶最高 FPS。
    pub max_fps: f64,
}

/// 解析 `-progress pipe:1` 的 `frame=` 行（与桌面 `parse_progress_frame` 等价）。
#[must_use]
pub fn parse_progress_frame(line: &str) -> Option<u64> {
    let raw = line.strip_prefix("frame=")?;
    let value = raw.trim();
    if value.is_empty() || !value.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

/// 汇总帧数（与桌面 `summarize_frames` 等价）。
#[must_use]
pub fn summarize_frames(samples: &[(f64, u64)], duration_secs: f64) -> Option<FrameSummary> {
    if samples.is_empty() || !duration_secs.is_finite() || duration_secs <= 0.0 {
        return None;
    }
    let total_frames = samples.last()?.1;
    let mut per_second: Vec<f64> = Vec::new();
    let mut previous: u64 = 0;
    let mut current: u64 = 0;
    let mut index = 0usize;
    let whole_seconds = duration_secs.floor().max(0.0) as u64;
    for second in 1..=whole_seconds {
        while index < samples.len() && samples[index].0 <= second as f64 {
            current = samples[index].1;
            index += 1;
        }
        per_second.push(current.saturating_sub(previous) as f64);
        previous = current;
    }
    let average_fps = total_frames as f64 / duration_secs;
    if per_second.is_empty() {
        per_second.push(average_fps);
    }
    let mut min_fps = f64::INFINITY;
    let mut max_fps = f64::NEG_INFINITY;
    for value in per_second {
        min_fps = min_fps.min(value);
        max_fps = max_fps.max(value);
    }
    Some(FrameSummary {
        total_frames,
        average_fps,
        min_fps,
        max_fps,
    })
}

/// 由资源样本构造统计（与桌面 `ResourceStats::from_samples` 等价）。
#[must_use]
pub fn resource_stats_from_samples(values: &[f64]) -> ResourceStatsDto {
    let mut stats = ResourceStatsDto::default();
    let mut sum = 0.0;
    for value in values.iter().copied() {
        if !value.is_finite() || value < 0.0 {
            continue;
        }
        if stats.samples == 0 {
            stats.min = value;
            stats.max = value;
        } else {
            stats.min = stats.min.min(value);
            stats.max = stats.max.max(value);
        }
        stats.samples += 1;
        sum += value;
    }
    if stats.samples > 0 {
        stats.average = sum / stats.samples as f64;
    }
    stats
}

/// 失败提示正文（错误 + stderr 尾部；与桌面 `build_failure_message` 等价）。
fn build_failure_message(error: &str, stderr_tail: &str) -> String {
    let mut message = error.trim().to_owned();
    let tail = stderr_tail.trim();
    if !tail.is_empty() {
        message.push_str("\n\nFFmpeg 错误输出（末尾）：\n");
        message.push_str(tail);
    }
    message
}

/// 超时/窗口参数（默认对齐桌面；测试可注入短值）。
#[derive(Debug, Clone, Copy)]
struct BenchmarkLimits {
    test_seconds: f64,
    first_frame_timeout: Duration,
    sample_interval: Duration,
    terminate_grace: Duration,
}

impl Default for BenchmarkLimits {
    fn default() -> Self {
        Self {
            test_seconds: TEST_SECONDS,
            first_frame_timeout: FIRST_FRAME_TIMEOUT,
            sample_interval: SAMPLE_INTERVAL,
            terminate_grace: TERMINATE_GRACE,
        }
    }
}

/// 单次运行记录（注册表内部）。
struct RunRecord {
    state: BenchmarkRunState,
    progress: Option<BenchmarkProgressDto>,
    result: Option<BenchmarkResultDto>,
    error: Option<String>,
    /// 取消标志（worker 与 `cancel` 共享）。
    cancel: Arc<AtomicBool>,
    /// 子进程句柄槽（worker 收尾时取走；`cancel` 可先终止整棵进程树）。
    child: ChildSlot,
    /// 工作线程句柄（`cancel`/`shutdown` 负责 join）。
    worker: Option<JoinHandle<()>>,
}

/// 子进程句柄共享槽（`Box<dyn ChildHandle>` 为 `Send`，Mutex 串行访问）。
type ChildSlot = Arc<Mutex<Option<Box<dyn ChildHandle>>>>;

/// 测试注入的收尾同步钩子（仅测试构建存在，用于确定性覆盖取消/完成终态竞态）。
#[cfg(test)]
type FinalizeHook = Arc<dyn Fn() + Send + Sync>;

/// 基准测试服务（`Arc` 共享；后台运行记录仅内存保存）。
pub struct BenchmarkService {
    runner: Arc<dyn ProcessRunner>,
    _planner: Arc<dyn PlanProvider>,
    feature_programs: Arc<RwLock<FeatureProgramsTable>>,
    monitor: Arc<MonitorService>,
    events: Arc<ServiceEventBus>,
    tmp_root: PathBuf,
    limits: BenchmarkLimits,
    next_id: AtomicU64,
    runs: Arc<Mutex<HashMap<BenchmarkRunId, RunRecord>>>,
    /// 测试注入的收尾同步钩子；生产构建不存在。worker 算出终态候选后、写记录前调用。
    #[cfg(test)]
    finalize_hook: Option<FinalizeHook>,
}

impl BenchmarkService {
    /// 构造基准测试服务。
    ///
    /// `runner`/`planner` 固定使用 `core::queue::engine::{ProcessRunner, PlanProvider}`
    /// （与 `platform::engine_adapter::platform_runner()`/`platform_feature_planner()` 返回
    /// 类型一致；不得误用 `platform::process::ProcessRunner`）；`feature_programs`
    /// 提供 8 功能 ffmpeg/ffprobe 路径表（基准使用 `PrimaryEncode` 的 ffmpeg）；
    /// `monitor` 提供进程资源采样与数据目录（临时目录为 `<data>/tmp`）；`events` 用于失败
    /// 错误事件。
    #[must_use]
    pub fn new(
        runner: Arc<dyn ProcessRunner>,
        planner: Arc<dyn PlanProvider>,
        feature_programs: Arc<RwLock<FeatureProgramsTable>>,
        monitor: Arc<MonitorService>,
        events: Arc<ServiceEventBus>,
    ) -> Arc<Self> {
        let tmp_root = monitor.data_dir().join("tmp");
        Arc::new(Self {
            runner,
            _planner: planner,
            feature_programs,
            monitor,
            events,
            tmp_root,
            limits: BenchmarkLimits::default(),
            next_id: AtomicU64::new(0),
            runs: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(test)]
            finalize_hook: None,
        })
    }

    /// 发起一次基准测试：校验分辨率/生成命令/创建临时目录/启动子进程与后台线程。
    ///
    /// 校验失败返回简体中文错误（Web 映射 422）；成功返回运行 id（状态 `running`）。
    pub fn start(&self, req: BenchmarkRequest) -> Result<BenchmarkRunId, String> {
        let resolution = RESOLUTIONS
            .get(req.resolution_index)
            .copied()
            .ok_or_else(|| {
                format!(
                    "基准测试分辨率下标非法：{}（有效范围 0..{}）。",
                    req.resolution_index,
                    RESOLUTIONS.len()
                )
            })?;
        let stage = generate_benchmark_stage(&req.preset, resolution.width, resolution.height)
            .map_err(|error| format!("无法生成基准测试命令：{error}"))?;
        let program = self
            .feature_programs
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(FfmpegFeature::PrimaryEncode)
            .ffmpeg
            .clone();

        // 回收已结束运行的工作线程句柄，避免长生命周期服务积累已完成的 join 句柄。
        let finished: Vec<JoinHandle<()>> = {
            let mut runs = self
                .runs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            runs.values_mut()
                .filter(|record| record.state != BenchmarkRunState::Running)
                .filter_map(|record| record.worker.take())
                .collect()
        };
        for handle in finished {
            let _ = handle.join();
        }

        let tmp_dir = create_benchmark_temp_dir(&self.tmp_root)?;
        let temp = TempDirGuard::new(tmp_dir.clone());
        let spec = SpawnSpec::new(program)
            .args(stage.argv.clone())
            .cwd(tmp_dir.clone());
        let child = self
            .runner
            .spawn(spec)
            .map_err(|error| format!("基准测试启动失败：{error}"))?;
        let pid = child.pid();
        let stdout = child.stdout_lines().clone();
        let stderr = child.stderr_lines().clone();
        let cancel = Arc::new(AtomicBool::new(false));
        let child_slot: ChildSlot = Arc::new(Mutex::new(Some(child)));
        let id = format!(
            "benchmark-{}",
            self.next_id.fetch_add(1, Ordering::SeqCst) + 1
        );
        {
            let mut runs = self
                .runs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            runs.insert(
                id.clone(),
                RunRecord {
                    state: BenchmarkRunState::Running,
                    progress: Some(BenchmarkProgressDto::default()),
                    result: None,
                    error: None,
                    cancel: Arc::clone(&cancel),
                    child: Arc::clone(&child_slot),
                    worker: None,
                },
            );
        }
        let context = WorkerContext {
            id: id.clone(),
            runs: Arc::clone(&self.runs),
            events: Arc::clone(&self.events),
            monitor: Arc::clone(&self.monitor),
            limits: self.limits,
            cancel,
            child: Arc::clone(&child_slot),
            stdout,
            stderr,
            pid,
            temp,
            #[cfg(test)]
            finalize_hook: self.finalize_hook.clone(),
        };
        let spawned = thread::Builder::new()
            .name(format!("ffmpegfreeui-rs-benchmark-{id}"))
            .spawn(move || run_worker(context));
        match spawned {
            Ok(handle) => {
                let mut runs = self
                    .runs
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some(record) = runs.get_mut(&id) {
                    record.worker = Some(handle);
                }
                Ok(id)
            }
            Err(error) => {
                // 闭包在 spawn 失败时被丢弃：临时目录守卫与子进程句柄随之清理。
                self.runs
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(&id);
                Err(format!("无法创建基准测试线程：{error}"))
            }
        }
    }

    /// 查询运行状态（未知 id 返回 `None`）。
    #[must_use]
    pub fn status(&self, id: &str) -> Option<BenchmarkRunDto> {
        let runs = self
            .runs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        runs.get(id).map(|record| BenchmarkRunDto {
            id: id.to_owned(),
            state: record.state,
            progress: record.progress,
            result: record.result,
            error: record.error.clone(),
        })
    }

    /// 取消运行：停止子进程、标记 `cancelled` 并等待临时目录清理完成。
    ///
    /// 未知 id 或非运行中返回 `false`；取消成功返回 `true`。
    pub fn cancel(&self, id: &str) -> bool {
        let (child, worker) = {
            let mut runs = self
                .runs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(record) = runs.get_mut(id) else {
                return false;
            };
            if record.state != BenchmarkRunState::Running {
                return false;
            }
            record.state = BenchmarkRunState::Cancelled;
            record.progress = None;
            record.result = None;
            record.error = None;
            record.cancel.store(true, Ordering::SeqCst);
            (Arc::clone(&record.child), record.worker.take())
        };
        // 在注册表锁外终止子进程并等待工作线程收尾（临时目录在终态前清理）。
        terminate_child(&child, self.limits.terminate_grace);
        if let Some(worker) = worker {
            let _ = worker.join();
        }
        true
    }

    /// 服务关闭：取消全部运行中的基准并 join 全部工作线程（清理临时目录；幂等）。
    pub fn shutdown(&self) {
        let running: Vec<BenchmarkRunId> = {
            let runs = self
                .runs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            runs.iter()
                .filter(|(_, record)| record.state == BenchmarkRunState::Running)
                .map(|(id, _)| id.clone())
                .collect()
        };
        for id in running {
            let _ = self.cancel(&id);
        }
        let handles: Vec<JoinHandle<()>> = {
            let mut runs = self
                .runs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            runs.values_mut()
                .filter_map(|record| record.worker.take())
                .collect()
        };
        for handle in handles {
            let _ = handle.join();
        }
    }
}

impl Drop for BenchmarkService {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 工作线程上下文（不持有 `Arc<BenchmarkService>`，避免与 `Drop` 形成引用环）。
struct WorkerContext {
    id: BenchmarkRunId,
    runs: Arc<Mutex<HashMap<BenchmarkRunId, RunRecord>>>,
    events: Arc<ServiceEventBus>,
    monitor: Arc<MonitorService>,
    limits: BenchmarkLimits,
    cancel: Arc<AtomicBool>,
    child: ChildSlot,
    stdout: Receiver<LineEvent>,
    stderr: Receiver<LineEvent>,
    pid: u32,
    temp: TempDirGuard,
    #[cfg(test)]
    finalize_hook: Option<FinalizeHook>,
}

/// 临时目录守卫：正常路径显式 [`TempDirGuard::cleanup`]，panic/提前返回由 `Drop` 兜底。
struct TempDirGuard {
    path: Option<PathBuf>,
}

impl TempDirGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn cleanup(mut self) {
        if let Some(path) = self.path.take() {
            remove_temp_dir(&path);
        }
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_dir_all(path);
        }
    }
}

fn remove_temp_dir(path: &Path) {
    if let Err(error) = fs::remove_dir_all(path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        eprintln!(
            "[ffmpegfreeui-rs][警告] 清理基准测试临时目录失败（{}）：{error}",
            path.display()
        );
    }
}

static NEXT_TEMP_DIR: AtomicU64 = AtomicU64::new(1);

/// 在 `<data>/tmp` 下创建唯一临时目录 `benchmark-<pid>-<millis>-<seq>`。
fn create_benchmark_temp_dir(tmp_root: &Path) -> Result<PathBuf, String> {
    fs::create_dir_all(tmp_root).map_err(|error| {
        format!(
            "无法创建基准测试临时根目录（{}）：{error}",
            tmp_root.display()
        )
    })?;
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let pid = std::process::id();
    for _ in 0..128 {
        let seq = NEXT_TEMP_DIR.fetch_add(1, Ordering::Relaxed);
        let path = tmp_root.join(format!("benchmark-{pid}-{millis}-{seq}"));
        match fs::create_dir(&path) {
            Ok(()) => return Ok(path),
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(error) => {
                return Err(format!(
                    "无法创建基准测试临时目录（{}）：{error}",
                    path.display()
                ));
            }
        }
    }
    Err(format!(
        "无法创建基准测试临时目录（{}）：重试后仍冲突",
        tmp_root.display()
    ))
}

/// 终止子进程树（不取走句柄；可重复调用）。
fn terminate_child(slot: &ChildSlot, grace: Duration) {
    let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(child) = guard.as_mut() {
        let _ = child.terminate_tree(grace);
    }
}

fn try_wait_child(slot: &ChildSlot) -> Option<ExitInfo> {
    let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.as_mut()?.try_wait().ok().flatten()
}

/// 有界等待子进程自然退出（输出 EOF 后避免把正常结束误判为异常终止）。
fn wait_for_exit(slot: &ChildSlot, timeout: Duration) -> Option<ExitInfo> {
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(exit) = try_wait_child(slot) {
            return Some(exit);
        }
        if Instant::now() >= deadline {
            return None;
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// 取走子进程句柄并收尾（终止整棵进程树 + 收尸）。
fn finish_child(slot: &ChildSlot, grace: Duration) {
    let mut guard = slot.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(mut child) = guard.take() {
        let _ = child.terminate_tree(grace);
        let _ = child.wait();
    }
}

/// 更新运行中进度（仅在仍为 `Running` 时生效；取消/完成后不得写回）。
fn update_progress(
    runs: &Arc<Mutex<HashMap<BenchmarkRunId, RunRecord>>>,
    id: &str,
    progress: BenchmarkProgressDto,
) {
    let mut guard = runs.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(record) = guard.get_mut(id)
        && record.state == BenchmarkRunState::Running
    {
        record.progress = Some(progress);
    }
}

/// 资源样本聚合（内部形式）。
#[derive(Debug, Default)]
struct SampledResources {
    cpu: ResourceStatsDto,
    ram: ResourceStatsDto,
    gpu: ResourceStatsDto,
}

fn detect_core_count() -> f64 {
    detect_cpu_groups()
        .iter()
        .map(|group| group.core_count)
        .sum::<usize>()
        .max(1) as f64
}

/// 每 `interval` 采样一次子进程 CPU/RAM/GPU（首拍只建立 CPU/GPU 差分基线；RAM 首拍即记录）。
fn sample_resources(
    monitor: &MonitorService,
    pid: u32,
    stop: &AtomicBool,
    interval: Duration,
    core_count: f64,
) -> SampledResources {
    let mut cpu_values: Vec<f64> = Vec::new();
    let mut ram_values: Vec<f64> = Vec::new();
    let mut gpu_values: Vec<f64> = Vec::new();
    let mut first_tick = true;
    loop {
        if stop.load(Ordering::SeqCst) {
            break;
        }
        let Some(snapshot) = monitor.sample_process(pid) else {
            break;
        };
        if !first_tick {
            // `sample_process` 是「单核满载 ≈ 100%」口径；换算为桌面基准的「全核合计 100%」。
            let all_cores = (snapshot.cpu_percent / core_count).clamp(0.0, 100.0);
            cpu_values.push(all_cores);
        }
        if snapshot.rss_bytes > 0 {
            ram_values.push(snapshot.rss_bytes as f64);
        }
        if let Some(gpu_percent) = snapshot.gpu_percent {
            gpu_values.push(f64::from(gpu_percent));
        }
        first_tick = false;
        let deadline = Instant::now() + interval;
        while Instant::now() < deadline {
            if stop.load(Ordering::SeqCst) {
                return SampledResources {
                    cpu: resource_stats_from_samples(&cpu_values),
                    ram: resource_stats_from_samples(&ram_values),
                    gpu: resource_stats_from_samples(&gpu_values),
                };
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            thread::sleep(remaining.min(Duration::from_millis(20)));
        }
    }
    SampledResources {
        cpu: resource_stats_from_samples(&cpu_values),
        ram: resource_stats_from_samples(&ram_values),
        gpu: resource_stats_from_samples(&gpu_values),
    }
}

/// 追加一行到 stderr 尾部并按上限截断（保留最后 N 字节、字符边界安全）。
fn append_tail(tail: &mut String, line: &str) {
    let line = line.trim_end();
    if line.is_empty() {
        return;
    }
    if !tail.is_empty() {
        tail.push('\n');
    }
    tail.push_str(line);
    if tail.len() > STDERR_TAIL_LIMIT {
        let mut start = tail.len() - STDERR_TAIL_LIMIT;
        while start < tail.len() && !tail.is_char_boundary(start) {
            start += 1;
        }
        tail.drain(..start);
    }
}

fn drain_stderr(receiver: &Receiver<LineEvent>, tail: &mut String) {
    while let Ok(event) = receiver.try_recv() {
        match event {
            LineEvent::Line(line) | LineEvent::Error(line) => append_tail(tail, &line),
            LineEvent::Truncated { text, .. } => append_tail(tail, &text),
        }
    }
}

fn drain_stderr_blocking(receiver: &Receiver<LineEvent>, tail: &mut String, max_wait: Duration) {
    let deadline = Instant::now() + max_wait;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return;
        }
        match receiver.recv_timeout(remaining) {
            Ok(LineEvent::Line(line) | LineEvent::Error(line)) => append_tail(tail, &line),
            Ok(LineEvent::Truncated { text, .. }) => append_tail(tail, &text),
            Err(_) => return,
        }
    }
}

/// 基准测试后台工作线程（帧率解析/窗口/超时/资源采样/收尾与清理）。
fn run_worker(context: WorkerContext) {
    let WorkerContext {
        id,
        runs,
        events,
        monitor,
        limits,
        cancel,
        child,
        stdout,
        stderr,
        pid,
        temp,
        #[cfg(test)]
        finalize_hook,
    } = context;
    let core_count = detect_core_count();
    let sampler_stop = Arc::new(AtomicBool::new(false));
    let sampler = {
        let stop = Arc::clone(&sampler_stop);
        let monitor = Arc::clone(&monitor);
        let interval = limits.sample_interval;
        thread::Builder::new()
            .name("ffmpegfreeui-rs-benchmark-sample".to_owned())
            .spawn(move || sample_resources(&monitor, pid, &stop, interval, core_count))
            .ok()
    };

    let mut stderr_tail = String::new();
    let mut samples: Vec<(f64, u64)> = Vec::new();
    let mut first_frame_at: Option<Instant> = None;
    let mut first_frames: u64 = 0;
    let mut cancelled = false;
    let mut first_frame_timeout = false;
    let mut output_closed = false;
    let started = Instant::now();

    loop {
        if cancel.load(Ordering::SeqCst) {
            cancelled = true;
            break;
        }
        if let Some(first) = first_frame_at {
            if first.elapsed().as_secs_f64() >= limits.test_seconds {
                break;
            }
        } else if started.elapsed() >= limits.first_frame_timeout {
            first_frame_timeout = true;
            break;
        }

        let mut stdout_closed = false;
        match stdout.recv_timeout(LOOP_POLL) {
            Ok(LineEvent::Line(line)) => {
                if let Some(frames) = parse_progress_frame(&line) {
                    let now = Instant::now();
                    if first_frame_at.is_none() {
                        first_frame_at = Some(now);
                        first_frames = frames;
                    }
                    let elapsed = first_frame_at
                        .map(|first| first.elapsed().as_secs_f64())
                        .unwrap_or(0.0);
                    if elapsed >= limits.test_seconds {
                        break;
                    }
                    let cumulative = frames.saturating_sub(first_frames);
                    samples.push((elapsed, cumulative));
                    update_progress(
                        &runs,
                        &id,
                        BenchmarkProgressDto {
                            seconds: elapsed,
                            first_frame_seen: true,
                        },
                    );
                }
            }
            Ok(LineEvent::Truncated { .. }) => {}
            Ok(LineEvent::Error(message)) => append_tail(&mut stderr_tail, &message),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => stdout_closed = true,
        }
        drain_stderr(&stderr, &mut stderr_tail);
        if stdout_closed {
            output_closed = true;
            break;
        }
    }
    // 取消可能在循环退出后才被置位（如子进程先退出）。
    if cancel.load(Ordering::SeqCst) {
        cancelled = true;
    }
    let measured_secs = first_frame_at.map_or(0.0, |first| {
        first.elapsed().as_secs_f64().min(limits.test_seconds)
    });
    sampler_stop.store(true, Ordering::SeqCst);
    let resources = sampler
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default();

    // 输出 EOF 与进程真正退出之间可能有竞态；先有界等待自然退出，避免误判。
    let early_exit_code = if output_closed {
        wait_for_exit(&child, EARLY_EXIT_WAIT).and_then(|exit| exit.code)
    } else {
        try_wait_child(&child).and_then(|exit| exit.code)
    };
    finish_child(&child, limits.terminate_grace);
    drain_stderr_blocking(&stderr, &mut stderr_tail, STDERR_TAIL_WAIT);
    drain_stderr(&stderr, &mut stderr_tail);
    // 临时目录在终态可见前清理（清理失败只记警告，不覆盖运行结果）。
    temp.cleanup();

    let mut error: Option<String> = None;
    if first_frame_timeout {
        error = Some(format!(
            "基准测试超时：{:.0} 秒内未收到任何编码进度（首帧）。已终止测试，请检查当前编码器/视频参数能否在本机 ffmpeg 上正常初始化。",
            limits.first_frame_timeout.as_secs_f64()
        ));
    } else if !cancelled && measured_secs < limits.test_seconds {
        if early_exit_code != Some(0) || samples.is_empty() {
            let detail = stderr_tail.trim();
            error = Some(if detail.is_empty() {
                match early_exit_code {
                    Some(code) => format!("FFmpeg 未返回可用的编码进度（退出码 {code}）。"),
                    None => "FFmpeg 未返回可用的编码进度（进程被异常终止）。".to_owned(),
                }
            } else {
                detail.to_owned()
            });
        }
    } else if !cancelled && samples.is_empty() {
        error = Some("基准测试未收到任何编码进度样本，已终止测试。".to_owned());
    }

    let result = if error.is_none() && !cancelled {
        summarize_frames(&samples, measured_secs).map(|summary| BenchmarkResultDto {
            total_frames: summary.total_frames,
            average_fps: summary.average_fps,
            min_fps: summary.min_fps,
            max_fps: summary.max_fps,
            duration_secs: measured_secs,
            cpu: resources.cpu,
            ram: resources.ram,
            gpu: resources.gpu,
        })
    } else {
        None
    };

    let (state, error, result) = if cancel.load(Ordering::SeqCst) {
        (BenchmarkRunState::Cancelled, None, None)
    } else if let Some(error) = error {
        (BenchmarkRunState::Failed, Some(error), None)
    } else if let Some(result) = result {
        (BenchmarkRunState::Completed, None, Some(result))
    } else {
        (
            BenchmarkRunState::Failed,
            Some("基准测试未产生可用统计结果。".to_owned()),
            None,
        )
    };
    #[cfg(test)]
    if let Some(hook) = &finalize_hook {
        hook();
    }
    // 终态提交（与 `cancel` 的注册表锁串行）：
    // - 取消是终态：`cancel` 已在锁内置为 `cancelled` 并置位取消标志；即使本线程在
    //   取消前已算出 completed/failed 候选，也不得覆盖取消，更不能补发失败事件；
    // - 仅 `running` 记录允许写入本次候选终态；已有终态一律不覆盖（防御）。
    let publish_error = {
        let mut guard = runs.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        match guard.get_mut(&id) {
            Some(record)
                if record.state == BenchmarkRunState::Cancelled
                    || record.cancel.load(Ordering::SeqCst) =>
            {
                record.state = BenchmarkRunState::Cancelled;
                record.progress = None;
                record.result = None;
                record.error = None;
                None
            }
            Some(record) if record.state == BenchmarkRunState::Running => {
                record.state = state;
                record.progress = None;
                record.result = result;
                record.error = error.clone();
                if state == BenchmarkRunState::Failed {
                    error
                } else {
                    None
                }
            }
            _ => None,
        }
    };
    if let Some(error) = publish_error {
        let text = build_failure_message(&error, &stderr_tail);
        events.publish(ServiceEvent::Error {
            title: "基准测试失败".to_owned(),
            text,
        });
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::Path;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{Arc, Mutex, RwLock};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use crossbeam_channel::{Receiver, unbounded};
    use ffmpegfreeui_rs_core::ffmpeg::FeatureProgramsTable;
    use ffmpegfreeui_rs_core::preset::PresetV6;
    use ffmpegfreeui_rs_core::queue::engine::{
        ChildHandle, CommandPlan, ExitInfo, GeneratedStage, LineEvent, PlanProvider, ProcessError,
        ProcessRunner, SpawnSpec,
    };
    use ffmpegfreeui_rs_platform::monitor::detect_cpu_groups;

    use super::*;
    use crate::api::benchmark::{BenchmarkRequest, BenchmarkRunState, ResourceStatsDto};
    use crate::events::{ServiceEvent, ServiceEventBus};
    use crate::monitor::{MonitorService, MonitorSource, PlatformMonitorSource, ProcessSample};

    // -----------------------------------------------------------------------
    // 测试夹具：临时目录、fake 进程、fake 计划器、fake 监控源
    // -----------------------------------------------------------------------

    static NEXT_TEST_DIR: AtomicU32 = AtomicU32::new(1);

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(tag: &str) -> Self {
            let stamp = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("系统时间")
                .as_nanos();
            let seq = NEXT_TEST_DIR.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "ffmpegfreeui-rs-{tag}-{}-{stamp}-{seq}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("创建测试目录");
            Self { path }
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    #[derive(Clone)]
    enum FakeScript {
        Emit {
            stdout: Vec<String>,
            stderr: Vec<String>,
            delay: Duration,
            exit_code: i32,
        },
        StreamFrames {
            interval: Duration,
        },
        Silent,
    }

    struct FakeShared {
        exited: Mutex<Option<ExitInfo>>,
        terminated: AtomicBool,
        stop: AtomicBool,
    }

    impl FakeShared {
        fn set_exited(&self, info: ExitInfo) {
            let mut guard = self.exited.lock().expect("fake exited");
            if guard.is_none() {
                *guard = Some(info);
            }
        }
    }

    struct FakeChild {
        pid: u32,
        stdout: Receiver<LineEvent>,
        stderr: Receiver<LineEvent>,
        shared: Arc<FakeShared>,
        terminated_flag: Arc<AtomicBool>,
        producer: Option<JoinHandle<()>>,
    }

    impl FakeChild {
        fn new(script: FakeScript, terminated_flag: Arc<AtomicBool>) -> Self {
            static NEXT_PID: AtomicU32 = AtomicU32::new(41_000);
            let pid = NEXT_PID.fetch_add(1, Ordering::Relaxed);
            let (out_tx, out_rx) = unbounded();
            let (err_tx, err_rx) = unbounded();
            let shared = Arc::new(FakeShared {
                exited: Mutex::new(None),
                terminated: AtomicBool::new(false),
                stop: AtomicBool::new(false),
            });
            let producer_shared = Arc::clone(&shared);
            let producer = thread::Builder::new()
                .name(format!("fake-benchmark-{pid}"))
                .spawn(move || match script {
                    FakeScript::Emit {
                        stdout,
                        stderr,
                        delay,
                        exit_code,
                    } => {
                        for line in stdout {
                            if producer_shared.stop.load(Ordering::SeqCst) {
                                break;
                            }
                            let _ = out_tx.send(LineEvent::Line(line));
                            thread::sleep(delay);
                        }
                        for line in stderr {
                            let _ = err_tx.send(LineEvent::Line(line));
                        }
                        producer_shared.set_exited(ExitInfo::from_code(Some(exit_code)));
                    }
                    FakeScript::StreamFrames { interval } => {
                        let mut frame = 0u64;
                        loop {
                            if producer_shared.stop.load(Ordering::SeqCst) {
                                break;
                            }
                            frame += 1;
                            let _ = out_tx.send(LineEvent::Line(format!("frame={frame}")));
                            thread::sleep(interval);
                        }
                        producer_shared.set_exited(ExitInfo::from_code(None));
                    }
                    FakeScript::Silent => {
                        while !producer_shared.stop.load(Ordering::SeqCst) {
                            thread::sleep(Duration::from_millis(2));
                        }
                        producer_shared.set_exited(ExitInfo::from_code(None));
                    }
                })
                .expect("创建 fake 进程线程");
            Self {
                pid,
                stdout: out_rx,
                stderr: err_rx,
                shared,
                terminated_flag,
                producer: Some(producer),
            }
        }

        fn join_producer(&mut self) {
            if let Some(handle) = self.producer.take() {
                let _ = handle.join();
            }
        }
    }

    impl ChildHandle for FakeChild {
        fn pid(&self) -> u32 {
            self.pid
        }

        fn stdout_lines(&self) -> &Receiver<LineEvent> {
            &self.stdout
        }

        fn stderr_lines(&self) -> &Receiver<LineEvent> {
            &self.stderr
        }

        fn try_wait(&mut self) -> Result<Option<ExitInfo>, ProcessError> {
            Ok(*self.shared.exited.lock().expect("fake exited"))
        }

        fn wait(&mut self) -> Result<ExitInfo, ProcessError> {
            self.join_producer();
            Ok(self
                .shared
                .exited
                .lock()
                .expect("fake exited")
                .unwrap_or(ExitInfo::from_code(None)))
        }

        fn suspend(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }

        fn resume(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }

        fn terminate_tree(&mut self, _grace: Duration) -> Result<(), ProcessError> {
            let was_running = self.shared.exited.lock().expect("fake exited").is_none();
            self.shared.terminated.store(true, Ordering::SeqCst);
            self.shared.stop.store(true, Ordering::SeqCst);
            self.join_producer();
            if self.shared.exited.lock().expect("fake exited").is_none() {
                self.shared.set_exited(ExitInfo::from_code(None));
            }
            if was_running {
                self.terminated_flag.store(true, Ordering::SeqCst);
            }
            Ok(())
        }
    }

    impl Drop for FakeChild {
        fn drop(&mut self) {
            self.shared.stop.store(true, Ordering::SeqCst);
            self.join_producer();
        }
    }

    struct FakeRunner {
        script: FakeScript,
        spawn_error: Option<String>,
        specs: Mutex<Vec<SpawnSpec>>,
        terminated: Arc<AtomicBool>,
    }

    impl FakeRunner {
        fn new(script: FakeScript) -> Arc<Self> {
            Arc::new(Self {
                script,
                spawn_error: None,
                specs: Mutex::new(Vec::new()),
                terminated: Arc::new(AtomicBool::new(false)),
            })
        }

        fn failing(message: &str) -> Arc<Self> {
            Arc::new(Self {
                script: FakeScript::Silent,
                spawn_error: Some(message.to_owned()),
                specs: Mutex::new(Vec::new()),
                terminated: Arc::new(AtomicBool::new(false)),
            })
        }

        fn specs(&self) -> Vec<SpawnSpec> {
            self.specs.lock().expect("读取 fake specs").clone()
        }

        fn terminated(&self) -> bool {
            self.terminated.load(Ordering::SeqCst)
        }
    }

    impl ProcessRunner for FakeRunner {
        fn spawn(&self, spec: SpawnSpec) -> Result<Box<dyn ChildHandle>, ProcessError> {
            self.specs.lock().expect("记录 fake spec").push(spec);
            if let Some(message) = &self.spawn_error {
                return Err(ProcessError::Spawn(message.clone()));
            }
            Ok(Box::new(FakeChild::new(
                self.script.clone(),
                Arc::clone(&self.terminated),
            )))
        }
    }

    struct DummyPlanner;

    impl PlanProvider for DummyPlanner {
        fn plan(
            &self,
            _preset: &PresetV6,
            _input: &Path,
            _output: &Path,
            _media_duration_seconds: Option<f64>,
        ) -> CommandPlan {
            CommandPlan::default()
        }

        fn probe_duration(&self, _input: &Path) -> GeneratedStage {
            GeneratedStage::default()
        }
    }

    struct FakeMonitorSource {
        process: Option<ProcessSample>,
        sampled_pids: Mutex<Vec<u32>>,
    }

    impl FakeMonitorSource {
        fn new(process: Option<ProcessSample>) -> Arc<Self> {
            Arc::new(Self {
                process,
                sampled_pids: Mutex::new(Vec::new()),
            })
        }
    }

    impl MonitorSource for FakeMonitorSource {
        fn sample(&self, _data_dir: &Path) -> crate::api::monitor::MonitorDto {
            crate::api::monitor::MonitorDto::default()
        }

        fn sample_process(&self, pid: u32) -> Option<ProcessSample> {
            self.sampled_pids
                .lock()
                .expect("记录 fake 采样 pid")
                .push(pid);
            self.process
        }
    }

    fn test_preset() -> PresetV6 {
        PresetV6 {
            video_encoder_codec: "libx264".to_owned(),
            ..PresetV6::default()
        }
    }

    fn request(resolution_index: usize) -> BenchmarkRequest {
        BenchmarkRequest {
            preset: test_preset(),
            resolution_index,
        }
    }

    fn build_service_with_runner(
        runner: Arc<FakeRunner>,
        process: Option<ProcessSample>,
    ) -> (
        Arc<BenchmarkService>,
        Arc<FakeRunner>,
        Arc<FakeMonitorSource>,
        TestDir,
        Arc<ServiceEventBus>,
    ) {
        let data = TestDir::new("benchmark");
        let source = FakeMonitorSource::new(process);
        let monitor = Arc::new(MonitorService::with_data_dir(
            source.clone(),
            data.path.join("data"),
        ));
        let events = Arc::new(ServiceEventBus::new());
        let programs = Arc::new(RwLock::new(FeatureProgramsTable::all_same(
            "/opt/fake/ffmpeg",
            "/opt/fake/ffprobe",
        )));
        let service = BenchmarkService::new(
            runner.clone(),
            Arc::new(DummyPlanner),
            programs,
            monitor,
            events.clone(),
        );
        (service, runner, source, data, events)
    }

    fn build_service(
        script: FakeScript,
        process: Option<ProcessSample>,
    ) -> (
        Arc<BenchmarkService>,
        Arc<FakeRunner>,
        Arc<FakeMonitorSource>,
        TestDir,
        Arc<ServiceEventBus>,
    ) {
        build_service_with_runner(FakeRunner::new(script), process)
    }

    fn wait_until(timeout: Duration, mut condition: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if condition() {
                return true;
            }
            if Instant::now() >= deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn tmp_entries(data: &Path) -> Vec<String> {
        fs::read_dir(data.join("data").join("tmp"))
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .collect()
            })
            .unwrap_or_default()
    }

    // -----------------------------------------------------------------------
    // 必需测试
    // -----------------------------------------------------------------------

    #[test]
    fn benchmark_start_rejects_invalid_resolution() {
        let (service, runner, _source, data, _events) = build_service(FakeScript::Silent, None);
        let invalid = RESOLUTIONS.len();
        let error = service
            .start(request(invalid))
            .expect_err("越界分辨率下标应被拒绝");
        assert!(error.contains("分辨率"), "{error}");
        assert!(error.contains(&invalid.to_string()), "{error}");
        let too_large = service
            .start(request(usize::MAX))
            .expect_err("极大分辨率下标应被拒绝");
        assert!(too_large.contains("分辨率"), "{too_large}");
        assert!(runner.specs().is_empty(), "非法分辨率不得启动子进程");
        assert!(
            !data.path.join("data").join("tmp").exists(),
            "非法分辨率不得创建临时目录"
        );

        // 合法档位边界（与桌面表一致的 6 档）。
        assert_eq!(RESOLUTIONS[0].width, 1280);
        assert_eq!(RESOLUTIONS[5].height, 4320);
        assert_eq!(RESOLUTIONS[DEFAULT_RESOLUTION_INDEX].label, "1080P");
    }

    #[test]
    fn benchmark_run_completes_with_fake_process_runner() {
        let (service, runner, _source, data, events) = build_service(
            FakeScript::Emit {
                stdout: vec![
                    "frame=5".to_owned(),
                    "frame=15".to_owned(),
                    "frame=30".to_owned(),
                ],
                stderr: Vec::new(),
                delay: Duration::from_millis(100),
                exit_code: 0,
            },
            None,
        );
        let receiver = events.subscribe();
        let id = service.start(request(2)).expect("应能启动基准");
        assert_eq!(id, "benchmark-1");

        let saw_running = wait_until(Duration::from_secs(3), || {
            service.status(&id).is_some_and(|status| {
                status.state == BenchmarkRunState::Running
                    && status
                        .progress
                        .is_some_and(|progress| progress.first_frame_seen)
            })
        });
        assert!(
            saw_running,
            "运行中应可见首帧进度：{:?}",
            service.status(&id)
        );

        let completed = wait_until(Duration::from_secs(5), || {
            service
                .status(&id)
                .is_some_and(|status| status.state == BenchmarkRunState::Completed)
        });
        assert!(completed, "基准应完成：{:?}", service.status(&id));
        let status = service.status(&id).expect("应可查询状态");
        assert_eq!(status.id, id);
        assert_eq!(status.progress, None, "完成后不再提供运行进度");
        assert_eq!(status.error, None);
        let result = status.result.expect("完成应带结果");
        assert_eq!(result.total_frames, 25, "总帧数取最后样本 30-5");
        assert!(result.duration_secs > 0.0);
        assert!(result.duration_secs <= TEST_SECONDS, "{result:?}");
        assert!(result.average_fps > 0.0);
        assert!(result.min_fps > 0.0 && result.max_fps > 0.0);
        assert!(result.min_fps <= result.max_fps);
        // fake 监控源无进程样本 → 资源统计 samples=0（不伪造 0 值）。
        assert_eq!(result.cpu.samples, 0);
        assert_eq!(result.ram.samples, 0);
        assert_eq!(result.gpu.samples, 0);
        // 完成/取消不发布通知事件。
        assert!(
            receiver.try_recv().is_err(),
            "成功完成不应发布通知/错误事件"
        );

        let specs = runner.specs();
        assert_eq!(specs.len(), 1);
        assert_eq!(specs[0].program, PathBuf::from("/opt/fake/ffmpeg"));
        assert!(
            specs[0]
                .argv
                .iter()
                .any(|arg| arg == "testsrc2=size=1920x1080:rate=30"),
            "{:?}",
            specs[0].argv
        );
        assert!(specs[0].argv.iter().any(|arg| arg == "-progress"));
        assert!(specs[0].argv.iter().any(|arg| arg == "pipe:1"));
        let cwd = specs[0].cwd.clone().expect("必须设置临时工作目录");
        assert!(
            cwd.starts_with(data.path.join("data").join("tmp")),
            "子进程工作目录应在 <data>/tmp 下：{}",
            cwd.display()
        );
    }

    #[test]
    fn benchmark_cancel_stops_child_and_marks_cancelled() {
        let (service, runner, _source, data, _events) = build_service(
            FakeScript::StreamFrames {
                interval: Duration::from_millis(15),
            },
            None,
        );
        let id = service.start(request(0)).expect("应能启动基准");
        assert!(
            wait_until(Duration::from_secs(3), || {
                service.status(&id).is_some_and(|status| {
                    status
                        .progress
                        .is_some_and(|progress| progress.first_frame_seen)
                })
            }),
            "应收到首帧进度：{:?}",
            service.status(&id)
        );
        assert!(!runner.terminated(), "取消前子进程不应被终止");
        let cwd = runner.specs()[0].cwd.clone().expect("临时工作目录");

        assert!(service.cancel(&id), "运行中的基准应可取消");
        let status = service.status(&id).expect("应可查询状态");
        assert_eq!(status.state, BenchmarkRunState::Cancelled);
        assert_eq!(status.progress, None);
        assert_eq!(
            status.result, None,
            "取消不返回 result（Web DTO 仅完成时提供）"
        );
        assert_eq!(status.error, None, "取消不是失败");
        assert!(runner.terminated(), "取消必须终止子进程");
        assert!(!cwd.exists(), "取消后临时目录应已清理");
        assert!(
            tmp_entries(&data.path).is_empty(),
            "{:?}",
            tmp_entries(&data.path)
        );
        assert!(!service.cancel(&id), "已取消的运行不可再次取消");
        assert!(!service.cancel("no-such-run"), "未知 id 取消应返回 false");
    }

    #[test]
    fn benchmark_cancel_wins_over_concurrent_completion() {
        let (mut service, runner, _source, data, events) = build_service(
            FakeScript::Emit {
                stdout: vec!["frame=5".to_owned(), "frame=15".to_owned()],
                stderr: Vec::new(),
                delay: Duration::from_millis(5),
                exit_code: 0,
            },
            None,
        );
        // 在 worker 算出 completed 候选后、写终态前暂停，让 cancel 明确赢得竞争。
        let (entered_tx, entered_rx) = unbounded::<()>();
        let (release_tx, release_rx) = unbounded::<()>();
        let hook: FinalizeHook = Arc::new(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv();
        });
        Arc::get_mut(&mut service)
            .expect("测试中服务应独占")
            .finalize_hook = Some(hook);
        let error_events = events.subscribe();
        let id = service.start(request(2)).expect("应能启动基准");

        entered_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("工作线程应到达收尾同步点（已算出完成候选、尚未写终态）");
        assert_eq!(
            service.status(&id).expect("状态").state,
            BenchmarkRunState::Running,
            "收尾同步点处仍应为 running"
        );

        let cancel_service = Arc::clone(&service);
        let cancel_id = id.clone();
        let cancel_thread = thread::spawn(move || cancel_service.cancel(&cancel_id));
        let marked = wait_until(Duration::from_secs(2), || {
            service
                .status(&id)
                .is_some_and(|status| status.state == BenchmarkRunState::Cancelled)
        });
        // 无论断言结果如何都先放行 worker，避免遗留阻塞线程。
        let _ = release_tx.send(());
        let cancelled = cancel_thread.join().expect("cancel 线程不应 panic");
        assert!(marked, "cancel 应把状态置为 cancelled");
        assert!(cancelled, "运行中的基准应可取消");

        let status = service.status(&id).expect("状态");
        assert_eq!(
            status.state,
            BenchmarkRunState::Cancelled,
            "取消是终态，不得被完成候选覆盖：{status:?}"
        );
        assert_eq!(status.progress, None);
        assert_eq!(status.result, None);
        assert_eq!(status.error, None);
        assert!(
            !matches!(error_events.try_recv(), Ok(ServiceEvent::Error { .. })),
            "取消不得发布失败事件"
        );
        assert_eq!(runner.specs().len(), 1);
        assert!(
            tmp_entries(&data.path).is_empty(),
            "临时目录应清理：{:?}",
            tmp_entries(&data.path)
        );
        assert!(!service.cancel(&id), "终态取消不可再次取消");
    }

    #[test]
    fn benchmark_failure_surfaces_error() {
        let (service, _runner, _source, _data, events) = build_service(
            FakeScript::Emit {
                stdout: Vec::new(),
                stderr: vec!["编码器初始化失败：device not found".to_owned()],
                delay: Duration::from_millis(1),
                exit_code: 3,
            },
            None,
        );
        let receiver = events.subscribe();
        let id = service.start(request(2)).expect("应能启动基准");
        assert!(
            wait_until(Duration::from_secs(5), || {
                service
                    .status(&id)
                    .is_some_and(|status| status.state == BenchmarkRunState::Failed)
            }),
            "应以 failed 收尾：{:?}",
            service.status(&id)
        );
        let status = service.status(&id).expect("应可查询状态");
        let error = status.error.expect("失败应带错误原因");
        assert!(error.contains("编码器初始化失败"), "{error}");
        assert!(error.contains("device not found"), "{error}");
        assert_eq!(status.result, None);
        assert_eq!(status.progress, None);

        let event = receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("失败应发布一次 Error 事件");
        match event {
            ServiceEvent::Error { title, text } => {
                assert_eq!(title, "基准测试失败");
                assert!(text.contains("编码器初始化失败"), "{text}");
            }
            other => panic!("应为 ServiceEvent::Error，实际：{other:?}"),
        }
    }

    #[test]
    fn benchmark_tmp_dir_cleaned() {
        let (service, runner, _source, data, _events) = build_service(
            FakeScript::Emit {
                stdout: vec!["frame=1".to_owned(), "frame=2".to_owned()],
                stderr: Vec::new(),
                delay: Duration::from_millis(20),
                exit_code: 0,
            },
            None,
        );
        let id = service.start(request(2)).expect("应能启动基准");
        assert!(
            wait_until(Duration::from_secs(5), || {
                service
                    .status(&id)
                    .is_some_and(|status| status.state == BenchmarkRunState::Completed)
            }),
            "{:?}",
            service.status(&id)
        );
        let spec = runner.specs()[0].clone();
        let cwd = spec.cwd.expect("临时工作目录");
        let name = cwd
            .file_name()
            .expect("临时目录名")
            .to_string_lossy()
            .into_owned();
        assert!(name.starts_with("benchmark-"), "临时目录名：{name}");
        assert!(cwd.starts_with(data.path.join("data").join("tmp")));
        assert!(!cwd.exists(), "完成后临时目录必须清理：{}", cwd.display());
        assert!(
            tmp_entries(&data.path).is_empty(),
            "<data>/tmp 下不应残留 benchmark-*：{:?}",
            tmp_entries(&data.path)
        );
    }

    #[test]
    fn benchmark_status_unknown_id_none() {
        let (service, _runner, _source, _data, _events) = build_service(FakeScript::Silent, None);
        assert!(service.status("no-such-run").is_none());
        assert!(service.status("").is_none());
        assert!(service.status("benchmark-999").is_none());
    }

    #[test]
    fn benchmark_uses_temp_dir_not_user_preset() {
        let data = TestDir::new("benchmark-preset");
        let data_root = data.path.join("data");
        let user_dir = data_root.join("Preset_v6").join("User");
        fs::create_dir_all(&user_dir).expect("创建用户预设目录");
        let preset_path = user_dir.join("我的预设.json");
        fs::write(&preset_path, "{\"保留\":true}").expect("写入用户预设");
        let before_entries: Vec<String> = fs::read_dir(&user_dir)
            .expect("列出预设目录")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();

        let runner = FakeRunner::new(FakeScript::Emit {
            stdout: vec!["frame=1".to_owned(), "frame=2".to_owned()],
            stderr: Vec::new(),
            delay: Duration::from_millis(10),
            exit_code: 0,
        });
        let source = FakeMonitorSource::new(None);
        let monitor = Arc::new(MonitorService::with_data_dir(
            source.clone(),
            data_root.clone(),
        ));
        let events = Arc::new(ServiceEventBus::new());
        let programs = Arc::new(RwLock::new(FeatureProgramsTable::all_same(
            "/opt/fake/ffmpeg",
            "/opt/fake/ffprobe",
        )));
        let service = BenchmarkService::new(
            runner.clone(),
            Arc::new(DummyPlanner),
            programs,
            monitor,
            events,
        );
        let id = service.start(request(2)).expect("应能启动基准");
        assert!(
            wait_until(Duration::from_secs(5), || {
                service
                    .status(&id)
                    .is_some_and(|status| status.state == BenchmarkRunState::Completed)
            }),
            "{:?}",
            service.status(&id)
        );

        let spec = runner.specs()[0].clone();
        let cwd = spec.cwd.expect("临时工作目录");
        assert!(
            cwd.starts_with(data_root.join("tmp")),
            "临时目录应位于 <data>/tmp：{}",
            cwd.display()
        );
        assert!(
            cwd.file_name()
                .expect("目录名")
                .to_string_lossy()
                .starts_with("benchmark-")
        );
        assert!(!cwd.exists(), "运行后临时目录应清理");
        assert_eq!(
            fs::read(&preset_path).expect("读取用户预设"),
            "{\"保留\":true}".as_bytes(),
            "基准测试不得改写用户预设"
        );
        let after_entries: Vec<String> = fs::read_dir(&user_dir)
            .expect("列出预设目录")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            after_entries.len(),
            before_entries.len(),
            "基准测试不得在用户预设目录新增/删除文件"
        );
        assert!(
            !data_root.join("Settings.json").exists(),
            "基准测试不得写 Settings.json"
        );
        assert!(
            tmp_entries(&data.path).is_empty(),
            "临时目录应清理：{:?}",
            tmp_entries(&data.path)
        );
    }

    // -----------------------------------------------------------------------
    // 补充行为测试
    // -----------------------------------------------------------------------

    #[test]
    fn benchmark_shutdown_cancels_running_runs_and_cleans_tmp() {
        let (service, runner, _source, data, _events) = build_service(
            FakeScript::StreamFrames {
                interval: Duration::from_millis(15),
            },
            None,
        );
        let id = service.start(request(2)).expect("应能启动基准");
        assert!(
            wait_until(Duration::from_secs(3), || {
                service.status(&id).is_some_and(|status| {
                    status
                        .progress
                        .is_some_and(|progress| progress.first_frame_seen)
                })
            }),
            "应收到首帧进度"
        );
        let cwd = runner.specs()[0].cwd.clone().expect("临时工作目录");
        service.shutdown();
        let status = service.status(&id).expect("应可查询状态");
        assert_eq!(status.state, BenchmarkRunState::Cancelled);
        assert!(runner.terminated(), "shutdown 必须终止运行中的子进程");
        assert!(!cwd.exists(), "shutdown 后临时目录应清理");
        assert!(
            tmp_entries(&data.path).is_empty(),
            "{:?}",
            tmp_entries(&data.path)
        );
        // 幂等。
        service.shutdown();
    }

    #[test]
    fn benchmark_spawn_failure_cleans_tmp_and_returns_error() {
        let (service, runner, _source, data, _events) =
            build_service_with_runner(FakeRunner::failing("找不到 ffmpeg 程序"), None);
        let error = service
            .start(request(2))
            .expect_err("子进程启动失败应在 start 返回错误");
        assert!(error.contains("启动"), "{error}");
        assert!(error.contains("找不到 ffmpeg 程序"), "{error}");
        assert_eq!(runner.specs().len(), 1, "应尝试启动一次");
        assert!(
            tmp_entries(&data.path).is_empty(),
            "启动失败后不得残留临时目录：{:?}",
            tmp_entries(&data.path)
        );
        assert!(
            service.status("benchmark-1").is_none(),
            "启动失败不留下运行记录"
        );
    }

    #[test]
    fn benchmark_start_rejects_unusable_preset() {
        let (service, runner, _source, _data, _events) = build_service(FakeScript::Silent, None);
        let error = service
            .start(BenchmarkRequest {
                preset: PresetV6::default(),
                resolution_index: 2,
            })
            .expect_err("无编码器预设应被拒绝");
        assert!(error.contains("请先选择"), "{error}");
        assert!(runner.specs().is_empty(), "预设非法不得启动子进程");
    }

    #[test]
    fn benchmark_first_frame_timeout_fails() {
        let (mut service, runner, _source, data, _events) = build_service(FakeScript::Silent, None);
        Arc::get_mut(&mut service).expect("测试中服务应独占").limits = BenchmarkLimits {
            test_seconds: 2.0,
            first_frame_timeout: Duration::from_millis(120),
            sample_interval: Duration::from_millis(20),
            terminate_grace: Duration::from_millis(300),
        };
        let id = service.start(request(2)).expect("应能启动基准");
        assert!(
            wait_until(Duration::from_secs(5), || {
                service
                    .status(&id)
                    .is_some_and(|status| status.state == BenchmarkRunState::Failed)
            }),
            "{:?}",
            service.status(&id)
        );
        let status = service.status(&id).expect("应可查询状态");
        let error = status.error.expect("超时应带错误");
        assert!(error.contains("超时"), "{error}");
        assert!(error.contains("首帧"), "{error}");
        assert!(runner.terminated(), "无首帧超时必须终止子进程");
        assert!(
            tmp_entries(&data.path).is_empty(),
            "{:?}",
            tmp_entries(&data.path)
        );
    }

    #[test]
    fn benchmark_samples_resources_from_monitor() {
        let mut stdout = Vec::new();
        for frame in (1..=12).map(|n| n * 5) {
            stdout.push(format!("frame={frame}"));
        }
        let (mut service, _runner, source, _data, _events) = build_service(
            FakeScript::Emit {
                stdout,
                stderr: Vec::new(),
                delay: Duration::from_millis(25),
                exit_code: 0,
            },
            Some(ProcessSample {
                cpu_percent: 100.0,
                rss_bytes: 1024 * 1024,
                gpu_percent: Some(50.0),
            }),
        );
        Arc::get_mut(&mut service).expect("测试中服务应独占").limits = BenchmarkLimits {
            sample_interval: Duration::from_millis(10),
            ..BenchmarkLimits::default()
        };
        let id = service.start(request(2)).expect("应能启动基准");
        assert!(
            wait_until(Duration::from_secs(5), || {
                service
                    .status(&id)
                    .is_some_and(|status| status.state == BenchmarkRunState::Completed)
            }),
            "{:?}",
            service.status(&id)
        );
        let result = service
            .status(&id)
            .and_then(|status| status.result)
            .expect("应带结果");
        let cores = detect_cpu_groups()
            .iter()
            .map(|group| group.core_count)
            .sum::<usize>()
            .max(1) as f64;
        assert!(result.cpu.samples > 0, "应采到 CPU 样本：{:?}", result.cpu);
        assert!(result.ram.samples > 0, "应采到 RAM 样本：{:?}", result.ram);
        assert!(
            result.gpu.samples > 0,
            "fake 源提供 GPU 样本：{:?}",
            result.gpu
        );
        assert!(
            (result.cpu.average - (100.0 / cores)).abs() < 1e-9,
            "CPU 应换算为全核合计 100% 口径：{:?}（cores={cores}）",
            result.cpu
        );
        assert!(
            (result.ram.average - 1024.0 * 1024.0).abs() < 1e-9,
            "{:?}",
            result.ram
        );
        assert!((result.gpu.average - 50.0).abs() < 1e-9, "{:?}", result.gpu);
        assert!(
            !source
                .sampled_pids
                .lock()
                .expect("读取 fake 采样 pid")
                .is_empty(),
            "应通过注入的 MonitorService 采样"
        );
    }

    // -----------------------------------------------------------------------
    // 与桌面 UI 等价的纯函数
    // -----------------------------------------------------------------------

    #[test]
    fn resolutions_match_ui_table() {
        let expected = [
            ("720P", 1280, 720),
            ("900P", 1600, 900),
            ("1080P", 1920, 1080),
            ("1440P", 2560, 1440),
            ("2160P", 3840, 2160),
            ("4320P", 7680, 4320),
        ];
        assert_eq!(RESOLUTIONS.len(), expected.len());
        for (resolution, (label, width, height)) in RESOLUTIONS.iter().zip(expected) {
            assert_eq!(
                (resolution.label, resolution.width, resolution.height),
                (label, width, height)
            );
        }
        assert_eq!(DEFAULT_RESOLUTION_INDEX, 2);
    }

    #[test]
    fn progress_frame_parser_matches_ui_rule() {
        assert_eq!(parse_progress_frame("frame=0"), Some(0));
        assert_eq!(parse_progress_frame("frame=123"), Some(123));
        assert_eq!(parse_progress_frame("frame= 12"), Some(12));
        assert_eq!(parse_progress_frame("fps=30.0"), None);
        assert_eq!(parse_progress_frame("frame=-1"), None);
        assert_eq!(parse_progress_frame("frame=abc"), None);
        assert_eq!(parse_progress_frame("frame=1.5"), None);
        assert_eq!(parse_progress_frame(" frame=1"), None);
        assert_eq!(parse_progress_frame(""), None);
    }

    #[test]
    fn frame_summary_matches_ui_bucket_semantics() {
        let summary =
            summarize_frames(&[(0.5, 15), (1.0, 30), (1.5, 45), (2.0, 60)], 2.0).expect("应有结果");
        assert_eq!(summary.total_frames, 60);
        assert!((summary.average_fps - 30.0).abs() < 1e-9);
        assert!((summary.min_fps - 30.0).abs() < 1e-9);
        assert!((summary.max_fps - 30.0).abs() < 1e-9);

        // 时长 2.5 秒：桶只到第 2 秒；平均按 2.5 秒算。
        let summary = summarize_frames(&[(0.5, 15), (1.0, 30), (2.0, 60)], 2.5).expect("应有结果");
        assert_eq!(summary.total_frames, 60);
        assert!((summary.average_fps - 24.0).abs() < 1e-9);
        assert!((summary.min_fps - 30.0).abs() < 1e-9);
        assert!((summary.max_fps - 30.0).abs() < 1e-9);

        // 不足 1 秒：逐秒桶为空 → 最低/最高退化为平均值。
        let summary = summarize_frames(&[(0.2, 20)], 0.5).expect("应有结果");
        assert_eq!(summary.total_frames, 20);
        assert!((summary.average_fps - 40.0).abs() < 1e-9);
        assert!((summary.min_fps - 40.0).abs() < 1e-9);
        assert!((summary.max_fps - 40.0).abs() < 1e-9);

        assert!(summarize_frames(&[], 10.0).is_none());
        assert!(summarize_frames(&[(0.1, 1)], 0.0).is_none());
        assert!(summarize_frames(&[(0.1, 1)], f64::NAN).is_none());
    }

    #[test]
    fn resource_stats_from_samples_matches_ui_rules() {
        let stats = resource_stats_from_samples(&[10.0, 20.0, f64::NAN, -1.0]);
        assert_eq!(stats.samples, 2);
        assert!((stats.average - 15.0).abs() < 1e-9);
        assert!((stats.min - 10.0).abs() < 1e-9);
        assert!((stats.max - 20.0).abs() < 1e-9);
        assert_eq!(
            stats,
            ResourceStatsDto {
                samples: 2,
                average: 15.0,
                min: 10.0,
                max: 20.0
            }
        );

        let empty = resource_stats_from_samples(&[]);
        assert_eq!(empty, ResourceStatsDto::default());
        let invalid = resource_stats_from_samples(&[f64::NAN, f64::INFINITY, -5.0]);
        assert_eq!(invalid, ResourceStatsDto::default());
        let single = resource_stats_from_samples(&[42.0]);
        assert_eq!(single.samples, 1);
        assert_eq!(single.average, 42.0);
        assert_eq!(single.min, 42.0);
        assert_eq!(single.max, 42.0);
    }

    #[test]
    fn failure_message_includes_stderr_tail() {
        let message = build_failure_message("编码失败", "  [h264_qsv] 设备初始化失败\n");
        assert!(message.starts_with("编码失败"));
        assert!(message.contains("FFmpeg 错误输出（末尾）"));
        assert!(message.contains("[h264_qsv] 设备初始化失败"));
        assert_eq!(build_failure_message("编码失败", "   "), "编码失败");
    }

    // -----------------------------------------------------------------------
    // 真实 ffmpeg 人工门控（默认忽略；设置 FFMPEGFREEUI_RS_TEST_FFMPEG=1 后 --ignored）
    // -----------------------------------------------------------------------

    #[test]
    #[ignore = "真实 ffmpeg 基准：设置 FFMPEGFREEUI_RS_TEST_FFMPEG=1 后运行 --ignored"]
    fn real_ffmpeg_benchmark_completes_with_platform_runner() {
        if std::env::var("FFMPEGFREEUI_RS_TEST_FFMPEG").ok().as_deref() != Some("1") {
            eprintln!(
                "跳过真实 ffmpeg 基准测试：设置 FFMPEGFREEUI_RS_TEST_FFMPEG=1 后运行 --ignored"
            );
            return;
        }
        use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
        use ffmpegfreeui_rs_core::settings::FfmpegVersionSettings;
        use ffmpegfreeui_rs_platform::engine_adapter::{platform_feature_planner, platform_runner};
        use ffmpegfreeui_rs_platform::ffmpeg::resolve_feature;

        // 真实路径：resolve_feature（Primary）→ 功能表 → platform_runner/platform_feature_planner。
        let resolved = resolve_feature(
            &FfmpegVersionSettings::default(),
            Path::new("."),
            FfmpegFeature::PrimaryEncode,
        );
        assert!(
            resolved.ffmpeg.is_file(),
            "未找到可用 ffmpeg：{}",
            resolved.ffmpeg.display()
        );
        eprintln!("真实 ffmpeg：{}", resolved.ffmpeg.display());
        let table =
            FeatureProgramsTable::all_same(resolved.ffmpeg.clone(), resolved.ffprobe.clone());
        let planner = platform_feature_planner(table.clone());
        let programs = Arc::new(RwLock::new(table));
        let data = TestDir::new("benchmark-real");
        let monitor = Arc::new(MonitorService::with_data_dir(
            Arc::new(PlatformMonitorSource::new()),
            data.path.join("data"),
        ));
        let events = Arc::new(ServiceEventBus::new());
        let receiver = events.subscribe();
        let service = BenchmarkService::new(platform_runner(), planner, programs, monitor, events);

        // 选本机 Debian ffmpeg 自带、core 编码器表中的软件编码器（不依赖 libx264）。
        let preset = PresetV6 {
            video_encoder_codec: "mpeg4".to_owned(),
            ..PresetV6::default()
        };
        let id = service
            .start(BenchmarkRequest {
                preset,
                resolution_index: 0,
            })
            .expect("真实 ffmpeg 基准应能启动");
        let finished = wait_until(Duration::from_secs(30), || {
            service.status(&id).is_some_and(|status| {
                matches!(
                    status.state,
                    BenchmarkRunState::Completed
                        | BenchmarkRunState::Failed
                        | BenchmarkRunState::Cancelled
                )
            })
        });
        assert!(finished, "等待真实基准超时：{:?}", service.status(&id));
        let status = service.status(&id).expect("应可查询状态");
        eprintln!("真实基准状态：{status:#?}");
        assert_eq!(
            status.state,
            BenchmarkRunState::Completed,
            "真实基准应完成：{status:#?}"
        );
        let result = status.result.expect("真实基准应带结果");
        assert!(result.total_frames > 0, "{result:?}");
        assert!(result.average_fps > 0.0, "{result:?}");
        assert!(result.duration_secs > 0.0 && result.duration_secs <= TEST_SECONDS);
        assert!(
            result.ram.samples > 0,
            "应采到进程 RAM 样本：{:?}",
            result.ram
        );
        assert!(
            !matches!(receiver.try_recv(), Ok(ServiceEvent::Error { .. })),
            "成功不应发布错误事件"
        );
        assert!(
            tmp_entries(&data.path).is_empty(),
            "真实基准后临时目录应清理：{:?}",
            tmp_entries(&data.path)
        );
        service.shutdown();
    }
}
