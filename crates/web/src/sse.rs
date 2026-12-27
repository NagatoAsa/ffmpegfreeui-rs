//! SSE 事件中心。
//!
//! # 语义
//!
//! - **事件 id**：进程内单调 `u64`（从 1 起，仅在真正入环时分配）。环形缓冲默认容量
//!   [`DEFAULT_EVENT_HUB_CAPACITY`]（10,000，可注入小容量测试）。
//! - **订阅首帧**（[`EventHub::subscribe`]）：
//!   - 无 `Last-Event-ID` 或 `0` → 先发 `snapshot`（id = 当前最新事件 id），随后实时；
//!   - `Last-Event-ID` 在有效区间（`最旧 id - 1 ..= 最新`）→ 仅重放缺失事件（不重发快照；
//!     `== 最新` 时无重放），随后实时；
//!   - `Last-Event-ID` 大于最新（跨进程/服务重启）→ 先发 `resync {reason:"server_restart"}`；
//!   - `Last-Event-ID` 早于缓冲最旧（存在不可重放缺口）→ 先发 `resync {reason:"gap"}`；
//!     gap/restart 后均补 `snapshot`。
//!   - 快照读取与订阅者注册在同一把 hub 锁内完成：并发发布不会丢失或重复。
//! - **定向日志**：日志事件仅在至少一个会话订阅该任务日志时入环；实时投递只发给已订阅
//!   该任务的会话，未订阅会话收到 `resync {reason:"gap"}` 而非日志内容；重放同样过滤
//!   （未订阅会话以 `resync` 替代日志事件，并保持事件 id 顺序）。
//! - **日志订阅引用计数**：`subscribe_log` 0→1 调用 `QueueService::request_log`；重复订阅
//!   幂等并返回快照；`unsubscribe_log` 1→0 调用 `QueueService::close_log_task`；`remove_session`
//!   清理其日志订阅与引用计数并结束其流（登出/会话过期清理调用）。SSE 连接断开（订阅
//!   丢弃）只清理连接资源，不自动退订日志（刷新不丢订阅）。
//! - **进度节流**：按任务合并，同一任务两次入环间隔 ≥ [`PROGRESS_MIN_INTERVAL`]（100ms，
//!   ≤10Hz），窗口内只保留最新值；`flush_progress(now)` 供事件泵 tick 与测试调用。
//!   发布 `Task`/`TaskFailed` 事件前清除该任务尚未 flush 的进度（终态同时清除节流窗口），
//!   `snapshot` 中已不存在的任务、终态任务与超出 [`MAX_TRACKED_PROGRESS_TASKS`] 的最旧
//!   条目都会清理/淘汰任务进度跟踪，避免旧进度晚于终态事件或随任务数无界增长。
//! - **慢订阅者**：每订阅有界队列（[`SUBSCRIBER_QUEUE_CAPACITY`]）；发布者只用
//!   `try_send`，队列满时丢弃并标记；订阅者恢复读取时先收到 `resync {reason:"gap"}`
//!   （丢弃过期帧），不阻塞发布者。
//! - **日志仅内存**：hub 与 `QueueService` 日志缓存都在内存；进程重启后均为空，旧
//!   `Last-Event-ID` 会得到 `resync {reason:"server_restart"}` + 新快照。
//! - **心跳**：路由层 `axum::response::sse::KeepAlive` 每 15s 发送注释 `: ping`
//!   （不算事件、不分配 id）；`snapshot` 帧携带 `retry: 3000`。
//!
//! # 后台事件泵
//!
//! [`EventPump`] 是 `ServiceEventBus` 的首个订阅者：它把 `ServiceEvent::Queue` 应用到
//! `QueueService`（维护任务/日志视图并在批末发布一次快照），并把派生事件转换为
//! [`SseEvent`] 发布到 [`EventHub`]：`TaskUpdated`→`task`、`TaskProgress`→`progress`、
//! `TaskLog`→`log`（`reset=true` 时发送 `resync {reason:"gap"}` 以触发重同步，不当作追加
//! 日志）、`TaskFailed`→`task_failed`、`Notice`→`notice`、`Error`→`error`、
//! `Batch`→`batch`；`QueueEvent::Snapshot` 在派生任务事件处理完且总线暂时空闲后发布
//! 一次全量 `snapshot`（由快照 provider 生成）。

use std::collections::{HashMap, HashSet, VecDeque};
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use axum::response::sse::Event;
use ffmpegfreeui_rs_core::queue::QueueEvent;
use ffmpegfreeui_rs_service::api::events::{
    BatchEventDto, BatchFailureDto, ErrorEventDto, LogEventDto, NoticeEventDto, ResyncEventDto,
    ResyncReason,
};
use ffmpegfreeui_rs_service::api::queue::{
    LogEntryDto, QueueSnapshotDto, TaskDto, TaskFailedDto, TaskLogDto, TaskProgressDto,
    log_category_name, task_progress_event_dto,
};
use ffmpegfreeui_rs_service::events::{ServiceEvent, ServiceEventBus};
use ffmpegfreeui_rs_service::queue::{LogEntryView, QueueService};
use futures_core::Stream;
use tokio::sync::{mpsc, watch};

/// `EventHub` 环形缓冲默认容量（10,000）。
pub const DEFAULT_EVENT_HUB_CAPACITY: usize = 10_000;
/// 同一任务进度事件的最小入环间隔（100ms → ≤10Hz）。
pub const PROGRESS_MIN_INTERVAL: Duration = Duration::from_millis(100);
/// 每个 SSE 订阅的发送队列上限（超出即标记溢出，由订阅端以 `resync` 恢复）。
pub const SUBSCRIBER_QUEUE_CAPACITY: usize = 64;
/// SSE 心跳间隔（`KeepAlive` 发送 `: ping` 注释；不算事件）。
pub const PING_INTERVAL: Duration = Duration::from_secs(15);
/// `EventSource` 重连提示（随 `snapshot` 帧发送 `retry: 3000`）。
pub const RETRY_INTERVAL: Duration = Duration::from_millis(3_000);
/// 进度节流跟踪（`last_progress`，并连同其 pending）保留的任务数上限；超出淘汰最旧条目。
pub const MAX_TRACKED_PROGRESS_TASKS: usize = 1024;

/// 单次事件泵循环最多连续排空的批次（避免持续高负载下长时间不处理进度 tick）。
const EVENT_PUMP_DRAIN_LIMIT: usize = 512;
/// SSE 连接转发任务到 HTTP body 的通道容量。
const SSE_CHANNEL_CAPACITY: usize = 32;

/// 快照 provider：订阅时同步调用以获取最新 [`QueueSnapshotDto`]（不得在内部重入 hub）。
pub type SnapshotProvider = Arc<dyn Fn() -> QueueSnapshotDto + Send + Sync>;
/// 可注入时钟（进度节流窗口判定；测试用假时钟避免真实 sleep）。
pub type Clock = Arc<dyn Fn() -> Instant + Send + Sync>;

/// SSE 事件（9 个冻结类型；data 形状见对应 DTO）。
#[derive(Debug, Clone, PartialEq)]
pub enum SseEvent {
    /// `snapshot` → `QueueSnapshotDto`。
    Snapshot(QueueSnapshotDto),
    /// `task` → `TaskDto`（`TaskDto` 较大，用 `Box` 避免放大整个事件枚举）。
    Task(Box<TaskDto>),
    /// `progress` → `TaskProgressDto`（带 `id`/`state`）。
    Progress(TaskProgressDto),
    /// `log` → `{task_id, entries, next_seq}`。
    Log(LogEventDto),
    /// `task_failed` → `TaskFailedDto`。
    TaskFailed(TaskFailedDto),
    /// `notice` → `NoticeEventDto`。
    Notice(NoticeEventDto),
    /// `error` → `ErrorEventDto`。
    Error(ErrorEventDto),
    /// `batch` → `BatchEventDto`。
    Batch(BatchEventDto),
    /// `resync` → `ResyncEventDto`。
    Resync(ResyncEventDto),
}

impl SseEvent {
    /// 冻结事件名（与 `service::api::events::SSE_EVENT_NAMES` 一致）。
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            Self::Snapshot(_) => "snapshot",
            Self::Task(_) => "task",
            Self::Progress(_) => "progress",
            Self::Log(_) => "log",
            Self::TaskFailed(_) => "task_failed",
            Self::Notice(_) => "notice",
            Self::Error(_) => "error",
            Self::Batch(_) => "batch",
            Self::Resync(_) => "resync",
        }
    }

    /// data 的 JSON 序列化（各事件仅序列化 data 形状本身，不带枚举标签）。
    #[must_use]
    pub fn data_json(&self) -> String {
        let result = match self {
            Self::Snapshot(dto) => serde_json::to_string(dto),
            Self::Task(dto) => serde_json::to_string(dto),
            Self::Progress(dto) => serde_json::to_string(dto),
            Self::Log(dto) => serde_json::to_string(dto),
            Self::TaskFailed(dto) => serde_json::to_string(dto),
            Self::Notice(dto) => serde_json::to_string(dto),
            Self::Error(dto) => serde_json::to_string(dto),
            Self::Batch(dto) => serde_json::to_string(dto),
            Self::Resync(dto) => serde_json::to_string(dto),
        };
        result.unwrap_or_else(|_| "{}".to_owned())
    }

    /// 日志事件的任务 id（用于定向过滤/重放过滤）。
    fn log_task_id(&self) -> Option<&str> {
        match self {
            Self::Log(log) => Some(&log.task_id),
            _ => None,
        }
    }
}

/// SSE 帧（`id` / `event` / `data`；由路由层转换为 `axum::response::sse::Event`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseFrame {
    /// 事件 id（进程内单调；快照/resync 帧为当前最新事件 id）。
    pub id: u64,
    /// 事件名（9 个冻结类型之一）。
    pub event: String,
    /// data JSON 文本。
    pub data: String,
}

impl SseFrame {
    /// 构造帧。
    #[must_use]
    pub fn new(id: u64, event: impl Into<String>, data: impl Into<String>) -> Self {
        Self {
            id,
            event: event.into(),
            data: data.into(),
        }
    }

    /// 转为 axum SSE 事件；`snapshot` 帧附带 `retry: 3000` 以提示 `EventSource` 重连间隔。
    pub fn to_sse_event(&self) -> Event {
        let mut event = Event::default()
            .id(self.id.to_string())
            .event(self.event.clone());
        if self.event == "snapshot" {
            event = event.retry(RETRY_INTERVAL);
        }
        event.data(self.data.clone())
    }
}

fn frame_for(id: u64, event: &SseEvent) -> SseFrame {
    SseFrame::new(id, event.name(), event.data_json())
}

fn resync_frame(id: u64, reason: ResyncReason) -> SseFrame {
    frame_for(id, &SseEvent::Resync(ResyncEventDto { reason }))
}

/// 日志订阅结果（`subscribe_log`）。
#[derive(Debug, Clone, PartialEq)]
pub enum LogSubscribeResult {
    /// 已订阅并返回初始快照 `{entries, next_seq}`。
    Subscribed(TaskLogDto),
    /// 任务不在当前队列（路由映射 404 `task_not_found`）。
    TaskNotFound,
}

/// 日志视图条目 → 契约 [`LogEntryDto`]。
fn log_entry_view_to_dto(entry: LogEntryView) -> LogEntryDto {
    LogEntryDto {
        seq: entry.seq,
        time: entry.time,
        category: log_category_name(entry.category).to_owned(),
        text: entry.text,
    }
}

/// 已入环事件（记录事件自身；日志任务的定向信息在 `SseEvent::Log` 中）。
struct RingEntry {
    id: u64,
    event: SseEvent,
}

/// 单个 SSE 连接的发布端句柄（由 hub 持有；`SseSubscription` 的 Drop 清理连接资源）。
struct SubscriberHandle {
    session_id: String,
    tx: mpsc::Sender<SseFrame>,
    overflow: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
}

/// 会话级状态：已订阅日志的任务集合 + 当前 SSE 连接（订阅者 id）集合。
#[derive(Default)]
struct SessionSubs {
    tasks: HashSet<String>,
    subscribers: HashSet<u64>,
}

/// hub 可变状态（单锁保护；锁顺序：hub → `QueueService`/`SettingsService`）。
struct HubState {
    next_id: u64,
    ring: VecDeque<RingEntry>,
    subscribers: HashMap<u64, SubscriberHandle>,
    next_subscriber_id: u64,
    sessions: HashMap<String, SessionSubs>,
    pending_progress: HashMap<String, TaskProgressDto>,
    last_progress: HashMap<String, (Instant, u64)>,
}

impl Default for HubState {
    fn default() -> Self {
        Self {
            next_id: 1,
            ring: VecDeque::new(),
            subscribers: HashMap::new(),
            next_subscriber_id: 1,
            sessions: HashMap::new(),
            pending_progress: HashMap::new(),
            last_progress: HashMap::new(),
        }
    }
}

impl HubState {
    fn has_log_subscribers(&self, task_id: &str) -> bool {
        self.sessions
            .values()
            .any(|session| session.tasks.contains(task_id))
    }

    fn session_subscribed_to(&self, session_id: &str, task_id: &str) -> bool {
        self.sessions
            .get(session_id)
            .is_some_and(|session| session.tasks.contains(task_id))
    }

    /// 发布 Task/TaskFailed/Snapshot 前清理任务进度跟踪：
    /// - `Task`：清除未 flush 的 pending（避免旧 running 进度晚于 Task 事件）；终态
    ///   （completed/stopped/error）同时清除 `last_progress`；
    /// - `TaskFailed`：清除 pending 与 `last_progress`；
    /// - `Snapshot`：清除快照中已不存在的任务（任务移除）。
    fn prepare_progress_cleanup(&mut self, event: &SseEvent) {
        match event {
            SseEvent::Task(task) => {
                self.pending_progress.remove(&task.id);
                if is_terminal_task_state(&task.state) {
                    self.last_progress.remove(&task.id);
                }
            }
            SseEvent::TaskFailed(failed) => {
                self.pending_progress.remove(&failed.id);
                self.last_progress.remove(&failed.id);
            }
            SseEvent::Snapshot(snapshot) => {
                let present: HashSet<&str> =
                    snapshot.tasks.iter().map(|task| task.id.as_str()).collect();
                self.pending_progress
                    .retain(|task_id, _| present.contains(task_id.as_str()));
                self.last_progress
                    .retain(|task_id, _| present.contains(task_id.as_str()));
            }
            _ => {}
        }
    }
}

/// 任务状态字符串是否终态（契约：`pending/running/paused/completed/stopped/error`）。
fn is_terminal_task_state(state: &str) -> bool {
    matches!(state, "completed" | "stopped" | "error")
}

/// 记录任务最近一次进度发布（时间 + 事件 id），并在超过
/// [`MAX_TRACKED_PROGRESS_TASKS`] 时淘汰最旧条目（连同其 pending，避免无界增长）。
fn record_last_progress(state: &mut HubState, task_id: String, now: Instant, id: u64) {
    state.last_progress.insert(task_id, (now, id));
    if state.last_progress.len() <= MAX_TRACKED_PROGRESS_TASKS {
        return;
    }
    let mut by_age: Vec<(String, Instant)> = state
        .last_progress
        .iter()
        .map(|(task_id, (at, _))| (task_id.clone(), *at))
        .collect();
    by_age.sort_by_key(|(_, at)| *at);
    let excess = state.last_progress.len() - MAX_TRACKED_PROGRESS_TASKS;
    for (task_id, _) in by_age.into_iter().take(excess) {
        state.last_progress.remove(&task_id);
        state.pending_progress.remove(&task_id);
    }
}

struct HubInner {
    capacity: usize,
    snapshot_provider: SnapshotProvider,
    queue: Arc<QueueService>,
    clock: Clock,
    state: Mutex<HubState>,
    latest_id: AtomicU64,
}

/// SSE 事件中心（环形缓冲 + `Last-Event-ID` 重放/`resync` + 定向日志 + 订阅引用计数）。
pub struct EventHub {
    inner: Arc<HubInner>,
}

impl EventHub {
    /// 新建 hub（容量可注入；默认生产容量为 [`DEFAULT_EVENT_HUB_CAPACITY`]）。
    #[must_use]
    pub fn new(
        capacity: usize,
        snapshot_provider: SnapshotProvider,
        queue_service: Arc<QueueService>,
    ) -> Arc<Self> {
        Self::with_clock(
            capacity,
            snapshot_provider,
            queue_service,
            Arc::new(Instant::now),
        )
    }

    /// 新建 hub 并注入时钟（进度节流窗口判定；测试用假时钟避免真实 sleep）。
    #[must_use]
    pub fn with_clock(
        capacity: usize,
        snapshot_provider: SnapshotProvider,
        queue_service: Arc<QueueService>,
        clock: Clock,
    ) -> Arc<Self> {
        Arc::new(Self {
            inner: Arc::new(HubInner {
                capacity,
                snapshot_provider,
                queue: queue_service,
                clock,
                state: Mutex::new(HubState::default()),
                latest_id: AtomicU64::new(0),
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, HubState> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 环形缓冲容量（注入值；默认 [`DEFAULT_EVENT_HUB_CAPACITY`]）。
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.inner.capacity
    }

    /// 当前最新事件 id（尚无事件时为 0）。
    #[must_use]
    pub fn latest_event_id(&self) -> u64 {
        self.inner.latest_id.load(Ordering::Acquire)
    }

    /// 缓冲中最旧事件 id（空缓冲为 `None`）。
    #[must_use]
    pub fn oldest_event_id(&self) -> Option<u64> {
        self.lock().ring.front().map(|entry| entry.id)
    }

    /// 当前被进度节流跟踪的任务数（`last_progress` 与 pending 的并集；诊断/测试）。
    #[must_use]
    pub fn tracked_progress_tasks(&self) -> usize {
        let state = self.lock();
        let mut task_ids: HashSet<&str> = HashSet::new();
        task_ids.extend(state.last_progress.keys().map(String::as_str));
        task_ids.extend(state.pending_progress.keys().map(String::as_str));
        task_ids.len()
    }

    /// 某任务当前是否仍有进度节流跟踪（`last_progress` 或未 flush 的 pending；诊断/测试）。
    #[must_use]
    pub fn has_tracked_progress(&self, task_id: &str) -> bool {
        let state = self.lock();
        state.last_progress.contains_key(task_id) || state.pending_progress.contains_key(task_id)
    }

    /// 当前队列快照（调用订阅时注入的 provider；EventPump 发布实时 snapshot 也用它）。
    #[must_use]
    pub fn snapshot(&self) -> QueueSnapshotDto {
        (self.inner.snapshot_provider)()
    }

    /// 发布事件并返回分配的事件 id（日志事件无人订阅该任务时不入环并返回 0；
    /// 进度事件被合并到 100ms 窗口内时返回该任务最近一次已发布进度事件 id）。
    pub fn publish(&self, event: SseEvent) -> u64 {
        if let SseEvent::Progress(progress) = event {
            return self.publish_progress(progress);
        }
        let mut state = self.lock();
        if let SseEvent::Log(log) = &event
            && !state.has_log_subscribers(&log.task_id)
        {
            return 0;
        }
        // Task/TaskFailed 前清理该任务未 flush 的旧进度；终态与移除（snapshot）同时清理跟踪。
        state.prepare_progress_cleanup(&event);
        self.emit_locked(&mut state, event)
    }

    /// 发布日志事件（事件泵调用；仅当有会话订阅该任务日志时入环/定向投递）。
    pub fn publish_log(&self, task_id: &str, entries: Vec<LogEntryDto>, next_seq: u64) {
        let _ = self.publish(SseEvent::Log(LogEventDto {
            task_id: task_id.to_owned(),
            entries,
            next_seq,
        }));
    }

    /// 发布进度：同一任务 100ms 窗口内只保留最新值；窗口到期或 `flush_progress` 时入环。
    fn publish_progress(&self, progress: TaskProgressDto) -> u64 {
        let task_id = progress.id.clone().unwrap_or_default();
        let now = (self.inner.clock)();
        let mut state = self.lock();
        let due = state
            .last_progress
            .get(&task_id)
            .is_none_or(|(last, _)| now >= *last + PROGRESS_MIN_INTERVAL);
        if due {
            state.pending_progress.remove(&task_id);
            let id = self.emit_locked(&mut state, SseEvent::Progress(progress));
            record_last_progress(&mut state, task_id, now, id);
            id
        } else {
            let last_id = state.last_progress.get(&task_id).map_or(0, |(_, id)| *id);
            state.pending_progress.insert(task_id, progress);
            last_id
        }
    }

    /// 事件泵 tick/测试调用：入环所有已到期（距上次发布 ≥100ms）的待发进度。
    pub fn flush_progress(&self, now: Instant) {
        let mut state = self.lock();
        let mut tasks: Vec<String> = state.pending_progress.keys().cloned().collect();
        tasks.sort_unstable();
        for task_id in tasks {
            let due = state
                .last_progress
                .get(&task_id)
                .is_none_or(|(last, _)| now >= *last + PROGRESS_MIN_INTERVAL);
            if !due {
                continue;
            }
            let Some(progress) = state.pending_progress.remove(&task_id) else {
                continue;
            };
            let id = self.emit_locked(&mut state, SseEvent::Progress(progress));
            record_last_progress(&mut state, task_id, now, id);
        }
    }

    /// 分配 id、写入环形缓冲、定向广播（日志按会话订阅过滤；慢订阅者丢弃并标记）。
    fn emit_locked(&self, state: &mut HubState, event: SseEvent) -> u64 {
        let id = state.next_id;
        state.next_id = state.next_id.saturating_add(1);
        state.ring.push_back(RingEntry {
            id,
            event: event.clone(),
        });
        while state.ring.len() > self.inner.capacity {
            state.ring.pop_front();
        }
        self.inner.latest_id.store(id, Ordering::Release);

        let log_task = event.log_task_id().map(str::to_owned);
        let mut closed_subscribers = Vec::new();
        for (subscriber_id, handle) in &state.subscribers {
            let frame = if let Some(task_id) = &log_task {
                if state.session_subscribed_to(&handle.session_id, task_id) {
                    frame_for(id, &event)
                } else {
                    // 未订阅会话收到 resync 而非日志内容（保持事件 id 顺序）。
                    resync_frame(id, ResyncReason::Gap)
                }
            } else {
                frame_for(id, &event)
            };
            match handle.tx.try_send(frame) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    handle.overflow.store(true, Ordering::Release);
                }
                Err(mpsc::error::TrySendError::Closed(_)) => {
                    closed_subscribers.push(*subscriber_id);
                }
            }
        }
        for subscriber_id in closed_subscribers {
            if let Some(handle) = state.subscribers.remove(&subscriber_id)
                && let Some(session) = state.sessions.get_mut(&handle.session_id)
            {
                session.subscribers.remove(&subscriber_id);
                let empty = session.tasks.is_empty() && session.subscribers.is_empty();
                if empty {
                    state.sessions.remove(&handle.session_id);
                }
            }
        }
        id
    }

    fn snapshot_frame(&self, id: u64) -> SseFrame {
        frame_for(id, &SseEvent::Snapshot(self.snapshot()))
    }

    /// 建立 SSE 订阅（`Last-Event-ID` 重放/`resync`/首帧 `snapshot`；原子取快照 + 注册）。
    pub fn subscribe(&self, session_id: &str, last_event_id: Option<u64>) -> SseSubscription {
        let mut state = self.lock();
        let latest = state.next_id.saturating_sub(1);
        let mut initial: VecDeque<SseFrame> = VecDeque::new();
        match last_event_id {
            // 首连（无 Last-Event-ID）或显式 0：snapshot 后实时。
            None | Some(0) => initial.push_back(self.snapshot_frame(latest)),
            // 大于最新（跨进程/服务重启）：先 resync(server_restart) 再 snapshot。
            Some(last) if last > latest => {
                initial.push_back(resync_frame(latest, ResyncReason::ServerRestart));
                initial.push_back(self.snapshot_frame(latest));
            }
            Some(last) => {
                // 早于缓冲最旧（缺失事件已不可重放）→ gap + snapshot；否则仅重放缺失。
                let oldest = state.ring.front().map(|entry| entry.id);
                let gap =
                    last < latest && oldest.is_none_or(|oldest| oldest > last.saturating_add(1));
                if gap {
                    initial.push_back(resync_frame(latest, ResyncReason::Gap));
                    initial.push_back(self.snapshot_frame(latest));
                } else {
                    let mut last_was_resync = false;
                    for entry in state.ring.iter().filter(|entry| entry.id > last) {
                        let suppressed = match &entry.event {
                            SseEvent::Log(log) => {
                                !state.session_subscribed_to(session_id, &log.task_id)
                            }
                            _ => false,
                        };
                        if suppressed {
                            // 未订阅会话：以 resync 替代日志内容；连续过滤日志合并为一条 resync，
                            // 但推进 id 以维持 Last-Event-ID 游标连续。
                            if last_was_resync {
                                if let Some(frame) = initial.back_mut() {
                                    frame.id = entry.id;
                                }
                            } else {
                                initial.push_back(resync_frame(entry.id, ResyncReason::Gap));
                                last_was_resync = true;
                            }
                        } else {
                            initial.push_back(frame_for(entry.id, &entry.event));
                            last_was_resync = false;
                        }
                    }
                }
            }
        }

        // 注册订阅者（与快照/重放同一把锁：并发发布不会在两者之间插入）。
        let subscriber_id = state.next_subscriber_id;
        state.next_subscriber_id = state.next_subscriber_id.saturating_add(1);
        let (tx, rx) = mpsc::channel(SUBSCRIBER_QUEUE_CAPACITY);
        let overflow = Arc::new(AtomicBool::new(false));
        let closed = Arc::new(AtomicBool::new(false));
        state.subscribers.insert(
            subscriber_id,
            SubscriberHandle {
                session_id: session_id.to_owned(),
                tx,
                overflow: Arc::clone(&overflow),
                closed: Arc::clone(&closed),
            },
        );
        state
            .sessions
            .entry(session_id.to_owned())
            .or_default()
            .subscribers
            .insert(subscriber_id);
        drop(state);

        SseSubscription {
            inner: Arc::clone(&self.inner),
            subscriber_id,
            session_id: session_id.to_owned(),
            rx,
            overflow,
            closed,
            pending: initial,
        }
    }

    /// 订阅某任务日志：0→1 调用 `QueueService::request_log`；重复订阅幂等并返回当前快照。
    pub fn subscribe_log(&self, session_id: &str, task_id: &str) -> LogSubscribeResult {
        let mut state = self.lock();
        let Some((entries, next_seq)) = self.inner.queue.log_snapshot(task_id, None) else {
            return LogSubscribeResult::TaskNotFound;
        };
        let inserted = state
            .sessions
            .entry(session_id.to_owned())
            .or_default()
            .tasks
            .insert(task_id.to_owned());
        let first_subscriber = inserted
            && state
                .sessions
                .values()
                .filter(|session| session.tasks.contains(task_id))
                .count()
                == 1;
        if first_subscriber {
            self.inner.queue.request_log(task_id);
        }
        drop(state);
        LogSubscribeResult::Subscribed(TaskLogDto {
            entries: entries.into_iter().map(log_entry_view_to_dto).collect(),
            next_seq,
        })
    }

    /// 退订某任务日志：1→0 调用 `QueueService::close_log_task`；不存在/重复退订幂等。
    pub fn unsubscribe_log(&self, session_id: &str, task_id: &str) {
        let mut state = self.lock();
        let Some(session) = state.sessions.get_mut(session_id) else {
            return;
        };
        let removed = session.tasks.remove(task_id);
        let empty = session.tasks.is_empty() && session.subscribers.is_empty();
        if empty {
            state.sessions.remove(session_id);
        }
        if !removed {
            return;
        }
        let still_subscribed = state
            .sessions
            .values()
            .any(|session| session.tasks.contains(task_id));
        if !still_subscribed {
            self.inner.queue.close_log_task(task_id);
        }
    }

    /// 清理会话：移除其全部日志订阅与引用计数（最后一方的任务 `close_log_task`），并结束其流。
    ///
    /// 登出/会话过期清理调用；不存在会话幂等。
    pub fn remove_session(&self, session_id: &str) {
        let mut state = self.lock();
        let Some(session) = state.sessions.remove(session_id) else {
            return;
        };
        for subscriber_id in &session.subscribers {
            if let Some(handle) = state.subscribers.remove(subscriber_id) {
                handle.closed.store(true, Ordering::Release);
                // handle 在此处丢弃 → 发送端关闭，唤醒等待中的流。
            }
        }
        let tasks_to_close: Vec<String> = session
            .tasks
            .into_iter()
            .filter(|task_id| {
                !state
                    .sessions
                    .values()
                    .any(|other| other.tasks.contains(task_id))
            })
            .collect();
        for task_id in tasks_to_close {
            self.inner.queue.close_log_task(&task_id);
        }
    }

    /// 是否至少有一个会话订阅了该任务日志。
    #[must_use]
    pub fn has_log_subscribers(&self, task_id: &str) -> bool {
        self.lock().has_log_subscribers(task_id)
    }

    /// 订阅某任务日志的会话数量（诊断/测试）。
    #[must_use]
    pub fn log_subscriber_count(&self, task_id: &str) -> usize {
        self.lock()
            .sessions
            .values()
            .filter(|session| session.tasks.contains(task_id))
            .count()
    }

    /// 某会话已订阅日志的任务 id（排序；诊断/测试）。
    #[must_use]
    pub fn session_log_tasks(&self, session_id: &str) -> Vec<String> {
        let state = self.lock();
        let mut tasks: Vec<String> = state
            .sessions
            .get(session_id)
            .map(|session| session.tasks.iter().cloned().collect())
            .unwrap_or_default();
        tasks.sort();
        tasks
    }

    /// hub 已知会话 id（排序；会话过期清理用）。
    #[must_use]
    pub fn session_ids(&self) -> Vec<String> {
        let state = self.lock();
        let mut ids: Vec<String> = state.sessions.keys().cloned().collect();
        ids.sort();
        ids
    }
}

/// 单条 SSE 订阅（连接级资源；Drop 清理订阅者句柄但**不**退订日志）。
pub struct SseSubscription {
    inner: Arc<HubInner>,
    subscriber_id: u64,
    session_id: String,
    rx: mpsc::Receiver<SseFrame>,
    overflow: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    pending: VecDeque<SseFrame>,
}

impl SseSubscription {
    /// 读取下一帧（初始快照/重放帧优先，随后实时；慢订阅者溢出时先发 `resync`）。
    ///
    /// 会话被 `remove_session` 清理时返回 `None`（结束流）。
    pub async fn next_frame(&mut self) -> Option<SseFrame> {
        if self.closed.load(Ordering::Acquire) {
            return None;
        }
        if self.overflow.swap(false, Ordering::AcqRel) {
            let cutoff = self.inner.latest_id.load(Ordering::Acquire);
            // 丢弃已过期的帧（id ≤ resync 位置）；resync 之后的新帧保留并按序投递。
            self.pending.retain(|frame| frame.id > cutoff);
            while let Ok(frame) = self.rx.try_recv() {
                if frame.id > cutoff {
                    self.pending.push_back(frame);
                }
            }
            if self.closed.load(Ordering::Acquire) {
                return None;
            }
            return Some(resync_frame(cutoff, ResyncReason::Gap));
        }
        if let Some(frame) = self.pending.pop_front() {
            return Some(frame);
        }
        match self.rx.recv().await {
            Some(frame) => {
                if self.closed.load(Ordering::Acquire) {
                    return None;
                }
                Some(frame)
            }
            None => None,
        }
    }

    /// 转为 axum SSE 流（`KeepAlive` 由路由层挂载）；`shutdown` 置 true 时结束流。
    pub fn into_sse_stream(
        mut self,
        mut shutdown: watch::Receiver<bool>,
    ) -> impl Stream<Item = Result<Event, Infallible>> + Send + 'static {
        let (tx, rx) = mpsc::channel::<Result<Event, Infallible>>(SSE_CHANNEL_CAPACITY);
        tokio::spawn(async move {
            'connection: loop {
                if *shutdown.borrow() {
                    break;
                }
                let frame = tokio::select! {
                    biased;
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            break 'connection;
                        }
                        continue;
                    }
                    frame = self.next_frame() => frame,
                };
                let Some(frame) = frame else {
                    break;
                };
                let send = tx.send(Ok(frame.to_sse_event()));
                tokio::select! {
                    biased;
                    changed = shutdown.changed() => {
                        if changed.is_err() || *shutdown.borrow() {
                            break 'connection;
                        }
                    }
                    result = send => {
                        if result.is_err() {
                            break 'connection;
                        }
                    }
                }
            }
        });
        ChannelStream { rx }
    }
}

impl Drop for SseSubscription {
    fn drop(&mut self) {
        let mut state = self
            .inner
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        state.subscribers.remove(&self.subscriber_id);
        if let Some(session) = state.sessions.get_mut(&self.session_id) {
            session.subscribers.remove(&self.subscriber_id);
            let empty = session.tasks.is_empty() && session.subscribers.is_empty();
            if empty {
                state.sessions.remove(&self.session_id);
            }
        }
    }
}

/// `tokio::sync::mpsc::Receiver` → `futures_core::Stream` 适配（不引入 tokio-stream）。
struct ChannelStream<T> {
    rx: mpsc::Receiver<T>,
}

impl<T> Stream for ChannelStream<T> {
    type Item = T;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.get_mut().rx.poll_recv(cx)
    }
}

// ---------------------------------------------------------------------------
// ServiceEvent 转换与事件泵
// ---------------------------------------------------------------------------

/// 把 ServiceEvent 转换为 SSE 事件（`Queue`/`QueueLoadFailed` 不直接映射）。
///
/// `TaskLog` 的 `reset=true` 映射为 `resync {reason:"gap"}`（冻结 `log` 形状无 reset
/// 字段；客户端据此重取 `GET /tasks/{id}/log`），`reset=false` 映射为 `log`。
/// 是否发布由调用方（EventPump）按日志订阅与空条目门控。
#[must_use]
pub fn convert_service_event(event: &ServiceEvent) -> Option<SseEvent> {
    match event {
        ServiceEvent::TaskUpdated(view) => Some(SseEvent::Task(Box::new(view.dto.clone()))),
        ServiceEvent::TaskProgress(view) => Some(SseEvent::Progress(task_progress_event_dto(
            &view.task_id,
            view.state,
            &view.progress,
            view.elapsed_ms,
        ))),
        ServiceEvent::TaskLog {
            task_id,
            entries,
            next_seq,
            reset,
        } => {
            if *reset {
                Some(SseEvent::Resync(ResyncEventDto {
                    reason: ResyncReason::Gap,
                }))
            } else {
                Some(SseEvent::Log(LogEventDto {
                    task_id: task_id.clone(),
                    entries: entries.iter().cloned().map(log_entry_view_to_dto).collect(),
                    next_seq: *next_seq,
                }))
            }
        }
        ServiceEvent::TaskFailed(dto) => Some(SseEvent::TaskFailed(dto.clone())),
        ServiceEvent::Notice { level, text, key } => Some(SseEvent::Notice(NoticeEventDto {
            level: *level,
            text: text.clone(),
            key: key.clone(),
        })),
        ServiceEvent::Error { title, text } => Some(SseEvent::Error(ErrorEventDto {
            title: title.clone(),
            text: text.clone(),
        })),
        ServiceEvent::Batch(outcome) => Some(SseEvent::Batch(BatchEventDto {
            request_id: outcome.request_id,
            added: outcome.added,
            failures: outcome
                .failures
                .iter()
                .map(|failure| BatchFailureDto {
                    input: failure.input.clone(),
                    message: failure.message.clone(),
                })
                .collect(),
        })),
        ServiceEvent::Queue(_) | ServiceEvent::QueueLoadFailed { .. } => None,
    }
}

/// 将转换后的 SSE 事件发布到 hub（日志事件走 `publish_log` 以保持定向/重放语义）。
fn publish_converted(hub: &EventHub, event: SseEvent) {
    match event {
        SseEvent::Log(log) => hub.publish_log(&log.task_id, log.entries, log.next_seq),
        other => {
            let _ = hub.publish(other);
        }
    }
}

/// 处理一个 `ServiceEvent` 批：应用队列事件（视图/日志缓存），转换派生事件到 hub。
fn process_service_batch(
    events: Vec<ServiceEvent>,
    hub: &EventHub,
    queue: &QueueService,
    snapshot_dirty: &mut bool,
) {
    let mut had_queue_event = false;
    for event in events {
        match &event {
            ServiceEvent::Queue(queue_event) => {
                if queue.apply_service_event(&event) {
                    had_queue_event = true;
                }
                if matches!(queue_event, QueueEvent::Snapshot(_)) {
                    *snapshot_dirty = true;
                }
            }
            ServiceEvent::TaskLog {
                task_id,
                reset,
                entries,
                ..
            } => {
                // 日志仅对有会话订阅的任务入 hub；reset 空日志也需 resync 提示清空。
                if hub.has_log_subscribers(task_id)
                    && (*reset || !entries.is_empty())
                    && let Some(converted) = convert_service_event(&event)
                {
                    publish_converted(hub, converted);
                }
            }
            _ => {
                if let Some(converted) = convert_service_event(&event) {
                    publish_converted(hub, converted);
                }
            }
        }
    }
    if had_queue_event {
        queue.publish_snapshot();
    }
}

/// 后台事件泵：`ServiceEventBus` 首个订阅者；应用 `ServiceEvent::Queue` 并转换发布 SSE 事件。
///
/// 退出条件：总线关闭（`ServiceRuntime::shutdown` 调用 `ServiceEventBus::close`）后
/// 排空已有批次并退出；由 `AppState::shutdown_runtime` join。
pub struct EventPump {
    handle: Option<std::thread::JoinHandle<()>>,
}

impl EventPump {
    /// 启动事件泵线程（订阅在返回前建立，确保调用方之后发布的事件不会丢失）。
    pub fn spawn(
        events: &ServiceEventBus,
        hub: Arc<EventHub>,
        queue: Arc<QueueService>,
    ) -> std::io::Result<Self> {
        let batches = events.subscribe_batches();
        let handle = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-web-sse-events".to_owned())
            .spawn(move || {
                let mut snapshot_dirty = false;
                let mut next_progress_flush = Instant::now() + PROGRESS_MIN_INTERVAL;
                loop {
                    let timeout = next_progress_flush.saturating_duration_since(Instant::now());
                    match batches.recv_timeout(timeout) {
                        Ok(first_batch) => {
                            process_service_batch(first_batch, &hub, &queue, &mut snapshot_dirty);
                            // 排空当前已入队的派生/运行时批次（快照须在旧 TaskUpdated 之后发布，
                            // 避免客户端先见新快照再被旧任务事件回退）。
                            let mut drained = 0usize;
                            while drained < EVENT_PUMP_DRAIN_LIMIT {
                                match batches.try_recv() {
                                    Ok(batch) => {
                                        process_service_batch(
                                            batch,
                                            &hub,
                                            &queue,
                                            &mut snapshot_dirty,
                                        );
                                        drained += 1;
                                    }
                                    Err(_) => break,
                                }
                            }
                            if snapshot_dirty && batches.is_empty() {
                                let snapshot = hub.snapshot();
                                let _ = hub.publish(SseEvent::Snapshot(snapshot));
                                snapshot_dirty = false;
                            }
                            let now = Instant::now();
                            if now >= next_progress_flush {
                                hub.flush_progress(now);
                                next_progress_flush = now + PROGRESS_MIN_INTERVAL;
                            }
                        }
                        Err(error) if error.is_timeout() => {
                            let now = Instant::now();
                            hub.flush_progress(now);
                            next_progress_flush = now + PROGRESS_MIN_INTERVAL;
                            if snapshot_dirty {
                                let snapshot = hub.snapshot();
                                let _ = hub.publish(SseEvent::Snapshot(snapshot));
                                snapshot_dirty = false;
                            }
                        }
                        Err(_) => {
                            // 总线关闭：冲刷待发进度与待发快照后退出。
                            let now = Instant::now();
                            hub.flush_progress(now);
                            if snapshot_dirty {
                                let snapshot = hub.snapshot();
                                let _ = hub.publish(SseEvent::Snapshot(snapshot));
                            }
                            break;
                        }
                    }
                }
            })?;
        Ok(Self {
            handle: Some(handle),
        })
    }

    /// 等待事件泵线程结束（总线关闭后）。
    pub fn join(mut self) {
        if let Some(handle) = self.handle.take() {
            handle.join().ok();
        }
    }
}
