//! 队列桥/状态/日志/批处理（自 app `queue_bridge` 迁入 service）。
//!
//! [`QueueService`] 是桌面 UI 与 Web 共用的队列视图/缓存/批处理服务：
//! - `apply_event()`/`apply_snapshot_shared()`：消费引擎 [`QueueEvent`]（由 app 适配线程或
//!   Web 事件泵调用），维护任务日志/进度/摘要缓存与任务展示缓存（命令行/参数总览/预设
//!   JSON，按 revision/预设 Arc 失效），并向共享 [`ServiceEventBus`] 发布派生事件：
//!   `TaskUpdated(TaskView)`（Snapshot 变化任务）、`TaskProgress(TaskProgressView)`、
//!   `TaskLog { task_id, entries, next_seq, reset }`、`TaskFailed(TaskFailedDto)`；
//! - `publish_snapshot()`/`snapshot_shared()`/`snapshot()`：预构建并发布的 [`QueueView`]
//!   （每帧调用走内存缓存，无阻塞 IO）；
//! - 日志：每任务有界缓存（`log_keep`）与会话内单调 `seq`；`log_snapshot(task_id, after_seq)`
//!   供 Web 重同步；`request_log`/`close_log_task` 保持旧语义（幂等请求集合，引用计数由
//!   Web `EventHub` 负责）；
//! - 批处理：单一 FIFO worker 展开目录/缺失检查/引擎批量入队，结果经
//!   `ServiceEvent::Batch(BatchOutcome)` 发布；`allocate_request_id()` 与
//!   `submit_batch()`/`submit_preset_batch()`/`add_preset_files()` 供桌面与 Web 共用；
//! - 已完成文件大小：单一后台单读者 worker（首批 32、后续 256、失败吞掉）。
//!
//! 本模块不依赖 `ui` crate；视图类型见 [`crate::queue::view`]，事件见
//! [`crate::events`]。桌面 app 适配层只做 `QueueView → QueueUiSnapshot` 映射、UI 命令 →
//! [`QueueService`] 透传、`ServiceEvent → AppUiEvent` 通知/批次结果映射。
//!
//! 测试/调用约定：引擎事件由调用方喂入（app 适配线程或 Web 事件泵）；每个事件批处理结束
//! 后调用 [`QueueService::publish_snapshot`] 只重建一次快照（或直接使用
//! [`QueueService::apply_events_and_publish`]）。

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{Receiver, Sender};
use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::preset::overview::{OverviewDocument, render_overview_document};
use ffmpegfreeui_rs_core::queue::log::{LatestProgress, LogCategory, LogEntry};
use ffmpegfreeui_rs_core::queue::progress::{Progress, format_compact_time, format_size};
use ffmpegfreeui_rs_core::queue::{
    BatchPresetSpec, QueueCommand, QueueEvent, TaskFailureSummary, TaskState, TaskSummary,
};
use ffmpegfreeui_rs_core::settings::Settings;
use ffmpegfreeui_rs_platform::monitor::Monitor;

use crate::api::queue::{task_dto_with_progress, task_failed_dto};
use crate::events::{
    BatchFailure, BatchOrigin, BatchOutcome, BatchOutcomeKind, NoticeLevel, ServiceEvent,
    ServiceEventBus,
};
use crate::queue::view::{
    LogEntryView, PERFORMANCE_NO_PROCESS, PERFORMANCE_UNAVAILABLE, QueueStatsView, QueueView,
    TaskLogView, TaskPerformanceView, TaskProgressView, TaskView,
};
use crate::queue::wiring::{QueueWiring, task_command_text};

/// 队列服务：桌面与 Web 共用的队列状态/日志/批处理核心。
pub struct QueueService {
    queue: QueueWiring,
    events: Arc<ServiceEventBus>,
    state: Mutex<QueueState>,
    /// 每任务日志缓冲上限（0 = 不限制；跟随 3FUI 设置「任务日志保留行数」）。
    log_keep: Arc<AtomicUsize>,
    /// 任务日志窗口性能计数器可见性（设置「任务日志性能计数器」）。
    log_performance: Arc<AtomicBool>,
    /// 单一 FIFO 批量添加 worker。
    batch_worker: BatchWorker,
    /// 已完成文件大小单读者 worker。
    size_worker: SizeWorker,
    /// 批量请求编号生成器（从 1 起；`allocate_request_id` 与 `add_preset_files` 使用）。
    next_request_id: AtomicU64,
    /// 预构建并发布的快照：`(事件代次, 大小版本, Arc 快照)`。
    published: Mutex<Option<(u64, u64, Arc<QueueView>)>>,
    /// 事件/日志/进度/摘要变更代次（`apply_event` 递增，批末 publish 捕获）。
    generation: AtomicU64,
    /// 快照构建发布次数（测试计数：N 条事件批处理只 publish 一次）。
    publish_count: AtomicU64,
    /// 分段冲突校验次数（测试计数：批量只校验一次，失败零枚举）。
    #[cfg(test)]
    segment_conflict_checks: AtomicUsize,
}

#[derive(Default)]
struct QueueState {
    /// 最近一次引擎 `QueueEvent::Snapshot` 的任务摘要（共享只读，不逐帧克隆）。
    summaries: Arc<[TaskSummary]>,
    logs: HashMap<String, TaskLogCache>,
    /// 最近一次 `TaskProgress` 事件（引擎共享快照只在结构变化时更新，进度必须由桥合并）。
    progress: HashMap<String, Progress>,
    /// 运行中任务的本地耗时（暂停时冻结）。
    timers: HashMap<String, ElapsedTracker>,
    /// 已请求日志的任务 id（多 Tab：可同时查看多个任务；`RequestLog` 幂等插入）。
    requested_logs: BTreeSet<String>,
    /// 任务级展示缓存（命令行/参数总览/预设 JSON；按修订号失效）。
    task_cache: HashMap<String, TaskUiCache>,
    /// 共享预设 Arc → 预设 JSON 序列化缓存（按 Arc 指针去重；指针内容由强引用钉住）。
    preset_json: HashMap<usize, (Arc<PresetV6>, Arc<str>)>,
    /// 性能计数器采样器（仅日志窗口打开时惰性创建）。
    monitor: Option<Monitor>,
    /// 按任务 id 的性能计数器缓存（1s 节流；多 Tab 各自采样）。
    last_performance: HashMap<String, (Instant, TaskPerformanceView)>,
    /// 已发布 `TaskFailed` 的（任务 → 失败摘要）；同一失败不重复发布，非失败态时清理。
    failed_published: HashMap<String, TaskFailureSummary>,
}

impl QueueState {
    /// 请求任务日志（幂等；首次请求清掉该任务性能缓存以便立即采样）。
    fn request_log(&mut self, task_id: impl Into<String>) {
        let task_id = task_id.into();
        if self.requested_logs.insert(task_id.clone()) {
            self.last_performance.remove(&task_id);
        }
    }

    /// 关闭单个任务日志（其它已请求任务不受影响；日志条目缓存保留供重同步）。
    fn close_log_task(&mut self, task_id: &str) {
        self.requested_logs.remove(task_id);
        self.last_performance.remove(task_id);
    }

    /// 关闭全部任务日志（日志窗口关闭；逐项关闭等价）。
    fn close_logs(&mut self) {
        for task_id in std::mem::take(&mut self.requested_logs) {
            self.last_performance.remove(&task_id);
        }
        self.last_performance.clear();
    }
}

struct TaskLogCache {
    entries: VecDeque<LogEntryView>,
    /// 最近一条可展示的原始进度行（来自 `entries` 中的进度条目，或引擎独立于进度日志
    /// 保留设置维护的 `TaskLog.latest_progress`）。条目被保留行数裁掉后仍保留底行进度。
    last_progress: Option<LogEntryView>,
    version: u64,
    structure_version: u64,
    /// 会话内单调日志序号（下一条待分配；跨重置/裁剪不归零）。`seq=0` 表示尚无日志。
    next_seq: u64,
}

impl Default for TaskLogCache {
    fn default() -> Self {
        Self {
            entries: VecDeque::new(),
            last_progress: None,
            version: 0,
            structure_version: 0,
            next_seq: 1,
        }
    }
}

/// 任务耗时跟踪：运行中 `base + since.elapsed()`，暂停时冻结在 `base`。
#[derive(Debug, Clone, Copy)]
struct ElapsedTracker {
    base: Duration,
    since: Option<Instant>,
}

impl ElapsedTracker {
    fn running(base: Duration) -> Self {
        Self {
            base,
            since: Some(Instant::now()),
        }
    }

    fn paused(base: Duration) -> Self {
        Self { base, since: None }
    }

    fn freeze(&mut self) {
        if let Some(since) = self.since.take() {
            self.base = self.base.saturating_add(since.elapsed());
        }
    }

    fn elapsed(&self) -> Duration {
        match self.since {
            Some(since) => self.base.saturating_add(since.elapsed()),
            None => self.base,
        }
    }
}

#[derive(Default, Clone)]
struct TaskUiCache {
    revision: u64,
    name: String,
    /// 预设 Arc 指针（同一 revision 下整体替换预设快照也能失效）。
    preset_ptr: usize,
    command_line: Arc<str>,
    parameter_overview: Arc<OverviewDocument>,
    preset_json: Arc<str>,
}

/// 测试用注入计数（验证快照热路径无重复预设序列化、无同步 metadata 读取）。
#[cfg(test)]
mod counters {
    use std::cell::Cell;

    thread_local! {
        static PRESET_SERIALIZATIONS: Cell<usize> = const { Cell::new(0) };
        static METADATA_READS: Cell<usize> = const { Cell::new(0) };
    }

    /// 清零当前线程计数（保留给后续 27C 大小 worker 使用）。
    pub(super) fn reset() {
        PRESET_SERIALIZATIONS.with(|count| count.set(0));
        METADATA_READS.with(|count| count.set(0));
    }

    /// 当前线程 `serde_json::to_string(preset)` 调用次数。
    pub(super) fn preset_serializations() -> usize {
        PRESET_SERIALIZATIONS.with(Cell::get)
    }

    /// 当前线程 `fs::metadata` 调用次数（仅经本模块元数据入口计数）。
    pub(super) fn metadata_reads() -> usize {
        METADATA_READS.with(Cell::get)
    }

    pub(super) fn count_preset_serialization() {
        PRESET_SERIALIZATIONS.with(|count| count.set(count.get() + 1));
    }

    pub(super) fn count_metadata_read() {
        METADATA_READS.with(|count| count.set(count.get() + 1));
    }
}

/// 把预设序列化为 JSON（缓存未命中时才调用；测试注入计数）。
fn preset_json_for_preset(preset: &PresetV6) -> Option<String> {
    #[cfg(test)]
    counters::count_preset_serialization();
    serde_json::to_string(preset).ok()
}

/// 读取普通文件大小（后台大小 worker 唯一元数据入口；错误/非文件返回 `None`）。
fn read_file_len_for_size(path: &Path) -> Option<u64> {
    #[cfg(test)]
    counters::count_metadata_read();
    std::fs::metadata(path)
        .ok()
        .filter(|metadata| metadata.is_file())
        .map(|metadata| metadata.len())
}

/// 新快照到达时清理终态/未处理任务的实时进度与本地计时缓存（终态以快照最终值为准）。
fn apply_snapshot_updates(state: &mut QueueState, tasks: &[TaskSummary]) {
    for task in tasks {
        let task_id = task.id.as_str().to_owned();
        match task.state {
            TaskState::Completed | TaskState::Error | TaskState::Pending | TaskState::Stopped => {
                state.progress.remove(&task_id);
                state.timers.remove(&task_id);
            }
            TaskState::Running | TaskState::Paused => {}
        }
    }
}

/// 任务参数总览文档：预设走 core 文档（保留类别/警告元数据），
/// 命令行任务/无参数为纯文本回退行（不参与类别着色）。
fn parameter_overview_document(summary: &TaskSummary) -> OverviewDocument {
    if let Some(preset) = summary.preset.as_ref() {
        render_overview_document(preset, true)
    } else if summary.command_line_args.is_some() {
        // 3FUI `Form_v6_编码队列_查看参数.vb:19-21`：命令行任务显示「命令行任务：名称」。
        OverviewDocument::from_plain(format!("命令行任务：{}", summary.name))
    } else {
        OverviewDocument::from_plain("没有可显示的任务参数")
    }
}

/// 批量添加请求（service 侧；桌面 `QueueBatchAddRequest` 与 Web 入队共用）。
///
/// `preset`（已解析共享快照，Web 预解析路径）与 `preset_json`（桌面 JSON 路径）二选一；
/// `request_id = 0` 时由服务自动分配（返回值即最终编号）。
#[derive(Debug, Clone)]
pub struct BatchRequest {
    /// 输入路径（文件或目录；目录由批量 worker 递归展开）。
    pub paths: Vec<PathBuf>,
    /// 预设 JSON（桌面路径）；与 `preset` 二选一。
    pub preset_json: Option<String>,
    /// 已解析预设快照（Web 路径）；`Some` 时优先于 `preset_json`。
    pub preset: Option<Arc<PresetV6>>,
    /// 来源（决定缺失检查语义与桌面呈现）。
    pub origin: BatchOrigin,
    /// 是否在展开前按输入顺序检查第一个缺失文件（准备来源为真）。
    pub check_missing: bool,
    /// 是否允许自动开始（仍受全局自动开始开关约束）。
    pub allow_auto_start: bool,
    /// 批次请求编号（`0` = 自动分配）。
    pub request_id: u64,
}

impl BatchRequest {
    /// 新建请求（自动分配编号、允许自动开始、队列来源、不做缺失检查）。
    #[must_use]
    pub fn new(paths: Vec<PathBuf>, preset_json: Option<String>, origin: BatchOrigin) -> Self {
        Self {
            paths,
            preset_json,
            preset: None,
            origin,
            check_missing: false,
            allow_auto_start: true,
            request_id: 0,
        }
    }

    /// 指定是否在展开前检查第一个缺失文件。
    #[must_use]
    pub fn with_check_missing(mut self, check_missing: bool) -> Self {
        self.check_missing = check_missing;
        self
    }

    /// 指定允许自动开始。
    #[must_use]
    pub fn with_allow_auto_start(mut self, allow_auto_start: bool) -> Self {
        self.allow_auto_start = allow_auto_start;
        self
    }

    /// 指定请求编号（`0` 表示由服务分配）。
    #[must_use]
    pub fn with_request_id(mut self, request_id: u64) -> Self {
        self.request_id = request_id;
        self
    }
}

/// 批量添加 worker 的一项请求（预设已由调用线程解析并验证、同批共享同一 Arc）。
struct BatchAddRequest {
    request_id: u64,
    origin: BatchOrigin,
    paths: Vec<PathBuf>,
    preset: Arc<PresetV6>,
    allow_auto_start: bool,
    check_missing: bool,
}

/// 单一 FIFO 批量 worker 的句柄（停止/关闭通道；不阻塞退出）。
struct BatchWorker {
    tx: Mutex<Option<Sender<BatchAddRequest>>>,
    stop: Arc<AtomicBool>,
    /// 线程主循环已退出标志（测试/生命周期诊断用）。
    #[allow(dead_code)]
    finished: Arc<AtomicBool>,
    /// 已进入目录展开的批次数（测试诊断：确认前置校验失败时零枚举）。
    #[allow(dead_code)]
    expanded_batches: Arc<AtomicUsize>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl BatchWorker {
    fn spawn(queue: QueueWiring, events: Arc<ServiceEventBus>) -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        let stop = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let expanded_batches = Arc::new(AtomicUsize::new(0));
        let worker_stop = Arc::clone(&stop);
        let worker_finished = Arc::clone(&finished);
        let worker_expanded_batches = Arc::clone(&expanded_batches);
        let handle = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-batch-add".to_owned())
            .spawn(move || {
                batch_worker_loop(
                    rx,
                    worker_stop,
                    worker_finished,
                    queue,
                    events,
                    worker_expanded_batches,
                );
            })
            .map_err(|error| {
                eprintln!("[ffmpegfreeui-rs][警告] 创建批量添加 worker 失败：{error}");
            })
            .ok();
        Self {
            tx: Mutex::new(Some(tx)),
            stop,
            finished,
            expanded_batches,
            handle: Mutex::new(handle),
        }
    }

    fn submit(&self, request: BatchAddRequest) -> bool {
        if self.stop.load(Ordering::Acquire) {
            return false;
        }
        let Ok(guard) = self.tx.lock() else {
            return false;
        };
        let Some(tx) = guard.as_ref() else {
            return false;
        };
        tx.send(request).is_ok()
    }

    /// 停止并关闭通道；短等线程退出（慢盘阻塞时分离，不再向引擎发布）。
    fn stop(&self) -> bool {
        self.stop.store(true, Ordering::Release);
        if let Ok(mut guard) = self.tx.lock() {
            *guard = None;
        }
        join_worker_bounded(&self.handle)
    }
}

impl Drop for BatchWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 有界等待 worker 线程退出（避免网络盘/慢盘阻塞退出）；已退出则 join 回收。
fn join_worker_bounded(handle: &Mutex<Option<JoinHandle<()>>>) -> bool {
    let Ok(mut guard) = handle.lock() else {
        return false;
    };
    let Some(handle) = guard.take() else {
        return true;
    };
    let deadline = Instant::now() + Duration::from_millis(300);
    while !handle.is_finished() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(2));
    }
    if handle.is_finished() {
        let _ = handle.join();
        true
    } else {
        // 慢 IO 中：分离线程；停止标志保证其返回后不再向引擎发送命令。
        false
    }
}

/// 批量 worker 主循环：单线程 FIFO 处理，批内顺序 = 输入顺序 + 目录遍历顺序。
fn batch_worker_loop(
    rx: Receiver<BatchAddRequest>,
    stop: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    queue: QueueWiring,
    events: Arc<ServiceEventBus>,
    expanded_batches: Arc<AtomicUsize>,
) {
    while let Ok(request) = rx.recv() {
        if stop.load(Ordering::Acquire) {
            break;
        }
        if request.check_missing {
            // 准备来源：按输入顺序找第一个非文件（目录/不存在均视为缺失）。
            if let Some(missing) = request.paths.iter().find(|path| !path.is_file()) {
                let path = missing.to_string_lossy().into_owned();
                emit_batch_outcome(
                    &events,
                    BatchOutcome {
                        request_id: request.request_id,
                        added: 0,
                        failures: vec![BatchFailure {
                            input: path.clone(),
                            message: "找不到文件".to_owned(),
                        }],
                        origin: request.origin,
                        kind: BatchOutcomeKind::MissingFile { path },
                    },
                );
                continue;
            }
        }
        let mut expanded = Vec::new();
        let mut cancelled = false;
        expanded_batches.fetch_add(1, Ordering::AcqRel);
        for path in &request.paths {
            if stop.load(Ordering::Acquire) {
                cancelled = true;
                break;
            }
            if path.to_string_lossy().trim().is_empty() {
                continue;
            }
            if path.is_dir() {
                collect_files_recursive_cancellable(path, &mut expanded, &stop, 0, &mut cancelled);
                if cancelled {
                    break;
                }
            } else {
                expanded.push(path.clone());
            }
        }
        if cancelled || stop.load(Ordering::Acquire) {
            break;
        }
        let count = expanded.len();
        if count == 0 {
            emit_batch_outcome(
                &events,
                BatchOutcome {
                    request_id: request.request_id,
                    added: 0,
                    failures: Vec::new(),
                    origin: request.origin,
                    kind: BatchOutcomeKind::Added { count: 0 },
                },
            );
            continue;
        }
        let specs: Vec<BatchPresetSpec> = expanded
            .into_iter()
            .map(|input| BatchPresetSpec { input })
            .collect();
        // 发送引擎命令前最后检查停止：停止后不得再向引擎发布。
        if stop.load(Ordering::Acquire) {
            break;
        }
        let queued = queue.add_preset_batch(
            specs,
            Arc::clone(&request.preset),
            request.allow_auto_start,
            request.request_id,
        );
        if !queued {
            // 引擎命令通道已关闭：如实报告失败，不谎报 Added。
            let message = "编码队列已关闭".to_owned();
            emit_batch_outcome(
                &events,
                BatchOutcome {
                    request_id: request.request_id,
                    added: 0,
                    failures: vec![BatchFailure {
                        input: String::new(),
                        message: message.clone(),
                    }],
                    origin: request.origin,
                    kind: BatchOutcomeKind::Failed { message },
                },
            );
            continue;
        }
        emit_batch_outcome(
            &events,
            BatchOutcome {
                request_id: request.request_id,
                added: count,
                failures: Vec::new(),
                origin: request.origin,
                kind: BatchOutcomeKind::Added { count },
            },
        );
    }
    finished.store(true, Ordering::Release);
}

/// 发布一条批量结果事件（`ServiceEvent::Batch`）。
fn emit_batch_outcome(events: &ServiceEventBus, outcome: BatchOutcome) {
    events.publish(ServiceEvent::Batch(outcome));
}

/// 已完成文件大小查询键：`revision` 在重置/应用预设/开始执行时递增，
/// 相同 revision 的 Completed 任务视为同一次执行结果；输入/输出路径纳入键以覆盖路径变化。
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SizeKey {
    /// 任务 ID。
    pub task_id: String,
    /// 任务展示修订号。
    pub revision: u64,
    /// 输入文件路径。
    pub input: PathBuf,
    /// 输出文件路径。
    pub output: PathBuf,
}

/// 由任务摘要构造当前大小查询键。
fn size_key_for_summary(summary: &TaskSummary) -> SizeKey {
    SizeKey {
        task_id: summary.id.as_str().to_owned(),
        revision: summary.revision,
        input: summary.input.clone(),
        output: summary.output.clone(),
    }
}

/// 大小 worker 消息（查询键 / 停止）。
#[derive(Debug, Clone, PartialEq, Eq)]
enum SizeWorkerMessage {
    Query(SizeKey),
    /// 停止消息（`SizeWorker::stop` 发送以立即唤醒阻塞在 `recv` 的线程）。
    Stop,
}

/// 大小读取函数（生产为 `fs::metadata`；测试可注入慢盘/错误模拟）。
type SizeReader = Arc<dyn Fn(&Path) -> Option<u64> + Send + Sync>;
/// 每批处理完成回调（测试记录批次大小；生产 `None`）。
type SizeBatchCallback = Arc<dyn Fn(usize) + Send + Sync>;
/// worker 启动闸门（测试先入队再放行，保证批次边界确定；生产 `None`）。
type SizeStartGate = Arc<dyn Fn() + Send + Sync>;

/// 已完成文件大小单读者 worker 的批大小（3FUI：首批 32，其后每批 256）。
const SIZE_BATCH_FIRST: usize = 32;
const SIZE_BATCH_NEXT: usize = 256;

#[derive(Default)]
struct SizeSharedState {
    /// 已完成大小缓存（键含 revision/输入/输出）。
    cache: HashMap<SizeKey, SizeValue>,
    /// 已提交但尚未处理的查询（在途去重）。
    in_flight: HashSet<SizeKey>,
}

/// 单一后台大小读取 worker：
/// - 常驻线程 + FIFO 通道，单读者顺序读 metadata（慢盘不阻塞 UI/引擎）；
/// - 首批最多 32 项、后续每批最多 256 项；批间/项间检查停止标志；
/// - 结果写共享缓存并递增版本，由桥在下次 `snapshot_shared` 重建显示；
/// - 停止/退出有界等待后分离，不阻塞进程退出。
struct SizeWorker {
    tx: Mutex<Option<Sender<SizeWorkerMessage>>>,
    shared: Arc<Mutex<SizeSharedState>>,
    /// 结果版本（每项结果 +1；桥据此判断已发布快照是否过期）。
    version: Arc<AtomicU64>,
    stop: Arc<AtomicBool>,
    #[allow(dead_code)]
    finished: Arc<AtomicBool>,
    handle: Mutex<Option<JoinHandle<()>>>,
}

impl SizeWorker {
    /// 生产 worker：默认 `fs::metadata` 读取器。
    fn spawn() -> Self {
        Self::spawn_with(
            Arc::new(|path: &Path| read_file_len_for_size(path)),
            None,
            None,
        )
    }

    /// 可注入读取器/批完成回调/启动闸门（测试用；生产用 `spawn`）。
    fn spawn_with(
        reader: SizeReader,
        on_batch: Option<SizeBatchCallback>,
        start_gate: Option<SizeStartGate>,
    ) -> Self {
        let (tx, rx) = crossbeam_channel::unbounded();
        let shared = Arc::new(Mutex::new(SizeSharedState::default()));
        let version = Arc::new(AtomicU64::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let worker_shared = Arc::clone(&shared);
        let worker_version = Arc::clone(&version);
        let worker_stop = Arc::clone(&stop);
        let worker_finished = Arc::clone(&finished);
        let handle = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-size-reader".to_owned())
            .spawn(move || {
                size_worker_loop(
                    rx,
                    worker_stop,
                    worker_finished,
                    worker_shared,
                    worker_version,
                    reader,
                    on_batch,
                    start_gate,
                );
            })
            .map_err(|error| {
                eprintln!("[ffmpegfreeui-rs][警告] 创建文件大小 worker 失败：{error}");
            })
            .ok();
        Self {
            tx: Mutex::new(Some(tx)),
            shared,
            version,
            stop,
            finished,
            handle: Mutex::new(handle),
        }
    }

    fn version(&self) -> u64 {
        self.version.load(Ordering::Acquire)
    }

    #[cfg(test)]
    fn cached_value(&self, key: &SizeKey) -> Option<SizeValue> {
        self.shared
            .lock()
            .ok()
            .and_then(|state| state.cache.get(key).copied())
    }

    /// 提交单项查询（同一键在途去重；已缓存/已停止则忽略）。
    #[cfg(test)]
    fn request_key(&self, key: SizeKey) {
        if self.stop.load(Ordering::Acquire) {
            return;
        }
        {
            let Ok(mut state) = self.shared.lock() else {
                return;
            };
            if state.cache.contains_key(&key) || !state.in_flight.insert(key.clone()) {
                return;
            }
        }
        self.send_query(key);
    }

    fn send_query(&self, key: SizeKey) {
        let Ok(guard) = self.tx.lock() else {
            self.remove_in_flight(&key);
            return;
        };
        let Some(tx) = guard.as_ref() else {
            self.remove_in_flight(&key);
            return;
        };
        if tx.send(SizeWorkerMessage::Query(key.clone())).is_err() {
            self.remove_in_flight(&key);
        }
    }

    fn remove_in_flight(&self, key: &SizeKey) {
        if let Ok(mut state) = self.shared.lock() {
            state.in_flight.remove(key);
        }
    }

    /// 构建快照时同步当前 Completed 键集：清理不再适用的缓存/在途键、返回缓存结果，
    /// 对缺失项加入在途并提交查询（不持锁读盘）。
    fn sync_keys(&self, keys: &[SizeKey]) -> HashMap<SizeKey, SizeValue> {
        let mut values = HashMap::new();
        let mut to_request = Vec::new();
        if let Ok(mut state) = self.shared.lock() {
            let current: HashSet<SizeKey> = keys.iter().cloned().collect();
            state.cache.retain(|key, _| current.contains(key));
            state.in_flight.retain(|key| current.contains(key));
            for key in keys {
                if let Some(value) = state.cache.get(key) {
                    values.insert(key.clone(), *value);
                } else if !self.stop.load(Ordering::Acquire) && state.in_flight.insert(key.clone())
                {
                    to_request.push(key.clone());
                }
            }
        }
        for key in to_request {
            self.send_query(key);
        }
        values
    }

    /// 停止：置停止标志、关闭通道、有界等待线程退出（慢 IO 分离）。
    fn stop(&self) -> bool {
        self.stop.store(true, Ordering::Release);
        if let Ok(mut guard) = self.tx.lock() {
            if let Some(tx) = guard.as_ref() {
                let _ = tx.send(SizeWorkerMessage::Stop);
            }
            *guard = None;
        }
        join_worker_bounded(&self.handle)
    }
}

impl Drop for SizeWorker {
    fn drop(&mut self) {
        self.stop();
    }
}

/// 收集一批查询：已收到首项后非阻塞取最多 `limit` 项（保持 FIFO 顺序）。
fn collect_size_batch(
    rx: &Receiver<SizeWorkerMessage>,
    first: SizeKey,
    limit: usize,
) -> (Vec<SizeKey>, bool) {
    let mut batch = Vec::with_capacity(limit.max(1));
    batch.push(first);
    while batch.len() < limit {
        match rx.try_recv() {
            Ok(SizeWorkerMessage::Query(key)) => batch.push(key),
            Ok(SizeWorkerMessage::Stop) => return (batch, true),
            Err(crossbeam_channel::TryRecvError::Empty)
            | Err(crossbeam_channel::TryRecvError::Disconnected) => break,
        }
    }
    (batch, false)
}

/// 大小 worker 主循环：首批 32、后续 256，顺序读取，错误吞掉按 None/0 处理。
#[allow(clippy::too_many_arguments)]
fn size_worker_loop(
    rx: Receiver<SizeWorkerMessage>,
    stop: Arc<AtomicBool>,
    finished: Arc<AtomicBool>,
    shared: Arc<Mutex<SizeSharedState>>,
    version: Arc<AtomicU64>,
    reader: SizeReader,
    on_batch: Option<SizeBatchCallback>,
    start_gate: Option<SizeStartGate>,
) {
    if let Some(gate) = start_gate {
        gate();
    }
    let mut first_batch = true;
    loop {
        if stop.load(Ordering::Acquire) {
            break;
        }
        let message = match rx.recv() {
            Ok(message) => message,
            Err(_) => break,
        };
        let SizeWorkerMessage::Query(first_key) = message else {
            break;
        };
        let limit = if first_batch {
            SIZE_BATCH_FIRST
        } else {
            SIZE_BATCH_NEXT
        };
        let (batch, stop_requested) = collect_size_batch(&rx, first_key, limit);
        if stop_requested || stop.load(Ordering::Acquire) {
            break;
        }
        let batch_len = batch.len();
        for key in batch {
            if stop.load(Ordering::Acquire) {
                break;
            }
            let output = reader(&key.output);
            let input = if output.is_some() {
                reader(&key.input).unwrap_or(0)
            } else {
                0
            };
            if stop.load(Ordering::Acquire) {
                break;
            }
            if let Ok(mut state) = shared.lock() {
                state.cache.insert(key.clone(), SizeValue { output, input });
                state.in_flight.remove(&key);
            }
            version.fetch_add(1, Ordering::Release);
        }
        if let Some(on_batch) = &on_batch {
            on_batch(batch_len);
        }
        first_batch = false;
    }
    // 停止时清空在途标记，避免桥持有过期 in_flight。
    if let Ok(mut state) = shared.lock() {
        state.in_flight.clear();
    }
    finished.store(true, Ordering::Release);
}

impl QueueService {
    /// 创建队列服务（单 FIFO 批 worker + 单读者大小 worker；事件发布到 `events` 总线）。
    #[must_use]
    pub fn new(
        queue: QueueWiring,
        events: Arc<ServiceEventBus>,
        log_keep: Arc<AtomicUsize>,
        log_performance: Arc<AtomicBool>,
    ) -> Arc<Self> {
        let batch_worker = BatchWorker::spawn(queue.clone(), Arc::clone(&events));
        let size_worker = SizeWorker::spawn();
        Arc::new(Self {
            queue,
            events,
            state: Mutex::new(QueueState::default()),
            log_keep,
            log_performance,
            batch_worker,
            size_worker,
            next_request_id: AtomicU64::new(1),
            published: Mutex::new(None),
            generation: AtomicU64::new(1),
            publish_count: AtomicU64::new(0),
            #[cfg(test)]
            segment_conflict_checks: AtomicUsize::new(0),
        })
    }

    /// 队列接线句柄（命令/快照/设置重载/保存；Web/适配层读取共享任务摘要用）。
    #[must_use]
    pub fn queue(&self) -> &QueueWiring {
        &self.queue
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, QueueState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 事件转发线程调用：维护日志/进度/摘要缓存，并向事件总线发布派生事件。
    ///
    /// - `TaskLog` → `ServiceEvent::TaskLog { task_id, entries, next_seq, reset }`：
    ///   `reset=true` 时 `entries` 为重建后的全量日志（已按 `log_keep` 裁剪；消费方应替换缓存），
    ///   `reset=false` 时为本次新增的保留条目（消费方追加）；条目均带会话单调 seq；
    /// - `TaskProgress` → `ServiceEvent::TaskProgress(TaskProgressView)`；
    /// - `Snapshot` → 与上次摘要比较：变化/新增任务发布 `TaskUpdated(TaskView)`，新失败任务发布
    ///   `TaskFailed(TaskFailedDto)`；
    /// - `TaskUpdated(id)`：摘要由紧随的 `Snapshot` 更新，视图在 `Snapshot` 差异中发布
    ///   （避免用滞后摘要构造错误的任务事件）；
    /// - 其它事件只推进代次（批末仍会重建快照）。
    pub fn apply_event(&self, event: &QueueEvent) {
        if let QueueEvent::Snapshot(tasks) = event {
            self.apply_snapshot_shared(Arc::from(tasks.clone()));
            return;
        }
        let mut state = self.lock_state();
        let mut derived: Vec<ServiceEvent> = Vec::new();
        match event {
            QueueEvent::TaskLog {
                id,
                entries,
                version,
                structure_version,
                reset,
                latest_progress,
            } => {
                let cap = self.log_keep.load(Ordering::Relaxed);
                let cache = state.logs.entry(id.as_str().to_owned()).or_default();
                // 结构版本变化（清空/裁剪）由引擎以 reset=true 通知；缓存结构版本落后时同样
                // 视为全量重建，保证事件消费方明确知道应替换而非追加。
                let event_reset = *reset || cache.structure_version != *structure_version;
                let appended = apply_log_event(
                    cache,
                    entries,
                    latest_progress.as_ref(),
                    *version,
                    *structure_version,
                    *reset,
                    cap,
                );
                derived.push(ServiceEvent::TaskLog {
                    task_id: id.as_str().to_owned(),
                    entries: appended,
                    next_seq: cache.next_seq,
                    reset: event_reset,
                });
            }
            QueueEvent::TaskProgress { id, progress } => {
                // 引擎的共享快照只在结构/状态变化时更新；进度事件必须在此缓存，
                // 否则 UI/SSE 会直到任务结束（快照刷新）才显示任何实时数据。
                let task_id = id.as_str().to_owned();
                state.progress.insert(task_id.clone(), (**progress).clone());
                // 当前状态/耗时：优先取 `QueueWiring` 共享快照（运行时事件泵在发布本批事件前
                // 已用最新 Snapshot 更新它，因此同批内先于 Snapshot 到达的进度事件也能拿到
                // 当前状态/耗时）；合成事件/无共享快照时回退已应用的摘要缓存。
                let shared = self.queue.snapshot_shared();
                let summary = shared
                    .iter()
                    .find(|summary| summary.id.as_str() == task_id)
                    .or_else(|| {
                        state
                            .summaries
                            .iter()
                            .find(|summary| summary.id.as_str() == task_id)
                    });
                let (task_state, elapsed_ms) = match summary {
                    Some(summary) => (
                        summary.state,
                        u64::try_from(summary.elapsed.as_millis()).unwrap_or(u64::MAX),
                    ),
                    None => (TaskState::Pending, 0),
                };
                derived.push(ServiceEvent::TaskProgress(TaskProgressView {
                    task_id,
                    state: task_state,
                    progress: (**progress).clone(),
                    elapsed_ms,
                }));
            }
            QueueEvent::TaskUpdated(_) | QueueEvent::Snapshot(_) => {}
            _ => {}
        }
        self.generation.fetch_add(1, Ordering::Release);
        drop(state);
        if !derived.is_empty() {
            self.events.publish_batch(derived);
        }
    }

    /// 事件转发线程收到 `QueueEvent::Snapshot` 时直接共享同一 `Arc<[TaskSummary]>`：
    /// 一次深克隆同时供 `QueueWiring` 与桥摘要缓存使用，避免逐帧克隆全队列。
    ///
    /// 与上次摘要比较后发布 `TaskUpdated`/`TaskFailed` 派生事件；`publish_snapshot` 仍需由
    /// 调用方在批末执行（或改用 [`Self::apply_events_and_publish`]）。
    pub fn apply_snapshot_shared(&self, summaries: Arc<[TaskSummary]>) {
        let mut state = self.lock_state();
        let changed = changed_task_ids(&state.summaries, &summaries);
        apply_snapshot_updates(&mut state, &summaries);
        state.summaries = Arc::clone(&summaries);
        let mut derived: Vec<ServiceEvent> = Vec::new();
        if !changed.is_empty() {
            let changed: HashSet<&str> = changed.iter().map(String::as_str).collect();
            // 整次快照只同步一次大小缓存，避免按变化任务数重复 O(N) 键同步。
            let completed_values = self.completed_values_for(&summaries);
            for summary in summaries
                .iter()
                .filter(|summary| changed.contains(summary.id.as_str()))
            {
                let mut estimate_size_over_input = HashSet::new();
                let view = self.build_task_view(
                    &mut state,
                    summary,
                    &completed_values,
                    &mut estimate_size_over_input,
                );
                derived.push(ServiceEvent::TaskUpdated(Box::new(view)));
            }
        }
        collect_task_failed_events(&mut state, &summaries, &mut derived);
        self.generation.fetch_add(1, Ordering::Release);
        drop(state);
        if !derived.is_empty() {
            self.events.publish_batch(derived);
        }
    }

    /// 应用一批顺序事件并在批末只发布一次快照（等价适配层的逐条 `apply_event` + 批末一次
    /// `publish_snapshot`）。
    pub fn apply_events_and_publish(&self, events: &[QueueEvent]) -> Arc<QueueView> {
        for event in events {
            self.apply_event(event);
        }
        self.publish_snapshot()
    }

    /// 消费一条 `ServiceEvent`：仅 `ServiceEvent::Queue` 会更新队列视图缓存并返回 `true`
    /// （其余派生事件返回 `false`，由调用方转发给 SSE/UI）。
    ///
    /// 供桌面适配线程与 Web 事件泵共用：事件泵从 `ServiceEventBus` 收到批次后逐条调用本方法，
    /// 若本批次有 `true`，批末调用一次 [`Self::publish_snapshot`]。`Snapshot` 直接应用事件
    /// 携带的摘要（不依赖共享快照是否已更新，便于合成事件测试）。
    pub fn apply_service_event(&self, event: &ServiceEvent) -> bool {
        let ServiceEvent::Queue(queue_event) = event else {
            return false;
        };
        self.apply_event(queue_event);
        true
    }

    /// 发布用户通知（桌面适配层映射为 `AppEvent::Notice`；Web 映射为 `notice` SSE）。
    pub fn notice(&self, level: NoticeLevel, text: impl Into<String>) {
        self.events.publish(ServiceEvent::Notice {
            level,
            text: text.into(),
            key: None,
        });
    }

    /// 当前预先构建并发布的 `Arc<QueueView>`（未变化时直接复用，不等待状态锁）。
    pub fn snapshot_shared(&self) -> Arc<QueueView> {
        let generation = self.generation.load(Ordering::Acquire);
        let size_version = self.size_worker.version();
        if let Ok(published) = self.published.lock()
            && let Some((published_generation, published_size_version, snapshot)) =
                published.as_ref()
            && *published_generation == generation
            && *published_size_version == size_version
        {
            return Arc::clone(snapshot);
        }
        self.publish_snapshot()
    }

    /// 当前队列视图（深克隆；每帧读取请用 [`Self::snapshot_shared`]）。
    #[must_use]
    pub fn snapshot(&self) -> QueueView {
        (*self.snapshot_shared()).clone()
    }

    /// 构建并发布一次预构建快照（批末/惰性重建调用）；`generation` 在持锁时捕获，
    /// 若构建期间又有新事件，发布代次落后于当前代次，下一次读取会再重建。
    pub fn publish_snapshot(&self) -> Arc<QueueView> {
        let mut state = self.lock_state();
        let generation = self.generation.load(Ordering::Acquire);
        let size_version = self.size_worker.version();
        let snapshot = Arc::new(self.build_snapshot(&mut state));
        drop(state);
        if let Ok(mut published) = self.published.lock() {
            *published = Some((generation, size_version, Arc::clone(&snapshot)));
        }
        self.publish_count.fetch_add(1, Ordering::Relaxed);
        snapshot
    }

    /// 快照构建发布次数（诊断/测试用：验证批次事件只发布一次快照）。
    #[must_use]
    pub fn publish_count(&self) -> u64 {
        self.publish_count.load(Ordering::Acquire)
    }

    /// 按任务读取日志快照（`after_seq` 只返回 `seq > after_seq` 的条目）。
    ///
    /// 返回 `None` 表示任务不在当前队列（Web 映射 404 `task_not_found`）；任务存在但尚无
    /// 日志时返回 `Some((vec![], 1))`（下一条日志序号从 1 起）。`next_seq` 为下一条日志
    /// 将使用的序号（`after_seq` 续传游标）。
    #[must_use]
    pub fn log_snapshot(
        &self,
        task_id: &str,
        after_seq: Option<u64>,
    ) -> Option<(Vec<LogEntryView>, u64)> {
        let state = self.lock_state();
        let exists = state
            .summaries
            .iter()
            .any(|summary| summary.id.as_str() == task_id);
        if !exists {
            return None;
        }
        let after = after_seq.unwrap_or(0);
        let cache = state.logs.get(task_id);
        let next_seq = cache.map_or(1, |cache| cache.next_seq);
        let entries = cache
            .map(|cache| {
                cache
                    .entries
                    .iter()
                    .filter(|entry| entry.seq > after)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        Some((entries, next_seq))
    }

    /// 请求某任务日志（幂等：重复请求不改变集合；首次请求清除该任务性能缓存）。
    pub fn request_log(&self, task_id: &str) {
        let mut state = self.lock_state();
        state.request_log(task_id);
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// 关闭某任务日志（只移除请求标记与性能缓存，日志条目保留供 `log_snapshot` 重同步）。
    pub fn close_log_task(&self, task_id: &str) {
        let mut state = self.lock_state();
        state.close_log_task(task_id);
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// 关闭全部任务日志（逐项关闭请求标记与性能缓存）。
    pub fn close_logs(&self) {
        let mut state = self.lock_state();
        state.close_logs();
        self.generation.fetch_add(1, Ordering::Release);
    }

    /// 批量请求编号分配（从 1 起单调递增；`request_id` 与批次结果/SSE `batch` 关联）。
    pub fn allocate_request_id(&self) -> u64 {
        self.next_request_id.fetch_add(1, Ordering::Relaxed)
    }

    /// 提交批量预设文件请求（桌面 `QueueBatchAddRequest` 与 Web 入队共用入口）。
    ///
    /// 调用线程只做预设解析/校验与共享 Arc 创建；目录展开/缺失检查/引擎发布交给单一 FIFO
    /// worker；结果经 `ServiceEvent::Batch` 发布。返回最终 `request_id`（`request_id=0`
    /// 时自动分配）。
    pub fn submit_batch(&self, mut request: BatchRequest) -> u64 {
        let request_id = if request.request_id == 0 {
            self.allocate_request_id()
        } else {
            request.request_id
        };
        request.request_id = request_id;
        let origin = request.origin;
        let preset = if let Some(preset) = request.preset.take() {
            preset
        } else if let Some(preset_json) = request.preset_json.as_deref() {
            match serde_json::from_str::<PresetV6>(preset_json) {
                Ok(preset) => Arc::new(preset),
                Err(error) => {
                    self.emit_batch_failed(request_id, origin, format!("预设数据无效（{error}）"));
                    return request_id;
                }
            }
        } else {
            self.emit_batch_failed(request_id, origin, "预设数据无效（缺少预设）".to_owned());
            return request_id;
        };
        // 分段冲突必须先于输出后缀校验：失败不提交批量 worker（零目录枚举/零任务）。
        // 该纯函数只在私有副本上 normalize，不会修改共享只读预设快照。
        #[cfg(test)]
        self.segment_conflict_checks.fetch_add(1, Ordering::Relaxed);
        if let Some(conflict) = ffmpegfreeui_rs_core::segment::conflict(&preset) {
            // 只产生一条批量结果事件：桌面消费该结果时展示一次错误模态并解除 pending，
            // 不另推 ShowErrorDialog/通知（避免同时弹模态与错误提示）。
            let title = "无法分段编码".to_owned();
            let message = conflict.message();
            emit_batch_outcome(
                &self.events,
                BatchOutcome {
                    request_id,
                    added: 0,
                    failures: vec![BatchFailure {
                        input: String::new(),
                        message: format!("{title}：{message}"),
                    }],
                    origin,
                    kind: BatchOutcomeKind::Rejected { title, message },
                },
            );
            return request_id;
        }
        if preset.output_file_param_usage
            == ffmpegfreeui_rs_core::preset::OutputFileParamUsage::Normal
            && preset.output_container.trim().is_empty()
        {
            // 3FUI `验证可添加任务` 原文。
            self.emit_batch_failed(
                request_id,
                origin,
                "常规输出模式需要填写输出后缀，ffmpeg 需要后缀来决定封装。\n\n\
                 请先在 参数面板 -> 输出文件设置 中填写后缀，再加入编码队列。"
                    .to_owned(),
            );
            return request_id;
        }
        let worker_request = BatchAddRequest {
            request_id,
            origin,
            paths: request.paths,
            preset,
            allow_auto_start: request.allow_auto_start,
            check_missing: request.check_missing,
        };
        if !self.batch_worker.submit(worker_request) {
            self.emit_batch_failed(request_id, origin, "编码队列已关闭".to_owned());
        }
        request_id
    }

    /// 提交批量预设（已解析共享预设快照；Web `/queue/files` 入口）。
    ///
    /// `request_id = 0` 时自动分配；返回最终编号。批次结果经 `ServiceEvent::Batch` 发布
    /// （`batch` SSE）。`allow_auto_start` 透传给引擎（仍受全局自动开始开关约束）。
    pub fn submit_preset_batch(
        &self,
        paths: Vec<PathBuf>,
        preset: Arc<PresetV6>,
        allow_auto_start: bool,
        request_id: u64,
    ) -> u64 {
        self.submit_batch(BatchRequest {
            paths,
            preset_json: None,
            preset: Some(preset),
            origin: BatchOrigin::Queue,
            check_missing: false,
            allow_auto_start,
            request_id,
        })
    }

    /// 批量添加预设文件（旧 UI/桌面 `AddPresetFiles` 入口；`preset_json=Some` 时解析并校验）。
    ///
    /// 自动分配 `request_id`；队列来源、不做缺失检查、允许自动开始；返回 `request_id`。
    pub fn add_preset_files(&self, paths: Vec<PathBuf>, preset_json: Option<String>) -> u64 {
        self.submit_batch(BatchRequest::new(paths, preset_json, BatchOrigin::Queue))
    }

    fn emit_batch_failed(&self, request_id: u64, origin: BatchOrigin, message: String) {
        emit_batch_outcome(
            &self.events,
            BatchOutcome {
                request_id,
                added: 0,
                failures: vec![BatchFailure {
                    input: String::new(),
                    message: message.clone(),
                }],
                origin,
                kind: BatchOutcomeKind::Failed { message },
            },
        );
    }

    /// 停止批量/大小 worker（退出或运行时关闭；幂等，不阻塞慢 IO）。
    pub fn shutdown_workers(&self) {
        self.batch_worker.stop();
        self.size_worker.stop();
    }

    /// 发送引擎命令（队列控制全部经 [`QueueCommand`]）。
    pub fn send(&self, cmd: QueueCommand) {
        self.queue.send(cmd);
    }

    /// 语义命令透传：开始任务。
    pub fn start_tasks(&self, ids: &[String]) {
        self.queue.start_tasks(ids);
    }

    /// 语义命令透传：暂停任务。
    pub fn pause_tasks(&self, ids: &[String]) {
        self.queue.pause_tasks(ids);
    }

    /// 语义命令透传：恢复任务。
    pub fn resume_tasks(&self, ids: &[String]) {
        self.queue.resume_tasks(ids);
    }

    /// 语义命令透传：停止任务。
    pub fn stop_tasks(&self, ids: &[String]) {
        self.queue.stop_tasks(ids);
    }

    /// 语义命令透传：移除任务。
    pub fn remove_tasks(&self, ids: &[String]) {
        self.queue.remove_tasks(ids);
    }

    /// 语义命令透传：重置任务。
    pub fn reset_tasks(&self, ids: &[String]) {
        self.queue.reset_tasks(ids);
    }

    /// 语义命令透传：按完整顺序重排。
    pub fn reorder(&self, ordered_ids: &[String]) {
        self.queue.reorder(ordered_ids);
    }

    /// 语义命令透传：拖动排序到最终下标。
    pub fn reorder_to_index(&self, id: &str, to_index: usize) {
        self.queue.reorder_to_index(id, to_index);
    }

    /// 语义命令透传：设置单任务自动开始。
    pub fn set_task_auto_start(&self, id: &str, enabled: bool) {
        self.queue.set_task_auto_start(id, enabled);
    }

    /// 语义命令透传：重命名任务。
    pub fn rename_task(&self, id: &str, name: impl Into<String>) {
        self.queue.rename_task(id, name);
    }

    /// 应用参数面板预设（JSON）：解析失败发布 Warning 通知（桌面呈现与旧桥一致）。
    pub fn apply_preset_json(&self, ids: &[String], preset_json: &str) {
        match serde_json::from_str::<PresetV6>(preset_json) {
            Ok(preset) => self.queue.apply_preset_tasks(ids, preset),
            Err(error) => self.notice(
                NoticeLevel::Warning,
                format!("应用参数面板失败：预设数据无效（{error}）"),
            ),
        }
    }

    /// 立即下发编码队列自恢复开关（`QueueBridge::set_self_recovery` 透传）。
    pub fn set_self_recovery(&self, enabled: bool) {
        self.queue.set_self_recovery(enabled);
    }

    /// 设置保存后重载队列运行时设置（`QueueBridge::reload_settings` 透传）。
    pub fn reload_settings(&self, settings: &Settings) {
        self.queue.reload_settings(settings);
    }

    /// 退出前立即保存队列（`QueueBridge::save_queue_before_quit` 透传）。
    pub fn save_now(&self) -> Result<(), String> {
        self.queue.save_now()
    }

    /// 请求引擎下发一次全量快照（`QueueCommand::RequestSnapshot`）。
    pub fn request_snapshot(&self) {
        self.queue.send(QueueCommand::RequestSnapshot);
    }

    /// 任务性能计数器（3FUI `更新任务性能计数器`；1s 节流，仅日志窗口打开时采样）。
    fn performance_view(
        &self,
        summary: Option<&TaskSummary>,
        state: &mut QueueState,
    ) -> TaskPerformanceView {
        if !self.log_performance.load(Ordering::Relaxed) {
            return TaskPerformanceView::default();
        }
        let Some(summary) = summary else {
            return TaskPerformanceView {
                process_text: PERFORMANCE_NO_PROCESS.to_owned(),
                ..TaskPerformanceView::default()
            };
        };
        let Some(pid) = summary.pid else {
            return TaskPerformanceView {
                process_text: PERFORMANCE_NO_PROCESS.to_owned(),
                ..TaskPerformanceView::default()
            };
        };
        let task_id = summary.id.as_str().to_owned();
        if let Some((at, ui)) = state.last_performance.get(&task_id)
            && at.elapsed() < Duration::from_secs(1)
        {
            return ui.clone();
        }
        if state.monitor.is_none() {
            state.monitor = Some(Monitor::new());
        }
        let sample = state
            .monitor
            .as_mut()
            .and_then(|monitor| monitor.sample_process(pid));
        let ui = match sample {
            Some(sample) => TaskPerformanceView {
                cpu_percent: Some(sample.cpu_percent as f32),
                // 3FUI：RAM 活动私有工作集 / 提交大小（MB，取整）。
                memory_text: format!(
                    "{}M / {}M",
                    sample.rss_bytes / 1024 / 1024,
                    sample.commit_bytes / 1024 / 1024
                ),
                // Linux 无逐进程 GPU 指标（平台差异）：显示不可用占位。
                gpu_text: "--".to_owned(),
                process_text: format!("pid {pid}"),
            },
            None => TaskPerformanceView {
                process_text: PERFORMANCE_UNAVAILABLE.to_owned(),
                ..TaskPerformanceView::default()
            },
        };
        state
            .last_performance
            .insert(task_id, (Instant::now(), ui.clone()));
        ui
    }

    /// 重建任务展示缓存（命令行/参数总览/预设 JSON；仅在 revision/名称/预设 Arc 变化时调用）。
    fn task_cache(&self, summary: &TaskSummary, preset_json: Arc<str>) -> TaskUiCache {
        let settings = self.queue.command_settings();
        let command_line: Arc<str> = Arc::from(task_command_text(summary, &settings));
        let parameter_overview = Arc::new(parameter_overview_document(summary));
        TaskUiCache {
            revision: summary.revision,
            name: summary.name.clone(),
            preset_ptr: summary
                .preset
                .as_ref()
                .map(|preset| Arc::as_ptr(preset) as usize)
                .unwrap_or(0),
            command_line,
            parameter_overview,
            preset_json,
        }
    }

    /// 取共享预设 Arc 对应的 JSON：同一 Arc 只序列化一次（指针缓存，强引用防地址复用）。
    fn preset_json_for_summary(state: &mut QueueState, summary: &TaskSummary) -> Arc<str> {
        let Some(preset) = summary.preset.as_ref() else {
            return Arc::from("");
        };
        let ptr = Arc::as_ptr(preset) as usize;
        if let Some((cached, json)) = state.preset_json.get(&ptr)
            && Arc::ptr_eq(cached, preset)
        {
            return Arc::clone(json);
        }
        let json: Arc<str> = preset_json_for_preset(preset)
            .map(Arc::from)
            .unwrap_or_else(|| Arc::from(""));
        state
            .preset_json
            .insert(ptr, (Arc::clone(preset), Arc::clone(&json)));
        json
    }

    /// 取任务展示缓存（必要时重建）；返回 Arc 字段的克隆（不深克隆）。
    fn task_cache_for(&self, state: &mut QueueState, summary: &TaskSummary) -> TaskUiCache {
        let id = summary.id.as_str();
        let preset_ptr = summary
            .preset
            .as_ref()
            .map(|preset| Arc::as_ptr(preset) as usize)
            .unwrap_or(0);
        let cache_stale = state.task_cache.get(id).is_none_or(|cache| {
            cache.revision != summary.revision
                || cache.name != summary.name
                || cache.preset_ptr != preset_ptr
        });
        if cache_stale {
            let preset_json = Self::preset_json_for_summary(state, summary);
            let cache = self.task_cache(summary, preset_json);
            state.task_cache.insert(id.to_owned(), cache);
        }
        state.task_cache.get(id).cloned().unwrap_or_default()
    }

    fn completed_values_for(&self, summaries: &[TaskSummary]) -> HashMap<SizeKey, SizeValue> {
        let completed_keys: Vec<SizeKey> = summaries
            .iter()
            .filter(|summary| summary.state == TaskState::Completed)
            .map(size_key_for_summary)
            .collect();
        self.size_worker.sync_keys(&completed_keys)
    }

    fn build_task_view(
        &self,
        state: &mut QueueState,
        summary: &TaskSummary,
        completed_values: &HashMap<SizeKey, SizeValue>,
        estimate_size_over_input: &mut HashSet<String>,
    ) -> TaskView {
        let id = summary.id.as_str().to_owned();
        let cache = self.task_cache_for(state, summary);
        let progress = state
            .progress
            .get(&id)
            .cloned()
            .unwrap_or_else(|| summary.progress.clone());
        let (elapsed_text, elapsed_ms) = elapsed_for(state, summary, &id);
        let (latest_log, log_is_error) = latest_log_for(summary, state.logs.get(&id));
        let completed_size = if summary.state == TaskState::Completed {
            completed_values
                .get(&size_key_for_summary(summary))
                .copied()
        } else {
            None
        };
        task_view(
            summary,
            &cache.command_line,
            &cache.parameter_overview,
            latest_log,
            log_is_error,
            &progress,
            elapsed_ms,
            elapsed_text,
            completed_size,
            estimate_size_over_input,
        )
    }

    /// 构建一次队列整表快照（纯内存：不读文件、不重复序列化预设、不深克隆全队列）。
    fn build_snapshot(&self, state: &mut QueueState) -> QueueView {
        let summaries = Arc::clone(&state.summaries);
        // 仅对 Completed 任务同步大小缓存；缺失项提交后台单读者查询（不持锁 IO）。
        let completed_values = self.completed_values_for(&summaries);
        let mut tasks: Vec<TaskView> = Vec::with_capacity(summaries.len());
        let mut input_paths: HashMap<String, String> = HashMap::new();
        let mut presets: HashMap<String, String> = HashMap::new();
        let mut progress_texts: HashMap<String, String> = HashMap::new();
        let mut current_stages: HashMap<String, String> = HashMap::new();
        let mut estimate_size_over_input: HashSet<String> = HashSet::new();
        let present: HashSet<String> = summaries
            .iter()
            .map(|summary| summary.id.as_str().to_owned())
            .collect();
        let present_preset_ptrs: HashSet<usize> = summaries
            .iter()
            .filter_map(|summary| {
                summary
                    .preset
                    .as_ref()
                    .map(|preset| Arc::as_ptr(preset) as usize)
            })
            .collect();
        // 清理已移除任务的展示缓存/预设 JSON（避免内存增长与旧指针复用）。
        state.task_cache.retain(|id, _| present.contains(id));
        state
            .preset_json
            .retain(|ptr, _| present_preset_ptrs.contains(ptr));
        for summary in summaries.iter() {
            let id = summary.id.as_str().to_owned();
            // Arc 缓存克隆只增引用计数（不深克隆命令行/总览/预设 JSON）。
            let cache = self.task_cache_for(state, summary);
            if !summary.input.as_os_str().is_empty() {
                input_paths.insert(id.clone(), summary.input.to_string_lossy().into_owned());
            }
            if !cache.preset_json.is_empty() {
                presets.insert(id.clone(), cache.preset_json.to_string());
            }
            if !summary.step_display.is_empty() {
                current_stages.insert(id.clone(), summary.step_display.clone());
            }
            let progress = state
                .progress
                .get(&id)
                .cloned()
                .unwrap_or_else(|| summary.progress.clone());
            let progress_text = progress_text_for(summary, &progress);
            if !progress_text.is_empty() {
                progress_texts.insert(id.clone(), progress_text);
            }
            let (elapsed_text, elapsed_ms) = elapsed_for(state, summary, &id);
            let (latest_log, log_is_error) = latest_log_for(summary, state.logs.get(&id));
            // 完成大小只来自大小缓存；未就绪/输出缺失时回退进度大小（无百分比）。
            let completed_size = if summary.state == TaskState::Completed {
                completed_values
                    .get(&size_key_for_summary(summary))
                    .copied()
            } else {
                None
            };
            let task = task_view(
                summary,
                &cache.command_line,
                &cache.parameter_overview,
                latest_log,
                log_is_error,
                &progress,
                elapsed_ms,
                elapsed_text,
                completed_size,
                &mut estimate_size_over_input,
            );
            tasks.push(task);
        }
        // 清理已不在队列中的请求（任务移除后不再保留过期请求与性能缓存）。
        let stale: Vec<String> = state
            .requested_logs
            .iter()
            .filter(|task_id| !present.contains(task_id.as_str()))
            .cloned()
            .collect();
        for task_id in stale {
            state.close_log_task(&task_id);
        }
        // 只给已请求任务采集性能计数器（多 Tab 各自 1s 节流）。
        let mut performance: HashMap<String, TaskPerformanceView> = HashMap::new();
        for summary in summaries.iter() {
            let task_id = summary.id.as_str();
            if state.requested_logs.contains(task_id) {
                performance.insert(
                    task_id.to_owned(),
                    self.performance_view(Some(summary), state),
                );
            }
        }
        let logs = assemble_logs(&state.requested_logs, &summaries, state, &performance);
        // 兼容单日志字段：取第一个已请求任务（既有单日志调用方/截图与测试使用）。
        let log = state
            .requested_logs
            .iter()
            .next()
            .and_then(|task_id| logs.get(task_id).cloned());
        let stats = QueueStatsView::from_tasks(&tasks);
        QueueView {
            tasks,
            stats,
            log,
            logs,
            input_paths,
            presets,
            progress_texts,
            current_stages,
            estimate_size_over_input,
        }
    }
}

/// 预设/任务变化比较（忽略预设内容深比较，用 Arc 指针判等；`revision` 覆盖预设内容变化）。
fn summary_changed(previous: &TaskSummary, next: &TaskSummary) -> bool {
    let preset_ptr = |preset: &Option<Arc<PresetV6>>| {
        preset
            .as_ref()
            .map(|preset| Arc::as_ptr(preset) as usize)
            .unwrap_or(0)
    };
    next.name != previous.name
        || next.input != previous.input
        || next.output != previous.output
        || next.output_auto_named != previous.output_auto_named
        || next.feature != previous.feature
        || next.state != previous.state
        || next.progress != previous.progress
        || next.current_step != previous.current_step
        || next.step_count != previous.step_count
        || next.step_display != previous.step_display
        || next.step_state != previous.step_state
        || next.allow_auto_start != previous.allow_auto_start
        || next.manual_stop != previous.manual_stop
        || next.disconnected != previous.disconnected
        || next.input_size != previous.input_size
        || next.elapsed != previous.elapsed
        || next.executing != previous.executing
        || next.pid != previous.pid
        || next.revision != previous.revision
        || next.step_commands != previous.step_commands
        || next.failure != previous.failure
        || next.command_line_args != previous.command_line_args
        || preset_ptr(&next.preset) != preset_ptr(&previous.preset)
}

/// 新快照相对上次摘要变化/新增的任务 id（顺序与快照一致）。
fn changed_task_ids(previous: &[TaskSummary], next: &[TaskSummary]) -> Vec<String> {
    let previous_by_id: HashMap<&str, &TaskSummary> = previous
        .iter()
        .map(|summary| (summary.id.as_str(), summary))
        .collect();
    next.iter()
        .filter(|summary| {
            previous_by_id
                .get(summary.id.as_str())
                .is_none_or(|previous| summary_changed(previous, summary))
        })
        .map(|summary| summary.id.as_str().to_owned())
        .collect()
}

/// 失败的 Error 任务 → `ServiceEvent::TaskFailed`（同一失败只发布一次；任务恢复非失败态后
/// 清理，可再次发布）。
fn collect_task_failed_events(
    state: &mut QueueState,
    summaries: &[TaskSummary],
    derived: &mut Vec<ServiceEvent>,
) {
    let failed_now: HashSet<&str> = summaries
        .iter()
        .filter(|summary| summary.state == TaskState::Error && summary.failure.is_some())
        .map(|summary| summary.id.as_str())
        .collect();
    state
        .failed_published
        .retain(|task_id, _| failed_now.contains(task_id.as_str()));
    for summary in summaries {
        if summary.state != TaskState::Error {
            continue;
        }
        let Some(failure) = summary.failure.as_ref() else {
            continue;
        };
        let task_id = summary.id.as_str().to_owned();
        if state.failed_published.get(&task_id) == Some(failure) {
            continue;
        }
        if let Some(dto) = task_failed_dto(summary) {
            state.failed_published.insert(task_id, failure.clone());
            derived.push(ServiceEvent::TaskFailed(dto));
        }
    }
}

/// 递归展开目录（3FUI `Directory.GetFiles(..., AllDirectories)`）；普通文件原样保留。
#[cfg(test)]
fn expand_input_paths(paths: &[String]) -> Vec<PathBuf> {
    let mut expanded = Vec::new();
    for path in paths {
        if path.trim().is_empty() {
            continue;
        }
        let input = PathBuf::from(path);
        if input.is_dir() {
            collect_files_recursive(&input, &mut expanded);
        } else {
            expanded.push(input);
        }
    }
    expanded
}

#[cfg(test)]
fn collect_files_recursive(dir: &Path, output: &mut Vec<PathBuf>) {
    let stop = Arc::new(AtomicBool::new(false));
    let mut cancelled = false;
    collect_files_recursive_cancellable(dir, output, &stop, 0, &mut cancelled);
}

/// 目录递归上限（防符号链接循环/超深目录导致栈溢出或无限遍历；正常媒体目录远小于此）。
const MAX_INPUT_DIR_DEPTH: usize = 64;

/// 可取消的目录递归展开（3FUI `Directory.GetFiles(..., AllDirectories)` 顺序语义）：
/// 每项之间检查停止标志；`cancelled` 置真表示中途取消，调用方必须丢弃整批结果。
fn collect_files_recursive_cancellable(
    dir: &Path,
    output: &mut Vec<PathBuf>,
    stop: &AtomicBool,
    depth: usize,
    cancelled: &mut bool,
) {
    if depth > MAX_INPUT_DIR_DEPTH {
        return;
    }
    if stop.load(Ordering::Acquire) {
        *cancelled = true;
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if stop.load(Ordering::Acquire) {
            *cancelled = true;
            return;
        }
        let path = entry.path();
        if path.is_dir() {
            collect_files_recursive_cancellable(&path, output, stop, depth + 1, cancelled);
            if *cancelled {
                return;
            }
        } else if path.is_file() {
            output.push(path);
        }
    }
}

/// 3FUI 展示策略：进度文本（未处理空、完成 100%、其余用解析文本；停止保留最后文本）。
fn progress_text_for(summary: &TaskSummary, progress: &Progress) -> String {
    match summary.state {
        TaskState::Completed => "100%".to_owned(),
        TaskState::Pending => String::new(),
        _ => progress.percent_text.clone(),
    }
}

/// 3FUI `默认时间文本` + `格式化旧版耗时`（完成时）；同时返回与文本同源的毫秒值。
fn elapsed_for(state: &mut QueueState, summary: &TaskSummary, id: &str) -> (String, u64) {
    let millis = |elapsed: Duration| u64::try_from(elapsed.as_millis()).unwrap_or(u64::MAX);
    // 断开任务（3FUI `恢复进程仍在运行`）无法读取实时输出：总耗时用「已保存耗时 + 计时器」
    // 的冻结值（`TaskSummary::elapsed`，引擎恢复时含 saved_elapsed），不再本地累加。
    if summary.disconnected {
        state.timers.remove(id);
        return (
            format_compact_time(summary.elapsed.as_secs_f64()),
            millis(summary.elapsed),
        );
    }
    match summary.state {
        TaskState::Pending => (String::new(), millis(summary.elapsed)),
        TaskState::Completed => (
            format!("耗时 {}", format_old_elapsed(summary.elapsed)),
            millis(summary.elapsed),
        ),
        TaskState::Running => {
            let tracker = state
                .timers
                .entry(id.to_owned())
                .or_insert_with(|| ElapsedTracker::running(summary.elapsed));
            if tracker.since.is_none() {
                *tracker = ElapsedTracker::running(summary.elapsed);
            }
            let elapsed = tracker.elapsed();
            (format_compact_time(elapsed.as_secs_f64()), millis(elapsed))
        }
        TaskState::Paused => {
            let tracker = state
                .timers
                .entry(id.to_owned())
                .or_insert_with(|| ElapsedTracker::paused(summary.elapsed));
            tracker.freeze();
            let elapsed = tracker.elapsed();
            (format_compact_time(elapsed.as_secs_f64()), millis(elapsed))
        }
        TaskState::Stopped | TaskState::Error => {
            state.timers.remove(id);
            (
                format_compact_time(summary.elapsed.as_secs_f64()),
                millis(summary.elapsed),
            )
        }
    }
}

/// 3FUI `格式化旧版耗时`：`1 天 2 时 3 分 4 秒`（高于 0 的较大单位才出现）。
pub fn format_old_elapsed(elapsed: Duration) -> String {
    let total = elapsed.as_secs();
    let days = total / 86_400;
    let hours = (total % 86_400) / 3600;
    let minutes = (total % 3600) / 60;
    let seconds = total % 60;
    let mut parts: Vec<String> = Vec::new();
    if days > 0 {
        parts.push(format!("{days} 天"));
    }
    if hours > 0 || days > 0 {
        parts.push(format!("{hours} 时"));
    }
    if minutes > 0 || hours > 0 || days > 0 {
        parts.push(format!("{minutes} 分"));
    }
    parts.push(format!("{seconds} 秒"));
    parts.join(" ")
}

/// 3FUI 底部日志行：仅运行/暂停/错误显示「原始」日志（换行折成空格）。
///
/// - 运行中/已暂停：优先最近一条 `Progress` 原始进度行（含 frame/fps/q/size/time/bitrate/
///   speed/elapsed 等全部原始文本）；其后追加的 metadata/普通输出不覆盖它。尚无进度行时
///   回退到最新一条日志（例如启动阶段的系统消息）。
/// - 错误：优先最近一条非空错误日志，没有错误条目时回退最后一条日志；旧进度行不覆盖错误。
/// - 其它状态：不显示底部日志。
fn latest_log_for(summary: &TaskSummary, log: Option<&TaskLogCache>) -> (Option<String>, bool) {
    if !matches!(
        summary.state,
        TaskState::Running | TaskState::Paused | TaskState::Error
    ) {
        return (None, false);
    }
    let Some(cache) = log else {
        return (None, false);
    };
    let entry = match summary.state {
        TaskState::Running | TaskState::Paused => cache
            .last_progress
            .as_ref()
            .or_else(|| cache.entries.back()),
        TaskState::Error => cache
            .entries
            .iter()
            .rev()
            .find(|entry| entry.is_error && !entry.text.trim().is_empty())
            .or_else(|| cache.entries.back()),
        _ => None,
    };
    let Some(entry) = entry else {
        return (None, false);
    };
    let text = entry.text.replace(['\r', '\n'], " ").trim().to_owned();
    if text.is_empty() {
        (None, entry.is_error)
    } else {
        (Some(text), entry.is_error)
    }
}

/// 是否可作为队列卡片底行展示的原始进度日志。
fn is_displayable_progress(entry: &LogEntryView) -> bool {
    entry.category == LogCategory::Progress && !entry.is_error && !entry.text.trim().is_empty()
}

#[allow(clippy::too_many_arguments)]
fn task_view(
    summary: &TaskSummary,
    command_line: &str,
    parameter_overview: &OverviewDocument,
    latest_log: Option<String>,
    log_is_error: bool,
    progress: &Progress,
    elapsed_ms: u64,
    elapsed_text: String,
    completed_size: Option<SizeValue>,
    estimate_size_over_input: &mut HashSet<String>,
) -> TaskView {
    let state = summary.state;
    let percent = progress.percent.clamp(0.0, 1.0) as f32;
    let executing = summary.executing;
    // UI 渲染/快照路径不再同步读文件元数据；输入大小只用引擎在任务开始时缓存的
    // `TaskSummary.input_size`，完成后输出/输入大小由后台大小 worker 回填（`completed_size`）。
    let input_size = summary.input_size;
    let (output_size_text, size_over_input, estimate_over) = match summary.state {
        TaskState::Completed => completed_size_text(summary, completed_size, input_size),
        TaskState::Running | TaskState::Paused => {
            let actual_bytes = progress.size_kb.saturating_mul(1024);
            let actual_over = input_size > 0 && actual_bytes > input_size;
            let estimate_over = !actual_over && estimate_over_input(input_size, progress);
            // 断开任务大小列用 `恢复输出大小KB`：引擎恢复时已回填 `progress.size_kb/size_text`
            // （`TaskSummary` 未暴露 `saved_output_kb`，此处按契约要求回退进度大小）；
            // 仅断开任务用 `format_size` 兜底（普通运行中任务保持解析文本原样）。
            let size_text =
                if summary.disconnected && progress.size_text.is_empty() && progress.size_kb > 0 {
                    format_size(progress.size_kb)
                } else {
                    progress.size_text.clone()
                };
            (size_text, actual_over, estimate_over)
        }
        _ => (progress.size_text.clone(), false, false),
    };
    if estimate_over {
        estimate_size_over_input.insert(summary.id.as_str().to_owned());
    }
    // 3FUI `默认时间文本`：运行中与已暂停都显示「剩余 - 已用」。暂停不产生新的进度
    // 事件，ETA 保留暂停前最后一次解析结果（引擎不清空 `Progress.eta_text`）；
    // 只有终态/未处理才清空剩余（完成走 `耗时 …`、停止/错误只显示已用）。
    let remaining_text = if matches!(summary.state, TaskState::Running | TaskState::Paused) {
        progress.eta_text.clone()
    } else {
        String::new()
    };
    TaskView {
        id: summary.id.as_str().to_owned(),
        name: summary.name.clone(),
        state,
        // 3FUI `恢复进程仍在运行`：断开态由引擎恢复时判定，UI 渲染见 queue.rs。
        disconnected: summary.disconnected,
        progress: percent,
        speed_text: progress.speed_text.clone(),
        output_size_text,
        estimate_size_text: if summary.state == TaskState::Completed {
            String::new()
        } else {
            progress.estimate_text.clone()
        },
        size_over_input,
        quality_text: progress.quality.clone(),
        bitrate_text: progress.bitrate_text.clone(),
        remaining_text,
        elapsed_text,
        latest_log,
        log_is_error,
        auto_start: summary.allow_auto_start,
        can_start: !executing && summary.state == TaskState::Pending,
        can_pause: executing && summary.state == TaskState::Running,
        can_resume: executing && summary.state == TaskState::Paused,
        // 3FUI `可停止`：正在处理/已暂停/错误。
        can_stop: matches!(
            summary.state,
            TaskState::Running | TaskState::Paused | TaskState::Error
        ),
        // 3FUI `可移除`：非执行中且状态 ∈ 未处理/已完成/已停止/错误。
        can_remove: !executing
            && matches!(
                summary.state,
                TaskState::Pending | TaskState::Completed | TaskState::Stopped | TaskState::Error
            ),
        can_reset: !executing
            && matches!(
                summary.state,
                TaskState::Completed | TaskState::Stopped | TaskState::Error
            ),
        can_sort: !executing && !matches!(summary.state, TaskState::Running | TaskState::Paused),
        output_path: (!summary.output.as_os_str().is_empty())
            .then(|| summary.output.to_string_lossy().into_owned()),
        command_line: command_line.to_owned(),
        parameter_overview: parameter_overview.clone(),
        failure: summary.failure.clone(),
        dto: task_dto_with_progress(summary, progress, elapsed_ms),
    }
}

/// 大小 worker 回填的单任务结果：输出文件存在时为其字节数，输入字节数仅此时读取。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct SizeValue {
    output: Option<u64>,
    input: u64,
}

/// 完成任务的输出大小（3FUI `设置完成输出大小`：实际文件大小 + `(xx%)`）。
fn completed_size_text(
    summary: &TaskSummary,
    completed_size: Option<SizeValue>,
    fallback_input_size: u64,
) -> (String, bool, bool) {
    // 完成大小来自后台大小 worker 的缓存结果（查询键含 revision/输入/输出）；
    // 输入大小优先用查询结果（>0），否则回退引擎缓存的 `summary.input_size`。
    let input_size = match completed_size {
        Some(value) if value.input > 0 => value.input,
        _ => fallback_input_size,
    };
    if let Some(SizeValue {
        output: Some(output_bytes),
        ..
    }) = completed_size
    {
        let size_text = format_size(((output_bytes as f64) / 1024.0).round() as u64);
        let text = if input_size > 0 {
            format!(
                "{size_text} ({:.0}%)",
                output_bytes as f64 / input_size as f64 * 100.0
            )
        } else {
            size_text
        };
        return (text, input_size > 0 && output_bytes > input_size, false);
    }
    // 3FUI 兜底：查询结果未就绪/输出文件不存在时用进度里的输出大小（无百分比）。
    if summary.progress.size_kb > 0 {
        let text = format_size(summary.progress.size_kb);
        let over = input_size > 0 && summary.progress.size_kb.saturating_mul(1024) > input_size;
        (text, over, false)
    } else {
        (String::new(), false, false)
    }
}

/// 3FUI `预估输出大小过大`：0 < 百分比 < 1 且 `size / percent > 输入大小`。
fn estimate_over_input(input_size: u64, progress: &Progress) -> bool {
    if input_size == 0 || progress.size_kb == 0 {
        return false;
    }
    let percent = progress.percent;
    if !(percent > 0.0 && percent < 1.0) || !percent.is_finite() {
        return false;
    }
    let estimate_bytes = progress.size_kb as f64 * 1024.0 / percent;
    estimate_bytes > input_size as f64
}

/// 合并一次 `TaskLog` 事件（结构版本变化时清空重建；上限跟随 `log_keep`）。
///
/// `latest_progress` 是引擎独立于「进度日志保留」设置维护的最近一条完整原始进度行：
/// 即使进度日志关闭/被裁剪（`entries` 中没有进度条目），它仍会更新队列卡片底行。
///
/// 返回本次实际新增且保留的条目（每条带会话内单调 `seq`，长度 ≤ `log_keep`，用于
/// `ServiceEvent::TaskLog`）；重置/结构变化只清空条目缓存，`next_seq` 保持单调不回退。
///
/// `log_keep` 在发送前应用：单次事件超过上限时只保留最新 `cap` 条并只为它们分配 seq；
/// 事件负载不会超过缓存上限。底行进度仍扫描全部入站条目（即使进度条目被保留行数裁掉）。
fn apply_log_event(
    cache: &mut TaskLogCache,
    entries: &[LogEntry],
    latest_progress: Option<&LatestProgress>,
    version: u64,
    structure_version: u64,
    reset: bool,
    cap: usize,
) -> Vec<LogEntryView> {
    if reset || cache.structure_version != structure_version {
        cache.entries.clear();
        cache.last_progress = None;
    }
    // 底行进度优先看全部入站条目（与旧桥一致：进度条目被 log_keep 裁掉后底行仍保留）；
    // 被裁掉的进度条目没有会话 seq（仅作底行展示，不进入日志快照）。
    for entry in entries {
        let view = log_entry_view(entry, 0);
        if is_displayable_progress(&view) {
            cache.last_progress = Some(view);
        }
    }
    // 发送前应用 log_keep 裁剪：只保留入站条目的最新 cap 条，避免事件负载超过上限；
    // 随后只为保留条目分配会话单调 seq（不会产生被丢弃条目的 seq 空洞）。
    let retained: &[LogEntry] = if cap > 0 && entries.len() > cap {
        &entries[entries.len() - cap..]
    } else {
        entries
    };
    let mut appended = Vec::with_capacity(retained.len());
    for entry in retained {
        let seq = cache.next_seq;
        cache.next_seq = cache.next_seq.saturating_add(1);
        let view = log_entry_view(entry, seq);
        if is_displayable_progress(&view) {
            cache.last_progress = Some(view.clone());
        }
        cache.entries.push_back(view.clone());
        appended.push(view);
    }
    // 引擎的独立进度记录优先：`reset`/结构变化清空后若事件仍携带进度则恢复底行
    // （例如运行中把「进度日志保留」改为关闭）；普通输出事件不会清除已有进度。
    if let Some(progress) = latest_progress {
        cache.last_progress = Some(latest_progress_view(progress));
    }
    // 非重置事件追加后仍可能超上限（旧条目先被裁掉；本次 retained 均保留）。
    if cap > 0 {
        while cache.entries.len() > cap {
            cache.entries.pop_front();
        }
    }
    cache.version = version;
    cache.structure_version = structure_version;
    appended
}

/// 引擎独立进度记录 → 日志窗口/卡片底行条目（始终为进度级别，非错误；`seq=0` 不入日志条目）。
fn latest_progress_view(progress: &LatestProgress) -> LogEntryView {
    LogEntryView {
        seq: 0,
        time: format_log_time(progress.time),
        stage: progress.stage.clone(),
        text: progress.text.replace(['\r', '\n'], " "),
        category: LogCategory::Progress,
        is_error: false,
    }
}

fn log_entry_view(entry: &LogEntry, seq: u64) -> LogEntryView {
    LogEntryView {
        seq,
        time: format_log_time(entry.time),
        stage: entry.stage.clone(),
        text: entry.text.replace(['\r', '\n'], " "),
        category: entry.category,
        is_error: entry.is_error,
    }
}

fn format_log_time(time: SystemTime) -> String {
    ffmpegfreeui_rs_core::queue::log::format_wall_time_hms(time)
}

/// 由桥缓存生成单个任务日志视图。
///
/// 已请求但尚未产生日志的任务返回空日志（版本 0、next_seq 1），UI 据此区分「加载中」
/// （快照无该任务）与「该任务暂无日志」（已请求、空内容），不会一直停在加载态。
fn task_log_view_from(state: &QueueState, task_id: &str, task_name: &str) -> TaskLogView {
    let cache = state.logs.get(task_id);
    TaskLogView {
        task_id: task_id.to_owned(),
        task_name: task_name.to_owned(),
        version: cache.map_or(0, |cache| cache.version),
        structure_version: cache.map_or(0, |cache| cache.structure_version),
        next_seq: cache.map_or(1, |cache| cache.next_seq),
        entries: cache
            .map(|cache| cache.entries.iter().cloned().collect())
            .unwrap_or_default(),
        performance: TaskPerformanceView::default(),
    }
}

/// 组装按任务 id 的日志快照（多 Tab）：仅包含「已请求且仍在队列中」的任务。
fn assemble_logs(
    requested: &BTreeSet<String>,
    summaries: &[TaskSummary],
    state: &QueueState,
    performance: &HashMap<String, TaskPerformanceView>,
) -> HashMap<String, TaskLogView> {
    let mut logs = HashMap::with_capacity(requested.len());
    for task_id in requested {
        let Some(summary) = summaries
            .iter()
            .find(|summary| summary.id.as_str() == task_id)
        else {
            continue;
        };
        let mut log = task_log_view_from(state, task_id, &summary.name);
        log.performance = performance.get(task_id).cloned().unwrap_or_default();
        logs.insert(task_id.clone(), log);
    }
    logs
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 测试里逐字段设置更直观

    use super::*;
    use crate::api::queue::{task_detail_dto, task_dto};
    use crate::queue::wiring::{QueueRuntimeSwitches, SaveSlot, current_exe_dir};
    use crate::runtime::{ServiceConfig, ServiceRuntime};
    use ffmpegfreeui_rs_core::ffmpeg::{FeatureProgramsTable, FfmpegFeature};
    use ffmpegfreeui_rs_core::preset::{EditMethod, PresetV6, VideoEncoderType};
    use ffmpegfreeui_rs_core::queue::progress::Progress;
    use ffmpegfreeui_rs_core::queue::{QueueEvent, StepState, TaskId, TaskState, TaskSummary};
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant, SystemTime};

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("系统时间")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-service-bridge-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).expect("创建临时目录");
        root
    }

    fn wait_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if predicate() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        predicate()
    }

    fn test_settings() -> Settings {
        let mut settings = Settings::default();
        settings.queue.auto_start = false;
        settings.queue.refresh_interval_ms = 200;
        settings
    }

    /// 无引擎的独立队列服务（伪命令通道；用于纯视图/缓存/日志测试与批处理结果观察）。
    fn bare_service() -> (Arc<QueueService>, Arc<ServiceEventBus>) {
        bare_service_with_settings(Settings::default())
    }

    /// 带指定设置（如 `log_keep`）的无引擎独立队列服务。
    fn bare_service_with_settings(settings: Settings) -> (Arc<QueueService>, Arc<ServiceEventBus>) {
        let (tx, _rx) = crossbeam_channel::unbounded();
        let switches = QueueRuntimeSwitches::new(&settings, Path::new(""));
        let snapshot = Arc::new(Mutex::new(Arc::from(Vec::<TaskSummary>::new())));
        let queue = QueueWiring::new(tx, snapshot, switches, Arc::new(SaveSlot::default()));
        let log_keep = queue.log_keep();
        let log_performance = queue.log_performance();
        let events = Arc::new(ServiceEventBus::new());
        let service = QueueService::new(queue, Arc::clone(&events), log_keep, log_performance);
        (service, events)
    }

    /// 启动真实引擎（不创建事件泵；调用方可自行创建独立总线服务或手动喂事件）。
    fn start_engine(tag: &str, settings: Settings) -> (ServiceRuntime, PathBuf, QueueWiring) {
        let root = temp_root(tag);
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let runtime = ServiceRuntime::start(ServiceConfig {
            data: paths,
            settings,
            exe_dir: current_exe_dir(),
            output_roots: None,
        })
        .expect("启动服务运行时");
        let queue = runtime.queue().clone();
        (runtime, root, queue)
    }

    /// 与引擎共用一个独立事件总线的队列服务（不接运行时总线；用于确定性的批处理结果测试）。
    fn standalone_service(queue: &QueueWiring) -> (Arc<QueueService>, Arc<ServiceEventBus>) {
        let events = Arc::new(ServiceEventBus::new());
        let service = QueueService::new(
            queue.clone(),
            Arc::clone(&events),
            queue.log_keep(),
            queue.log_performance(),
        );
        (service, events)
    }

    /// 测试事件泵：把运行时总线事件喂给 `QueueService`（等价 app 适配线程/Web 事件泵），
    /// 并在批末只发布一次快照；同时记录收到的全部事件供断言。
    struct Harness {
        root: PathBuf,
        runtime: Option<ServiceRuntime>,
        queue: QueueWiring,
        service: Arc<QueueService>,
        recorded: Arc<Mutex<Vec<ServiceEvent>>>,
        pump: Option<JoinHandle<()>>,
    }

    impl Harness {
        fn start(tag: &str, settings: Settings) -> Self {
            Self::start_at(temp_root(tag), settings)
        }

        fn start_at(root: PathBuf, settings: Settings) -> Self {
            let paths = DataPaths::from_root(&root);
            paths.ensure_dirs().expect("创建数据目录");
            let runtime = ServiceRuntime::start(ServiceConfig {
                data: paths,
                settings,
                exe_dir: current_exe_dir(),
                output_roots: None,
            })
            .expect("启动服务运行时");
            let queue = runtime.queue().clone();
            let service = QueueService::new(
                queue.clone(),
                runtime.event_bus(),
                queue.log_keep(),
                queue.log_performance(),
            );
            let batches = runtime.subscribe_batches();
            let recorded = Arc::new(Mutex::new(Vec::new()));
            let pump_service = Arc::clone(&service);
            let pump_queue = queue.clone();
            let pump_recorded = Arc::clone(&recorded);
            let pump = std::thread::Builder::new()
                .name("ffmpegfreeui-rs-service-bridge-test".to_owned())
                .spawn(move || {
                    while let Ok(batch) = batches.recv() {
                        let mut had_queue_event = false;
                        for event in batch {
                            if let ServiceEvent::Queue(queue_event) = &event {
                                had_queue_event = true;
                                match queue_event {
                                    QueueEvent::Snapshot(_) => pump_service
                                        .apply_snapshot_shared(pump_queue.snapshot_shared()),
                                    _ => pump_service.apply_event(queue_event),
                                }
                            }
                            pump_recorded
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .push(event);
                        }
                        if had_queue_event {
                            pump_service.publish_snapshot();
                        }
                    }
                })
                .expect("创建测试事件泵");
            Self {
                root,
                runtime: Some(runtime),
                queue,
                service,
                recorded,
                pump: Some(pump),
            }
        }

        fn since(&self, mark: usize) -> Vec<ServiceEvent> {
            self.recorded
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(mark..)
                .map(<[ServiceEvent]>::to_vec)
                .unwrap_or_default()
        }

        fn stop(&mut self, stop_running: bool) -> crate::queue::wiring::ShutdownSummary {
            let runtime = self.runtime.take().expect("运行时已关闭");
            let summary = if stop_running {
                runtime.shutdown_stop_running()
            } else {
                runtime.shutdown()
            };
            if let Some(pump) = self.pump.take() {
                pump.join().ok();
            }
            summary
        }

        fn shutdown(mut self, stop_running: bool) -> crate::queue::wiring::ShutdownSummary {
            let summary = self.stop(stop_running);
            std::fs::remove_dir_all(&self.root).ok();
            summary
        }

        fn shutdown_keep_root(
            mut self,
            stop_running: bool,
        ) -> crate::queue::wiring::ShutdownSummary {
            self.stop(stop_running)
        }
    }

    fn collect_bus_until(
        rx: &crossbeam_channel::Receiver<ServiceEvent>,
        timeout: Duration,
        mut predicate: impl FnMut(&ServiceEvent) -> bool,
    ) -> Vec<ServiceEvent> {
        let deadline = Instant::now() + timeout;
        let mut events = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return events;
            }
            match rx.recv_timeout(remaining.min(Duration::from_millis(50))) {
                Ok(event) => {
                    let matched = predicate(&event);
                    events.push(event);
                    if matched {
                        return events;
                    }
                }
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return events,
            }
        }
    }

    fn wait_batch(
        rx: &crossbeam_channel::Receiver<ServiceEvent>,
        request_id: u64,
        timeout: Duration,
    ) -> Option<BatchOutcome> {
        let events = collect_bus_until(
            rx,
            timeout,
            |event| matches!(event, ServiceEvent::Batch(outcome) if outcome.request_id == request_id),
        );
        events.into_iter().find_map(|event| match event {
            ServiceEvent::Batch(outcome) if outcome.request_id == request_id => Some(outcome),
            _ => None,
        })
    }

    fn drain_bus(rx: &crossbeam_channel::Receiver<ServiceEvent>) -> Vec<ServiceEvent> {
        rx.try_iter().collect()
    }

    /// 等待下一条 `ServiceEvent::TaskLog`（丢弃其前的其它事件），返回 `(entries, next_seq, reset)`。
    fn wait_task_log_event(
        rx: &crossbeam_channel::Receiver<ServiceEvent>,
        timeout: Duration,
    ) -> Option<(Vec<LogEntryView>, u64, bool)> {
        collect_bus_until(rx, timeout, |event| {
            matches!(event, ServiceEvent::TaskLog { .. })
        })
        .into_iter()
        .find_map(|event| match event {
            ServiceEvent::TaskLog {
                entries,
                next_seq,
                reset,
                ..
            } => Some((entries, next_seq, reset)),
            _ => None,
        })
    }

    fn summary_for(state: TaskState) -> TaskSummary {
        TaskSummary {
            id: TaskId::from_string("task-1"),
            name: "任务 1".to_owned(),
            input: PathBuf::from("/videos/in.mp4"),
            output: PathBuf::new(),
            output_auto_named: false,
            feature: FfmpegFeature::PrimaryEncode,
            state,
            progress: Progress::default(),
            current_step: -1,
            step_count: 0,
            step_display: String::new(),
            step_state: StepState::Pending,
            allow_auto_start: false,
            manual_stop: false,
            disconnected: false,
            input_size: 0,
            elapsed: Duration::from_secs(0),
            executing: false,
            pid: None,
            revision: 0,
            step_commands: Vec::new(),
            preset: None,
            failure: None,
            command_line_args: None,
        }
    }

    fn summary_for_id(id: &str, state: TaskState) -> TaskSummary {
        let mut summary = summary_for(state);
        summary.id = TaskId::from_string(id);
        summary.name = format!("任务 {id}");
        summary
    }

    fn log_entry(seq: u64, text: &str) -> LogEntry {
        LogEntry {
            seq,
            time: SystemTime::now(),
            stage: String::new(),
            text: text.to_owned(),
            category: LogCategory::Output,
            is_error: false,
        }
    }

    fn entry_with_category(seq: u64, text: &str, category: LogCategory) -> LogEntry {
        let mut entry = log_entry(seq, text);
        entry.category = category;
        entry.is_error = category == LogCategory::Error;
        entry
    }

    fn progress_entry(seq: u64, text: &str) -> LogEntry {
        entry_with_category(seq, text, LogCategory::Progress)
    }

    fn latest_progress(seq: u64, text: &str) -> LatestProgress {
        LatestProgress {
            seq,
            time: SystemTime::now(),
            stage: String::new(),
            text: text.to_owned(),
        }
    }

    fn mkv_preset() -> PresetV6 {
        let mut preset = PresetV6::default();
        preset.output_container = "mkv".to_owned();
        preset
    }

    /// 结构版本变化（清空/裁剪）时桥清空缓存并用全量条目重建；上限跟随 log_keep。
    #[test]
    fn bridge_log_cache_resets_on_structure_change_and_respects_cap() {
        let mut cache = TaskLogCache::default();
        apply_log_event(
            &mut cache,
            &[log_entry(1, "a"), log_entry(2, "b")],
            None,
            2,
            1,
            true,
            0,
        );
        assert_eq!(cache.entries.len(), 2);
        apply_log_event(&mut cache, &[log_entry(3, "c")], None, 3, 1, false, 0);
        assert_eq!(cache.entries.len(), 3);
        // 裁剪（结构版本 +1）→ 全量重建，旧条目不能残留。
        apply_log_event(
            &mut cache,
            &[log_entry(3, "c"), log_entry(4, "d")],
            None,
            4,
            2,
            true,
            0,
        );
        assert_eq!(
            cache
                .entries
                .iter()
                .map(|entry| entry.text.as_str())
                .collect::<Vec<_>>(),
            vec!["c", "d"]
        );
        // 上限 2：只保留最新两条。
        apply_log_event(
            &mut cache,
            &[log_entry(5, "e"), log_entry(6, "f")],
            None,
            6,
            2,
            false,
            2,
        );
        assert_eq!(
            cache
                .entries
                .iter()
                .map(|entry| entry.text.as_str())
                .collect::<Vec<_>>(),
            vec!["e", "f"]
        );
        // 会话内单调 seq：重置/裁剪继续分配（a=1、b=2、c=3，重置重建 c=4、d=5，
        // 裁掉旧条目后 e=6、f=7），不回退。
        assert_eq!(
            cache
                .entries
                .iter()
                .map(|entry| entry.seq)
                .collect::<Vec<_>>(),
            vec![6, 7]
        );
        assert_eq!(cache.next_seq, 8);
    }

    /// 多任务日志请求幂等、可单独关闭；`CloseLog` 清空全部。
    #[test]
    fn requested_logs_support_multiple_tasks_and_individual_close() {
        let mut state = QueueState::default();
        state.request_log("task-a");
        state.request_log("task-b");
        // 同一任务重复请求幂等。
        state.request_log("task-a");
        assert_eq!(
            state.requested_logs.iter().cloned().collect::<Vec<_>>(),
            vec!["task-a".to_owned(), "task-b".to_owned()]
        );
        // 关闭单个 Tab：只移除该任务，其它任务继续请求。
        state.close_log_task("task-a");
        assert_eq!(state.requested_logs.len(), 1);
        assert!(state.requested_logs.contains("task-b"));
        // 关闭整个窗口：清空全部请求。
        state.close_logs();
        assert!(state.requested_logs.is_empty());
    }

    /// `snapshot.logs` 同时提供多个已请求任务的日志；未请求任务不进入快照。
    #[test]
    fn multiple_requested_logs_are_assembled_per_task() {
        let mut state = QueueState::default();
        state.request_log("task-a");
        state.request_log("task-b");
        let mut cache_a = TaskLogCache::default();
        apply_log_event(&mut cache_a, &[log_entry(1, "a-log")], None, 3, 1, true, 0);
        let mut cache_b = TaskLogCache::default();
        apply_log_event(&mut cache_b, &[log_entry(1, "b-log")], None, 2, 1, true, 0);
        state.logs.insert("task-a".to_owned(), cache_a);
        state.logs.insert("task-b".to_owned(), cache_b);
        // task-c 有缓存但未请求：不进入快照（避免为未打开 Tab 复制日志）。
        let mut cache_c = TaskLogCache::default();
        apply_log_event(&mut cache_c, &[log_entry(1, "c-log")], None, 1, 1, true, 0);
        state.logs.insert("task-c".to_owned(), cache_c);
        let summaries = vec![
            summary_for_id("task-a", TaskState::Running),
            summary_for_id("task-b", TaskState::Error),
            summary_for_id("task-c", TaskState::Completed),
        ];
        let mut performance = HashMap::new();
        performance.insert(
            "task-a".to_owned(),
            TaskPerformanceView {
                cpu_percent: Some(12.5),
                ..TaskPerformanceView::default()
            },
        );
        let logs = assemble_logs(&state.requested_logs, &summaries, &state, &performance);
        assert_eq!(logs.len(), 2);
        assert_eq!(logs["task-a"].entries[0].text, "a-log");
        assert_eq!(logs["task-a"].entries[0].seq, 1);
        assert_eq!(logs["task-a"].task_name, "任务 task-a");
        assert_eq!(logs["task-a"].next_seq, 2);
        assert_eq!(logs["task-b"].entries[0].text, "b-log");
        assert_eq!(logs["task-a"].version, 3);
        assert_eq!(
            logs["task-a"].performance.cpu_percent,
            Some(12.5),
            "性能计数器按任务填充"
        );
        assert!(!logs.contains_key("task-c"), "未请求任务不得进入日志快照");
        // 单独关闭 a 后只保留 b。
        state.close_log_task("task-a");
        let logs = assemble_logs(&state.requested_logs, &summaries, &state, &performance);
        assert_eq!(
            logs.keys().cloned().collect::<Vec<_>>(),
            vec!["task-b".to_owned()]
        );
    }

    /// 已请求但尚无日志数据的任务返回空日志（UI 显示「暂无日志」而非一直加载）。
    #[test]
    fn requested_log_without_cache_is_empty_not_missing() {
        let state = QueueState::default();
        let log = task_log_view_from(&state, "task-a", "任务 A");
        assert_eq!(log.task_id, "task-a");
        assert_eq!(log.task_name, "任务 A");
        assert_eq!(log.version, 0);
        assert_eq!(log.structure_version, 0);
        assert_eq!(log.next_seq, 1);
        assert!(log.entries.is_empty());
    }

    /// 对话框/拖放目录递归展开（3FUI Directory.GetFiles AllDirectories）。
    #[test]
    fn input_paths_expand_directories_recursively() {
        let root = temp_root("expand");
        let nested = root.join("sub").join("deep");
        std::fs::create_dir_all(&nested).expect("创建目录");
        let a = root.join("a.mp4");
        let b = nested.join("b.mkv");
        std::fs::write(&a, b"a").expect("写 a");
        std::fs::write(&b, b"b").expect("写 b");
        let expanded = expand_input_paths(&[
            root.to_string_lossy().into_owned(),
            a.to_string_lossy().into_owned(),
            "  ".to_owned(),
        ]);
        assert_eq!(
            expanded.len(),
            3,
            "目录内 2 个文件 + 直接文件：{expanded:?}"
        );
        assert!(expanded.iter().any(|path| path == &a));
        assert!(expanded.iter().any(|path| path == &b));
        std::fs::remove_dir_all(&root).ok();
    }

    /// 预设任务实时生成实际命令行与参数总览；预设变化后 revision 失效重建。
    #[test]
    fn command_text_overview_and_revision_cache() {
        use crate::queue::wiring::CommandSettings;

        let mut preset = PresetV6::default();
        preset.output_container = "mkv".to_owned();
        preset.custom_full_command = "-c copy".to_owned();
        let mut summary = summary_for(TaskState::Pending);
        summary.preset = Some(Arc::new(preset.clone()));
        summary.output = PathBuf::from("/videos/out.mkv");
        summary.revision = 1;
        let settings =
            CommandSettings::from_programs(FeatureProgramsTable::all_same("ffmpeg", "ffprobe"));
        let text = task_command_text(&summary, &settings);
        assert!(text.contains("ffmpeg"), "命令行应含进程名：{text}");
        assert!(text.contains("-c copy"), "命令行应含预设参数：{text}");
        let overview = render_overview_document(&preset, true).text();
        assert!(!overview.is_empty(), "预设任务参数总览不应为空");
        // 命令行任务：`进程名 + argv`（含空白参数加引号）。
        let mut command = summary_for(TaskState::Pending);
        command.command_line_args = Some(vec!["-i".to_owned(), "a b.mp4".to_owned()]);
        let text = task_command_text(&command, &settings);
        assert_eq!(text, "ffmpeg -i \"a b.mp4\"");
        // 无步骤/预设时按「进程名 + argv」生成实际命令行。
        assert_eq!(
            task_command_text(&command, &settings),
            "ffmpeg -i \"a b.mp4\""
        );
    }

    /// 参数总览文档透传：预设走 `OverviewDocument`（保留类别/警告元数据），
    /// 命令行任务/无参数用纯文本回退行（`label_len=0`、`warning=false`）。
    #[test]
    fn parameter_overview_document_uses_preset_metadata_and_plain_fallbacks() {
        let mut preset = PresetV6::default();
        preset.output_container = ".mkv".to_owned();
        preset.video_encoder_codec = "libx264".to_owned();
        let mut summary = summary_for(TaskState::Pending);
        summary.preset = Some(Arc::new(preset.clone()));
        let document = parameter_overview_document(&summary);
        assert_eq!(document, render_overview_document(&preset, true));
        assert!(!document.is_empty(), "预设任务应产生非空总览文档");
        assert!(
            document
                .lines()
                .iter()
                .any(|line| line.label_len > 0 && !line.warning),
            "预设总览应保留名称前缀长度元数据：{:?}",
            document.lines()
        );
        assert!(document.text().contains("视频编码器：libx264"));

        let mut command = summary_for(TaskState::Pending);
        command.name = "命令行样本".to_owned();
        command.command_line_args = Some(vec!["-i".to_owned(), "a b.mp4".to_owned()]);
        let document = parameter_overview_document(&command);
        assert_eq!(document.text(), "命令行任务：命令行样本");
        assert_eq!(document.lines().len(), 1);
        assert_eq!(document.lines()[0].label_len, 0, "纯文本行不参与类别着色");
        assert!(!document.lines()[0].warning);

        let plain = summary_for(TaskState::Pending);
        let document = parameter_overview_document(&plain);
        assert_eq!(document.text(), "没有可显示的任务参数");
        assert_eq!(document.lines().len(), 1);
        assert_eq!(document.lines()[0].label_len, 0);
        assert!(!document.lines()[0].warning);
    }

    /// 完成任务大小 `(xx%)`、能力矩阵与预估超输入判定。
    #[test]
    fn task_ui_completed_size_capabilities_and_estimate_warning() {
        let root = temp_root("completed-size");
        let input = root.join("in.mp4");
        let output = root.join("out.mp4");
        std::fs::write(&input, vec![0u8; 4096]).expect("写输入");
        std::fs::write(&output, vec![0u8; 2048]).expect("写输出");
        let mut summary = summary_for(TaskState::Completed);
        summary.input = input;
        summary.output = output;
        summary.input_size = 4096;
        summary.progress.size_kb = 1;
        let mut estimate = HashSet::new();
        let task = task_view(
            &summary,
            "",
            &OverviewDocument::default(),
            None,
            false,
            &summary.progress,
            0,
            "耗时 1 分 2 秒".to_owned(),
            Some(SizeValue {
                output: Some(2048),
                input: 4096,
            }),
            &mut estimate,
        );
        assert_eq!(task.output_size_text, "2 KB (50%)");
        assert!(!task.size_over_input);
        // 完成输出大于输入时按缓存结果标红；百分比取自同一查询结果。
        assert_eq!(
            completed_size_text(
                &summary,
                Some(SizeValue {
                    output: Some(5120),
                    input: 4096
                }),
                0
            ),
            ("5 KB (125%)".to_owned(), true, false),
            "输出 5KB > 输入 4KB 应标红并显示百分比"
        );
        assert!(!task.can_start && !task.can_pause && !task.can_stop);
        assert!(task.can_remove && task.can_reset);
        assert_eq!(task.elapsed_text, "耗时 1 分 2 秒");
        assert!(task.remaining_text.is_empty());

        // 运行中：实际超输入 → 红；预估超输入 → 黄集合。
        let mut running = summary_for(TaskState::Running);
        running.input_size = 1024;
        running.progress.size_kb = 1; // 1 KB 不大于 1 KB
        running.progress.percent = 0.5;
        let mut estimate = HashSet::new();
        let task = task_view(
            &running,
            "",
            &OverviewDocument::default(),
            None,
            false,
            &running.progress,
            0,
            "1s".to_owned(),
            None,
            &mut estimate,
        );
        assert!(!task.size_over_input);
        assert!(estimate.contains("task-1"), "预估 2KB > 输入 1KB 应标黄");
        running.progress.size_kb = 2;
        let mut estimate = HashSet::new();
        let task = task_view(
            &running,
            "",
            &OverviewDocument::default(),
            None,
            false,
            &running.progress,
            0,
            "1s".to_owned(),
            None,
            &mut estimate,
        );
        assert!(task.size_over_input, "实际 2KB > 输入 1KB 应标红");

        // 错误任务可停止/可移除/可重置；暂停中不可移除/不可排序。
        let error = summary_for(TaskState::Error);
        let task = task_view(
            &error,
            "",
            &OverviewDocument::default(),
            None,
            true,
            &error.progress,
            0,
            String::new(),
            None,
            &mut HashSet::new(),
        );
        assert!(task.can_stop && task.can_remove && task.can_reset);
        let mut paused = summary_for(TaskState::Paused);
        paused.executing = true;
        let task = task_view(
            &paused,
            "",
            &OverviewDocument::default(),
            None,
            false,
            &paused.progress,
            0,
            "3s".to_owned(),
            None,
            &mut HashSet::new(),
        );
        assert!(task.can_resume && task.can_stop);
        assert!(!task.can_remove && !task.can_reset && !task.can_sort);
        std::fs::remove_dir_all(&root).ok();
    }

    /// 用户反馈 5（暂停任务剩余列为空）：暂停保留最后 ETA，「剩余/已用」两列都有值。
    ///
    /// 3FUI `默认时间文本` 口径：运行中/已暂停显示「剩余 - 已用」；完成只显示「耗时 …」；
    /// 停止/错误只显示已用；ETA 尚不可用时只显示已用。
    #[test]
    fn paused_task_keeps_last_eta_while_terminal_tasks_clear_remaining() {
        let mut paused = summary_for(TaskState::Paused);
        paused.executing = true;
        paused.progress.eta_text = "5m52s".to_owned();
        let task = task_view(
            &paused,
            "",
            &OverviewDocument::default(),
            None,
            false,
            &paused.progress,
            0,
            "2s".to_owned(),
            None,
            &mut HashSet::new(),
        );
        assert_eq!(
            task.remaining_text, "5m52s",
            "已暂停任务必须保留暂停前的最后 ETA（剩余列不能为空）"
        );
        assert_eq!(task.elapsed_text, "2s");
        // 运行中同样显示剩余。
        let mut running = summary_for(TaskState::Running);
        running.progress.eta_text = "1m30s".to_owned();
        let task = task_view(
            &running,
            "",
            &OverviewDocument::default(),
            None,
            false,
            &running.progress,
            0,
            "10s".to_owned(),
            None,
            &mut HashSet::new(),
        );
        assert_eq!(task.remaining_text, "1m30s");
        // 终态：完成只显示「耗时 …」、停止/错误只显示已用（不显示剩余）。
        for (state, elapsed) in [
            (TaskState::Completed, "耗时 1 分 2 秒"),
            (TaskState::Stopped, "1m2s"),
            (TaskState::Error, "1m2s"),
        ] {
            let mut summary = summary_for(state);
            summary.progress.eta_text = "5m52s".to_owned();
            let task = task_view(
                &summary,
                "",
                &OverviewDocument::default(),
                None,
                false,
                &summary.progress,
                0,
                elapsed.to_owned(),
                None,
                &mut HashSet::new(),
            );
            assert!(
                task.remaining_text.is_empty(),
                "状态 {state:?} 不应显示剩余时间"
            );
            assert_eq!(task.elapsed_text, elapsed, "状态 {state:?} 的已用时文本");
        }
        // 暂停但 ETA 尚不可用：剩余列为空，只显示已用。
        let no_eta = summary_for(TaskState::Paused);
        let task = task_view(
            &no_eta,
            "",
            &OverviewDocument::default(),
            None,
            false,
            &no_eta.progress,
            0,
            "2s".to_owned(),
            None,
            &mut HashSet::new(),
        );
        assert!(task.remaining_text.is_empty());
        assert_eq!(task.elapsed_text, "2s");
    }

    /// 底部日志仅运行/暂停/错误；进度文本与旧版耗时格式。
    #[test]
    fn bottom_log_progress_text_and_elapsed_formats() {
        let mut cache = TaskLogCache::default();
        apply_log_event(&mut cache, &[log_entry(1, "frame= 1")], None, 1, 1, true, 0);
        for state in [TaskState::Running, TaskState::Paused, TaskState::Error] {
            let summary = summary_for(state);
            let (latest, _) = latest_log_for(&summary, Some(&cache));
            assert_eq!(latest.as_deref(), Some("frame= 1"), "状态 {state:?}");
        }
        for state in [TaskState::Pending, TaskState::Completed, TaskState::Stopped] {
            let summary = summary_for(state);
            let (latest, _) = latest_log_for(&summary, Some(&cache));
            assert!(latest.is_none(), "状态 {state:?} 不显示底部日志");
        }
        assert_eq!(
            progress_text_for(&summary_for(TaskState::Pending), &Progress::default()),
            ""
        );
        let mut progress = Progress::default();
        progress.percent_text = "42.5%".to_owned();
        assert_eq!(
            progress_text_for(&summary_for(TaskState::Stopped), &progress),
            "42.5%",
            "停止保留最后进度文本"
        );
        assert_eq!(
            progress_text_for(&summary_for(TaskState::Completed), &progress),
            "100%"
        );
        assert_eq!(
            format_old_elapsed(Duration::from_secs(90_061)),
            "1 天 1 时 1 分 1 秒"
        );
        assert_eq!(format_old_elapsed(Duration::from_secs(5)), "5 秒");
    }

    /// Issue #10：进度行后紧跟 metadata/普通输出时，运行中/已暂停仍显示最近一条完整原始
    /// 进度行（frame/fps/q/size/time/bitrate/speed/elapsed 原样），错误不被旧进度覆盖。
    #[test]
    fn bottom_log_prefers_latest_raw_progress_over_trailing_output() {
        const ISSUE_PROGRESS: &str = "frame= 557 fps=542 q=97.0 size= 768KiB time=00:00:09.99 bitrate= 629.6kbits/s speed=9.72x elapsed=0:00:01.02";
        const HANDLER: &str = "handler_name    :SoundHandler";
        let mut cache = TaskLogCache::default();
        apply_log_event(
            &mut cache,
            &[progress_entry(1, ISSUE_PROGRESS), log_entry(2, HANDLER)],
            None,
            2,
            1,
            true,
            0,
        );
        assert_eq!(
            cache
                .entries
                .iter()
                .map(|entry| entry.text.as_str())
                .collect::<Vec<_>>(),
            vec![ISSUE_PROGRESS, HANDLER],
            "缓存按真实顺序包含进度行与其后的 metadata 输出"
        );
        assert_eq!(cache.entries[1].category, LogCategory::Output);
        for state in [TaskState::Running, TaskState::Paused] {
            assert_eq!(
                latest_log_for(&summary_for(state), Some(&cache)),
                (Some(ISSUE_PROGRESS.to_owned()), false),
                "状态 {state:?} 应显示完整原始进度行而不是其后的 handler_name"
            );
        }
        // 断开隐藏由 UI 负责；桥保持同一 Running 选择语义。
        let mut disconnected = summary_for(TaskState::Running);
        disconnected.disconnected = true;
        assert_eq!(
            latest_log_for(&disconnected, Some(&cache)),
            (Some(ISSUE_PROGRESS.to_owned()), false)
        );
        // 错误状态：没有错误条目时显示最后日志（不被旧进度覆盖）。
        assert_eq!(
            latest_log_for(&summary_for(TaskState::Error), Some(&cache)),
            (Some(HANDLER.to_owned()), false)
        );
        // 完成/停止/未处理不显示底部日志（即使缓存里有完整进度）。
        for state in [TaskState::Pending, TaskState::Completed, TaskState::Stopped] {
            assert_eq!(
                latest_log_for(&summary_for(state), Some(&cache)),
                (None, false),
                "状态 {state:?} 不显示底部日志"
            );
        }

        // 尚无进度日志：运行/暂停/错误回退现有最新日志行为。
        let mut fallback = TaskLogCache::default();
        apply_log_event(
            &mut fallback,
            &[
                log_entry(1, HANDLER),
                entry_with_category(2, "[ffmpegfreeui-rs] 正在启动", LogCategory::System),
            ],
            None,
            2,
            1,
            true,
            0,
        );
        for state in [TaskState::Running, TaskState::Paused, TaskState::Error] {
            assert_eq!(
                latest_log_for(&summary_for(state), Some(&fallback)),
                (Some("[ffmpegfreeui-rs] 正在启动".to_owned()), false),
                "无进度时状态 {state:?} 回退到最后一条日志"
            );
        }
        assert_eq!(
            latest_log_for(&summary_for(TaskState::Running), None),
            (None, false),
            "无日志缓存返回空"
        );
    }

    /// 新进度到达后底行跟随最新进度；只追加 metadata 输出时不得把底行改回 handler_name。
    #[test]
    fn bottom_log_follows_new_progress_and_ignores_later_handler_output() {
        const FIRST: &str = "frame= 557 fps=542 q=97.0 size= 768KiB time=00:00:09.99 bitrate= 629.6kbits/s speed=9.72x elapsed=0:00:01.02";
        const SECOND: &str = "frame= 900 fps= 600 q=95.0 size= 1024KiB time=00:00:15.00 bitrate= 812.4kbits/s speed=11.25x elapsed=0:00:01.30";
        let mut cache = TaskLogCache::default();
        apply_log_event(
            &mut cache,
            &[
                progress_entry(1, FIRST),
                log_entry(2, "handler_name    :SoundHandler"),
            ],
            None,
            2,
            1,
            true,
            0,
        );
        // 只有普通输出（无新进度）：仍保留上一条进度。
        apply_log_event(
            &mut cache,
            &[log_entry(3, "handler_name    :VideoHandler")],
            None,
            3,
            1,
            false,
            0,
        );
        for state in [TaskState::Running, TaskState::Paused] {
            assert_eq!(
                latest_log_for(&summary_for(state), Some(&cache)),
                (Some(FIRST.to_owned()), false)
            );
        }
        // 新进度事件到达：底行更新到最新进度；其后普通输出再次不覆盖。
        apply_log_event(
            &mut cache,
            &[
                progress_entry(4, SECOND),
                log_entry(5, "handler_name    :SoundHandler"),
            ],
            None,
            5,
            1,
            false,
            0,
        );
        for state in [TaskState::Running, TaskState::Paused] {
            assert_eq!(
                latest_log_for(&summary_for(state), Some(&cache)),
                (Some(SECOND.to_owned()), false),
                "状态 {state:?} 底行应更新为最新进度"
            );
        }
    }

    /// 错误状态优先最新错误；之后即使还有旧/新进度或普通输出也不能覆盖错误文本。
    #[test]
    fn bottom_log_error_keeps_latest_error_over_progress_and_output() {
        const ERROR_TEXT: &str = "Conversion failed: Invalid argument";
        let mut cache = TaskLogCache::default();
        apply_log_event(
            &mut cache,
            &[
                progress_entry(1, "frame= 100 fps=25 q=28.0 time=00:00:01.00 speed=1.0x"),
                entry_with_category(2, ERROR_TEXT, LogCategory::Error),
                progress_entry(3, "frame= 120 fps=25 q=28.0 time=00:00:01.20 speed=1.0x"),
                log_entry(4, "handler_name    :SoundHandler"),
            ],
            None,
            4,
            1,
            true,
            0,
        );
        let (latest, is_error) = latest_log_for(&summary_for(TaskState::Error), Some(&cache));
        assert_eq!(latest.as_deref(), Some(ERROR_TEXT));
        assert!(is_error, "错误日志应保持错误标记（底行红色）");
    }

    /// 保留行数上限裁掉进度条目后仍保留最近进度；重置/结构重建后不沿用旧任务的进度。
    #[test]
    fn bottom_log_survives_cache_trim_but_resets_on_new_run() {
        const PROGRESS: &str =
            "frame= 557 fps=542 q=97.0 size= 768KiB time=00:00:09.99 speed=9.72x";
        let mut cache = TaskLogCache::default();
        apply_log_event(
            &mut cache,
            &[
                progress_entry(1, PROGRESS),
                log_entry(2, "handler_name    :SoundHandler"),
            ],
            None,
            2,
            1,
            true,
            1,
        );
        assert_eq!(
            cache
                .entries
                .iter()
                .map(|entry| entry.text.as_str())
                .collect::<Vec<_>>(),
            vec!["handler_name    :SoundHandler"],
            "保留行数 1 时日志窗口只保留最后一条普通输出"
        );
        for state in [TaskState::Running, TaskState::Paused] {
            assert_eq!(
                latest_log_for(&summary_for(state), Some(&cache)),
                (Some(PROGRESS.to_owned()), false),
                "进度条目被保留行数裁掉后底行仍显示最后进度"
            );
        }
        // 重跑/清空：reset 或结构版本变化都清掉旧任务的进度记忆。
        apply_log_event(
            &mut cache,
            &[entry_with_category(
                3,
                "[ffmpegfreeui-rs] 开始阶段：编码",
                LogCategory::System,
            )],
            None,
            3,
            2,
            true,
            1,
        );
        assert!(cache.last_progress.is_none(), "重置后不得保留旧任务进度");
        assert_eq!(
            latest_log_for(&summary_for(TaskState::Running), Some(&cache)),
            (Some("[ffmpegfreeui-rs] 开始阶段：编码".to_owned()), false),
            "新运行尚无进度时回退到最新系统日志"
        );
        apply_log_event(
            &mut cache,
            &[progress_entry(4, PROGRESS)],
            None,
            4,
            2,
            false,
            0,
        );
        apply_log_event(
            &mut cache,
            &[log_entry(5, "fresh output")],
            None,
            5,
            3,
            false,
            0,
        );
        assert!(cache.last_progress.is_none());
        assert_eq!(
            latest_log_for(&summary_for(TaskState::Paused), Some(&cache)),
            (Some("fresh output".to_owned()), false),
            "结构版本变化清空后不得沿用旧缓存进度"
        );
    }

    /// Issue #10：进度日志保留关闭时 `entries` 中没有 Progress 条目，引擎通过
    /// `TaskLog.latest_progress` 送达的最近进度仍必须成为运行中/已暂停任务底行；
    /// 后续普通输出与新进度按预期更新，终态/未处理不显示底行。
    #[test]
    fn bottom_log_uses_engine_latest_progress_when_progress_logs_disabled() {
        const ISSUE_PROGRESS: &str = "frame= 557 fps=542 q=97.0 size= 768KiB time=00:00:09.99 bitrate= 629.6kbits/s speed=9.72x elapsed=0:00:01.02";
        const HANDLER: &str = "handler_name    :SoundHandler";
        const NEXT_PROGRESS: &str = "frame= 900 fps= 600 q=95.0 size= 1024KiB time=00:00:15.00 bitrate= 812.4kbits/s speed=11.25x elapsed=0:00:01.30";
        let mut cache = TaskLogCache::default();
        // progress_log_keep=0：日志条目里只有 handler_name 普通输出，没有 Progress 条目。
        apply_log_event(
            &mut cache,
            &[log_entry(1, HANDLER)],
            Some(&latest_progress(1, ISSUE_PROGRESS)),
            1,
            1,
            true,
            0,
        );
        assert!(
            cache
                .entries
                .iter()
                .all(|entry| entry.category != LogCategory::Progress),
            "进度日志保留关闭时日志条目不得包含进度行"
        );
        for state in [TaskState::Running, TaskState::Paused] {
            assert_eq!(
                latest_log_for(&summary_for(state), Some(&cache)),
                (Some(ISSUE_PROGRESS.to_owned()), false),
                "状态 {state:?} 底行应使用引擎独立记录的最近进度"
            );
        }
        // 后续普通输出（事件不带进度）不覆盖；事件带同一最近进度也不改变结果。
        apply_log_event(
            &mut cache,
            &[log_entry(2, "metadata : VideoHandler")],
            None,
            2,
            1,
            false,
            0,
        );
        assert_eq!(
            latest_log_for(&summary_for(TaskState::Running), Some(&cache)),
            (Some(ISSUE_PROGRESS.to_owned()), false),
            "后续 handler_name/metadata 输出不得覆盖底行进度"
        );
        apply_log_event(
            &mut cache,
            &[log_entry(3, HANDLER)],
            Some(&latest_progress(1, ISSUE_PROGRESS)),
            3,
            1,
            false,
            0,
        );
        assert_eq!(
            latest_log_for(&summary_for(TaskState::Running), Some(&cache)),
            (Some(ISSUE_PROGRESS.to_owned()), false)
        );
        // 新进度事件（entries 为空、版本不变）更新底行。
        apply_log_event(
            &mut cache,
            &[],
            Some(&latest_progress(2, NEXT_PROGRESS)),
            3,
            1,
            false,
            0,
        );
        for state in [TaskState::Running, TaskState::Paused] {
            assert_eq!(
                latest_log_for(&summary_for(state), Some(&cache)),
                (Some(NEXT_PROGRESS.to_owned()), false),
                "状态 {state:?} 底行应跟随最新进度"
            );
        }
        // 未处理/已完成/已停止不显示底行（即使最近进度仍在缓存中）。
        for state in [TaskState::Pending, TaskState::Completed, TaskState::Stopped] {
            assert_eq!(
                latest_log_for(&summary_for(state), Some(&cache)),
                (None, false),
                "状态 {state:?} 不显示底行日志"
            );
        }
    }

    /// 进度条目被日志上限裁掉、运行中把「进度日志保留」改为关闭（结构版本变化 + reset）
    /// 都不得清掉最近进度；事件携带的最近进度会恢复底行。
    #[test]
    fn bottom_log_keeps_engine_latest_progress_across_trim_and_setting_disable() {
        const PROGRESS: &str =
            "frame= 557 fps=542 q=97.0 size= 768KiB time=00:00:09.99 speed=9.72x";
        let mut cache = TaskLogCache::default();
        // 保留行数 1：进度条目被桥的 log_keep 上限裁掉，仅剩 handler_name。
        apply_log_event(
            &mut cache,
            &[
                progress_entry(1, PROGRESS),
                log_entry(2, "handler_name    :SoundHandler"),
            ],
            Some(&latest_progress(1, PROGRESS)),
            2,
            1,
            true,
            1,
        );
        assert_eq!(cache.entries.len(), 1);
        assert_eq!(
            latest_log_for(&summary_for(TaskState::Running), Some(&cache)),
            (Some(PROGRESS.to_owned()), false)
        );
        // 设置改为 progress_log_keep=0：引擎裁剪已有进度条目并发送 reset 全量重建，
        // 事件携带的最近进度让底行继续可用。
        apply_log_event(
            &mut cache,
            &[log_entry(2, "handler_name    :SoundHandler")],
            Some(&latest_progress(1, PROGRESS)),
            3,
            2,
            true,
            1,
        );
        assert_eq!(cache.entries.len(), 1);
        assert_eq!(cache.entries[0].category, LogCategory::Output);
        for state in [TaskState::Running, TaskState::Paused] {
            assert_eq!(
                latest_log_for(&summary_for(state), Some(&cache)),
                (Some(PROGRESS.to_owned()), false),
                "状态 {state:?} 关闭/裁剪进度日志后底行仍显示最近进度"
            );
        }
    }

    /// 重置/重跑：reset（含结构版本变化）且事件不带进度时清掉旧进度；新运行先回退到
    /// 最新系统日志，新进度到达后只显示新进度。
    #[test]
    fn bottom_log_resets_engine_latest_progress_on_reset_and_new_run() {
        const OLD_PROGRESS: &str =
            "frame= 557 fps=542 q=97.0 size= 768KiB time=00:00:09.99 speed=9.72x";
        const NEW_PROGRESS: &str = "frame= 5 fps=25 q=28.0 size= 10KiB time=00:00:00.20 speed=1.0x";
        let mut cache = TaskLogCache::default();
        apply_log_event(
            &mut cache,
            &[log_entry(1, "handler_name    :SoundHandler")],
            Some(&latest_progress(1, OLD_PROGRESS)),
            1,
            1,
            true,
            0,
        );
        assert_eq!(
            latest_log_for(&summary_for(TaskState::Running), Some(&cache)),
            (Some(OLD_PROGRESS.to_owned()), false)
        );
        // 重置/重跑清空：事件不带进度，旧进度不得沿用。
        apply_log_event(&mut cache, &[], None, 2, 2, true, 0);
        assert!(cache.last_progress.is_none(), "重置后不得沿用旧进度");
        assert_eq!(
            latest_log_for(&summary_for(TaskState::Running), Some(&cache)),
            (None, false)
        );
        // 新运行尚无进度：回退到最新系统日志。
        apply_log_event(
            &mut cache,
            &[entry_with_category(
                1,
                "[ffmpegfreeui-rs] 任务开始：重跑",
                LogCategory::System,
            )],
            None,
            3,
            2,
            false,
            0,
        );
        assert_eq!(
            latest_log_for(&summary_for(TaskState::Running), Some(&cache)),
            (Some("[ffmpegfreeui-rs] 任务开始：重跑".to_owned()), false),
            "新运行尚无进度时回退到最新日志"
        );
        // 新进度只显示新值，不混入旧进度。
        apply_log_event(
            &mut cache,
            &[],
            Some(&latest_progress(2, NEW_PROGRESS)),
            3,
            2,
            false,
            0,
        );
        assert_eq!(
            latest_log_for(&summary_for(TaskState::Running), Some(&cache)),
            (Some(NEW_PROGRESS.to_owned()), false)
        );
        // 结构版本变化（裁剪/重建）且事件不带进度同样清掉旧进度。
        apply_log_event(
            &mut cache,
            &[log_entry(2, "fresh output")],
            None,
            4,
            3,
            false,
            0,
        );
        assert!(cache.last_progress.is_none());
        assert_eq!(
            latest_log_for(&summary_for(TaskState::Paused), Some(&cache)),
            (Some("fresh output".to_owned()), false),
            "结构版本变化清空后不得沿用旧进度"
        );
    }

    /// 错误态仍优先错误日志：即使最近进度由引擎独立记录（不在日志条目中），
    /// 错误状态也不显示进度；运行/暂停仍显示进度。
    #[test]
    fn bottom_log_error_prioritizes_error_over_engine_latest_progress() {
        const PROGRESS: &str = "frame= 557 fps=542 q=97.0 time=00:00:09.99 speed=9.72x";
        const NEXT_PROGRESS: &str = "frame= 600 fps=600 q=97.0 time=00:00:10.00 speed=9.72x";
        const ERROR_TEXT: &str = "Conversion failed: Invalid argument";
        let mut cache = TaskLogCache::default();
        apply_log_event(
            &mut cache,
            &[
                progress_entry(1, PROGRESS),
                entry_with_category(2, ERROR_TEXT, LogCategory::Error),
                log_entry(3, "handler_name    :SoundHandler"),
            ],
            Some(&latest_progress(1, PROGRESS)),
            3,
            1,
            true,
            0,
        );
        let (latest, is_error) = latest_log_for(&summary_for(TaskState::Error), Some(&cache));
        assert_eq!(latest.as_deref(), Some(ERROR_TEXT));
        assert!(is_error, "错误日志应保持错误标记（底行红色）");
        assert_eq!(
            latest_log_for(&summary_for(TaskState::Running), Some(&cache)),
            (Some(PROGRESS.to_owned()), false),
            "运行中仍显示最近进度"
        );
        // 错误之后到达的新进度不覆盖错误态底行。
        apply_log_event(
            &mut cache,
            &[],
            Some(&latest_progress(2, NEXT_PROGRESS)),
            3,
            1,
            false,
            0,
        );
        let (latest, is_error) = latest_log_for(&summary_for(TaskState::Error), Some(&cache));
        assert_eq!(latest.as_deref(), Some(ERROR_TEXT));
        assert!(is_error);
    }

    /// 暂停冻结本地耗时（3FUI `任务耗时计时器` 暂停时 Stop）。
    #[test]
    fn elapsed_tracker_freezes_on_pause() {
        let mut tracker = ElapsedTracker::running(Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(30));
        let running = tracker.elapsed();
        assert!(running >= Duration::from_millis(5020));
        tracker.freeze();
        let paused = tracker.elapsed();
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(tracker.elapsed(), paused, "暂停后本地耗时不得继续增长");
    }

    /// Issue #10（默认设置完整链路，失败复现）：默认 `progress_log_keep=0` 时，真实 FFmpeg
    /// 进度行经 `LogBuffer` → 引擎 `TaskLog` → 事件转发线程 → `QueueService` 后必须成为
    /// 队列卡片底行；其后输出的 `handler_name` 普通日志不得覆盖它，且进度日志仍不进入日志窗口。
    #[test]
    #[cfg(unix)]
    fn default_settings_bottom_log_shows_raw_progress_not_handler_name() {
        use std::os::unix::fs::PermissionsExt;

        const ISSUE_PROGRESS: &str = "frame= 557 fps=542 q=97.0 size= 768KiB time=00:00:09.99 bitrate= 629.6kbits/s speed=9.72x elapsed=0:00:01.02";
        const HANDLER: &str = "handler_name    :SoundHandler";

        let root = temp_root("default-progress-bottom");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        // 假 ffmpeg：先输出真实 FFmpeg 进度行，再输出其后的 metadata 行（handler_name），
        // 然后保持运行以便在「运行中」状态检查卡片底行。
        let fake_dir = root.join("fake-bin");
        std::fs::create_dir_all(&fake_dir).expect("创建假 FFmpeg 目录");
        let fake_ffmpeg = fake_dir.join("ffmpeg");
        let fake_ffprobe = fake_dir.join("ffprobe");
        std::fs::write(
            &fake_ffmpeg,
            format!(
                "#!/bin/sh\nprintf '%s\\n' '{ISSUE_PROGRESS}' >&2\nsleep 0.15\nprintf '%s\\n' '{HANDLER}' >&2\nsleep 5\n"
            ),
        )
        .expect("写假 ffmpeg");
        std::fs::write(&fake_ffprobe, "#!/bin/sh\nexit 0\n").expect("写假 ffprobe");
        for exe in [&fake_ffmpeg, &fake_ffprobe] {
            let mut permissions = std::fs::metadata(exe).expect("读取假程序").permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(exe, permissions).expect("设置假程序可执行");
        }
        let mut settings = test_settings();
        assert_eq!(
            settings.queue.progress_log_keep, 0,
            "默认设置必须关闭进度日志保留（Issue #10 的失效条件）"
        );
        let fake_dir_text = fake_dir.to_string_lossy().into_owned();
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(fake_dir_text.as_str()));

        let harness = Harness::start("default-progress-bottom", settings);
        let queue = harness.queue.clone();
        let service = Arc::clone(&harness.service);
        queue.add_command_line_task("进度底行", Vec::new(), false);
        assert!(
            wait_until(|| queue.snapshot().len() == 1, Duration::from_secs(3)),
            "任务未出现在快照中"
        );
        let id = queue.snapshot()[0].id.as_str().to_owned();
        queue.start_tasks(std::slice::from_ref(&id));
        assert!(
            wait_until(
                || queue
                    .snapshot()
                    .first()
                    .is_some_and(|task| task.state == TaskState::Running),
                Duration::from_secs(5)
            ),
            "任务未进入运行状态"
        );
        // 等桥收到 handler_name（它在进度行之后输出），保证断言覆盖「后续普通日志不覆盖底行」。
        assert!(
            wait_until(
                || {
                    let state = service.lock_state();
                    state.logs.get(&id).is_some_and(|cache| {
                        cache
                            .entries
                            .iter()
                            .any(|entry| entry.text.contains("SoundHandler"))
                    })
                },
                Duration::from_secs(5)
            ),
            "桥未收到进度行之后的 handler_name 普通日志"
        );
        let snapshot = service.snapshot();
        let task = snapshot.tasks.first().expect("应有任务");
        assert_eq!(
            task.latest_log.as_deref(),
            Some(ISSUE_PROGRESS),
            "默认 progress_log_keep=0 时底行仍必须显示完整原始进度行，而不是 handler_name（实际：{:?}）",
            task.latest_log
        );

        // 进度日志保留行为不变：默认关闭时进度条目仍不得出现在日志窗口，普通输出正常保留。
        service.request_log(&id);
        assert!(
            wait_until(
                || service
                    .snapshot()
                    .log
                    .as_ref()
                    .is_some_and(|log| !log.entries.is_empty()),
                Duration::from_secs(3)
            ),
            "RequestLog 后应能取到任务日志"
        );
        let log = service.snapshot().log.expect("日志窗口数据");
        assert!(
            log.entries
                .iter()
                .all(|entry| entry.category != LogCategory::Progress),
            "progress_log_keep=0 时进度日志仍不得保留在日志窗口：{:?}",
            log.entries
        );
        assert!(
            log.entries
                .iter()
                .any(|entry| entry.text.contains("SoundHandler")),
            "普通输出应保留在日志窗口：{:?}",
            log.entries
        );

        let shutdown = harness.shutdown(true);
        assert!(!shutdown.timed_out, "引擎退出超时");
        std::fs::remove_dir_all(&root).ok();
    }

    /// 进度日志保留开启（`progress_log_keep > 0`，完整链路）：进度行仍进入日志窗口，
    /// 同时底行仍显示最近一条完整原始进度行（独立进度记录不改变原有保留行为）。
    #[test]
    #[cfg(unix)]
    fn progress_log_retention_enabled_keeps_progress_logs_and_bottom_line() {
        use std::os::unix::fs::PermissionsExt;

        const ISSUE_PROGRESS: &str = "frame= 557 fps=542 q=97.0 size= 768KiB time=00:00:09.99 bitrate= 629.6kbits/s speed=9.72x elapsed=0:00:01.02";
        const HANDLER: &str = "handler_name    :SoundHandler";

        let root = temp_root("progress-retention-enabled");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let fake_dir = root.join("fake-bin");
        std::fs::create_dir_all(&fake_dir).expect("创建假 FFmpeg 目录");
        let fake_ffmpeg = fake_dir.join("ffmpeg");
        let fake_ffprobe = fake_dir.join("ffprobe");
        std::fs::write(
            &fake_ffmpeg,
            format!(
                "#!/bin/sh\nprintf '%s\\n' '{ISSUE_PROGRESS}' >&2\nsleep 0.15\nprintf '%s\\n' '{HANDLER}' >&2\nsleep 5\n"
            ),
        )
        .expect("写假 ffmpeg");
        std::fs::write(&fake_ffprobe, "#!/bin/sh\nexit 0\n").expect("写假 ffprobe");
        for exe in [&fake_ffmpeg, &fake_ffprobe] {
            let mut permissions = std::fs::metadata(exe).expect("读取假程序").permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(exe, permissions).expect("设置假程序可执行");
        }
        let mut settings = test_settings();
        settings.queue.progress_log_keep = 100;
        let fake_dir_text = fake_dir.to_string_lossy().into_owned();
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(fake_dir_text.as_str()));

        let harness = Harness::start("progress-retention-enabled", settings);
        let queue = harness.queue.clone();
        let service = Arc::clone(&harness.service);
        queue.add_command_line_task("进度保留开启", Vec::new(), false);
        assert!(
            wait_until(|| queue.snapshot().len() == 1, Duration::from_secs(3)),
            "任务未出现在快照中"
        );
        let id = queue.snapshot()[0].id.as_str().to_owned();
        queue.start_tasks(std::slice::from_ref(&id));
        assert!(
            wait_until(
                || {
                    let state = service.lock_state();
                    state.logs.get(&id).is_some_and(|cache| {
                        cache
                            .entries
                            .iter()
                            .any(|entry| entry.text.contains("SoundHandler"))
                    })
                },
                Duration::from_secs(5)
            ),
            "桥未收到进度行之后的 handler_name 普通日志"
        );
        let snapshot = service.snapshot();
        let task = snapshot.tasks.first().expect("应有任务");
        assert_eq!(
            task.latest_log.as_deref(),
            Some(ISSUE_PROGRESS),
            "进度保留开启时底行仍显示完整原始进度行"
        );
        service.request_log(&id);
        assert!(
            wait_until(
                || service
                    .snapshot()
                    .log
                    .as_ref()
                    .is_some_and(|log| !log.entries.is_empty()),
                Duration::from_secs(3)
            ),
            "RequestLog 后应能取到任务日志"
        );
        let log = service.snapshot().log.expect("日志窗口数据");
        assert!(
            log.entries.iter().any(
                |entry| entry.category == LogCategory::Progress && entry.text == ISSUE_PROGRESS
            ),
            "进度保留开启时进度行应保留在日志窗口：{:?}",
            log.entries
        );
        assert!(
            log.entries
                .iter()
                .any(|entry| entry.text.contains("SoundHandler")),
            "普通输出应保留在日志窗口：{:?}",
            log.entries
        );

        let shutdown = harness.shutdown(true);
        assert!(!shutdown.timed_out, "引擎退出超时");
        std::fs::remove_dir_all(&root).ok();
    }

    /// 真实 FFmpeg（环境变量门控）：默认 `progress_log_keep=0` 下，真实 ffmpeg 的原始进度行
    /// 仍成为运行中队列卡片底行（Issue #10），完成后底行清空。
    #[test]
    #[ignore = "需要真实 ffmpeg：设置 FFMPEGFREEUI_RS_TEST_FFMPEG=1 后运行 --ignored"]
    #[cfg(unix)]
    fn real_ffmpeg_progress_bottom_line_with_default_settings() {
        if std::env::var("FFMPEGFREEUI_RS_TEST_FFMPEG").ok().as_deref() != Some("1") {
            eprintln!("跳过真实 ffmpeg 测试：设置 FFMPEGFREEUI_RS_TEST_FFMPEG=1 后运行 --ignored");
            return;
        }
        let settings = test_settings();
        assert_eq!(
            settings.queue.progress_log_keep, 0,
            "默认设置必须关闭进度日志保留"
        );
        let harness = Harness::start("real-ffmpeg-bottom", settings);
        let queue = harness.queue.clone();
        let service = Arc::clone(&harness.service);
        // 真实 ffmpeg：3 秒 testsrc 按原生帧率（-re）实时产出，输出到 null 封装器，
        // stderr 持续打印真实 FFmpeg 进度行（frame/fps/q/size/time/bitrate/speed/elapsed）。
        queue.add_command_line_task(
            "真实进度",
            vec![
                "-hide_banner".to_owned(),
                "-re".to_owned(),
                "-f".to_owned(),
                "lavfi".to_owned(),
                "-i".to_owned(),
                "testsrc=duration=3:size=160x120:rate=25".to_owned(),
                "-f".to_owned(),
                "null".to_owned(),
                "-".to_owned(),
            ],
            false,
        );
        assert!(
            wait_until(|| queue.snapshot().len() == 1, Duration::from_secs(3)),
            "任务未出现在快照中"
        );
        let id = queue.snapshot()[0].id.as_str().to_owned();
        queue.start_tasks(std::slice::from_ref(&id));
        // 运行中观察底行：必须出现真实 FFmpeg 原始进度行（完整字段）。
        let mut observed: Option<String> = None;
        assert!(
            wait_until(
                || {
                    let snapshot = service.snapshot();
                    let Some(task) = snapshot.tasks.first() else {
                        return false;
                    };
                    if task.state != TaskState::Running {
                        return false;
                    }
                    let Some(latest) = task.latest_log.as_deref() else {
                        return false;
                    };
                    if latest.starts_with("frame=")
                        && latest.contains("fps=")
                        && latest.contains("q=")
                        && latest.contains("time=")
                        && latest.contains("speed=")
                    {
                        observed = Some(latest.to_owned());
                        return true;
                    }
                    false
                },
                Duration::from_secs(10)
            ),
            "真实 ffmpeg 运行中未在底行观察到完整原始进度行（实际底行：{:?}）",
            service
                .snapshot()
                .tasks
                .first()
                .and_then(|task| task.latest_log.clone())
        );
        let observed = observed.expect("应观察到进度行");
        assert!(
            observed.starts_with("frame="),
            "底行应为 FFmpeg 原始进度行：{observed}"
        );
        // 完成后底行清空（既有语义：仅运行/暂停/错误显示底行）。
        assert!(
            wait_until(
                || queue
                    .snapshot()
                    .first()
                    .is_some_and(|task| task.state == TaskState::Completed),
                Duration::from_secs(15)
            ),
            "真实 ffmpeg 任务未完成"
        );
        let mut after: Option<Option<String>> = None;
        assert!(
            wait_until(
                || {
                    let snapshot = service.snapshot();
                    if let Some(task) = snapshot.tasks.first()
                        && task.state == TaskState::Completed
                    {
                        after = Some(task.latest_log.clone());
                        return true;
                    }
                    false
                },
                Duration::from_secs(3)
            ),
            "桥未同步到完成任务快照"
        );
        assert_eq!(after, Some(None), "完成后底行应清空");
        let shutdown = harness.shutdown(false);
        assert!(!shutdown.timed_out, "引擎退出超时");
    }

    /// 回归（用户反馈）：准备文件页「加入编码队列」经服务批量入口后，
    /// 引擎中必须真的出现任务。
    #[test]
    fn add_preset_files_creates_queue_tasks() {
        let (runtime, root, queue) = start_engine("add-preset", test_settings());
        let (service, _events) = standalone_service(&queue);
        let input = root.join("输入 片段.mp4");
        std::fs::write(&input, b"fake media").expect("写测试输入文件");
        let preset = mkv_preset();
        let preset_json = serde_json::to_string(&preset).expect("序列化预设");
        service.add_preset_files(vec![input.clone()], Some(preset_json));
        assert!(
            wait_until(|| !queue.snapshot().is_empty(), Duration::from_secs(3)),
            "AddPresetFiles 未在引擎中创建任务"
        );
        let summary = queue.snapshot()[0].clone();
        assert!(
            summary.name.contains("输入"),
            "任务名应来自文件名，实际：{}",
            summary.name
        );
        assert!(
            queue
                .command_line_text(summary.id.as_str())
                .is_some_and(|text| text.contains("输入 片段.mp4")),
            "命令行应包含输入文件"
        );
        drop(service);
        let shutdown = runtime.shutdown();
        assert!(!shutdown.timed_out, "引擎退出超时");
        std::fs::remove_dir_all(&root).ok();
    }

    /// 回归（用户反馈：编码任务实时信息一直为空/进度 0%）：`TaskProgress` 事件必须
    /// 合并进队列视图（引擎的共享快照只在结构变化时更新），并且百分比不能二次除以 100。
    #[test]
    fn task_progress_events_update_bridge_snapshot() {
        let (service, _events) = bare_service();
        let summary = summary_for(TaskState::Pending);
        let task_id = summary.id.clone();
        service.apply_event(&QueueEvent::Snapshot(vec![summary]));
        let progress = Progress {
            percent: 0.5,
            speed_text: "2.0x".to_owned(),
            size_text: "10 MB".to_owned(),
            estimate_text: "20 MB".to_owned(),
            quality: "28".to_owned(),
            bitrate_text: "1500 kbps".to_owned(),
            eta_text: "1m00s".to_owned(),
            ..Progress::default()
        };
        service.apply_event(&QueueEvent::TaskProgress {
            id: task_id,
            progress: Box::new(progress),
        });
        let snapshot = service.snapshot();
        let task = snapshot.tasks.first().expect("应有任务");
        assert!(
            (task.progress - 0.5).abs() < 0.001,
            "进度应直接使用引擎百分比（0..1），实际：{}",
            task.progress
        );
        assert_eq!(task.speed_text, "2.0x");
        assert_eq!(task.output_size_text, "10 MB");
        assert_eq!(task.estimate_size_text, "20 MB");
        assert_eq!(task.quality_text, "28");
        assert_eq!(task.bitrate_text, "1500 kbps");
        // 3FUI `默认时间文本`：未处理任务不显示剩余/已用（进度事件本身仍被合并）。
        assert!(task.remaining_text.is_empty());
        assert!(task.elapsed_text.is_empty());
        service.shutdown_workers();
    }

    /// 回归（用户反馈：任务失败后没有日志可查）：失败任务的 ffmpeg 错误输出必须能
    /// 通过 `request_log` 从服务取到（UI 修复行选中后即可打开日志窗口）。
    #[test]
    fn failed_task_logs_are_available_through_bridge() {
        let mut settings = test_settings();
        settings.queue.auto_start = true;
        let harness = Harness::start("failed-log", settings);
        let queue = harness.queue.clone();
        let service = Arc::clone(&harness.service);
        // 用命令行任务制造真实失败（非法参数 → ffmpeg exit != 0）。
        queue.add_command_line_task(
            "失败任务",
            vec!["-hide_banner".to_owned(), "-bad_option".to_owned()],
            true,
        );
        assert!(
            wait_until(
                || {
                    queue
                        .snapshot()
                        .iter()
                        .any(|task| matches!(task.state, TaskState::Error | TaskState::Completed))
                },
                Duration::from_secs(5)
            ),
            "失败任务未进入终态"
        );
        let summary = queue
            .snapshot()
            .into_iter()
            .find(|task| task.name == "失败任务")
            .expect("失败任务应存在");
        service.request_log(summary.id.as_str());
        assert!(
            wait_until(
                || service
                    .snapshot()
                    .log
                    .as_ref()
                    .is_some_and(|log| !log.entries.is_empty()),
                Duration::from_secs(3)
            ),
            "RequestLog 后应能取到任务日志"
        );
        let log = service.snapshot().log.expect("日志窗口数据");
        assert!(
            log.entries.iter().any(|entry| entry.is_error),
            "失败任务日志应包含错误行：{:?}",
            log.entries
        );
        let shutdown = harness.shutdown(false);
        assert!(!shutdown.timed_out, "引擎退出超时");
    }

    /// 无效预设 JSON / 不存在文件：不建任务、不 panic（错误通过 Batch 事件回 UI）。
    #[test]
    fn add_preset_files_rejects_invalid_input() {
        let (runtime, root, queue) = start_engine("add-preset-invalid", test_settings());
        let (service, bus) = standalone_service(&queue);
        let events = bus.subscribe();
        let request_id = service.add_preset_files(
            vec![PathBuf::from("/不存在/的文件.mp4")],
            Some("{不是合法预设".to_owned()),
        );
        let batch = wait_batch(&events, request_id, Duration::from_secs(3))
            .expect("无效预设应发布 Batch 结果");
        assert!(
            matches!(batch.kind, BatchOutcomeKind::Failed { .. }),
            "无效预设应报告 Failed：{:?}",
            batch.kind
        );
        assert_eq!(batch.added, 0);
        std::thread::sleep(Duration::from_millis(150));
        assert!(queue.snapshot().is_empty(), "无效输入不应创建任务");
        drop(service);
        let shutdown = runtime.shutdown();
        assert!(!shutdown.timed_out, "引擎退出超时");
        std::fs::remove_dir_all(&root).ok();
    }

    /// 旧 `QueuePendingTasks_v6.json` 不再加载/迁移/启动时删除；只有成功恢复 v3 快照
    /// （或关闭自恢复开关）才删除两处历史位置；恢复保持静默。
    #[test]
    fn startup_ignores_legacy_pending_cache_and_v3_restore_deletes_it_silently() {
        use ffmpegfreeui_rs_core::queue::cache;

        let root = temp_root("legacy-pending-v3");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let legacy_bytes = r#"{"version":1,"saved_at_secs":0,"tasks":[{"name":"旧缓存任务","input":"/videos/in.mp4","output":"","output_auto_named":false,"preset":null,"command_line":["-version"],"allow_auto_start":true}]}"#;
        let pending_paths = cache::legacy_pending_cache_paths(&paths);
        for pending_path in &pending_paths {
            std::fs::create_dir_all(pending_path.parent().expect("父目录"))
                .expect("创建旧缓存目录");
            std::fs::write(pending_path, legacy_bytes).expect("写旧 pending");
        }

        // 第一次启动：无 v3 文件 → 旧 pending 不加载、不删除、不提示。
        let harness = Harness::start_at(root.clone(), test_settings());
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            harness.queue.snapshot().is_empty(),
            "旧 pending 不得被迁移入队"
        );
        assert!(
            !harness.since(0).iter().any(|event| matches!(
                event,
                ServiceEvent::Notice { text, .. } if text.contains("已恢复")
            )),
            "启动不得提示恢复：{:?}",
            harness.since(0)
        );
        for pending_path in &pending_paths {
            assert_eq!(
                std::fs::read(pending_path).expect("读取旧 pending"),
                legacy_bytes.as_bytes(),
                "无 v3 快照时不得删除/改写旧 pending"
            );
        }
        // 第一次保存 v3 后旧 pending 仍保留（只有成功恢复 v3 或关闭开关才删除）。
        harness
            .queue
            .add_command_line_task("v3任务", vec!["-version".to_owned()], false);
        assert!(
            wait_until(
                || harness.queue.snapshot().len() == 1,
                Duration::from_secs(3)
            ),
            "任务未出现"
        );
        harness.queue.save_now().expect("保存 v3 队列");
        let summary = harness.shutdown_keep_root(false);
        assert!(!summary.timed_out);
        for pending_path in &pending_paths {
            assert_eq!(
                std::fs::read(pending_path).expect("读取旧 pending"),
                legacy_bytes.as_bytes(),
                "首次 v3 保存不得删除旧 pending"
            );
        }

        // 第二次启动：成功恢复 v3 → 静默恢复并删除两处旧 pending。
        let harness = Harness::start_at(root.clone(), test_settings());
        assert!(
            wait_until(
                || harness.queue.snapshot().len() == 1,
                Duration::from_secs(3)
            ),
            "v3 任务未恢复"
        );
        let mut summary = harness.queue.snapshot();
        let restored = summary.remove(0);
        assert_eq!(restored.name, "v3任务");
        assert_eq!(restored.state, TaskState::Pending);
        std::thread::sleep(Duration::from_millis(300));
        assert!(
            !harness.since(0).iter().any(|event| matches!(
                event,
                ServiceEvent::Notice { text, .. } if text.contains("已恢复")
            )),
            "v3 恢复必须静默：{:?}",
            harness.since(0)
        );
        for pending_path in &pending_paths {
            assert!(
                !pending_path.exists(),
                "成功恢复 v3 后必须删除旧 pending：{}",
                pending_path.display()
            );
        }
        let summary = harness.shutdown(false);
        assert!(!summary.timed_out);
        std::fs::remove_dir_all(&root).ok();
    }

    // ---------------- 批量 worker / 结果事件 ----------------

    /// `batch_result_event_once`：一次批量请求只产生一条 `ServiceEvent::Batch`，
    /// 结果携带请求编号/来源/数量，并真的把任务发布到引擎。
    #[test]
    fn batch_result_event_once() {
        let (runtime, root, queue) = start_engine("batch-result-once", test_settings());
        let (service, bus) = standalone_service(&queue);
        let events = bus.subscribe();
        let input = root.join("批量输入.mp4");
        std::fs::write(&input, b"fake media").expect("写输入");
        let preset_json = serde_json::to_string(&mkv_preset()).expect("序列化预设");
        let request_id = service.submit_batch(BatchRequest {
            paths: vec![input],
            preset_json: Some(preset_json),
            preset: None,
            origin: BatchOrigin::Queue,
            check_missing: false,
            allow_auto_start: true,
            request_id: 42,
        });
        assert_eq!(request_id, 42, "显式 request_id 必须原样保留");
        assert!(
            wait_until(|| queue.snapshot().len() == 1, Duration::from_secs(3)),
            "批量请求未在引擎中创建任务"
        );
        let outcome = wait_batch(&events, 42, Duration::from_secs(3))
            .expect("成功后应产生一次 Batch 结果事件");
        assert_eq!(outcome.added, 1);
        assert_eq!(outcome.origin, BatchOrigin::Queue);
        assert_eq!(outcome.kind, BatchOutcomeKind::Added { count: 1 });
        assert!(outcome.failures.is_empty());
        std::thread::sleep(Duration::from_millis(120));
        let duplicates: Vec<_> = drain_bus(&events)
            .into_iter()
            .filter(
                |event| matches!(event, ServiceEvent::Batch(outcome) if outcome.request_id == 42),
            )
            .collect();
        assert!(
            duplicates.is_empty(),
            "同一请求不得重复报告结果：{duplicates:?}"
        );
        drop(service);
        let shutdown = runtime.shutdown();
        assert!(!shutdown.timed_out, "引擎退出超时");
        std::fs::remove_dir_all(&root).ok();
    }

    /// 空路径批次：报告 `Added(0)`，不创建任务、不发布批量命令。
    #[test]
    fn batch_add_empty_paths_reports_added_zero() {
        let (runtime, root, queue) = start_engine("batch-empty", test_settings());
        let (service, bus) = standalone_service(&queue);
        let events = bus.subscribe();
        let preset_json = serde_json::to_string(&mkv_preset()).expect("序列化预设");
        service.submit_batch(BatchRequest {
            paths: Vec::new(),
            preset_json: Some(preset_json),
            preset: None,
            origin: BatchOrigin::Queue,
            check_missing: false,
            allow_auto_start: true,
            request_id: 51,
        });
        let outcome =
            wait_batch(&events, 51, Duration::from_secs(3)).expect("空批应发布 Batch 结果");
        assert_eq!(outcome.added, 0);
        assert_eq!(outcome.kind, BatchOutcomeKind::Added { count: 0 });
        assert!(outcome.failures.is_empty());
        std::thread::sleep(Duration::from_millis(80));
        assert!(queue.snapshot().is_empty(), "空批不得创建任务");
        drop(service);
        let shutdown = runtime.shutdown();
        assert!(!shutdown.timed_out);
        std::fs::remove_dir_all(&root).ok();
    }

    /// 缺失检查（准备来源按输入顺序找第一个非文件）、目录递归、批次 FIFO 与停止后不再入队。
    #[test]
    fn batch_worker_missing_dir_order_stop() {
        let (runtime, root, queue) = start_engine("batch-worker", test_settings());
        let (service, bus) = standalone_service(&queue);
        let events = bus.subscribe();
        let preset_json = serde_json::to_string(&mkv_preset()).expect("序列化预设");

        // 1) 准备来源：按输入顺序找到第一个缺失路径即返回 MissingFile，不展开、不入队。
        let existing = root.join("准备存在.mp4");
        let missing = root.join("准备缺失.mp4");
        std::fs::write(&existing, b"x").expect("写存在文件");
        let dir = root.join("准备目录");
        std::fs::create_dir_all(dir.join("sub")).expect("创建目录");
        std::fs::write(dir.join("d1.mp4"), b"d1").expect("写目录文件");
        std::fs::write(dir.join("sub").join("d2.mkv"), b"d2").expect("写嵌套文件");
        service.submit_batch(BatchRequest {
            paths: vec![existing.clone(), missing.clone(), dir.clone()],
            preset_json: Some(preset_json.clone()),
            preset: None,
            origin: BatchOrigin::Prepare,
            check_missing: true,
            allow_auto_start: true,
            request_id: 61,
        });
        let outcome =
            wait_batch(&events, 61, Duration::from_secs(3)).expect("缺失检查应发布 Batch 结果");
        assert_eq!(
            outcome.kind,
            BatchOutcomeKind::MissingFile {
                path: missing.to_string_lossy().into_owned()
            },
            "缺失检查应命中第一个缺失文件（目录也算缺失）"
        );
        assert_eq!(outcome.origin, BatchOrigin::Prepare);
        assert_eq!(outcome.added, 0);
        assert_eq!(
            outcome.failures,
            vec![BatchFailure {
                input: missing.to_string_lossy().into_owned(),
                message: "找不到文件".to_owned(),
            }]
        );
        std::thread::sleep(Duration::from_millis(80));
        assert!(queue.snapshot().is_empty(), "缺失时不得展开/入队");

        // 2) 目录递归 + 批次 FIFO：批次 62（目录 + 直接文件）先于批次 63。
        let direct = root.join("直接文件.mp4");
        std::fs::write(&direct, b"direct").expect("写直接文件");
        let tail = root.join("尾部文件.mp4");
        std::fs::write(&tail, b"tail").expect("写尾部文件");
        service.submit_batch(BatchRequest {
            paths: vec![dir.clone(), direct.clone()],
            preset_json: Some(preset_json.clone()),
            preset: None,
            origin: BatchOrigin::Queue,
            check_missing: false,
            allow_auto_start: true,
            request_id: 62,
        });
        service.submit_batch(BatchRequest {
            paths: vec![tail.clone()],
            preset_json: Some(preset_json.clone()),
            preset: None,
            origin: BatchOrigin::Queue,
            check_missing: false,
            allow_auto_start: true,
            request_id: 63,
        });
        assert!(
            wait_until(|| queue.snapshot().len() == 4, Duration::from_secs(3)),
            "目录内 2 文件 + 直接文件 + 尾部文件应共 4 个任务，实际：{:?}",
            queue
                .snapshot()
                .iter()
                .map(|task| task.name.clone())
                .collect::<Vec<_>>()
        );
        let names: Vec<String> = queue.snapshot().into_iter().map(|task| task.name).collect();
        assert!(
            names.contains(&"d1.mp4".to_owned()) && names.contains(&"d2.mkv".to_owned()),
            "目录应递归展开全部普通文件：{names:?}"
        );
        assert!(
            names.contains(&"直接文件.mp4".to_owned()),
            "直接文件原样加入：{names:?}"
        );
        assert_eq!(
            names.last().map(String::as_str),
            Some("尾部文件.mp4"),
            "批次按 FIFO 顺序发布：{names:?}"
        );
        let outcome_62 =
            wait_batch(&events, 62, Duration::from_secs(3)).expect("批次 62 应发布 Batch 结果");
        assert_eq!(outcome_62.kind, BatchOutcomeKind::Added { count: 3 });
        assert_eq!(outcome_62.added, 3);
        let outcome_63 =
            wait_batch(&events, 63, Duration::from_secs(3)).expect("批次 63 应发布 Batch 结果");
        assert_eq!(outcome_63.kind, BatchOutcomeKind::Added { count: 1 });
        assert_eq!(outcome_63.added, 1);

        // 3) 停止后方 worker 不再向引擎发布命令（通道关闭/停止标志）。
        service.shutdown_workers();
        let after_stop = root.join("停止后.mp4");
        std::fs::write(&after_stop, b"stop").expect("写停止后文件");
        service.submit_batch(BatchRequest {
            paths: vec![after_stop],
            preset_json: Some(preset_json),
            preset: None,
            origin: BatchOrigin::Queue,
            check_missing: false,
            allow_auto_start: true,
            request_id: 64,
        });
        let stopped =
            wait_batch(&events, 64, Duration::from_secs(3)).expect("停止后请求应报告 Batch 结果");
        assert!(
            matches!(stopped.kind, BatchOutcomeKind::Failed { .. }),
            "worker 停止后请求应报告失败而不是静默入队：{:?}",
            stopped.kind
        );
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(queue.snapshot().len(), 4, "worker 停止后不得再发布批量任务");
        drop(service);
        let shutdown = runtime.shutdown();
        assert!(!shutdown.timed_out);
        std::fs::remove_dir_all(&root).ok();
    }

    // ---------------- 桥接分段校验与共享预设 ----------------

    /// 有效分段预设（无冲突；libx264/正常输出/分段 1 分钟）。
    fn segment_bridge_preset() -> PresetV6 {
        let mut preset = PresetV6::default();
        preset.video_encoder_type = VideoEncoderType::Video;
        preset.video_encoder_codec = "libx264".to_owned();
        preset.video_segment_minutes = 1;
        preset.output_container = "mkv".to_owned();
        preset
    }

    /// 分段冲突必须先于输出后缀校验：同时缺后缀 + 冲突时提示「无法分段编码」，
    /// 零任务、零目录枚举、不通知成功；无冲突预设仍执行输出后缀检查。
    #[test]
    fn bridge_rejects_segment_conflict_before_suffix_check_with_zero_tasks() {
        let (runtime, root, queue) = start_engine("segment-conflict-bridge", test_settings());
        let (service, bus) = standalone_service(&queue);
        let events = bus.subscribe();
        // 目录里有文件：若错误地先展开目录，就会产生任务。
        let input_dir = root.join("输入目录");
        std::fs::create_dir_all(&input_dir).expect("创建输入目录");
        std::fs::write(input_dir.join("会展开的输入.mp4"), b"media").expect("写输入");

        // 同时满足「剪辑区间冲突」与「常规输出模式缺后缀」：必须先报分段冲突。
        let mut conflict_preset = segment_bridge_preset();
        conflict_preset.clip_method = EditMethod::Rough;
        conflict_preset.output_container.clear();
        let conflict_json = serde_json::to_string(&conflict_preset).expect("序列化预设");
        service.submit_batch(BatchRequest {
            paths: vec![input_dir.clone()],
            preset_json: Some(conflict_json),
            preset: None,
            origin: BatchOrigin::Queue,
            check_missing: false,
            allow_auto_start: true,
            request_id: 81,
        });
        // 分段冲突只能产生一条 Batch 事件（不另推通知/错误模态）。
        let captured = collect_bus_until(
            &events,
            Duration::from_secs(3),
            |event| matches!(event, ServiceEvent::Batch(outcome) if outcome.request_id == 81),
        );
        let expected = ffmpegfreeui_rs_core::segment::SegmentConflict::ClipRange.message();
        assert_eq!(captured.len(), 1, "冲突只能产生一条事件：{captured:?}");
        let outcome = match &captured[0] {
            ServiceEvent::Batch(outcome) => outcome.clone(),
            other => panic!("应为 Batch 事件：{other:?}"),
        };
        assert_eq!(
            outcome.kind,
            BatchOutcomeKind::Rejected {
                title: "无法分段编码".to_owned(),
                message: expected.clone(),
            },
            "批量结果必须携带模态标题/正文的拒绝语义（不通知成功）"
        );
        assert_eq!(outcome.added, 0);
        assert_eq!(
            outcome.failures,
            vec![BatchFailure {
                input: String::new(),
                message: format!("无法分段编码：{expected}"),
            }]
        );
        assert!(
            queue.snapshot().is_empty(),
            "冲突时零任务加入（不得先展开目录/建任务）"
        );
        assert_eq!(
            service.segment_conflict_checks.load(Ordering::Relaxed),
            1,
            "分段冲突校验应执行一次"
        );
        assert_eq!(
            service
                .batch_worker
                .expanded_batches
                .load(Ordering::Acquire),
            0,
            "冲突失败必须零目录枚举（不得提交给批量 worker）"
        );

        // 输出后缀检查仍在（且不因分段冲突改变呈现）：分段关闭 + 缺后缀 → 既有提示。
        let suffix_json = serde_json::to_string(&PresetV6::default()).expect("序列化预设");
        service.submit_batch(BatchRequest {
            paths: vec![input_dir.clone()],
            preset_json: Some(suffix_json),
            preset: None,
            origin: BatchOrigin::Queue,
            check_missing: false,
            allow_auto_start: true,
            request_id: 82,
        });
        let captured = collect_bus_until(
            &events,
            Duration::from_secs(3),
            |event| matches!(event, ServiceEvent::Batch(outcome) if outcome.request_id == 82),
        );
        assert_eq!(
            captured.len(),
            1,
            "缺后缀只产生一条 Batch 事件：{captured:?}"
        );
        let outcome = match &captured[0] {
            ServiceEvent::Batch(outcome) => outcome.clone(),
            other => panic!("应为 Batch 事件：{other:?}"),
        };
        assert_eq!(outcome.added, 0);
        match outcome.kind {
            BatchOutcomeKind::Failed { message } => assert!(
                message.contains("常规输出模式需要填写输出后缀"),
                "输出后缀检查必须仍生效：{message}"
            ),
            other => panic!("缺后缀应报告 Failed：{other:?}"),
        }
        assert_eq!(queue.snapshot().len(), 0, "缺后缀检查失败仍应零任务");
        assert_eq!(
            service
                .batch_worker
                .expanded_batches
                .load(Ordering::Acquire),
            0,
            "缺后缀失败同样不展开目录"
        );
        drop(service);
        let shutdown = runtime.shutdown();
        assert!(!shutdown.timed_out);
        std::fs::remove_dir_all(&root).ok();
    }

    /// 批量共享预设：一次校验（不按文件重复校验）、不深拷贝（同批任务共享同一 Arc）、
    /// 不与冲突检查互相修改（共享只读快照保持原值）。
    #[test]
    fn batch_shared_preset_not_revalidated_or_deep_copied() {
        let (runtime, root, queue) = start_engine("segment-batch-shared", test_settings());
        let (service, bus) = standalone_service(&queue);
        let events = bus.subscribe();
        let input_dir = root.join("批量分段输入");
        std::fs::create_dir_all(&input_dir).expect("创建输入目录");
        std::fs::write(input_dir.join("一.mp4"), b"one").expect("写输入一");
        std::fs::write(input_dir.join("二.mkv"), b"two").expect("写输入二");
        let preset = segment_bridge_preset();
        let original = preset.clone();
        let request_id = service.submit_preset_batch(vec![input_dir], Arc::new(preset), true, 71);
        assert_eq!(request_id, 71);
        let outcome =
            wait_batch(&events, 71, Duration::from_secs(3)).expect("两个输入应一次批量加入");
        assert_eq!(
            outcome.kind,
            BatchOutcomeKind::Added { count: 2 },
            "两个输入应一次批量加入"
        );
        assert!(
            wait_until(|| queue.snapshot().len() == 2, Duration::from_secs(3)),
            "两个任务应出现在快照中"
        );
        assert_eq!(
            service.segment_conflict_checks.load(Ordering::Relaxed),
            1,
            "同一批次只做一次分段冲突校验（不得按文件重复校验）"
        );
        assert_eq!(
            service
                .batch_worker
                .expanded_batches
                .load(Ordering::Acquire),
            1,
            "目录只展开一次"
        );
        let summaries = queue.snapshot();
        let first = summaries[0].preset.as_ref().expect("任务一应有预设");
        let second = summaries[1].preset.as_ref().expect("任务二应有预设");
        assert!(
            Arc::ptr_eq(first, second),
            "同批任务必须共享同一只读预设快照（不深拷贝）"
        );
        assert_eq!(
            first.as_ref(),
            &original,
            "冲突校验/批量加入不得修改共享预设快照"
        );
        assert_eq!(first.video_segment_minutes, 1);
        assert_eq!(first.output_container, "mkv");
        drop(service);
        let shutdown = runtime.shutdown();
        assert!(!shutdown.timed_out);
        std::fs::remove_dir_all(&root).ok();
    }

    // ---------------- 预构建 Arc 快照 / 缓存 / 事件批处理 ----------------

    fn no_io_summary(root: &Path) -> TaskSummary {
        let input = root.join("输入.mp4");
        std::fs::write(&input, vec![0u8; 4096]).expect("写输入");
        let mut summary = summary_for_id("task-no-io", TaskState::Pending);
        summary.input = input;
        // 输入大小故意为 0：旧同步路径（task_ui 输入大小兜底）会读 metadata；新快照不得读盘。
        summary.input_size = 0;
        summary.revision = 1;
        summary
    }

    /// 快照热路径：不调用 `serde_json::to_string(preset)`、不调用 `fs::metadata`，
    /// 无变化（无新事件/大小结果）时直接复用发布的 `Arc`。
    #[test]
    fn snapshot_shared_no_serde_or_metadata() {
        let root = temp_root("snapshot-no-io");
        let (service, _events) = bare_service();
        let mut summary = no_io_summary(&root);
        let mut preset = PresetV6::default();
        preset.output_container = "mp4".to_owned();
        summary.preset = Some(Arc::new(preset));
        counters::reset();
        service.apply_snapshot_shared(Arc::from(vec![summary]));
        // 首次构建（允许首次对共享预设序列化一次），但绝不能同步读文件元数据。
        let first = service.snapshot_shared();
        assert_eq!(
            counters::metadata_reads(),
            0,
            "快照构建不得同步调用 fs::metadata"
        );
        let task = first.tasks.first().expect("应有任务");
        assert!(task.output_size_text.is_empty(), "未处理任务不显示完成大小");
        assert!(!task.size_over_input);
        // 无新事件/大小结果：再次调用直接复用已发布 Arc，不重新序列化/读盘。
        counters::reset();
        let second = service.snapshot_shared();
        assert!(
            Arc::ptr_eq(&first, &second),
            "未变化时应直接复用发布的 Arc 快照"
        );
        assert_eq!(
            counters::preset_serializations(),
            0,
            "缓存命中时不得重复 serde_json::to_string(preset)"
        );
        assert_eq!(counters::metadata_reads(), 0);
        // 计数器本身有效：元数据入口调用会被记录（供 27C 大小 worker 使用）。
        assert_eq!(
            read_file_len_for_size(&root.join("输入.mp4")),
            Some(4096),
            "元数据入口可读取文件大小"
        );
        assert_eq!(counters::metadata_reads(), 1);
        service.shutdown_workers();
        std::fs::remove_dir_all(&root).ok();
    }

    /// 一次事件批处理只在批末 publish 一次；批内最新进度体现在快照中。
    #[test]
    fn event_batch_publishes_once() {
        let (service, _events) = bare_service();
        let mut summary = summary_for(TaskState::Pending);
        summary.id = TaskId::from_string("batch-event-task");
        let id = summary.id.clone();
        service.apply_snapshot_shared(Arc::from(vec![summary]));
        let _base = service.snapshot_shared();
        let before = service.publish_count.load(Ordering::Acquire);
        let events: Vec<QueueEvent> = (1..=9)
            .map(|step| QueueEvent::TaskProgress {
                id: id.clone(),
                progress: Box::new(Progress {
                    percent: step as f64 / 10.0,
                    ..Progress::default()
                }),
            })
            .collect();
        let snapshot = service.apply_events_and_publish(&events);
        assert_eq!(
            service.publish_count.load(Ordering::Acquire) - before,
            1,
            "9 条事件批处理只 publish 一次"
        );
        assert!(
            (snapshot.tasks[0].progress - 0.9).abs() < 0.001,
            "批内最后一条进度应体现在发布快照中"
        );
        // 无新事件：snapshot_shared 不再 publish，复用同一 Arc。
        let before = service.publish_count.load(Ordering::Acquire);
        let again = service.snapshot_shared();
        assert_eq!(service.publish_count.load(Ordering::Acquire), before);
        assert!(Arc::ptr_eq(&snapshot, &again));
        service.shutdown_workers();
    }

    /// N=1000 个共享同一预设 Arc 的任务：同一 Arc 只序列化预设 JSON 一次；
    /// 缓存命中后的 snapshot_shared 不再重复序列化。
    #[test]
    fn n1000_no_repeated_preset_serialization() {
        let (service, _events) = bare_service();
        let preset = Arc::new(PresetV6 {
            output_container: "mkv".to_owned(),
            ..PresetV6::default()
        });
        let mut summaries = Vec::with_capacity(1000);
        for index in 0..1000 {
            let mut summary = summary_for_id(&format!("n1000-{index}"), TaskState::Pending);
            summary.preset = Some(Arc::clone(&preset));
            summary.revision = 1;
            summary.input = PathBuf::from(format!("/videos/n1000-{index}.mp4"));
            summaries.push(summary);
        }
        counters::reset();
        service.apply_snapshot_shared(Arc::from(summaries));
        let snapshot = service.snapshot_shared();
        assert_eq!(snapshot.tasks.len(), 1000);
        assert_eq!(
            counters::preset_serializations(),
            1,
            "1000 个任务共享同一预设 Arc 时只应序列化一次"
        );
        assert_eq!(
            snapshot
                .presets
                .values()
                .filter(|json| !json.is_empty())
                .count(),
            1000,
            "每个任务都应拿到缓存中的预设 JSON"
        );
        counters::reset();
        let again = service.snapshot_shared();
        assert_eq!(
            counters::preset_serializations(),
            0,
            "缓存命中时 snapshot_shared 不得再序列化预设"
        );
        assert!(Arc::ptr_eq(&snapshot, &again));
        assert_eq!(counters::metadata_reads(), 0);
        service.shutdown_workers();
    }

    /// `TaskUiCache`：revision/名称/预设 Arc 变化才重建；同一 revision 命中缓存，
    /// 共享预设 JSON 只从缓存克隆。
    #[test]
    fn task_ui_cache_revision_invalidation() {
        let (service, _events) = bare_service();
        let preset_a = Arc::new(PresetV6 {
            output_container: "mkv".to_owned(),
            custom_full_command: "-c copy".to_owned(),
            ..PresetV6::default()
        });
        let mut summary = summary_for_id("cache-task", TaskState::Pending);
        summary.preset = Some(Arc::clone(&preset_a));
        summary.revision = 1;
        summary.name = "缓存任务A".to_owned();
        counters::reset();
        service.apply_snapshot_shared(Arc::from(vec![summary.clone()]));
        let first = service.snapshot_shared();
        assert_eq!(counters::preset_serializations(), 1);
        assert!(first.tasks[0].command_line.contains("-c copy"));
        // 同一 revision/名称/预设 Arc：命中缓存，不重复序列化。
        counters::reset();
        service.apply_snapshot_shared(Arc::from(vec![summary.clone()]));
        let cached = service.snapshot_shared();
        assert_eq!(
            counters::preset_serializations(),
            0,
            "同 revision 应命中缓存"
        );
        assert_eq!(cached.tasks[0].command_line, first.tasks[0].command_line);
        // revision 变化 + 新预设：重建该任务缓存（预设 JSON 重新序列化一次）。
        let mut changed = summary.clone();
        changed.revision = 2;
        changed.name = "缓存任务B".to_owned();
        changed.preset = Some(Arc::new(PresetV6 {
            output_container: "mkv".to_owned(),
            custom_full_command: "-c:v libx264".to_owned(),
            ..PresetV6::default()
        }));
        counters::reset();
        service.apply_snapshot_shared(Arc::from(vec![changed.clone()]));
        let second = service.snapshot_shared();
        assert_eq!(
            counters::preset_serializations(),
            1,
            "revision 变化后必须重建预设 JSON"
        );
        assert!(second.tasks[0].command_line.contains("libx264"));
        assert!(!second.tasks[0].command_line.contains("-c copy"));
        // 同 revision 但预设 Arc 指针变化：也必须失效（整体替换快照语义）。
        let mut ptr_changed = changed;
        ptr_changed.preset = Some(Arc::new(PresetV6 {
            output_container: "mkv".to_owned(),
            custom_full_command: "-c:a aac".to_owned(),
            ..PresetV6::default()
        }));
        counters::reset();
        service.apply_snapshot_shared(Arc::from(vec![ptr_changed]));
        let third = service.snapshot_shared();
        assert_eq!(counters::preset_serializations(), 1);
        assert!(third.tasks[0].command_line.contains("aac"));
        service.shutdown_workers();
    }

    // ---------------- 已完成文件大小 worker / 生命周期 ----------------

    fn size_key(id: &str, revision: u64, input: &Path, output: &Path) -> SizeKey {
        SizeKey {
            task_id: id.to_owned(),
            revision,
            input: input.to_path_buf(),
            output: output.to_path_buf(),
        }
    }

    type BatchGateState = Arc<(Mutex<bool>, std::sync::Condvar)>;
    type BatchGateWait = Arc<dyn Fn() + Send + Sync>;

    fn batch_gate() -> (BatchGateState, BatchGateWait) {
        let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let gate_worker = Arc::clone(&gate);
        let wait = Arc::new(move || {
            let (lock, condvar) = &*gate_worker;
            let mut released = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            while !*released {
                released = condvar
                    .wait(released)
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
            }
        });
        (gate, wait)
    }

    fn release_gate(gate: &(Mutex<bool>, std::sync::Condvar)) {
        let (lock, condvar) = gate;
        *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = true;
        condvar.notify_all();
    }

    /// 大小 worker 批处理：首批 32、其后每批 256；批内逐项读取并写入缓存。
    #[test]
    fn size_worker_batches_32_256() {
        use crossbeam_channel::unbounded;

        // 1) 批收集纯逻辑：32 → 256 → 余数。
        let (tx, rx) = unbounded();
        for index in 0..300 {
            tx.send(SizeWorkerMessage::Query(size_key(
                &format!("k{index}"),
                1,
                Path::new("/in"),
                Path::new("/out"),
            )))
            .expect("发送查询");
        }
        let first = match rx.recv().expect("首项") {
            SizeWorkerMessage::Query(key) => key,
            SizeWorkerMessage::Stop => panic!("意外 Stop"),
        };
        let (batch_one, stop) = collect_size_batch(&rx, first, SIZE_BATCH_FIRST);
        assert!(!stop);
        assert_eq!(batch_one.len(), 32, "首批 32 个");
        let second = match rx.recv().expect("第二项") {
            SizeWorkerMessage::Query(key) => key,
            SizeWorkerMessage::Stop => panic!("意外 Stop"),
        };
        let (batch_two, _) = collect_size_batch(&rx, second, SIZE_BATCH_NEXT);
        assert_eq!(batch_two.len(), 256, "后续每批 256 个");
        let third = match rx.recv().expect("第三项") {
            SizeWorkerMessage::Query(key) => key,
            SizeWorkerMessage::Stop => panic!("意外 Stop"),
        };
        let (batch_three, _) = collect_size_batch(&rx, third, SIZE_BATCH_NEXT);
        assert_eq!(batch_three.len(), 12, "最后余数 12 个");
        assert!(rx.try_recv().is_err(), "队列应已取空");

        // 2) worker 端到端（启动闸门保证 300 个请求先入队，批次边界确定）。
        let (gate, wait) = batch_gate();
        let batches = Arc::new(Mutex::new(Vec::<usize>::new()));
        let reads = Arc::new(AtomicUsize::new(0));
        let reader = {
            let reads = Arc::clone(&reads);
            Arc::new(move |path: &Path| {
                reads.fetch_add(1, Ordering::Relaxed);
                if path.ends_with("out.bin") {
                    Some(100u64)
                } else {
                    Some(40u64)
                }
            }) as Arc<dyn Fn(&Path) -> Option<u64> + Send + Sync>
        };
        let on_batch = {
            let batches = Arc::clone(&batches);
            Arc::new(move |size: usize| {
                batches
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(size);
            }) as Arc<dyn Fn(usize) + Send + Sync>
        };
        let worker = SizeWorker::spawn_with(reader, Some(on_batch), Some(wait));
        for index in 0..300 {
            worker.request_key(size_key(
                &format!("k{index}"),
                1,
                Path::new("/in/in.bin"),
                Path::new("/in/out.bin"),
            ));
        }
        assert_eq!(reads.load(Ordering::Relaxed), 0, "闸门释放前不得读盘");
        release_gate(&gate);
        assert!(
            wait_until(
                || batches
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .len()
                    == 3,
                Duration::from_secs(3)
            ),
            "应完成 3 个批次"
        );
        assert_eq!(
            *batches
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            vec![32, 256, 12],
            "批次大小必须为首批 32、后续 256、最后余数"
        );
        assert!(
            wait_until(
                || reads.load(Ordering::Relaxed) == 600,
                Duration::from_secs(3)
            ),
            "每个键读输出 + 输入各一次（300×2）：实际 {}",
            reads.load(Ordering::Relaxed)
        );
        assert_eq!(
            worker.cached_value(&size_key(
                "k0",
                1,
                Path::new("/in/in.bin"),
                Path::new("/in/out.bin")
            )),
            Some(SizeValue {
                output: Some(100),
                input: 40
            })
        );
        assert!(worker.stop(), "空闲 worker 应能正常 join 退出");
    }

    /// revision/输出变化后旧大小结果失效：新键重新查询，显示不回退为旧结果。
    #[test]
    fn size_key_invalidation_reset_rerun() {
        let root = temp_root("size-invalidation");
        let (service, _events) = bare_service();
        let input = root.join("in.mp4");
        let output_one = root.join("out1.mp4");
        let output_two = root.join("out2.mp4");
        std::fs::write(&input, vec![0u8; 4096]).expect("写输入");
        std::fs::write(&output_one, vec![0u8; 2048]).expect("写输出1");
        std::fs::write(&output_two, vec![0u8; 3072]).expect("写输出2");

        let mut summary = summary_for_id("size-task", TaskState::Completed);
        summary.input = input.clone();
        summary.output = output_one.clone();
        summary.input_size = 4096;
        summary.progress.size_kb = 1;
        summary.revision = 1;
        service.apply_snapshot_shared(Arc::from(vec![summary.clone()]));
        assert!(
            wait_until(
                || service
                    .snapshot_shared()
                    .tasks
                    .first()
                    .is_some_and(|task| task.output_size_text == "2 KB (50%)"),
                Duration::from_secs(3)
            ),
            "完成大小应由后台 worker 回填为 2 KB (50%)"
        );
        let key_one = size_key("size-task", 1, &input, &output_one);
        assert_eq!(
            service.size_worker.cached_value(&key_one),
            Some(SizeValue {
                output: Some(2048),
                input: 4096
            }),
            "worker 应缓存输出与输入大小"
        );

        // 重置/重跑后 revision 变化、输出变化：旧键失效，重新查询新键。
        let key_two = size_key("size-task", 2, &input, &output_two);
        assert_ne!(key_one, key_two, "revision/输出变化必须产生不同的 SizeKey");
        let mut changed = summary;
        changed.revision = 2;
        changed.output = output_two;
        changed.progress.size_kb = 1;
        service.apply_snapshot_shared(Arc::from(vec![changed]));
        assert!(
            wait_until(
                || service
                    .snapshot_shared()
                    .tasks
                    .first()
                    .is_some_and(|task| task.output_size_text == "3 KB (75%)"),
                Duration::from_secs(3)
            ),
            "新 revision 应回填新输出大小 3 KB (75%)，而不是旧结果"
        );
        let task = service
            .snapshot_shared()
            .tasks
            .first()
            .cloned()
            .expect("任务");
        assert_eq!(task.output_size_text, "3 KB (75%)");
        assert!(!task.size_over_input);
        assert!(
            service.size_worker.cached_value(&key_one).is_none(),
            "旧 revision 键应在构建时被清理"
        );
        assert_eq!(
            service.size_worker.cached_value(&key_two),
            Some(SizeValue {
                output: Some(3072),
                input: 4096
            })
        );
        service.shutdown_workers();
        std::fs::remove_dir_all(&root).ok();
    }

    /// 输出文件缺失：worker 缓存 `output=None, input=0`；显示回退进度大小（无百分比），
    /// 超输入按回退 KB 值判定。
    #[test]
    fn size_worker_output_missing_fallback() {
        let root = temp_root("size-missing-output");
        let (service, _events) = bare_service();
        let input = root.join("in.mp4");
        let missing_output = root.join("missing.mp4");
        std::fs::write(&input, vec![0u8; 2048]).expect("写输入");
        let mut summary = summary_for_id("missing-size-task", TaskState::Completed);
        summary.input = input.clone();
        summary.output = missing_output.clone();
        summary.input_size = 2048;
        summary.progress.size_kb = 3;
        summary.revision = 1;
        service.apply_snapshot_shared(Arc::from(vec![summary.clone()]));
        // 首次构建会为 Completed 任务提交后台大小查询。
        let _initial = service.snapshot_shared();
        let key = size_key("missing-size-task", 1, &input, &missing_output);
        assert!(
            wait_until(
                || service.size_worker.cached_value(&key).is_some(),
                Duration::from_secs(3)
            ),
            "worker 应记录缺失输出结果"
        );
        assert_eq!(
            service.size_worker.cached_value(&key),
            Some(SizeValue {
                output: None,
                input: 0
            }),
            "输出不存在时不读输入，结果为 None/0"
        );
        let task = service
            .snapshot_shared()
            .tasks
            .first()
            .cloned()
            .expect("任务");
        assert_eq!(
            task.output_size_text, "3 KB",
            "输出缺失回退进度大小且不带百分比"
        );
        assert!(task.size_over_input, "回退 KB 值 3KB > 输入 2KB 应标红判定");
        assert_eq!(
            completed_size_text(&summary, Some(SizeValue::default()), 2048).0,
            "3 KB"
        );
        service.shutdown_workers();
        std::fs::remove_dir_all(&root).ok();
    }

    /// 元数据错误被吞掉（按 None/0 处理、不 panic）；停止后不再读取/回填。
    #[test]
    fn size_worker_error_swallowed_and_stop() {
        let worker = SizeWorker::spawn();
        let key = size_key(
            "error-task",
            1,
            Path::new("/不存在/输入.mp4"),
            Path::new("/不存在/输出.mp4"),
        );
        worker.request_key(key.clone());
        assert!(
            wait_until(
                || worker.cached_value(&key).is_some(),
                Duration::from_secs(3)
            ),
            "错误路径也应产出缓存条目（错误吞掉）"
        );
        assert_eq!(
            worker.cached_value(&key),
            Some(SizeValue {
                output: None,
                input: 0
            })
        );
        // 目录/非法路径：metadata 成功但不是普通文件 → None。
        let dir_key = size_key("dir-task", 1, Path::new("/"), Path::new("/"));
        worker.request_key(dir_key.clone());
        assert!(
            wait_until(
                || worker.cached_value(&dir_key).is_some(),
                Duration::from_secs(3)
            ),
            "非普通文件输出也应产出 None"
        );
        assert_eq!(
            worker.cached_value(&dir_key),
            Some(SizeValue {
                output: None,
                input: 0
            })
        );
        assert!(worker.stop(), "worker 应停止并回收线程");
        // 停止后提交的查询不得再处理/回填。
        let stopped_key = size_key(
            "after-stop",
            1,
            Path::new("/不存在/停止输入.mp4"),
            Path::new("/不存在/停止输出.mp4"),
        );
        worker.request_key(stopped_key.clone());
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(worker.cached_value(&stopped_key), None);
    }

    /// 退出时批量/大小 worker 线程都必须被停止并真正退出（无孤儿线程）。
    #[test]
    fn worker_shutdown_no_orphan() {
        let (service, _events) = bare_service();
        assert!(
            !service.batch_worker.finished.load(Ordering::Acquire),
            "批量 worker 应在运行"
        );
        assert!(
            !service.size_worker.finished.load(Ordering::Acquire),
            "大小 worker 应在运行"
        );
        service.shutdown_workers();
        assert!(
            wait_until(
                || service.batch_worker.finished.load(Ordering::Acquire),
                Duration::from_secs(2)
            ),
            "批量 worker 线程必须退出"
        );
        assert!(
            wait_until(
                || service.size_worker.finished.load(Ordering::Acquire),
                Duration::from_secs(2)
            ),
            "大小 worker 线程必须退出"
        );
        assert!(service.batch_worker.stop.load(Ordering::Acquire));
        assert!(service.size_worker.stop.load(Ordering::Acquire));
        // 幂等：重复 shutdown_workers 不 panic。
        service.shutdown_workers();
    }

    // ---------------- 新增：日志 seq / 请求缓存 / 事件总线 / DTO 映射 ----------------

    /// 日志条目按会话内单调 `seq` 分配；`after_seq` 只返回更新的条目；
    /// 结构变化重置后 seq 继续递增不回退；`next_seq` 为下一条待分配序号。
    #[test]
    fn log_entries_assign_monotonic_seq_and_after_seq_filters() {
        let (service, bus) = bare_service();
        let summary = summary_for_id("task-log-seq", TaskState::Running);
        let task_id = summary.id.clone();
        service.apply_event(&QueueEvent::Snapshot(vec![summary.clone()]));
        service.apply_event(&QueueEvent::TaskLog {
            id: task_id.clone(),
            entries: vec![log_entry(1, "a"), log_entry(2, "b")],
            version: 1,
            structure_version: 1,
            reset: false,
            latest_progress: None,
        });
        service.apply_event(&QueueEvent::TaskLog {
            id: task_id.clone(),
            entries: vec![log_entry(3, "c")],
            version: 2,
            structure_version: 1,
            reset: false,
            latest_progress: None,
        });

        let (all, next_seq) = service
            .log_snapshot("task-log-seq", None)
            .expect("任务存在应有日志快照");
        assert_eq!(
            all.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            vec![1, 2, 3],
            "日志条目必须按到达顺序获得会话内单调 seq"
        );
        assert_eq!(
            all.iter()
                .map(|entry| entry.text.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b", "c"]
        );
        assert_eq!(next_seq, 4, "next_seq 为下一条日志待分配序号");

        let (after_one, next_seq) = service
            .log_snapshot("task-log-seq", Some(1))
            .expect("任务存在");
        assert_eq!(
            after_one.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            vec![2, 3],
            "after_seq=1 只返回 seq > 1 的条目"
        );
        assert_eq!(next_seq, 4);

        let (after_latest, next_seq) = service
            .log_snapshot("task-log-seq", Some(3))
            .expect("任务存在");
        assert!(after_latest.is_empty(), "after_seq=3 无更新条目");
        assert_eq!(next_seq, 4, "after_seq 大于最新时 next_seq 仍为当前值");

        // 结构变化（reset）后缓存清空重建，但 seq 保持单调不回退。
        service.apply_event(&QueueEvent::TaskLog {
            id: task_id.clone(),
            entries: vec![log_entry(4, "d")],
            version: 3,
            structure_version: 2,
            reset: true,
            latest_progress: None,
        });
        let (rebuilt, next_seq) = service
            .log_snapshot("task-log-seq", None)
            .expect("任务存在");
        assert_eq!(rebuilt.len(), 1);
        assert_eq!(rebuilt[0].seq, 4, "重置后 seq 必须继续递增");
        assert_eq!(rebuilt[0].text, "d");
        assert_eq!(next_seq, 5);
        let (after_old, _) = service
            .log_snapshot("task-log-seq", Some(3))
            .expect("任务存在");
        assert_eq!(after_old.len(), 1, "重置后的新条目应满足 after_seq=3");
        assert!(service.log_snapshot("missing-task", None).is_none());

        // 派生事件中的 TaskLog 条目同样携带 seq/next_seq/reset：
        // 首事件（缓存结构版本 0→1）与 reset 事件为全量重建，中间事件为增量。
        let derived: Vec<ServiceEvent> = bus.subscribe().try_iter().collect();
        let log_events: Vec<(Vec<u64>, u64, bool)> = derived
            .into_iter()
            .filter_map(|event| match event {
                ServiceEvent::TaskLog {
                    entries,
                    next_seq,
                    reset,
                    ..
                } => Some((
                    entries.iter().map(|entry| entry.seq).collect(),
                    next_seq,
                    reset,
                )),
                _ => None,
            })
            .collect();
        assert_eq!(
            log_events,
            vec![
                (vec![1, 2], 3, true),
                (vec![3], 4, false),
                (vec![4], 5, true),
            ],
            "ServiceEvent::TaskLog 必须携带新增条目的 seq、next_seq 与 reset"
        );
        service.shutdown_workers();
    }

    /// `TaskLog` 的 reset/超限裁剪与后续增量语义（供日志窗口消费）：
    /// - reset/结构版本变化 → `reset=true`，`entries` 为按 `log_keep` 裁剪后的全量替换内容；
    /// - 增量 → `reset=false`，`entries` 为本次追加且保留的条目（超限时发送前裁剪）；
    /// - `after_seq` 过滤与后续增量在 reset 后仍保持单调、不重复、不超上限。
    #[test]
    fn log_reset_event_marks_reset_trims_to_log_keep_and_keeps_after_seq_semantics() {
        let mut settings = Settings::default();
        settings.queue.log_keep = 3;
        let (service, bus) = bare_service_with_settings(settings);
        let events = bus.subscribe();
        let summary = summary_for_id("task-log-cap", TaskState::Running);
        let task_id = summary.id.clone();
        service.apply_service_event(&ServiceEvent::Queue(QueueEvent::Snapshot(vec![summary])));
        // 丢弃 Snapshot 派生的 TaskUpdated，便于按事件顺序断言 TaskLog。
        let _ = collect_bus_until(&events, Duration::from_millis(80), |_| false);

        // 首事件（缓存结构版本 0→1，缓存为空）：按全量重建标记 reset=true，a,b → seq 1,2。
        service.apply_event(&QueueEvent::TaskLog {
            id: task_id.clone(),
            entries: vec![log_entry(1, "a"), log_entry(2, "b")],
            version: 1,
            structure_version: 1,
            reset: false,
            latest_progress: None,
        });
        let (entries, next_seq, reset) =
            wait_task_log_event(&events, Duration::from_secs(1)).expect("首条 TaskLog 事件");
        assert!(reset, "缓存为空 + 结构版本变化应按全量重建标记 reset");
        assert_eq!(
            entries.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            vec![1, 2]
        );
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.text.as_str())
                .collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        assert_eq!(next_seq, 3);

        // 增量 c（结构版本不变）：reset=false、seq 3；缓存达到上限 3。
        service.apply_event(&QueueEvent::TaskLog {
            id: task_id.clone(),
            entries: vec![log_entry(3, "c")],
            version: 2,
            structure_version: 1,
            reset: false,
            latest_progress: None,
        });
        let (entries, next_seq, reset) =
            wait_task_log_event(&events, Duration::from_secs(1)).expect("增量 TaskLog 事件");
        assert!(!reset, "结构版本不变的增量必须 reset=false");
        assert_eq!(
            entries.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            vec![3]
        );
        assert_eq!(next_seq, 4);

        // reset=true 全量 5 条（> log_keep=3）：发送前裁到最后 3 条，seq 4,5,6，reset=true。
        let full: Vec<LogEntry> = ["r1", "r2", "r3", "r4", "r5"]
            .iter()
            .enumerate()
            .map(|(index, text)| log_entry(index as u64 + 1, text))
            .collect();
        service.apply_event(&QueueEvent::TaskLog {
            id: task_id.clone(),
            entries: full,
            version: 3,
            structure_version: 2,
            reset: true,
            latest_progress: None,
        });
        let (entries, next_seq, reset) =
            wait_task_log_event(&events, Duration::from_secs(1)).expect("reset TaskLog 事件");
        assert!(reset, "reset=true 必须标记 reset 供消费方替换缓存");
        assert_eq!(
            entries.len(),
            3,
            "TaskLog 事件必须在发送前应用 log_keep 裁剪（不超上限）"
        );
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.text.as_str())
                .collect::<Vec<_>>(),
            vec!["r3", "r4", "r5"]
        );
        assert_eq!(
            entries.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            vec![4, 5, 6]
        );
        assert_eq!(next_seq, 7);
        assert!(entries.len() <= 3, "事件负载不得超过 log_keep");

        let (all, all_next) = service
            .log_snapshot("task-log-cap", None)
            .expect("任务存在");
        assert_eq!(all.len(), 3, "缓存视图同样受 log_keep 限制");
        assert_eq!(all, entries, "log_snapshot 与 reset 事件负载一致");
        assert_eq!(all_next, 7);
        let (after_old, after_old_next) = service
            .log_snapshot("task-log-cap", Some(3))
            .expect("任务存在");
        assert_eq!(
            after_old, entries,
            "reset 后 after_seq=旧游标 3 返回重建的全量新条目（seq 均 > 3）"
        );
        assert_eq!(after_old_next, 7);
        let (after_reset, _) = service
            .log_snapshot("task-log-cap", Some(6))
            .expect("任务存在");
        assert!(after_reset.is_empty(), "after_seq=最新 seq 时无条目");

        // 后续增量 d：reset=false、seq 7；缓存裁掉旧条目后为 r4,r5,d（seq 5,6,7）。
        service.apply_event(&QueueEvent::TaskLog {
            id: task_id.clone(),
            entries: vec![log_entry(4, "d")],
            version: 4,
            structure_version: 2,
            reset: false,
            latest_progress: None,
        });
        let (entries, next_seq, reset) =
            wait_task_log_event(&events, Duration::from_secs(1)).expect("后续增量 TaskLog 事件");
        assert!(!reset, "reset 后的正常追加必须 reset=false");
        assert_eq!(
            entries.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            vec![7]
        );
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.text.as_str())
                .collect::<Vec<_>>(),
            vec!["d"]
        );
        assert_eq!(next_seq, 8);
        let (after_prev, _) = service
            .log_snapshot("task-log-cap", Some(6))
            .expect("任务存在");
        assert_eq!(
            after_prev, entries,
            "后续增量按 after_seq=6 精确返回新条目（不重复旧条目）"
        );
        let (all, _) = service
            .log_snapshot("task-log-cap", None)
            .expect("任务存在");
        assert_eq!(
            all.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            vec![5, 6, 7],
            "缓存按上限裁剪旧条目"
        );

        // 超限的增量事件（4 条 > cap 3）：发送前裁到最后 3 条（seq 8,9,10），不超上限。
        let incoming: Vec<LogEntry> = ["e1", "e2", "e3", "e4"]
            .iter()
            .enumerate()
            .map(|(index, text)| log_entry(index as u64 + 1, text))
            .collect();
        service.apply_event(&QueueEvent::TaskLog {
            id: task_id.clone(),
            entries: incoming,
            version: 5,
            structure_version: 2,
            reset: false,
            latest_progress: None,
        });
        let (entries, next_seq, reset) =
            wait_task_log_event(&events, Duration::from_secs(1)).expect("超限增量 TaskLog 事件");
        assert!(!reset);
        assert_eq!(entries.len(), 3, "增量事件也必须在发送前应用 log_keep 裁剪");
        assert_eq!(
            entries
                .iter()
                .map(|entry| entry.text.as_str())
                .collect::<Vec<_>>(),
            vec!["e2", "e3", "e4"]
        );
        assert_eq!(
            entries.iter().map(|entry| entry.seq).collect::<Vec<_>>(),
            vec![8, 9, 10]
        );
        assert_eq!(next_seq, 11);

        // 结构版本变化但引擎未带 reset 标记：等价地按 reset=true 发布全量替换。
        service.apply_event(&QueueEvent::TaskLog {
            id: task_id.clone(),
            entries: vec![log_entry(1, "z")],
            version: 6,
            structure_version: 3,
            reset: false,
            latest_progress: None,
        });
        let (entries, next_seq, reset) = wait_task_log_event(&events, Duration::from_secs(1))
            .expect("结构版本变化 TaskLog 事件");
        assert!(reset, "结构版本变化（缓存重建）必须标记 reset");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].text, "z");
        assert_eq!(entries[0].seq, 11);
        assert_eq!(next_seq, 12);
        let (all, _) = service
            .log_snapshot("task-log-cap", None)
            .expect("任务存在");
        assert_eq!(
            all.iter()
                .map(|entry| entry.text.as_str())
                .collect::<Vec<_>>(),
            vec!["z"]
        );
        service.shutdown_workers();
    }

    /// `TaskProgress` 派生事件的状态/已用时间取当前共享快照（而非滞后的摘要缓存）；
    /// 共享快照缺失（合成事件）时回退已应用摘要缓存。
    #[test]
    fn task_progress_event_uses_current_shared_snapshot_state_and_elapsed() {
        let (service, bus) = bare_service();
        let events = bus.subscribe();
        let task_id = TaskId::from_string("task-progress-current");
        let pending = summary_for_id(task_id.as_str(), TaskState::Pending);
        service.apply_event(&QueueEvent::Snapshot(vec![pending]));
        let _ = collect_bus_until(&events, Duration::from_millis(80), |_| false);

        // 模拟运行时事件泵：共享快照已用最新 Snapshot 更新为 Running/已用 6500ms，
        // 而本服务的摘要缓存仍是旧 Pending（进度事件先于同批 Snapshot 被应用）。
        let mut running = summary_for_id(task_id.as_str(), TaskState::Running);
        running.elapsed = Duration::from_millis(6500);
        *service
            .queue
            .snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::from(vec![running]);

        service.apply_event(&QueueEvent::TaskProgress {
            id: task_id.clone(),
            progress: Box::new(Progress {
                percent: 0.6,
                speed_text: "2.0x".to_owned(),
                ..Progress::default()
            }),
        });
        let view = collect_bus_until(&events, Duration::from_secs(1), |event| {
            matches!(event, ServiceEvent::TaskProgress(_))
        })
        .into_iter()
        .find_map(|event| match event {
            ServiceEvent::TaskProgress(view) => Some(view),
            _ => None,
        })
        .expect("应发布 TaskProgress");
        assert_eq!(view.task_id, task_id.as_str());
        assert_eq!(
            view.state,
            TaskState::Running,
            "进度事件状态必须取当前共享快照（不是滞后摘要缓存）"
        );
        assert_eq!(view.elapsed_ms, 6500, "已用时间必须取当前共享快照");
        assert_eq!(view.progress.percent, 0.6);

        // 共享快照缺失时回退已应用的摘要缓存（合成事件测试路径）。
        *service
            .queue
            .snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::from(Vec::new());
        let mut paused = summary_for_id(task_id.as_str(), TaskState::Paused);
        paused.elapsed = Duration::from_millis(3000);
        service.apply_event(&QueueEvent::Snapshot(vec![paused]));
        service.apply_event(&QueueEvent::TaskProgress {
            id: task_id,
            progress: Box::new(Progress {
                percent: 0.6,
                ..Progress::default()
            }),
        });
        let view = collect_bus_until(&events, Duration::from_secs(1), |event| {
            matches!(event, ServiceEvent::TaskProgress(_))
        })
        .into_iter()
        .find_map(|event| match event {
            ServiceEvent::TaskProgress(view) => Some(view),
            _ => None,
        })
        .expect("应发布 TaskProgress");
        assert_eq!(
            view.state,
            TaskState::Paused,
            "共享快照缺失时回退已应用摘要"
        );
        assert_eq!(view.elapsed_ms, 3000);
        service.shutdown_workers();
    }

    /// `request_log` 幂等；`close_log_task` 移除请求缓存（请求集合/性能缓存/视图日志），
    /// 日志条目缓存保留供 `log_snapshot` 重同步（保持旧桥语义）。
    #[test]
    fn request_log_is_idempotent_and_close_removes_cache() {
        let (service, _events) = bare_service();
        let summary = summary_for_id("task-log-req", TaskState::Running);
        service.apply_event(&QueueEvent::Snapshot(vec![summary]));
        service.request_log("task-log-req");
        service.request_log("task-log-req");
        {
            let state = service.lock_state();
            assert_eq!(
                state.requested_logs.iter().cloned().collect::<Vec<_>>(),
                vec!["task-log-req".to_owned()],
                "重复请求幂等（集合不重复）"
            );
        }
        let view = service.snapshot();
        assert!(view.logs.contains_key("task-log-req"));
        let _ = view.log.expect("兼容单日志字段");
        // 请求后缓存已有日志条目；关闭只移除请求缓存，不删条目（供 after_seq 重同步）。
        service.apply_event(&QueueEvent::TaskLog {
            id: TaskId::from_string("task-log-req"),
            entries: vec![log_entry(1, "保留条目")],
            version: 1,
            structure_version: 1,
            reset: false,
            latest_progress: None,
        });
        service.close_log_task("task-log-req");
        let view = service.snapshot();
        assert!(
            !view.logs.contains_key("task-log-req"),
            "关闭后不再把该任务日志放入视图缓存"
        );
        assert!(view.log.is_none());
        {
            let state = service.lock_state();
            assert!(state.requested_logs.is_empty(), "请求集合已移除");
            assert!(
                !state.last_performance.contains_key("task-log-req"),
                "性能缓存已移除"
            );
        }
        let (entries, next_seq) = service
            .log_snapshot("task-log-req", None)
            .expect("日志条目缓存保留供重同步");
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].text, "保留条目");
        assert_eq!(next_seq, 2);
        // 关闭全部：逐项清空请求集合与性能缓存。
        service.request_log("task-log-req");
        service.request_log("task-other");
        service.close_logs();
        let state = service.lock_state();
        assert!(state.requested_logs.is_empty());
        assert!(state.last_performance.is_empty());
        service.shutdown_workers();
    }

    /// 共享事件总线向全部订阅者（app 适配线程 + Web hub）交付同一事件。
    #[test]
    fn service_event_bus_delivers_to_multiple_subscribers() {
        let (service, bus) = bare_service();
        let first = bus.subscribe();
        let second = bus.subscribe();
        assert_eq!(bus.subscriber_count(), 2);

        service.notice(NoticeLevel::Warning, "多订阅者通知");
        for receiver in [&first, &second] {
            match receiver.recv_timeout(Duration::from_secs(1)) {
                Ok(ServiceEvent::Notice {
                    level: NoticeLevel::Warning,
                    text,
                    key: None,
                }) => assert_eq!(text, "多订阅者通知"),
                other => panic!("两个订阅者都应收到通知：{other:?}"),
            }
        }

        // 批量结果同样送给全部订阅者（无效预设 → Batch Failed）。
        let request_id = service.add_preset_files(Vec::new(), None);
        for receiver in [&first, &second] {
            match receiver.recv_timeout(Duration::from_secs(1)) {
                Ok(ServiceEvent::Batch(outcome)) => {
                    assert_eq!(outcome.request_id, request_id);
                    assert!(matches!(outcome.kind, BatchOutcomeKind::Failed { .. }));
                }
                other => panic!("两个订阅者都应收到 Batch：{other:?}"),
            }
        }
        service.shutdown_workers();
    }

    /// `apply_service_event` 只消费 `ServiceEvent::Queue`（供 app 适配线程/Web 事件泵共用），
    /// 派生事件返回 `false` 且不改变队列视图。
    #[test]
    fn apply_service_event_consumes_only_queue_events() {
        let (service, _bus) = bare_service();
        assert!(
            !service.apply_service_event(&ServiceEvent::Notice {
                level: NoticeLevel::Info,
                text: "派生通知".to_owned(),
                key: None,
            }),
            "非队列事件不进入视图缓存"
        );
        assert!(
            service.apply_service_event(&ServiceEvent::Queue(QueueEvent::Snapshot(vec![
                summary_for_id("task-svc", TaskState::Pending)
            ])))
        );
        assert!(
            service
                .snapshot()
                .tasks
                .iter()
                .any(|task| task.id == "task-svc"),
            "Queue(Snapshot) 应更新队列视图"
        );
        assert!(service.apply_service_event(&ServiceEvent::Queue(QueueEvent::QueueChanged)));
        service.shutdown_workers();
    }

    /// 队列服务派生事件契约：Snapshot 变化 → `TaskUpdated`（含 TaskDto）；进度事件 →
    /// `TaskProgress`；新失败 → `TaskFailed`（DTO 含退出码/关键日志/建议，同一失败不重复）；
    /// 通知 → `Notice`。
    #[test]
    fn queue_service_publishes_task_updated_progress_failed_and_notice_events() {
        let (service, bus) = bare_service();
        let events = bus.subscribe();

        let running = summary_for_id("task-events", TaskState::Running);
        service.apply_event(&QueueEvent::Snapshot(vec![running]));
        let updated = collect_bus_until(
            &events,
            Duration::from_secs(1),
            |event| matches!(event, ServiceEvent::TaskUpdated(view) if view.id == "task-events"),
        )
        .into_iter()
        .find_map(|event| match event {
            ServiceEvent::TaskUpdated(view) => Some(view),
            _ => None,
        })
        .expect("Snapshot 变化任务应发布 TaskUpdated");
        assert_eq!(updated.id, "task-events");
        assert_eq!(updated.state, TaskState::Running);
        assert_eq!(updated.dto.id, "task-events");
        assert_eq!(updated.dto.state, "running");

        let progress = Progress {
            percent: 0.25,
            speed_text: "1.5x".to_owned(),
            ..Progress::default()
        };
        service.apply_event(&QueueEvent::TaskProgress {
            id: TaskId::from_string("task-events"),
            progress: Box::new(progress.clone()),
        });
        let progress_event = collect_bus_until(&events, Duration::from_secs(1), |event| {
            matches!(event, ServiceEvent::TaskProgress(_))
        })
        .into_iter()
        .find_map(|event| match event {
            ServiceEvent::TaskProgress(view) => Some(view),
            _ => None,
        })
        .expect("TaskProgress 事件应发布派生 TaskProgress");
        assert_eq!(progress_event.task_id, "task-events");
        assert_eq!(progress_event.state, TaskState::Running);
        assert_eq!(progress_event.progress, progress);
        assert_eq!(progress_event.elapsed_ms, 0);

        let mut failed = summary_for_id("task-failed", TaskState::Error);
        failed.failure = Some(TaskFailureSummary::StageExit {
            exit_code: Some(1),
            advice: "检查编码参数".to_owned(),
            key_log: Some("Error while decoding".to_owned()),
            stage_display: "编码".to_owned(),
            is_probe: false,
        });
        service.apply_event(&QueueEvent::Snapshot(vec![failed.clone()]));
        let batch = collect_bus_until(&events, Duration::from_secs(1), |event| {
            matches!(event, ServiceEvent::TaskFailed(_))
        });
        let mut saw_updated = false;
        let mut failure_dto = None;
        for event in batch {
            match event {
                ServiceEvent::TaskUpdated(view) => {
                    assert_eq!(view.id, "task-failed");
                    assert_eq!(view.state, TaskState::Error);
                    saw_updated = true;
                }
                ServiceEvent::TaskFailed(dto) => failure_dto = Some(dto),
                _ => {}
            }
        }
        assert!(saw_updated, "失败任务也应先发布 TaskUpdated");
        let dto = failure_dto.expect("Error + failure 应发布 TaskFailed");
        assert_eq!(dto.id, "task-failed");
        assert_eq!(dto.title, "编码失败（退出码 1）");
        assert_eq!(dto.exit_code, Some(1));
        assert_eq!(dto.key_log.as_deref(), Some("Error while decoding"));
        assert_eq!(dto.suggestions, vec!["检查编码参数".to_owned()]);
        assert_eq!(dto.suppress_key, None);

        // 同一失败不重复发布（快照未变化时无 TaskUpdated/TaskFailed）。
        service.apply_event(&QueueEvent::Snapshot(vec![failed]));
        let repeated = collect_bus_until(&events, Duration::from_millis(120), |_| false);
        assert!(
            repeated.is_empty(),
            "同一快照/同一失败不得重复发布派生事件：{repeated:?}"
        );

        service.notice(NoticeLevel::Info, "派生通知");
        let notice = collect_bus_until(&events, Duration::from_secs(1), |event| {
            matches!(event, ServiceEvent::Notice { .. })
        })
        .into_iter()
        .find_map(|event| match event {
            ServiceEvent::Notice { level, text, key } => Some((level, text, key)),
            _ => None,
        })
        .expect("notice 应发布 Notice");
        assert_eq!(notice, (NoticeLevel::Info, "派生通知".to_owned(), None));
        service.shutdown_workers();
    }

    /// 运行视图的 `TaskView.dto`/任务详情 DTO 必须取实时 progress 与计时器 elapsed；
    /// 引擎摘要里旧的 `summary.progress`/`summary.elapsed` 不得泄漏进 Web DTO。
    #[test]
    fn task_view_dto_uses_live_progress_and_elapsed() {
        let (service, _events) = bare_service();
        let mut summary = summary_for(TaskState::Running);
        summary.executing = true;
        summary.current_step = 1;
        summary.step_count = 2;
        summary.step_display = "二次编码".to_owned();
        summary.step_state = StepState::Running;
        summary.elapsed = Duration::from_millis(1_000);
        summary.progress = Progress {
            percent: 0.1,
            speed_text: "0.2x".to_owned(),
            bitrate_text: "100 kbps".to_owned(),
            size_kb: 10,
            ..Progress::default()
        };
        let task_id = summary.id.clone();
        service.apply_event(&QueueEvent::Snapshot(vec![summary.clone()]));
        // 第一次构建视图会建立运行计时器；随后注入实时 Progress 缓存（与引擎摘要不同）。
        let before = service.snapshot_shared();
        assert_eq!(before.tasks[0].dto.progress.percent, Some(10.0));
        std::thread::sleep(Duration::from_millis(80));
        let live = Progress {
            percent: 0.6,
            percent_text: "60%".to_owned(),
            speed: 2.5,
            speed_text: "250%".to_owned(),
            bitrate: 1_500.0,
            bitrate_text: "1500 kbps".to_owned(),
            size_kb: 2_048,
            size_text: "2 MB".to_owned(),
            estimate_text: "4 MB".to_owned(),
            eta_text: "30s".to_owned(),
            ..Progress::default()
        };
        service.apply_event(&QueueEvent::TaskProgress {
            id: task_id.clone(),
            progress: Box::new(live.clone()),
        });
        let snapshot = service.snapshot_shared();
        let view = &snapshot.tasks[0];
        assert_eq!(view.progress, 0.6, "TaskView 本身取实时进度");
        let dto = &view.dto;
        assert_eq!(
            dto.progress.percent,
            Some(60.0),
            "TaskView.dto 必须取实时 progress，不能取滞后的 summary.progress"
        );
        assert_eq!(dto.progress.speed, Some(2.5));
        assert_eq!(dto.progress.bitrate, Some(1_500.0));
        assert_eq!(dto.progress.size_bytes, Some(2_048 * 1024));
        assert_eq!(
            dto.current_step, summary.current_step,
            "current_step 保持与任务视图摘要一致"
        );
        assert_eq!(dto.step_display, "二次编码");
        assert_eq!(dto.step_state, "running");
        assert!(
            dto.elapsed_ms > 1_000,
            "TaskView.dto.elapsed_ms 必须取运行计时器实时值（> summary 的 1000ms），实际 {}",
            dto.elapsed_ms
        );
        assert_eq!(dto.progress.elapsed_ms, Some(dto.elapsed_ms));
        assert_eq!(
            summary.progress.percent, 0.1,
            "测试前提：引擎摘要旧进度与实时缓存不同"
        );
        assert_eq!(summary.elapsed, Duration::from_millis(1_000));
        let detail = service.task_detail("task-1").expect("任务详情应存在");
        assert_eq!(detail.task.progress.percent, Some(60.0));
        assert_eq!(detail.task.current_step, 1);
        assert!(
            detail.task.elapsed_ms > 1_000,
            "TaskDetailDto 的 task 也必须使用实时 elapsed"
        );
        service.shutdown_workers();
    }

    /// 任务 DTO 映射：列表 `TaskDto` 不含 preset；详情 `TaskDetailDto` 含预设全文与步骤。
    #[test]
    fn task_dto_mapping_excludes_preset_and_detail_includes_preset() {
        let mut preset = PresetV6::default();
        preset.output_container = "mkv".to_owned();
        preset.preset_note = "详情专用备注".to_owned();
        let mut summary = summary_for(TaskState::Running);
        summary.name = "映射任务".to_owned();
        summary.preset = Some(Arc::new(preset.clone()));
        summary.step_commands = vec!["ffmpeg -i in.mp4 out.mkv".to_owned()];
        summary.current_step = 0;
        summary.step_count = 1;
        summary.step_display = "编码".to_owned();
        summary.step_state = StepState::Running;

        let dto = task_dto(&summary);
        assert_eq!(dto.id, "task-1");
        let value = serde_json::to_value(&dto).expect("序列化 TaskDto");
        assert!(
            value.get("preset").is_none(),
            "列表 TaskDto 不得包含 preset 字段"
        );
        assert_eq!(value["state"], "running");

        let detail = task_detail_dto(&summary);
        assert_eq!(detail.task, dto, "详情内任务项与列表 DTO 一致");
        assert_eq!(
            detail.preset.as_ref(),
            Some(&preset),
            "详情必须包含预设全文"
        );
        assert_eq!(detail.steps.len(), 1);
        assert_eq!(detail.steps[0].index, 0);
        assert_eq!(detail.steps[0].display, "编码");
        assert_eq!(detail.steps[0].state, "running");
        assert_eq!(detail.steps[0].command, "ffmpeg -i in.mp4 out.mkv");
        let value = serde_json::to_value(&detail).expect("序列化 TaskDetailDto");
        assert_eq!(value["preset"]["输出容器"], "mkv");
        assert_eq!(value["preset"]["预设备注"], "详情专用备注");
        assert!(value["task"].get("preset").is_none());
        assert_eq!(value["steps"][0]["command"], "ffmpeg -i in.mp4 out.mkv");

        // 命令行任务（无预设）：详情 preset 省略，列表字段保持不变。
        let mut command = summary_for(TaskState::Pending);
        command.command_line_args = Some(vec!["-version".to_owned()]);
        let detail = task_detail_dto(&command);
        assert!(detail.preset.is_none());
        assert!(detail.steps.is_empty());
        let value = serde_json::to_value(&detail).expect("序列化 TaskDetailDto");
        assert!(value.get("preset").is_none(), "无预设时详情省略 preset");
    }
}
