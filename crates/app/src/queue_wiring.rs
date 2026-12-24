//! 队列引擎 app 接线。
//!
//! 职责：
//! - 用 `platform::engine_adapter` 的生产端口(`SystemProcessRunner` / `CorePlanProvider`)
//!   构造 [`EngineConfig`] 并通过 `QueueEngine::start` 启动单所有者引擎线程；
//! - 把 `QueueEvent` 转发到 [`AppBus`](`AppEvent::Queue`)并缓存最新快照，
//!   供 UI 每帧低成本拉取；
//! - 消费 `AppCommand`：启动参数（CLI/单实例）→ `QueueCommand`；剪辑区间 → `AppEvent::PanelPatch`；
//! - 提供线程安全的查询/命令 API（快照、开始/暂停/恢复/停止/移除/重置/排序/复制命令行）；
//! - 退出时按引擎语义优雅关闭（`stop_running` 语义见 [`QueueWiring::shutdown`]）。
//!
//! 本模块**不修改** core 队列引擎与 ui crate；UI 页面接线通过 `AppBus` 事件 +
//! [`crate::queue_bridge::UiQueueBridge`]（实现 `ffmpegfreeui_rs_ui::pages::queue::QueueBridge`，
//! 由 main 在启动 UI 前 `install_bridge` 全局安装）。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use ffmpegfreeui_rs_core::command::CommandStage;
use ffmpegfreeui_rs_core::command::segment::generate_preview_plan;
use ffmpegfreeui_rs_core::ffmpeg::{FeatureProgramsTable, FfmpegFeature};
use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::preset::builtin::builtin_presets;
use ffmpegfreeui_rs_core::preset::io::{PresetError, PresetStore};
use ffmpegfreeui_rs_core::queue::{
    BatchPresetSpec, EngineConfig, QueueCommand, QueueEngine, QueueEvent, RuntimeSettings, TaskId,
    TaskState, TaskSummary, format_process_name,
};
use ffmpegfreeui_rs_core::settings::{DataPaths, QUEUE_REFRESH_INTERVAL_OPTIONS_MS, Settings};
use ffmpegfreeui_rs_platform::engine_adapter::{platform_feature_planner, platform_runner};
use ffmpegfreeui_rs_platform::ffmpeg::resolve_queue_programs;
use ffmpegfreeui_rs_platform::process::platform_process_control;

use crate::bus::{AppBus, AppEvent, NoticeLevel};
use crate::cli::{StartupArgs, StartupRequest};
use crate::queue_bridge::UiQueueBridge;

/// 退出等待完成的上限（引擎在无运行任务时可立即结束）。
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// 退出前立即保存队列的等待上限（`SaveQueueNow` → `QueueSaved`）。
///
/// 引擎保存是纯本地原子写（毫秒级），2s 仅用于防止引擎线程已异常退出时 UI 永久阻塞。
pub const SAVE_QUEUE_TIMEOUT: Duration = Duration::from_secs(2);

/// 命令行/查看参数展示所需的设置快照：按功能解析出的 ffmpeg/ffprobe 路径表。
///
/// 显示名取对应功能路径字符串（3FUI `获取FFmpeg进程文件名`，经
/// `format_process_name` 处理空白引号）；不再保存单独的手动进程名。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSettings {
    /// 8 个功能的 ffmpeg/ffprobe 路径表。
    pub feature_programs: FeatureProgramsTable,
}

impl CommandSettings {
    /// 由设置 + 可执行文件目录按功能解析构造。
    pub fn from_settings(settings: &Settings, exe_dir: &Path) -> Self {
        Self {
            feature_programs: resolve_queue_programs(&settings.ffmpeg_versions, exe_dir),
        }
    }

    /// 直接由功能表构造（测试/兼容）。
    pub fn from_programs(feature_programs: FeatureProgramsTable) -> Self {
        Self { feature_programs }
    }

    /// 某功能对应阶段的进程显示名（路径字符串经 `format_process_name`）。
    pub fn program_display(&self, feature: FfmpegFeature, stage: CommandStage) -> String {
        let programs = self.feature_programs.get(feature);
        let program = if stage == CommandStage::ProbeDuration {
            &programs.ffprobe
        } else {
            &programs.ffmpeg
        };
        format_process_name(&program.to_string_lossy())
    }
}

impl Default for CommandSettings {
    fn default() -> Self {
        Self::from_programs(FeatureProgramsTable::all_same("ffmpeg", "ffprobe"))
    }
}

/// 当前可执行文件目录（解析程序路径的搜索起点；不可用时为空路径）。
fn current_exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .unwrap_or_default()
}

/// 队列接线句柄：持有引擎命令发送端与共享快照，可克隆给后台线程/UI。
#[derive(Clone)]
pub struct QueueWiring {
    command_tx: Sender<QueueCommand>,
    /// 当前队列摘要（共享只读；事件转发线程整批替换，`snapshot_shared` 只克隆 Arc）。
    snapshot: Arc<Mutex<Arc<[TaskSummary]>>>,
    switches: QueueRuntimeSwitches,
    /// 退出前保存的同步等待槽（`SaveQueueNow` → `QueueSaved`）。
    save_slot: Arc<SaveSlot>,
}

/// 退出前保存的同步等待槽：UI 线程发 `SaveQueueNow` 后阻塞等待引擎应答。
///
/// 事件转发线程收到 `QueueEvent::QueueSaved` 时写入结果并唤醒等待者；
/// `save_now` 用 [`SAVE_QUEUE_TIMEOUT`] 兜底，避免引擎已退出时永久阻塞。
#[derive(Default)]
struct SaveSlot {
    outcome: Mutex<Option<Result<(), String>>>,
    ready: Condvar,
}

impl SaveSlot {
    /// 清空上一轮结果（每次保存前调用，避免读到旧应答）。
    fn reset(&self) {
        if let Ok(mut guard) = self.outcome.lock() {
            *guard = None;
        }
    }

    /// 事件转发线程调用：写入保存结果并唤醒等待者。
    fn complete(&self, outcome: Result<(), String>) {
        if let Ok(mut guard) = self.outcome.lock() {
            *guard = Some(outcome);
            self.ready.notify_all();
        }
    }

    /// 等待保存结果；超时返回 `None`。
    fn wait(&self, timeout: Duration) -> Option<Result<(), String>> {
        let deadline = Instant::now() + timeout;
        let mut guard = match self.outcome.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        loop {
            if let Some(outcome) = guard.take() {
                return Some(outcome);
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let waited = match self.ready.wait_timeout(guard, remaining) {
                Ok(waited) => waited,
                Err(poisoned) => poisoned.into_inner(),
            };
            guard = waited.0;
        }
    }
}

/// 队列运行时共享开关（桥/事件线程与设置重载共享）。
#[derive(Clone)]
pub(crate) struct QueueRuntimeSwitches {
    pub auto_start: Arc<AtomicBool>,
    pub refresh_interval_ms: Arc<AtomicUsize>,
    pub play_finished_sound: Arc<AtomicBool>,
    pub command_settings: Arc<RwLock<CommandSettings>>,
    pub log_keep: Arc<AtomicUsize>,
    pub log_performance: Arc<AtomicBool>,
    /// 最近一次已应用/已保存的编码队列自恢复开关（用于启动错误前缀与变更去重）。
    pub self_recovery_enabled: Arc<AtomicBool>,
}

impl QueueRuntimeSwitches {
    fn new(settings: &Settings) -> Self {
        Self {
            auto_start: Arc::new(AtomicBool::new(settings.queue.auto_start)),
            refresh_interval_ms: Arc::new(AtomicUsize::new(refresh_interval_ms(settings) as usize)),
            play_finished_sound: Arc::new(AtomicBool::new(settings.behavior.play_finished_sound)),
            command_settings: Arc::new(RwLock::new(CommandSettings::from_settings(
                settings,
                &current_exe_dir(),
            ))),
            log_keep: Arc::new(AtomicUsize::new(settings.queue.log_keep)),
            log_performance: Arc::new(AtomicBool::new(settings.queue.log_performance)),
            self_recovery_enabled: Arc::new(AtomicBool::new(settings.queue.self_recovery_enabled)),
        }
    }

    /// 应用设置重载到共享开关（引擎命令另行发送）。
    fn apply(&self, settings: &Settings) {
        self.auto_start
            .store(settings.queue.auto_start, Ordering::Relaxed);
        self.refresh_interval_ms
            .store(refresh_interval_ms(settings) as usize, Ordering::Relaxed);
        self.play_finished_sound
            .store(settings.behavior.play_finished_sound, Ordering::Relaxed);
        self.log_keep
            .store(settings.queue.log_keep, Ordering::Relaxed);
        self.log_performance
            .store(settings.queue.log_performance, Ordering::Relaxed);
        self.self_recovery_enabled
            .store(settings.queue.self_recovery_enabled, Ordering::Relaxed);
        if let Ok(mut command_settings) = self.command_settings.write() {
            *command_settings = CommandSettings::from_settings(settings, &current_exe_dir());
        }
    }
}

/// 3FUI 队列刷新间隔（5 档），越界回退默认 1000ms。
fn refresh_interval_ms(settings: &Settings) -> u64 {
    let value = settings.queue.refresh_interval_ms;
    if QUEUE_REFRESH_INTERVAL_OPTIONS_MS.contains(&value) {
        value
    } else {
        QUEUE_REFRESH_INTERVAL_OPTIONS_MS[2]
    }
}

/// 取出一个事件批：首条 + 已排队事件（保持通道顺序），批末由调用方统一 publish 一次。
fn drain_event_batch(rx: &Receiver<QueueEvent>, first: QueueEvent) -> Vec<QueueEvent> {
    let mut events = Vec::with_capacity(8);
    events.push(first);
    while let Ok(next) = rx.try_recv() {
        events.push(next);
    }
    events
}

/// UI 侧桥接需要的快照信息（引擎统计 + 任务列表）。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueueStats {
    /// 未处理任务数。
    pub pending: usize,
    /// 运行中/暂停任务数。
    pub running: usize,
    /// 已完成任务数。
    pub completed: usize,
    /// 错误任务数。
    pub errors: usize,
}

/// 队列接线启动结果。
pub struct QueueRuntime {
    /// 面板/命令 API（可克隆）。
    pub queue: QueueWiring,
    bridge: Arc<UiQueueBridge>,
    event_forwarder: Option<std::thread::JoinHandle<()>>,
    command_consumer: Option<std::thread::JoinHandle<()>>,
    consumer_stop: Option<Sender<()>>,
    finished_rx: Receiver<(usize, usize)>,
}

impl QueueRuntime {
    /// 启动队列引擎线程并接线 app 总线。
    ///
    /// 新解析接口（`resolve_queue_programs`）永不因“未找到/不可执行”失败，队列引擎
    /// 始终启动；返回 `Option` 仅为保持对外入口兼容（当前不存在其它致命启动错误）。
    /// 无可用 ffmpeg 时，任务/工具在启动子进程时按实际路径报错，设置页仍可配置版本。
    pub fn start(settings: &Settings, paths: &DataPaths, app_bus: &AppBus) -> Option<Self> {
        let exe_dir = current_exe_dir();
        let feature_programs = resolve_queue_programs(&settings.ffmpeg_versions, &exe_dir);

        // 启动恢复由引擎 `startup` 静默完成（v3 journal：加载/修复；旧格式不读取、
        // 归档失败保留原文件并广播 QueueLoadFailed），app 不提示「已恢复 N 个」。
        let config = build_engine_config(settings, paths, &feature_programs);
        let (command_tx, event_rx) = QueueEngine::start(config);
        let snapshot: Arc<Mutex<Arc<[TaskSummary]>>> =
            Arc::new(Mutex::new(Arc::from(Vec::<TaskSummary>::new())));
        let preset_store = PresetStore::new(paths.preset_dir.clone());
        let switches = QueueRuntimeSwitches::new(settings);
        let save_slot = Arc::new(SaveSlot::default());

        let queue = QueueWiring {
            command_tx: command_tx.clone(),
            snapshot: Arc::clone(&snapshot),
            switches: switches.clone(),
            save_slot: Arc::clone(&save_slot),
        };
        // UI 队列页桥：事件转发线程把 QueueEvent 同步进桥的缓存（日志/快照）。
        let bridge = Arc::new(UiQueueBridge::new(
            queue.clone(),
            app_bus.event_sender(),
            Arc::clone(&switches.log_keep),
            Arc::clone(&switches.log_performance),
        ));

        // 事件转发线程：QueueEvent → 桥缓存 + AppBus + 快照缓存。
        let (finished_tx, finished_rx) = crossbeam_channel::bounded(1);
        let event_tx = app_bus.event_sender();
        let forward_snapshot = Arc::clone(&snapshot);
        let forward_bridge = Arc::clone(&bridge);
        let forward_save_slot = Arc::clone(&save_slot);
        let sound_enabled = Arc::clone(&switches.play_finished_sound);
        let forward_self_recovery = Arc::clone(&switches.self_recovery_enabled);
        let event_forwarder = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-queue-events".to_owned())
            .spawn(move || {
                while let Ok(first) = event_rx.recv() {
                    // 事件批处理：收到首条后把已排队事件按顺序合并为一批，
                    // 批末只发布一次预构建 Arc 快照（N 条事件 → 1 次 publish）。
                    let events = drain_event_batch(&event_rx, first);
                    for event in events {
                        match &event {
                            QueueEvent::Finished { errors, completed } => {
                                let _ = finished_tx.send((*errors, *completed));
                            }
                            // 退出前立即保存的应答：唤醒 UI 线程(`QueueWiring::save_now`)。
                            QueueEvent::QueueSaved { error, .. } => {
                                forward_save_slot.complete(error.clone().map_or(Ok(()), Err));
                            }
                            // 3FUI 6.6.11 `FormMain_v6.vb:89-91`：启动恢复/关闭清理失败 →
                            // 标题「编码队列自恢复」，正文前缀随开关（恢复编码队列失败：/
                            // 删除编码队列缓存失败：）。引擎不阻塞启动；app 经 UiEventSink 弹
                            // 阻塞式 Critical 错误模态。
                            QueueEvent::QueueLoadFailed { path, error } => {
                                let enabled = forward_self_recovery.load(Ordering::Relaxed);
                                eprintln!(
                                    "[ffmpegfreeui-rs][错误] {}：{error}（{}）",
                                    if enabled {
                                        "恢复编码队列失败"
                                    } else {
                                        "删除编码队列缓存失败"
                                    },
                                    path.display()
                                );
                                if let Some(sink) = crate::ui_event_sink::ui_event_sink() {
                                    sink.push(queue_load_failed_ui_event(error, enabled));
                                }
                            }
                            // 运行期自恢复开关结果：成功给 Info 提示，删除缓存失败给警告模态。
                            QueueEvent::SelfRecoveryApplied { enabled, error } => {
                                match error {
                                    Some(error) => eprintln!(
                                        "[ffmpegfreeui-rs][警告] 编码队列自恢复{}失败：{error}",
                                        if *enabled { "开启" } else { "关闭" }
                                    ),
                                    None => eprintln!(
                                        "[ffmpegfreeui-rs][队列] 编码队列自恢复已{}",
                                        if *enabled { "开启" } else { "关闭" }
                                    ),
                                }
                                if let Some(sink) = crate::ui_event_sink::ui_event_sink() {
                                    sink.push(self_recovery_applied_ui_event(
                                        *enabled,
                                        error.as_deref(),
                                    ));
                                }
                            }
                            _ => {}
                        }
                        // 3FUI `检查全部完成提示`：按设置播放成功/错误提示音。
                        if let QueueEvent::BatchCompleted { has_error } = &event
                            && sound_enabled.load(Ordering::Relaxed)
                        {
                            play_completion_sound(*has_error);
                        }
                        // 先更新桥缓存/共享摘要，再发布队列共享快照：保证看到
                        // `QueueWiring::snapshot_shared()` 新值的调用方不会拿到旧桥摘要。
                        match &event {
                            QueueEvent::Snapshot(tasks) => {
                                let shared: Arc<[TaskSummary]> = Arc::from(tasks.clone());
                                forward_bridge.apply_snapshot_shared(Arc::clone(&shared));
                                if let Ok(mut guard) = forward_snapshot.lock() {
                                    *guard = shared;
                                }
                            }
                            _ => forward_bridge.apply_event(&event),
                        }
                        let _ = event_tx.send(AppEvent::Queue(event));
                    }
                    // 批末统一 publish：预构建 `Arc<QueueUiSnapshot>`（无 IO/无重复序列化）。
                    forward_bridge.publish_snapshot();
                }
            })
            .expect("创建队列事件转发线程失败");

        // 命令消费线程：AppCommand → QueueCommand / 面板补丁事件。
        let (consumer_stop, stop_rx) = crossbeam_channel::unbounded();
        let command_rx = app_bus.command_receiver();
        let consumer_queue_tx = command_tx.clone();
        let consumer_event_tx = app_bus.event_sender();
        let consumer_preset_store = preset_store.clone();
        let consumer_switches = switches.clone();
        let command_consumer = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-queue-commands".to_owned())
            .spawn(move || {
                loop {
                    crossbeam_channel::select! {
                        recv(command_rx) -> message => match message {
                            Ok(command) => handle_app_command(
                                command,
                                &consumer_queue_tx,
                                &consumer_event_tx,
                                &consumer_preset_store,
                                &consumer_switches,
                            ),
                            Err(_) => break,
                        },
                        recv(stop_rx) -> _ => break,
                    }
                }
            })
            .expect("创建队列命令消费线程失败");

        Some(Self {
            queue,
            bridge,
            event_forwarder: Some(event_forwarder),
            command_consumer: Some(command_consumer),
            consumer_stop: Some(consumer_stop),
            finished_rx,
        })
    }

    /// 队列页 UI 桥（main 在启动 UI 前 `install_bridge` 全局安装）。
    pub fn bridge(&self) -> Arc<UiQueueBridge> {
        Arc::clone(&self.bridge)
    }

    /// 退出语义：`ShutdownMode::WaitRunning`（不再调度、等运行任务自然结束 前行为）。
    ///
    /// 新退出流程**统一用 [`Self::shutdown_detach`]**（Detach 不改任务字段）
    /// 本方法保留给测试与明确需要 Stop/Wait 语义的调用方。
    #[allow(dead_code)] // 测试覆盖 Stop/Wait 语义；app 退出路径统一 Detach（复审 Important 2）
    pub fn shutdown(self, stop_running: bool) -> ShutdownSummary {
        let command = QueueCommand::Shutdown { stop_running };
        self.shutdown_with(command)
    }

    /// 退出语义：`ShutdownMode::Detach`（3FUI 默认退出语义）。
    ///
    /// 停止调度、停读管道、**不杀子进程**、立即保存队列（保留运行中状态与 `saved_process`），
    /// 下次启动由引擎按 PID starttime+boot_id 恢复为「断开」。
    pub fn shutdown_detach(self) -> ShutdownSummary {
        self.shutdown_with(QueueCommand::Detach)
    }

    /// 发送退出命令并回收转发/消费线程，等待 `Finished`（带超时）。
    fn shutdown_with(mut self, command: QueueCommand) -> ShutdownSummary {
        let _ = self.queue.command_tx.send(command);
        // 先停引擎命令入口（已发退出命令），再关闭桥 worker：停止后不再向引擎发布，
        // 也不阻塞退出（慢 IO 线程有界等待后分离）。
        self.bridge.shutdown_workers();
        let finished = self.finished_rx.recv_timeout(SHUTDOWN_TIMEOUT);
        if let Some(stop) = self.consumer_stop.take() {
            let _ = stop.send(());
        }
        if let Some(handle) = self.event_forwarder.take() {
            handle.join().ok();
        }
        if let Some(handle) = self.command_consumer.take() {
            handle.join().ok();
        }
        match finished {
            Ok((errors, completed)) => ShutdownSummary {
                errors,
                completed,
                timed_out: false,
            },
            Err(_) => ShutdownSummary {
                errors: 0,
                completed: 0,
                timed_out: true,
            },
        }
    }
}

/// 关闭结果。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ShutdownSummary {
    /// 错误任务数。
    pub errors: usize,
    /// 已完成任务数。
    pub completed: usize,
    /// 是否等待引擎退出超时（超时通常意味着仍有任务无法停止）。
    pub timed_out: bool,
}

#[allow(dead_code)] // 对外 API：UI/测试使用；bin target 未全部调用（保留供后续页面接线）
impl QueueWiring {
    /// 最新任务摘要共享快照：只克隆 `Arc`，不复制任务列表。
    pub fn snapshot_shared(&self) -> Arc<[TaskSummary]> {
        match self.snapshot.lock() {
            Ok(guard) => Arc::clone(&guard),
            Err(poisoned) => Arc::clone(&poisoned.into_inner()),
        }
    }

    /// 最新任务快照（兼容/测试克隆；内部基于 [`Self::snapshot_shared`] 复制列表）。
    pub fn snapshot(&self) -> Vec<TaskSummary> {
        self.snapshot_shared().iter().cloned().collect()
    }

    /// 队列统计（由快照派生）。
    pub fn stats(&self) -> QueueStats {
        let tasks = self.snapshot_shared();
        let mut stats = QueueStats::default();
        for task in tasks.iter() {
            match task.state {
                TaskState::Pending => stats.pending += 1,
                TaskState::Running | TaskState::Paused => stats.running += 1,
                TaskState::Completed => stats.completed += 1,
                TaskState::Error => stats.errors += 1,
                _ => {}
            }
        }
        stats
    }

    /// 是否存在运行中/已暂停任务（3FUI `获取进行中任务数量`；退出判断用）。
    ///
    /// 断开任务状态沿用「正在处理/已暂停」，同样计入（与 3FUI 一致）。
    pub fn has_running_or_paused(&self) -> bool {
        self.snapshot_shared()
            .iter()
            .any(|task| matches!(task.state, TaskState::Running | TaskState::Paused))
    }

    /// 兼容旧名：等价 [`Self::has_running_or_paused`]。
    pub fn has_running_tasks(&self) -> bool {
        self.has_running_or_paused()
    }

    /// 退出前立即保存队列（`QueueBridge::save_queue_before_quit` 覆写用）。
    pub fn save_now(&self) -> Result<(), String> {
        self.save_slot.reset();
        if self.command_tx.send(QueueCommand::SaveQueueNow).is_err() {
            return Err("队列引擎已退出，无法保存编码队列".to_owned());
        }
        match self.save_slot.wait(SAVE_QUEUE_TIMEOUT) {
            Some(outcome) => outcome,
            None => Err("等待保存编码队列结果超时".to_owned()),
        }
    }

    /// 直接发送引擎命令（高级用法；UI 优先用下面的语义化方法）。
    pub fn send(&self, command: QueueCommand) {
        let _ = self.command_tx.send(command);
    }

    /// 命令行/查看参数展示所需的设置快照。
    pub fn command_settings(&self) -> CommandSettings {
        self.switches
            .command_settings
            .read()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// 开始任务。
    pub fn start_tasks(&self, ids: &[String]) {
        self.send(QueueCommand::Start(to_task_ids(ids)));
    }

    /// 暂停任务。
    pub fn pause_tasks(&self, ids: &[String]) {
        self.send(QueueCommand::Pause(to_task_ids(ids)));
    }

    /// 恢复任务。
    pub fn resume_tasks(&self, ids: &[String]) {
        self.send(QueueCommand::Resume(to_task_ids(ids)));
    }

    /// 停止任务（停止后不会被自动重启）。
    pub fn stop_tasks(&self, ids: &[String]) {
        self.send(QueueCommand::Stop(to_task_ids(ids)));
    }

    /// 移除任务。
    pub fn remove_tasks(&self, ids: &[String]) {
        self.send(QueueCommand::Remove(to_task_ids(ids)));
    }

    /// 重置任务。
    pub fn reset_tasks(&self, ids: &[String]) {
        self.send(QueueCommand::Reset(to_task_ids(ids)));
    }

    /// 重命名任务（3FUI 标签编辑允许空名）。
    pub fn rename_task(&self, id: &str, name: impl Into<String>) {
        self.send(QueueCommand::Rename {
            id: TaskId::from_string(id),
            name: name.into(),
        });
    }

    /// 取消指定任务的自动开始。
    pub fn cancel_auto_start(&self, ids: &[String]) {
        self.send(QueueCommand::CancelAutoStart(to_task_ids(ids)));
    }

    /// 允许/禁止单个任务的自动开始（可重新启用）。
    pub fn set_task_auto_start(&self, id: &str, enabled: bool) {
        self.send(QueueCommand::SetTaskAutoStart {
            id: TaskId::from_string(id),
            enabled,
        });
    }

    /// 用参数面板预设覆盖选中的未处理任务（3FUI `修改预设任务核心`）。
    pub fn apply_preset_tasks(&self, ids: &[String], preset: PresetV6) {
        self.send(QueueCommand::ApplyPreset {
            ids: to_task_ids(ids),
            preset: Box::new(preset),
        });
    }

    /// 上移任务。
    pub fn move_up(&self, id: &str) {
        self.send(QueueCommand::MoveUp(TaskId::from_string(id)));
    }

    /// 下移任务。
    pub fn move_down(&self, id: &str) {
        self.send(QueueCommand::MoveDown(TaskId::from_string(id)));
    }

    /// 按完整 id 顺序重排队列（3FUI `重新排序`；运行中任务位置不得变化）。
    pub fn reorder(&self, ordered_ids: &[String]) {
        self.send(QueueCommand::Reorder(to_task_ids(ordered_ids)));
    }

    /// 把 UI 的「拖到 to_index」转换成完整顺序的引擎重排命令。
    pub fn reorder_to_index(&self, id: &str, to_index: usize) {
        let mut ids: Vec<String> = self
            .snapshot_shared()
            .iter()
            .map(|task| task.id.as_str().to_owned())
            .collect();
        if let Some(current) = ids.iter().position(|existing| existing == id) {
            let id = ids.remove(current);
            let index = to_index.min(ids.len());
            ids.insert(index, id);
            self.reorder(&ids);
        }
    }

    /// 设置全局自动开始并批量应用到未处理/已停止任务（3FUI `应用自动开始任务设置`）。
    pub fn set_auto_start(&self, enabled: bool) {
        self.switches.auto_start.store(enabled, Ordering::Relaxed);
        self.send(QueueCommand::SetAutoStart(enabled));
    }

    /// 运行时设置重载：更新桥共享开关并下发引擎命令。
    ///
    /// 设置页保存成功后经 `UiQueueBridge::reload_settings`（`QueueBridge` 全局桥）调用，
    /// 即时生效、无需重启引擎。
    pub fn reload_settings(&self, settings: &Settings) {
        let previous_self_recovery = self.switches.self_recovery_enabled.load(Ordering::Relaxed);
        self.switches.apply(settings);
        let feature_programs =
            resolve_queue_programs(&settings.ffmpeg_versions, &current_exe_dir());
        self.send(QueueCommand::ReloadSettings(Box::new(RuntimeSettings {
            concurrency_setting: settings.queue.concurrency.saturating_sub(1),
            auto_start: settings.queue.auto_start,
            log_keep: settings.queue.log_keep,
            progress_log_keep: settings.queue.progress_log_keep,
            failed_output_delete: settings.behavior.failed_output_delete,
            feature_programs,
            affinity_cores: settings.queue.processor_affinity_cores(),
            task_name_obfuscation: settings.behavior.task_name_obfuscation,
        })));
        // 自恢复开关只在值变化时下发（避免每次保存都触发重建/删除缓存）。
        if previous_self_recovery != settings.queue.self_recovery_enabled {
            self.send(QueueCommand::SetSelfRecovery(
                settings.queue.self_recovery_enabled,
            ));
        }
    }

    /// 添加预设任务（输出为空时引擎按预设自动命名）。
    pub fn add_preset_task(
        &self,
        name: impl Into<String>,
        input: PathBuf,
        preset: PresetV6,
        allow_auto_start: bool,
    ) {
        let name = name.into();
        let effective_auto_start =
            allow_auto_start && self.switches.auto_start.load(Ordering::Relaxed);
        self.send(QueueCommand::AddPreset {
            name,
            input,
            output: PathBuf::new(),
            output_auto_named: false,
            preset: Box::new(preset),
            allow_auto_start: effective_auto_start,
        });
    }

    /// 批量添加共享同一预设快照的任务（一次引擎命令、一次发布、一次自动调度）。
    pub fn add_preset_batch(
        &self,
        specs: Vec<BatchPresetSpec>,
        preset: Arc<PresetV6>,
        allow_auto_start: bool,
        request_id: u64,
    ) -> bool {
        self.command_tx
            .send(QueueCommand::AddPresetBatch {
                specs,
                preset,
                allow_auto_start,
                request_id,
            })
            .is_ok()
    }

    /// 立即下发自恢复开关（`QueueBridge::set_self_recovery` 覆写用）。
    pub fn set_self_recovery(&self, enabled: bool) {
        self.switches
            .self_recovery_enabled
            .store(enabled, Ordering::Relaxed);
        self.send(QueueCommand::SetSelfRecovery(enabled));
    }

    /// 添加现成命令行任务。
    pub fn add_command_line_task(
        &self,
        name: impl Into<String>,
        argv: Vec<String>,
        allow_auto_start: bool,
    ) {
        self.add_command_line_task_with_paths(
            name,
            PathBuf::new(),
            PathBuf::new(),
            argv,
            allow_auto_start,
        );
    }

    /// 添加指定 FFmpeg 功能的命令行任务（旧入口默认主要编码任务）。
    pub fn add_command_line_task_for_feature(
        &self,
        feature: FfmpegFeature,
        name: impl Into<String>,
        argv: Vec<String>,
        allow_auto_start: bool,
    ) {
        self.add_command_line_task_with_paths_for_feature(
            feature,
            name,
            PathBuf::new(),
            PathBuf::new(),
            argv,
            allow_auto_start,
        );
    }

    /// 添加现成命令行任务（携带输入/输出路径，供集成工具任务展示/定位/复制）。
    pub fn add_command_line_task_with_paths(
        &self,
        name: impl Into<String>,
        input: PathBuf,
        output: PathBuf,
        argv: Vec<String>,
        allow_auto_start: bool,
    ) {
        self.add_command_line_task_with_paths_for_feature(
            FfmpegFeature::PrimaryEncode,
            name,
            input,
            output,
            argv,
            allow_auto_start,
        );
    }

    /// 添加指定 FFmpeg 功能、携带输入/输出路径的命令行任务。
    pub fn add_command_line_task_with_paths_for_feature(
        &self,
        feature: FfmpegFeature,
        name: impl Into<String>,
        input: PathBuf,
        output: PathBuf,
        argv: Vec<String>,
        allow_auto_start: bool,
    ) {
        let name = name.into();
        let effective_auto_start =
            allow_auto_start && self.switches.auto_start.load(Ordering::Relaxed);
        self.send(QueueCommand::AddCommandLine {
            name,
            input,
            output,
            argv,
            feature,
            allow_auto_start: effective_auto_start,
        });
    }

    /// 复制任务命令行文本（供 UI「复制命令行」；`None` 表示无法重建）。
    pub fn command_line_text(&self, id: &str) -> Option<String> {
        let summary = self
            .snapshot_shared()
            .iter()
            .find(|task| task.id.as_str() == id)
            .cloned()?;
        let text = task_command_text(&summary, &self.command_settings());
        (!text.is_empty()).then_some(text)
    }
}

/// 按 3FUI `获取任务执行命令行文本` 生成一个任务的「实际命令行」：
///
/// - 已有步骤：直接用步骤快照（引擎已按实际进程名填充，未启动步骤按当前设置生成）；
/// - 预设任务：按当前输入/输出实时生成阶段化命令行（输出未分配时按预设计算）；
///   与参数面板命令行模板共用 `generate_preview_plan`（分段任务显示扫描/分段/合并
///   阶段模板与占位符，冲突或关闭分段时回退普通 `generate_plan`）；
/// - 命令行任务：进程名（设置）+ argv。
pub fn task_command_text(summary: &TaskSummary, settings: &CommandSettings) -> String {
    if !summary.step_commands.is_empty() {
        return summary.step_commands.join("\n");
    }
    if let Some(preset) = summary.preset.as_ref() {
        let output = if summary.output.as_os_str().is_empty() {
            ffmpegfreeui_rs_core::command::output::compute_output_path(
                preset,
                &summary.input,
                &std::collections::HashSet::new(),
                std::time::SystemTime::now(),
            )
        } else {
            summary.output.clone()
        };
        let plan = generate_preview_plan(preset, &summary.input, &output, None, "");
        let lines: Vec<String> = plan
            .stages
            .iter()
            .map(|stage| {
                format_actual_command(settings, summary.feature, stage.stage, &stage.display)
            })
            .collect();
        return lines.join("\n");
    }
    if let Some(argv) = summary.command_line_args.as_ref() {
        let display = ffmpegfreeui_rs_core::queue::display_argv(argv);
        return format_actual_command(
            settings,
            summary.feature,
            CommandStage::NormalSingle,
            &display,
        );
    }
    String::new()
}

/// 3FUI `格式化实际执行命令行`：进程显示名 + 实际参数文本。
fn format_actual_command(
    settings: &CommandSettings,
    feature: FfmpegFeature,
    stage: CommandStage,
    display: &str,
) -> String {
    let program = settings.program_display(feature, stage);
    let args = display.trim();
    if args.is_empty() {
        program
    } else {
        format!("{program} {args}")
    }
}

fn to_task_ids(ids: &[String]) -> Vec<TaskId> {
    ids.iter().map(TaskId::from_string).collect()
}

/// 构造引擎配置（settings → EngineConfig）。
fn build_engine_config(
    settings: &Settings,
    paths: &DataPaths,
    feature_programs: &FeatureProgramsTable,
) -> EngineConfig {
    let mut config = EngineConfig::new(
        platform_runner(),
        platform_feature_planner(feature_programs.clone()),
        paths.clone(),
    );
    // 断开任务身份校验端口：Windows 用 PID + 进程创建时间 + 系统启动标识；
    // 其它平台沿用 core 默认实现（Linux `/proc` + `kill`；macOS 等不支持平台恢复时按
    // 「已停止」处理）——注入不改变既有行为。
    // 处理器核心绑定也走同一端口（Windows `SetProcessAffinityMask` / Linux `sched_setaffinity`）。
    config = config.with_process_control(platform_process_control());
    // 回收站端口：Windows 用 shell `SHFileOperationW(FOF_ALLOWUNDO)`（
    // 不注入时「删除到回收站」会退化为永久删除）；Linux 留空由 core 用 `gio trash`。
    #[cfg(windows)]
    {
        config = config.with_recycle(std::sync::Arc::new(|path: &std::path::Path| {
            ffmpegfreeui_rs_platform::paths::recycle_to_trash(path)
        }));
    }
    config = config.with_feature_programs(feature_programs.clone());
    // 3FUI 并发是「索引式」：引擎上限 = clamp（设置 + 1, 1, 10）；
    // ffmpegfreeui-rs settings 存的是实际并发数，这里反推为索引值。
    config.concurrency_setting = settings.queue.concurrency.saturating_sub(1);
    config.auto_start = settings.queue.auto_start;
    config.log_keep = settings.queue.log_keep;
    config.progress_log_keep = settings.queue.progress_log_keep;
    // 引擎内部泵间隔固定为短周期（输出排空/调度响应），UI 刷新节奏由设置决定。
    config.tick = Duration::from_millis(20);
    config.stop_grace = Duration::from_secs(2);
    config.failed_output_delete = settings.behavior.failed_output_delete;
    config.self_recovery_enabled = settings.queue.self_recovery_enabled;
    // 3FUI 性能调度/功能设定：处理器核心（下次子进程启动生效）与任务名称混淆（入队时生效）。
    config.affinity_cores = settings.queue.processor_affinity_cores();
    config.task_name_obfuscation = settings.behavior.task_name_obfuscation;
    config
}

/// 消费一条 `AppCommand`。
fn handle_app_command(
    command: crate::bus::AppCommand,
    queue_tx: &Sender<QueueCommand>,
    event_tx: &Sender<AppEvent>,
    preset_store: &PresetStore,
    switches: &QueueRuntimeSwitches,
) {
    use crate::bus::AppCommand;
    match command {
        AppCommand::HandleStartupArgs(args) => {
            let warnings = handle_startup_args(&args, queue_tx, event_tx, preset_store, switches);
            for warning in warnings {
                let _ = event_tx.send(AppEvent::Notice {
                    level: NoticeLevel::Warning,
                    message: warning,
                });
            }
        }
        AppCommand::ReloadSettings => {
            // 设置页保存成功后由 UI 直接经 `QueueBridge::reload_settings` →
            // `QueueWiring::reload_settings` 下发（不需要设置内容走 AppCommand 通道）；
            // 此分支保留给后台/测试触发方，当前无携带设置的语义。
        }
        AppCommand::Shutdown => {
            //  复审：app 退出统一 Detach（3FUI 默认不停止运行中任务）
            // 绝不走 `Shutdown{stop_running:true}` 杀任务路径；保留 Detach 作为兜底映射。
            let _ = queue_tx.send(QueueCommand::Detach);
        }
    }
}

/// 3FUI 6.6.11 `FormMain_v6.vb:89-91` 启动错误 Critical 模态事件：
/// 标题逐字「编码队列自恢复」；启用时正文「恢复编码队列失败：{err}」，
/// 关闭清理缓存失败时正文「删除编码队列缓存失败：{err}」。
///
/// 引擎 `QueueLoadFailed.path` 用于日志；模态正文与 3FUI `ExOverlayMsgBox` 一致（只用异常消息）。
fn queue_load_failed_ui_event(
    error: &str,
    self_recovery_enabled: bool,
) -> ffmpegfreeui_rs_ui::events::AppUiEvent {
    let prefix = if self_recovery_enabled {
        "恢复编码队列失败："
    } else {
        "删除编码队列缓存失败："
    };
    ffmpegfreeui_rs_ui::events::AppUiEvent::ShowErrorDialog {
        title: "编码队列自恢复".to_owned(),
        message: format!("{prefix}{error}"),
    }
}

/// 运行期自恢复开关的结果提示/警告模态（3FUI 设置页 `应用自恢复设置` +
/// `Form_v6_设置_编码队列自恢复.vb` 的清理失败提示）。
fn self_recovery_applied_ui_event(
    enabled: bool,
    error: Option<&str>,
) -> ffmpegfreeui_rs_ui::events::AppUiEvent {
    use ffmpegfreeui_rs_ui::events::{AppUiEvent, UiNoticeLevel};

    match (enabled, error) {
        (false, Some(error)) => AppUiEvent::ShowErrorDialog {
            title: "编码队列自恢复".to_owned(),
            message: format!("自恢复已关闭，但部分缓存文件未能删除。\n{error}"),
        },
        (true, Some(error)) => AppUiEvent::ShowErrorDialog {
            title: "编码队列自恢复".to_owned(),
            message: format!("开启编码队列自恢复失败：{error}"),
        },
        (false, None) => AppUiEvent::Notice {
            level: UiNoticeLevel::Info,
            text: "已关闭编码队列自恢复并删除队列缓存；当前内存队列仍保留。".to_owned(),
        },
        (true, None) => AppUiEvent::Notice {
            level: UiNoticeLevel::Info,
            text: "已开启编码队列自恢复，将从当前队列重建恢复缓存。".to_owned(),
        },
    }
}

/// `AppCommand::Shutdown` 是 bus.rs 的预留接口变体： 复审后 app 退出**统一 Detach**
/// 不再发送该命令（避免误走停任务路径）。此构造仅用于保持枚举变体在二进制 crate 中可达，
/// 不产生运行时副作用、不被调用。
#[allow(dead_code)]
fn reserved_app_shutdown_command() -> crate::bus::AppCommand {
    crate::bus::AppCommand::Shutdown
}

/// 启动参数 → 队列命令 + 面板补丁事件；返回警告文本列表。
fn handle_startup_args(
    args: &StartupArgs,
    queue_tx: &Sender<QueueCommand>,
    event_tx: &Sender<AppEvent>,
    preset_store: &PresetStore,
    switches: &QueueRuntimeSwitches,
) -> Vec<String> {
    let mut warnings: Vec<String> = Vec::new();
    if let Some(request) = args.queue_request() {
        match request {
            StartupRequest::CommandLine { argv, task_name } => {
                let name = task_name.unwrap_or_else(|| format!("命令行任务 {}", argv.len()));
                let allow_auto_start = switches.auto_start.load(Ordering::Relaxed);
                let _ = queue_tx.send(QueueCommand::AddCommandLine {
                    name,
                    input: PathBuf::new(),
                    output: PathBuf::new(),
                    argv,
                    feature: FfmpegFeature::PrimaryEncode,
                    allow_auto_start,
                });
            }
            StartupRequest::PresetTask {
                input,
                preset,
                in_point,
                out_point,
                clip_edit_method,
            } => match resolve_preset(&preset, preset_store) {
                Ok(mut preset_data) => {
                    if in_point.is_some() || out_point.is_some() {
                        preset_data.clip_start = in_point.clone().unwrap_or_default();
                        preset_data.clip_end = out_point.clone().unwrap_or_default();
                        preset_data.clip_method = clip_edit_method
                            .unwrap_or(ffmpegfreeui_rs_core::preset::EditMethod::Rough);
                    }
                    let name = preset.clone();
                    let _ = queue_tx.send(QueueCommand::AddPreset {
                        name,
                        input,
                        // 启动参数没有输出路径：必须声明「自动命名」，由引擎按预设的
                        // 输出容器/命名规则计算（3FUI `计算输出位置`）。
                        // 旧实现用 `PathBuf::new() + output_auto_named:false`，导致任务以
                        // 空输出参数启动、ffmpeg 立即失败。
                        output: PathBuf::new(),
                        output_auto_named: true,
                        preset: Box::new(preset_data),
                        allow_auto_start: switches.auto_start.load(Ordering::Relaxed),
                    });
                }
                Err(error) => warnings.push(error),
            },
        }
    }
    if let Some(patch) = args.panel_patch() {
        let _ = event_tx.send(AppEvent::PanelPatch(patch));
    }
    warnings
}

/// 播放整批任务结束提示音（Windows 系统事件音；Linux freedesktop best-effort）。
#[cfg(windows)]
fn play_completion_sound(has_error: bool) {
    ffmpegfreeui_rs_platform::sound::play_completion(has_error);
}

/// 播放批次完成/失败提示音（Linux：freedesktop 声音主题）。
///
/// 3FUI 用内嵌 `完成.wav` / `错误.wav`；本移植使用 freedesktop 声音主题的对应音效，
/// 找不到命令/音效时 no-op（并记录调试日志），不阻塞 UI。
#[cfg(not(windows))]
fn play_completion_sound(has_error: bool) {
    use std::process::{Command, Stdio};
    const SUCCESS: &[&str] = &[
        "/usr/share/sounds/freedesktop/stereo/complete.oga",
        "/usr/share/sounds/freedesktop/stereo/complete.wav",
        "/usr/share/sounds/gnome/default/alerts/glass.ogg",
    ];
    const ERROR: &[&str] = &[
        "/usr/share/sounds/freedesktop/stereo/dialog-error.oga",
        "/usr/share/sounds/freedesktop/stereo/dialog-error.wav",
        "/usr/share/sounds/gnome/default/alerts/drip.ogg",
    ];
    let candidates = if has_error { ERROR } else { SUCCESS };
    let Some(sound) = candidates.iter().find(|path| Path::new(path).is_file()) else {
        eprintln!("[ffmpegfreeui-rs][队列] 未找到系统提示音音效，已跳过结束提示音");
        return;
    };
    for program in ["paplay", "aplay"] {
        match Command::new(program)
            .arg(*sound)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        {
            Ok(mut child) => {
                // 后台收尸，避免提示音播放进程成为僵尸。
                let _ = std::thread::Builder::new()
                    .name("ffmpegfreeui-rs-sound-reaper".to_owned())
                    .spawn(move || {
                        let _ = child.wait();
                    });
                return;
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return,
        }
    }
}

/// 解析启动参数中的预设：文件路径、开发者内置预设名、用户/社区预设名。
fn resolve_preset(spec: &str, store: &PresetStore) -> Result<PresetV6, String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err("启动参数中的预设名为空".to_owned());
    }
    let path = Path::new(spec);
    if path.is_file() {
        return ffmpegfreeui_rs_core::preset::io::PresetIo::load_file(path)
            .map_err(|error| format!("读取预设文件失败：{error}"));
    }
    if let Some((_, preset)) = builtin_presets()
        .into_iter()
        .find(|(name, _)| *name == spec)
    {
        return Ok(preset);
    }
    store
        .load(spec)
        .map_err(|error: PresetError| format!("加载预设「{spec}」失败：{error}"))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::cli::parse_startup_args;
    use ffmpegfreeui_rs_core::ffmpeg::{FeatureProgramsTable, FfmpegFeature};
    use ffmpegfreeui_rs_core::preset::{
        AttachmentItem, AttachmentType, ChapterOption, ChapterSource, EditMethod, MetadataItem,
        QualityControlMode, VideoEncoderType,
    };
    use ffmpegfreeui_rs_core::probe::{MediaInfo, parse_media_info_json};
    use ffmpegfreeui_rs_core::queue::{
        JournalLoad, QueueEvent as CoreQueueEvent, cache, load_journal,
    };
    use ffmpegfreeui_rs_core::settings::Settings;

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("系统时间")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-app-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).expect("创建临时数据目录");
        root
    }

    fn test_settings() -> Settings {
        let mut settings = Settings::default();
        settings.queue.auto_start = false;
        settings.queue.refresh_interval_ms = 200;
        settings
    }

    fn wait_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            if predicate() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        predicate()
    }

    /// 关闭自恢复应删除的全部缓存路径：主队列、备份与两个历史旧 pending 位置。
    ///
    /// 删除由 Writer 线程按主文件 → 备份 → 旧 pending 顺序逐个执行；测试必须等待
    /// **全部缓存**消失后再断言，不能只看主/备份消失（否则会与后续 pending 删除竞态）。
    fn self_recovery_cache_paths(paths: &DataPaths) -> Vec<PathBuf> {
        let queue_path = ffmpegfreeui_rs_core::queue::queue_file_path(paths);
        let mut all = vec![
            queue_path.clone(),
            ffmpegfreeui_rs_core::queue::queue_backup_path(&queue_path),
        ];
        all.extend(cache::legacy_pending_cache_paths(paths));
        all
    }

    /// 需要本机 ffmpeg 可解析；解析失败时跳过（CI 无声环境）。
    fn can_start() -> bool {
        let table =
            resolve_queue_programs(&Settings::default().ffmpeg_versions, &current_exe_dir());
        let primary = table.get(FfmpegFeature::PrimaryEncode);
        primary.ffmpeg.is_absolute()
            && primary.ffmpeg.is_file()
            && primary.ffprobe.is_absolute()
            && primary.ffprobe.is_file()
    }

    /// 引擎配置必须注入平台进程控制端口：Windows 用 PID+创建时间+启动标识；其它平台保持默认。
    #[test]
    fn build_engine_config_injects_platform_process_control() {
        let root = temp_root("process-control");
        let paths = DataPaths::from_root(&root);
        let settings = test_settings();
        let table = FeatureProgramsTable::all_same("ffmpeg", "ffprobe");
        let config = build_engine_config(&settings, &paths, &table);
        assert_eq!(
            config.feature_programs, table,
            "引擎配置必须持有按功能解析出的程序表"
        );
        assert_eq!(
            config.process_control.supported(),
            cfg!(any(windows, target_os = "linux")),
            "平台进程控制能力应与平台实现一致"
        );
        // Linux：注入的实现仍能读取自身进程身份（既有行为未被破坏）。
        #[cfg(target_os = "linux")]
        {
            let identity = config
                .process_control
                .identity(std::process::id())
                .expect("Linux 下自身进程身份必须可读");
            assert!(identity.start_ticks > 0, "starttime 必须为正");
            assert!(!identity.boot_id.is_empty(), "boot_id 必须非空");
        }
        // Windows 必须注入原生回收站实现，否则「删除到回收站」退化为永久删除。
        assert_eq!(
            config.recycle.is_some(),
            cfg!(windows),
            "回收站端口应由平台注入（Windows）或留空（Linux 用 gio trash）"
        );
        // 处理器核心绑定必须走平台端口（不再由 core spawn taskset）。
        assert_eq!(
            config.process_control.supports_affinity(),
            cfg!(any(windows, target_os = "linux")),
            "亲和性能力应与平台实现一致"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn startup_args_resolve_builtin_preset_and_clip_points() {
        let root = temp_root("startup-builtin");
        let paths = DataPaths::from_root(&root);
        let store = PresetStore::new(paths.preset_dir.clone());
        let args = parse_startup_args(&[
            "-i".to_owned(),
            "/videos/in.mp4".to_owned(),
            "--preset-file".to_owned(),
            "RTX50 AV1".to_owned(),
            "--in-point".to_owned(),
            "00:00:02".to_owned(),
            "--out-point".to_owned(),
            "00:00:08".to_owned(),
        ]);
        let request = args.queue_request().expect("队列请求");
        match request {
            StartupRequest::PresetTask {
                preset,
                in_point,
                out_point,
                clip_edit_method,
                ..
            } => {
                assert_eq!(preset, "RTX50 AV1");
                assert_eq!(in_point.as_deref(), Some("00:00:02"));
                assert_eq!(out_point.as_deref(), Some("00:00:08"));
                assert!(clip_edit_method.is_some());
            }
            other => panic!("意外的启动请求：{other:?}"),
        }
        // 内置预设可解析；未知预设报中文错误
        assert!(resolve_preset("RTX50 AV1", &store).is_ok());
        assert!(
            resolve_preset("不存在的预设", &store)
                .expect_err("未知预设应报错")
                .contains("加载预设")
        );
        assert!(args.panel_patch().is_some());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn startup_command_line_becomes_queue_command() {
        let root = temp_root("startup-cmdline");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().ok();
        std::fs::create_dir_all(&paths.preset_dir).ok();
        let store = PresetStore::new(paths.preset_dir.clone());
        let (queue_tx, queue_rx) = crossbeam_channel::unbounded();
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let switches = QueueRuntimeSwitches::new(&{
            let mut settings = Settings::default();
            settings.queue.auto_start = false;
            settings
        });
        let args = parse_startup_args(&[
            "-ffmpeg".to_owned(),
            "ffmpeg".to_owned(),
            "-i".to_owned(),
            "in.mp4".to_owned(),
            "-c".to_owned(),
            "copy".to_owned(),
            "out.mkv".to_owned(),
        ]);
        let warnings = handle_startup_args(&args, &queue_tx, &event_tx, &store, &switches);
        assert!(warnings.is_empty());
        match queue_rx.recv_timeout(Duration::from_secs(1)) {
            Ok(QueueCommand::AddCommandLine { name, argv, .. }) => {
                assert!(!name.is_empty());
                assert_eq!(argv, vec!["-i", "in.mp4", "-c", "copy", "out.mkv"]);
            }
            other => panic!("期望 AddCommandLine，实际 {other:?}"),
        }
        assert!(event_rx.try_recv().is_err(), "无入出点时不发面板补丁");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn engine_wiring_adds_pending_task_and_shuts_down() {
        if !can_start() {
            eprintln!("跳过：本机未找到 ffmpeg，无法启动队列引擎");
            return;
        }
        let root = temp_root("engine-task");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let bus = AppBus::new();
        let settings = test_settings();
        let runtime = QueueRuntime::start(&settings, &paths, &bus).expect("启动队列引擎");
        let queue = runtime.queue.clone();
        queue.add_command_line_task("测试命令行任务", vec!["-version".to_owned()], false);
        assert!(
            wait_until(|| queue.snapshot().len() == 1, Duration::from_secs(3)),
            "任务未出现在快照中"
        );
        let summary = queue.snapshot()[0].clone();
        assert_eq!(summary.state, TaskState::Pending);
        assert_eq!(queue.stats().pending, 1);
        assert!(
            queue
                .command_line_text(summary.id.as_str())
                .expect("复制命令行")
                .contains("-version")
        );
        // 退出：无运行任务 → wait 模式（引擎以 v3 保存队列；不写旧 pending 缓存）。
        let shutdown = runtime.shutdown(false);
        assert!(!shutdown.timed_out, "等待引擎退出超时");
        match load_journal(&ffmpegfreeui_rs_core::queue::queue_file_path(&paths)) {
            JournalLoad::Loaded(loaded) => {
                let tasks = loaded.file.to_tasks();
                assert_eq!(tasks.len(), 1);
                assert_eq!(tasks[0].name, "测试命令行任务");
                assert_eq!(tasks[0].state, TaskState::Pending);
                assert!(!tasks[0].allow_auto_start);
            }
            other => panic!("等待模式退出应写出有效 v3 队列：{other:?}"),
        }
        for pending_path in cache::legacy_pending_cache_paths(&paths) {
            assert!(
                !pending_path.exists(),
                "不得写旧 pending 缓存：{}",
                pending_path.display()
            );
        }
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn engine_wiring_preserves_tool_task_paths() {
        if !can_start() {
            eprintln!("跳过：本机未找到 ffmpeg，无法启动队列引擎");
            return;
        }
        let root = temp_root("engine-tool-paths");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let bus = AppBus::new();
        let settings = test_settings();
        let runtime = QueueRuntime::start(&settings, &paths, &bus).expect("启动队列引擎");
        let queue = runtime.queue.clone();
        // 集成工具任务：入队必须携带输入/输出路径，供展示/定位/复制命令行。
        queue.add_command_line_task_with_paths(
            "混流任务 120000",
            PathBuf::from("/videos/a.mkv"),
            PathBuf::from("/videos/out.mkv"),
            vec!["-i".to_owned(), "a.mkv".to_owned()],
            false,
        );
        assert!(
            wait_until(|| queue.snapshot().len() == 1, Duration::from_secs(3)),
            "工具任务未出现在快照中"
        );
        let summary = queue.snapshot()[0].clone();
        assert_eq!(summary.name, "混流任务 120000");
        assert_eq!(summary.input, PathBuf::from("/videos/a.mkv"));
        assert_eq!(summary.output, PathBuf::from("/videos/out.mkv"));
        assert!(!summary.allow_auto_start, "混流任务不参与自动调度");
        let _ = runtime.shutdown(false);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn engine_wiring_consumes_startup_args_and_panel_patch() {
        if !can_start() {
            eprintln!("跳过：本机未找到 ffmpeg，无法启动队列引擎");
            return;
        }
        let root = temp_root("engine-startup");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let bus = AppBus::new();
        let settings = test_settings();
        let runtime = QueueRuntime::start(&settings, &paths, &bus).expect("启动队列引擎");
        let queue = runtime.queue.clone();
        let event_rx = bus.event_receiver();
        let startup = parse_startup_args(&[
            "-i".to_owned(),
            "/videos/in.mp4".to_owned(),
            "--preset-file".to_owned(),
            "RTX50 AV1".to_owned(),
            "--in-point".to_owned(),
            "1".to_owned(),
        ]);
        bus.send_command(crate::bus::AppCommand::HandleStartupArgs(startup));
        assert!(
            wait_until(|| queue.snapshot().len() == 1, Duration::from_secs(3)),
            "启动参数未生成任务"
        );
        // 事件流中应包含面板补丁与队列快照事件。
        let mut saw_patch = false;
        let mut saw_queue_event = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline && !(saw_patch && saw_queue_event) {
            match event_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(AppEvent::PanelPatch(_)) => saw_patch = true,
                Ok(AppEvent::Queue(_)) => saw_queue_event = true,
                Ok(_) => {}
                Err(_) => {}
            }
        }
        assert!(saw_patch, "未收到面板补丁事件");
        assert!(saw_queue_event, "未收到队列事件");
        let shutdown = runtime.shutdown(true);
        assert!(!shutdown.timed_out);
        std::fs::remove_dir_all(&root).ok();
    }

    /// 重命名、单任务自动开始重开、运行时设置重载（并发/自动开始/日志/失败清理）。
    #[test]
    fn engine_wiring_rename_auto_start_and_reload_settings() {
        if !can_start() {
            eprintln!("跳过：本机未找到 ffmpeg，无法启动队列引擎");
            return;
        }
        let root = temp_root("engine-reload");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let bus = AppBus::new();
        let runtime = QueueRuntime::start(&test_settings(), &paths, &bus).expect("启动队列引擎");
        let queue = runtime.queue.clone();
        queue.add_command_line_task("旧名称", vec!["-version".to_owned()], false);
        assert!(
            wait_until(|| queue.snapshot().len() == 1, Duration::from_secs(3)),
            "任务未出现"
        );
        let id = queue.snapshot()[0].id.as_str().to_owned();
        queue.rename_task(&id, "新名称");
        assert!(
            wait_until(
                || queue.snapshot()[0].name == "新名称",
                Duration::from_secs(3)
            ),
            "重命名未生效"
        );
        queue.set_task_auto_start(&id, true);
        assert!(
            wait_until(
                || queue.snapshot()[0].allow_auto_start,
                Duration::from_secs(3)
            ),
            "自动开始未重新启用"
        );
        let mut settings = Settings::default();
        settings.queue.auto_start = false;
        settings.queue.concurrency = 4;
        settings.queue.log_keep = 100;
        settings.behavior.failed_output_delete =
            ffmpegfreeui_rs_core::settings::FailedOutputDelete::Permanently;
        queue.reload_settings(&settings);
        assert!(
            wait_until(
                || !queue.snapshot()[0].allow_auto_start,
                Duration::from_secs(3)
            ),
            "设置重载未批量关闭未处理任务的自动开始"
        );
        let command_settings = queue.command_settings();
        assert_eq!(
            command_settings
                .feature_programs
                .get(FfmpegFeature::PrimaryEncode)
                .ffmpeg,
            resolve_queue_programs(&settings.ffmpeg_versions, &current_exe_dir())
                .get(FfmpegFeature::PrimaryEncode)
                .ffmpeg,
            "重载后命令设置与引擎使用同一功能表解析结果"
        );
        let shutdown = runtime.shutdown(true);
        assert!(!shutdown.timed_out, "引擎退出超时");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn engine_wiring_idle_shutdown_is_clean() {
        if !can_start() {
            eprintln!("跳过：本机未找到 ffmpeg，无法启动队列引擎");
            return;
        }
        let root = temp_root("engine-idle");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let bus = AppBus::new();
        let runtime = QueueRuntime::start(&test_settings(), &paths, &bus).expect("启动队列引擎");
        assert_eq!(runtime.queue.snapshot().len(), 0);
        let shutdown = runtime.shutdown(true);
        assert_eq!(shutdown.completed, 0);
        assert_eq!(shutdown.errors, 0);
        assert!(!shutdown.timed_out);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn runtime_switches_apply_settings_saved_from_settings_page() {
        // 设置页保存后 `QueueWiring::reload_settings` 会调用 `QueueRuntimeSwitches::apply`；
        // 这里直接验证桥接开关（队列页刷新间隔、日志缓冲上限、性能计数器、提示音）
        // 能被新设置即时更新（无需重启引擎）。
        let switches = QueueRuntimeSwitches::new(&Settings::default());
        assert_eq!(
            switches.refresh_interval_ms.load(Ordering::Relaxed),
            1000,
            "默认刷新速度 = 1s"
        );
        assert_eq!(switches.log_keep.load(Ordering::Relaxed), 500);
        assert!(switches.log_performance.load(Ordering::Relaxed));
        assert!(switches.play_finished_sound.load(Ordering::Relaxed));
        assert!(switches.auto_start.load(Ordering::Relaxed));

        let mut settings = Settings::default();
        settings.queue.refresh_interval_ms = 3000;
        settings.queue.log_keep = 0; // 不限制
        settings.queue.log_performance = false;
        settings.queue.auto_start = false;
        settings.behavior.play_finished_sound = false;
        switches.apply(&settings);

        assert_eq!(switches.refresh_interval_ms.load(Ordering::Relaxed), 3000);
        assert_eq!(switches.log_keep.load(Ordering::Relaxed), 0);
        assert!(!switches.log_performance.load(Ordering::Relaxed));
        assert!(!switches.play_finished_sound.load(Ordering::Relaxed));
        assert!(!switches.auto_start.load(Ordering::Relaxed));
        let command_settings = switches
            .command_settings
            .read()
            .expect("命令设置锁可用")
            .clone();
        assert_eq!(
            command_settings.feature_programs,
            resolve_queue_programs(&settings.ffmpeg_versions, &current_exe_dir())
        );

        // 非 3FUI 5 档的旧值回退默认 1000ms（队列页/桥的运行时语义一致）。
        settings.queue.refresh_interval_ms = 250;
        switches.apply(&settings);
        assert_eq!(switches.refresh_interval_ms.load(Ordering::Relaxed), 1000);
    }

    #[test]
    fn queue_events_are_forwarded_to_bus() {
        if !can_start() {
            eprintln!("跳过：本机未找到 ffmpeg，无法启动队列引擎");
            return;
        }
        let root = temp_root("engine-events");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let bus = AppBus::new();
        let runtime = QueueRuntime::start(&test_settings(), &paths, &bus).expect("启动队列引擎");
        let queue = runtime.queue.clone();
        let event_rx = bus.event_receiver();
        queue.add_command_line_task("事件任务", vec!["-version".to_owned()], false);
        let mut saw_event = false;
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while std::time::Instant::now() < deadline {
            match event_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(AppEvent::Queue(CoreQueueEvent::Snapshot(_))) => {
                    saw_event = true;
                    break;
                }
                Ok(_) => {}
                Err(_) => {}
            }
        }
        assert!(saw_event, "未转发队列快照事件到 AppBus");
        let _ = runtime.shutdown(true);
        std::fs::remove_dir_all(&root).ok();
    }

    // ---- ：启动静默恢复 / 退出前保存 / Detach / ffplay ----

    /// 测试子进程清理守卫：Drop 时尽力 `kill -9` 进程组（假 ffmpeg 的 pgid = pid）。
    #[cfg(unix)]
    struct ChildKiller {
        pid: u32,
        killed: std::cell::Cell<bool>,
    }

    #[cfg(unix)]
    impl ChildKiller {
        fn new(pid: u32) -> Self {
            Self {
                pid,
                killed: std::cell::Cell::new(false),
            }
        }

        fn kill(&self) {
            if self.killed.replace(true) {
                return;
            }
            let script = format!(
                "kill -9 -- -{pid} 2>/dev/null || kill -9 {pid} 2>/dev/null",
                pid = self.pid
            );
            let _ = std::process::Command::new("sh")
                .arg("-c")
                .arg(script)
                .status();
        }
    }

    #[cfg(unix)]
    impl Drop for ChildKiller {
        fn drop(&mut self) {
            self.kill();
        }
    }

    /// 进程是否仍存活：`/proc/<pid>/stat` 存在且状态非 `Z`（僵尸 = 已退出等待收尸）。
    ///
    /// Linux 上 detached 子进程的父进程是测试进程，被 kill 后会短暂成为僵尸直到测试进程退出；
    /// 因此「/proc 消失或僵尸」=「进程已终止」，比只看引擎状态更严格（复审要求）。
    #[cfg(unix)]
    fn process_alive(pid: u32) -> bool {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) else {
            return false;
        };
        let Some((_, after_comm)) = stat.rsplit_once(')') else {
            return false;
        };
        after_comm.split_whitespace().next().unwrap_or("?") != "Z"
    }

    /// 退出前立即保存（`SaveQueueNow` → `QueueSaved`）把队列写到 `QueueTasks.json`。
    #[test]
    fn save_now_persists_queue_file_before_quit() {
        if !can_start() {
            eprintln!("跳过：本机未找到 ffmpeg，无法启动队列引擎");
            return;
        }
        let root = temp_root("save-now");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let bus = AppBus::new();
        let runtime = QueueRuntime::start(&test_settings(), &paths, &bus).expect("启动队列引擎");
        let queue = runtime.queue.clone();
        queue.add_command_line_task("待保存任务", vec!["-version".to_owned()], false);
        assert!(
            wait_until(|| queue.snapshot().len() == 1, Duration::from_secs(3)),
            "任务未出现在快照中"
        );

        queue.save_now().expect("退出前保存队列应成功");

        match load_journal(&ffmpegfreeui_rs_core::queue::queue_file_path(&paths)) {
            JournalLoad::Loaded(loaded) => {
                let tasks = loaded.file.to_tasks();
                assert_eq!(tasks.len(), 1);
                assert_eq!(tasks[0].name, "待保存任务");
            }
            other => panic!("退出前保存应写出有效 v3 队列：{other:?}"),
        }
        let _ = runtime.shutdown(false);
        std::fs::remove_dir_all(&root).ok();
    }

    /// 坏 v3 队列文件在加载时归档为 `.corrupt-*`，归档成功后保存可重建。
    #[test]
    fn save_now_archives_corrupt_queue_file_and_rebuilds() {
        if !can_start() {
            eprintln!("跳过：本机未找到 ffmpeg，无法启动队列引擎");
            return;
        }
        let root = temp_root("save-now-archive");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let queue_path = ffmpegfreeui_rs_core::queue::persistence::queue_file_path(&paths);
        let broken = "3FUI Queue Journal v3\n{ 坏队列文件\n";
        std::fs::write(&queue_path, broken).expect("写坏 v3 队列文件");

        let bus = AppBus::new();
        let runtime = QueueRuntime::start(&test_settings(), &paths, &bus).expect("启动队列引擎");
        // 空队列且无待写变化：立即保存为空操作（不删除归档，也不凭空写文件）。
        runtime
            .queue
            .save_now()
            .expect("坏文件归档后空队列保存应成功");
        assert!(!queue_path.exists(), "归档后空队列无变化保存不应写新主文件");

        let archived: Vec<std::path::PathBuf> = std::fs::read_dir(&root)
            .expect("读取数据根目录")
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.contains(".corrupt-"))
            })
            .collect();
        assert!(
            !archived.is_empty(),
            "坏队列文件应归档为 .corrupt-*：{archived:?}"
        );
        assert!(
            archived
                .iter()
                .any(|path| std::fs::read_to_string(path).expect("读取归档文件") == broken),
            "归档必须保留原始数据：{archived:?}"
        );
        // 归档成功后首次 v3 保存可重建队列文件。
        runtime
            .queue
            .add_command_line_task("归档后任务", vec!["-version".to_owned()], false);
        assert!(
            wait_until(
                || runtime.queue.snapshot().len() == 1,
                Duration::from_secs(3)
            ),
            "任务未出现"
        );
        runtime
            .queue
            .save_now()
            .expect("归档后保存应成功并重建 v3 队列");
        match load_journal(&queue_path) {
            JournalLoad::Loaded(loaded) => {
                assert_eq!(loaded.file.tasks.len(), 1);
                assert_eq!(loaded.file.tasks[0].name, "归档后任务");
            }
            other => panic!("归档后保存应重建有效 v3 队列：{other:?}"),
        }
        let _ = runtime.shutdown(false);
        std::fs::remove_dir_all(&root).ok();
    }

    /// 坏文件无法归档（目录只读、rename 失败）时引擎暂停保存，退出前保存失败且不覆盖原文件。
    #[test]
    fn save_now_reports_unarchivable_corrupt_queue_and_keeps_original() {
        use std::os::unix::fs::PermissionsExt;

        if !can_start() {
            eprintln!("跳过：本机未找到 ffmpeg，无法启动队列引擎");
            return;
        }
        let root = temp_root("save-now-failure");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let queue_path = ffmpegfreeui_rs_core::queue::persistence::queue_file_path(&paths);
        let broken = "3FUI Queue Journal v3\n{ 坏队列文件\n";
        std::fs::write(&queue_path, broken).expect("写坏 v3 队列文件");
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o555))
            .expect("设置只读目录");

        let bus = AppBus::new();
        let runtime = QueueRuntime::start(&test_settings(), &paths, &bus).expect("启动队列引擎");
        let outcome = runtime.queue.save_now();
        // 先恢复权限，避免断言失败时留下只读目录。
        std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755))
            .expect("恢复目录权限");
        let error = outcome.expect_err("坏文件无法归档时保存必须失败");
        assert!(
            error.contains("原文件已保留") && error.contains("暂停保存"),
            "失败文本应来自引擎且可展示：{error}"
        );
        assert_eq!(
            std::fs::read_to_string(&queue_path).expect("读取原文件"),
            broken,
            "保存失败不得覆盖原文件"
        );
        let _ = runtime.shutdown(false);
        std::fs::remove_dir_all(&root).ok();
    }

    /// 启动失败 Critical 模态的标题/前缀随自恢复开关
    /// （3FUI 6.6.11 `FormMain_v6.vb:89-91`：标题“编码队列自恢复”，启用“恢复编码队列失败：”，
    /// 关闭“删除编码队列缓存失败：”）。
    #[test]
    fn startup_error_title_and_prefix_follow_switch() {
        match queue_load_failed_ui_event("队列持久化文件格式或版本不受支持", true) {
            ffmpegfreeui_rs_ui::events::AppUiEvent::ShowErrorDialog { title, message } => {
                assert_eq!(title, "编码队列自恢复", "标题必须逐字");
                assert_eq!(
                    message, "恢复编码队列失败：队列持久化文件格式或版本不受支持",
                    "启用时正文为恢复前缀 + 引擎错误文本"
                );
            }
            other => panic!("恢复失败必须是 ShowErrorDialog 模态事件：{other:?}"),
        }
        match queue_load_failed_ui_event("无法删除 QueueTasks.json：权限不足", false) {
            ffmpegfreeui_rs_ui::events::AppUiEvent::ShowErrorDialog { title, message } => {
                assert_eq!(title, "编码队列自恢复", "关闭清理失败标题同样逐字");
                assert_eq!(
                    message, "删除编码队列缓存失败：无法删除 QueueTasks.json：权限不足",
                    "关闭时正文为删除缓存前缀 + 引擎错误文本"
                );
            }
            other => panic!("清理失败必须是 ShowErrorDialog 模态事件：{other:?}"),
        }
    }

    /// 运行期开关结果提示/警告（成功提示或删除缓存失败警告模态）。
    #[test]
    fn self_recovery_applied_result_mapping() {
        use ffmpegfreeui_rs_ui::events::{AppUiEvent, UiNoticeLevel};

        match self_recovery_applied_ui_event(false, None) {
            AppUiEvent::Notice { level, text } => {
                assert_eq!(level, UiNoticeLevel::Info);
                assert!(
                    text.contains("已关闭") && text.contains("内存队列"),
                    "关闭成功提示应说明缓存已删/内存队列保留：{text}"
                );
            }
            other => panic!("关闭成功应为 Info 通知：{other:?}"),
        }
        match self_recovery_applied_ui_event(true, None) {
            AppUiEvent::Notice { level, text } => {
                assert_eq!(level, UiNoticeLevel::Info);
                assert!(
                    text.contains("已开启") && text.contains("重建"),
                    "开启成功提示应说明从当前队列重建：{text}"
                );
            }
            other => panic!("开启成功应为 Info 通知：{other:?}"),
        }
        match self_recovery_applied_ui_event(false, Some("权限不足")) {
            AppUiEvent::ShowErrorDialog { title, message } => {
                assert_eq!(title, "编码队列自恢复");
                assert_eq!(
                    message, "自恢复已关闭，但部分缓存文件未能删除。\n权限不足",
                    "关闭清理失败文案必须保留“自恢复已关闭，但部分缓存文件未能删除。”语义"
                );
            }
            other => panic!("关闭清理失败应为 ShowErrorDialog：{other:?}"),
        }
        match self_recovery_applied_ui_event(true, Some("写入失败")) {
            AppUiEvent::ShowErrorDialog { title, message } => {
                assert_eq!(title, "编码队列自恢复");
                assert!(
                    message.contains("开启编码队列自恢复失败") && message.contains("写入失败"),
                    "开启失败应可展示：{message}"
                );
            }
            other => panic!("开启失败应为 ShowErrorDialog：{other:?}"),
        }
    }

    /// 设置保存经 `QueueWiring::reload_settings` 同步开关——
    /// 关闭停写并删除主/备/旧 pending、保留内存队列；重新开启从当前内存队列重建检查点。
    #[test]
    fn self_recovery_toggle_from_reload_settings_deletes_and_rebuilds_caches() {
        let root = temp_root("self-recovery-reload");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let bus = AppBus::new();
        let mut settings = test_settings();
        let runtime = QueueRuntime::start(&settings, &paths, &bus).expect("启动队列引擎");
        let queue = runtime.queue.clone();
        queue.add_command_line_task("开关同步任务", vec!["-version".to_owned()], false);
        assert!(
            wait_until(|| queue.snapshot().len() == 1, Duration::from_secs(3)),
            "任务未出现"
        );
        queue.save_now().expect("初始保存应成功");
        let queue_path = ffmpegfreeui_rs_core::queue::queue_file_path(&paths);
        let backup_path = ffmpegfreeui_rs_core::queue::queue_backup_path(&queue_path);
        assert!(
            queue_path.is_file() && backup_path.is_file(),
            "初始保存应写主备"
        );
        let pending_paths = cache::legacy_pending_cache_paths(&paths);
        let cache_paths = self_recovery_cache_paths(&paths);
        for pending_path in &pending_paths {
            std::fs::create_dir_all(pending_path.parent().expect("父目录"))
                .expect("创建旧缓存目录");
            std::fs::write(pending_path, b"legacy pending").expect("写旧 pending");
        }

        settings.queue.self_recovery_enabled = false;
        queue.reload_settings(&settings);
        assert!(
            wait_until(
                || cache_paths.iter().all(|path| !path.exists()),
                Duration::from_secs(5)
            ),
            "设置保存同步关闭后应删除主/备与旧 pending 缓存（未删除则开关未同步到引擎或删除未完成）"
        );
        for pending_path in &pending_paths {
            assert!(!pending_path.exists(), "关闭时应删除旧 pending 缓存");
        }
        assert!(
            queue.snapshot().len() == 1,
            "关闭只停写/删缓存，必须保留内存队列"
        );
        assert!(
            !queue_path.exists() && !backup_path.exists(),
            "关闭状态下后续保存不得重建缓存"
        );

        settings.queue.self_recovery_enabled = true;
        queue.reload_settings(&settings);
        assert!(
            wait_until(
                || matches!(
                    load_journal(&queue_path),
                    JournalLoad::Loaded(ref loaded)
                        if !loaded.needs_repair
                            && loaded.file.tasks.len() == 1
                            && loaded.file.tasks[0].name == "开关同步任务"
                ),
                Duration::from_secs(5)
            ),
            "重新开启应 0ms 从当前内存队列重建完整检查点"
        );
        let shutdown = runtime.shutdown_detach();
        assert!(!shutdown.timed_out, "退出超时");
        std::fs::remove_dir_all(&root).ok();
    }

    /// 启动时开关关闭——存在有效 v3 队列也要删除主/备/旧 pending 且不恢复任务；
    /// 启动清空后立即保存/退出不写盘。
    #[test]
    fn startup_with_self_recovery_disabled_deletes_cache_without_restore() {
        let root = temp_root("self-recovery-startup-disabled");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let queue_path = ffmpegfreeui_rs_core::queue::queue_file_path(&paths);
        let backup_path = ffmpegfreeui_rs_core::queue::queue_backup_path(&queue_path);

        // 第一次启动（默认开启）写入一个有效 v3 检查点。
        let mut settings = test_settings();
        let bus = AppBus::new();
        let runtime = QueueRuntime::start(&settings, &paths, &bus).expect("启动队列引擎");
        runtime
            .queue
            .add_command_line_task("不应恢复", vec!["-version".to_owned()], false);
        assert!(
            wait_until(
                || runtime.queue.snapshot().len() == 1,
                Duration::from_secs(3)
            ),
            "任务未出现"
        );
        runtime.queue.save_now().expect("初始保存应成功");
        let shutdown = runtime.shutdown_detach();
        assert!(!shutdown.timed_out);
        assert!(queue_path.is_file() && backup_path.is_file());
        let pending_paths = cache::legacy_pending_cache_paths(&paths);
        let cache_paths = self_recovery_cache_paths(&paths);
        for pending_path in &pending_paths {
            std::fs::create_dir_all(pending_path.parent().expect("父目录"))
                .expect("创建旧缓存目录");
            std::fs::write(pending_path, b"legacy pending").expect("写旧 pending");
        }

        // 第二次启动：开关关闭。
        settings.queue.self_recovery_enabled = false;
        let bus2 = AppBus::new();
        let runtime2 = QueueRuntime::start(&settings, &paths, &bus2).expect("启动队列引擎");
        assert!(
            wait_until(
                || cache_paths.iter().all(|path| !path.exists()),
                Duration::from_secs(5)
            ),
            "启动关闭必须删除主/备与旧 pending 缓存（删除未完成）"
        );
        for pending_path in &pending_paths {
            assert!(!pending_path.exists(), "启动关闭必须删除旧 pending 缓存");
        }
        assert!(
            !queue_path.exists() && !backup_path.exists(),
            "启动关闭必须删除主/备缓存"
        );
        runtime2.queue.save_now().expect("关闭状态立即保存直接成功");
        assert!(runtime2.queue.snapshot().is_empty(), "启动关闭不得恢复任务");
        assert!(
            !queue_path.exists() && !backup_path.exists(),
            "关闭状态立即保存不得重建缓存"
        );
        let shutdown = runtime2.shutdown_detach();
        assert!(!shutdown.timed_out);
        assert!(
            !queue_path.exists() && !backup_path.exists(),
            "关闭状态退出不得重建缓存"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    ///  复审(Important 3)：`AppCommand::Shutdown` 不得映射为停任务（改为 Detach）。
    #[test]
    fn app_shutdown_command_maps_to_detach_not_kill() {
        let (queue_tx, queue_rx) = crossbeam_channel::unbounded();
        let (event_tx, _event_rx) = crossbeam_channel::unbounded();
        let root = temp_root("shutdown-detach");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let store = PresetStore::new(paths.preset_dir.clone());
        let switches = QueueRuntimeSwitches::new(&test_settings());
        handle_app_command(
            crate::bus::AppCommand::Shutdown,
            &queue_tx,
            &event_tx,
            &store,
            &switches,
        );
        match queue_rx.recv_timeout(Duration::from_secs(1)) {
            Ok(QueueCommand::Detach) => {}
            other => panic!("AppCommand::Shutdown 必须映射为 Detach，实际 {other:?}"),
        }
        std::fs::remove_dir_all(&root).ok();
    }

    ///  复审(Important 2)：退出统一 Detach（无 WaitRunning）——
    /// pending-only 退出后 `allow_auto_start` 不变、`QueueTasks.json` 内容正确、
    /// 不写旧 `QueuePendingTasks_v6.json`（3FUI FormClosing 只立即保存队列，不改任务字段）。
    #[test]
    fn detach_exit_preserves_pending_fields_and_does_not_write_legacy_cache() {
        if !can_start() {
            eprintln!("跳过：本机未找到 ffmpeg，无法启动队列引擎");
            return;
        }
        let root = temp_root("detach-pending-only");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let bus = AppBus::new();
        let runtime = QueueRuntime::start(&test_settings(), &paths, &bus).expect("启动队列引擎");
        let queue = runtime.queue.clone();
        queue.add_command_line_task("待处理任务", vec!["-version".to_owned()], false);
        assert!(
            wait_until(|| queue.snapshot().len() == 1, Duration::from_secs(3)),
            "任务未出现"
        );
        let id = queue.snapshot()[0].id.as_str().to_owned();
        // 显式允许自动启动（Pending 状态可重新启用）；Detach 退出不得改动该字段。
        queue.set_task_auto_start(&id, true);
        assert!(
            wait_until(
                || queue.snapshot()[0].allow_auto_start,
                Duration::from_secs(3)
            ),
            "自动开始未启用"
        );
        assert!(!queue.has_running_or_paused(), "本用例应只有未处理任务");

        let summary = runtime.shutdown_detach();
        assert!(!summary.timed_out, "Detach 退出超时");
        match load_journal(&ffmpegfreeui_rs_core::queue::queue_file_path(&paths)) {
            JournalLoad::Loaded(loaded) => {
                let tasks = loaded.file.to_tasks();
                assert_eq!(tasks.len(), 1);
                assert_eq!(tasks[0].state, TaskState::Pending);
                assert!(
                    tasks[0].allow_auto_start,
                    "Detach 退出不得改写 Pending 的 allow_auto_start（旧 WaitRunning 会清零）"
                );
            }
            other => panic!("Detach 退出应写出有效 v3 队列：{other:?}"),
        }
        for pending_path in cache::legacy_pending_cache_paths(&paths) {
            assert!(
                !pending_path.exists(),
                "Detach 退出不得写旧 pending 缓存：{}",
                pending_path.display()
            );
        }
        std::fs::remove_dir_all(&root).ok();
    }

    ///  端到端（假 ffmpeg）：运行中任务 → Detach 不杀子进程 + 保存 `saved_process` 身份
    /// → 二次启动静默恢复为「断开」→ 进程消失后轮询归一「已停止」。
    ///
    /// ⚠️ 真实 GUI 主进程 kill -9 重启无法在无头单测中复现；本测试等价模拟「主进程退出后
    /// 子进程存活 + 再次启动恢复」路径（与 引擎级 E2E 同源）。
    #[test]
    #[cfg(unix)]
    fn detach_keeps_running_task_and_restart_restores_disconnected() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_root("detach-e2e");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        // 假 ffmpeg：忽略参数长时间运行；假 ffprobe：命令任务不会用到。
        let fake_dir = root.join("fake-bin");
        std::fs::create_dir_all(&fake_dir).expect("创建假 FFmpeg 目录");
        let fake_ffmpeg = fake_dir.join("ffmpeg");
        let fake_ffprobe = fake_dir.join("ffprobe");
        std::fs::write(&fake_ffmpeg, "#!/bin/sh\nsleep 60\n").expect("写假 ffmpeg");
        std::fs::write(&fake_ffprobe, "#!/bin/sh\nexit 0\n").expect("写假 ffprobe");
        for exe in [&fake_ffmpeg, &fake_ffprobe] {
            let mut permissions = std::fs::metadata(exe).expect("读取假程序").permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(exe, permissions).expect("设置假程序可执行");
        }
        let mut settings = test_settings();
        let fake_dir_text = fake_dir.to_string_lossy().into_owned();
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(fake_dir_text.as_str()));

        // 第一次启动：手动开始一个长时间任务，等 PID 就绪。
        let bus = AppBus::new();
        let runtime = QueueRuntime::start(&settings, &paths, &bus).expect("启动队列引擎");
        let queue = runtime.queue.clone();
        queue.add_command_line_task(
            "假 ffmpeg 长任务",
            vec!["-i".to_owned(), "x".to_owned()],
            false,
        );
        assert!(
            wait_until(|| queue.snapshot().len() == 1, Duration::from_secs(3)),
            "任务未出现"
        );
        let id = queue.snapshot()[0].id.as_str().to_owned();
        queue.start_tasks(&[id]);
        assert!(
            wait_until(
                || queue.snapshot()[0].state == TaskState::Running
                    && queue.snapshot()[0].pid.is_some(),
                Duration::from_secs(5)
            ),
            "任务未进入运行且记录 PID"
        );
        let pid = queue.snapshot()[0].pid.expect("运行中任务必须有 PID");
        let _killer = ChildKiller::new(pid);

        // Detach：不杀子进程、立即保存队列（保留 Running + saved_process 身份）。
        let summary = runtime.shutdown_detach();
        assert!(!summary.timed_out, "Detach 退出超时");
        assert!(
            process_alive(pid),
            "Detach 不得杀运行中的子进程（pid {pid} 必须仍存活）"
        );
        let JournalLoad::Loaded(loaded) =
            load_journal(&ffmpegfreeui_rs_core::queue::queue_file_path(&paths))
        else {
            panic!("Detach 退出应写出有效 v3 队列");
        };
        let tasks = loaded.file.to_tasks();
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].state, TaskState::Running);
        let saved = tasks[0]
            .saved_process
            .as_ref()
            .expect("Detach 前必须保存恢复进程身份");
        assert_eq!(saved.pid, pid);
        assert!(
            saved.start_time_utc_ms.is_some(),
            "v3 必须保存进程启动时间（防 PID 复用）"
        );
        assert_eq!(saved.start_ticks, 0, "v3 不持久化 start_ticks");
        assert!(saved.boot_id.is_empty(), "v3 不持久化 boot_id");

        // 第二次启动：同一数据目录静默恢复，存活进程 → 断开（状态沿用 Running，不自动开始）。
        let bus2 = AppBus::new();
        let runtime2 = QueueRuntime::start(&settings, &paths, &bus2).expect("二次启动队列引擎");
        assert!(
            wait_until(
                || runtime2.queue.snapshot().len() == 1,
                Duration::from_secs(3)
            ),
            "二次启动未恢复任务"
        );
        let restored = runtime2.queue.snapshot().remove(0);
        assert_eq!(
            restored.state,
            TaskState::Running,
            "断开任务状态保持正在处理"
        );
        assert!(restored.disconnected, "存活 PID 应恢复为断开");
        assert_eq!(restored.pid, Some(pid));
        let restored_id = restored.id.as_str().to_owned();

        // 清理/能力矩阵：断开任务可停止（3FUI 停止按钮；引擎校验 PID 身份后
        // SIGTERM→宽限→SIGKILL 进程组）。 复审：不能只信引擎状态（signal 失败也会置
        // Stopped），必须轮询验证进程已真正终止（proc 消失或僵尸）后再断言。
        runtime2.queue.stop_tasks(&[restored_id]);
        assert!(
            wait_until(|| !process_alive(pid), Duration::from_secs(5)),
            "停止断开任务后进程必须真正终止（pid {pid} 仍存活）"
        );
        assert!(
            wait_until(
                || runtime2.queue.snapshot()[0].state == TaskState::Stopped,
                Duration::from_secs(5)
            ),
            "断开任务停止后应标记已停止"
        );
        let shutdown = runtime2.shutdown_detach();
        assert!(!shutdown.timed_out, "二次退出超时");
        std::fs::remove_dir_all(&root).ok();
    }

    // ---------------- 功能表接线 ----------------

    /// `CommandSettings` 持有按功能解析出的程序表，不再保存单一路径/显示名。
    #[test]
    fn command_settings_use_feature_programs_table() {
        let mut settings = Settings::default();
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::PrimaryEncode, Some("/opt/primary"));
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::Quality, Some("/opt/quality"));
        let command_settings = CommandSettings::from_settings(&settings, Path::new("/opt/exe"));
        let primary = command_settings
            .feature_programs
            .get(FfmpegFeature::PrimaryEncode);
        assert_eq!(primary.ffmpeg, PathBuf::from("/opt/primary/ffmpeg"));
        assert_eq!(primary.ffprobe, PathBuf::from("/opt/primary/ffprobe"));
        let quality = command_settings
            .feature_programs
            .get(FfmpegFeature::Quality);
        assert_eq!(quality.ffmpeg, PathBuf::from("/opt/quality/ffmpeg"));
        assert_eq!(quality.ffprobe, PathBuf::from("/opt/quality/ffprobe"));
        // 未显式分配的其它功能沿用主功能目录（该目录组件存在时按解析规则；此处仅验证
        // 主功能显式路径未被混入别的功能表项）。
        assert_eq!(
            command_settings
                .program_display(FfmpegFeature::PrimaryEncode, CommandStage::NormalSingle),
            "/opt/primary/ffmpeg"
        );
        assert_eq!(
            command_settings
                .program_display(FfmpegFeature::PrimaryEncode, CommandStage::ProbeDuration),
            "/opt/primary/ffprobe"
        );

        let defaults = CommandSettings::default();
        assert_eq!(
            defaults.feature_programs,
            FeatureProgramsTable::all_same("ffmpeg", "ffprobe")
        );
        assert_eq!(
            defaults.program_display(FfmpegFeature::PrimaryEncode, CommandStage::NormalSingle),
            "ffmpeg"
        );
    }

    /// 旧命令入口（不带功能）保持兼容并默认主要编码任务；新入口显式传递功能。
    #[test]
    fn legacy_command_line_entry_points_default_to_primary() {
        let root = temp_root("command-line-feature");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let bus = AppBus::new();
        let runtime = QueueRuntime::start(&test_settings(), &paths, &bus)
            .expect("队列引擎启动入口保持兼容（始终返回 Some）");
        let queue = runtime.queue.clone();
        queue.add_command_line_task("旧入口", vec!["-version".to_owned()], false);
        queue.add_command_line_task_with_paths(
            "旧路径入口",
            PathBuf::from("/videos/a.mkv"),
            PathBuf::from("/videos/a-out.mkv"),
            vec!["-version".to_owned()],
            false,
        );
        queue.add_command_line_task_for_feature(
            FfmpegFeature::Mux,
            "混流入口",
            vec!["-version".to_owned()],
            false,
        );
        queue.add_command_line_task_with_paths_for_feature(
            FfmpegFeature::Concat,
            "合并入口",
            PathBuf::from("/videos/b.mkv"),
            PathBuf::from("/videos/b-out.mkv"),
            vec!["-version".to_owned()],
            false,
        );
        assert!(
            wait_until(|| queue.snapshot().len() == 4, Duration::from_secs(3)),
            "4 个命令行任务未全部出现在快照中"
        );
        let snapshot = queue.snapshot();
        let feature_of = |name: &str| {
            snapshot
                .iter()
                .find(|summary| summary.name == name)
                .unwrap_or_else(|| panic!("缺少任务：{name}"))
                .feature
        };
        assert_eq!(
            feature_of("旧入口"),
            FfmpegFeature::PrimaryEncode,
            "旧入口默认主要编码任务"
        );
        assert_eq!(
            feature_of("旧路径入口"),
            FfmpegFeature::PrimaryEncode,
            "旧带路径入口默认主要编码任务"
        );
        assert_eq!(feature_of("混流入口"), FfmpegFeature::Mux);
        assert_eq!(feature_of("合并入口"), FfmpegFeature::Concat);
        let _ = runtime.shutdown(false);
        std::fs::remove_dir_all(&root).ok();
    }

    /// 复制命令行按任务功能取对应路径；设置重载更新命令设置（功能表）与引擎表。
    #[test]
    fn task_command_text_and_reload_use_task_feature_programs() {
        let root = temp_root("feature-command-text");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let bus = AppBus::new();
        let mut settings = test_settings();
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::Quality, Some("/opt/quality"));
        let runtime = QueueRuntime::start(&settings, &paths, &bus).expect("启动队列引擎");
        let queue = runtime.queue.clone();
        queue.add_command_line_task_for_feature(
            FfmpegFeature::Quality,
            "质量任务",
            vec!["-i".to_owned(), "x".to_owned()],
            false,
        );
        assert!(
            wait_until(|| queue.snapshot().len() == 1, Duration::from_secs(3)),
            "任务未出现在快照中"
        );
        let id = queue.snapshot()[0].id.as_str().to_owned();
        assert_eq!(
            queue.command_line_text(&id).as_deref(),
            Some("/opt/quality/ffmpeg -i x"),
            "命令行显示按任务功能取路径"
        );

        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::Quality, Some("/opt/quality2"));
        queue.reload_settings(&settings);
        assert!(
            wait_until(
                || queue
                    .command_settings()
                    .feature_programs
                    .get(FfmpegFeature::Quality)
                    .ffmpeg
                    .as_path()
                    == Path::new("/opt/quality2/ffmpeg"),
                Duration::from_secs(3)
            ),
            "设置重载未更新命令设置的功能表"
        );
        assert_eq!(
            queue.command_line_text(&id).as_deref(),
            Some("/opt/quality2/ffmpeg -i x"),
            "重载后未启动任务的复制命令行显示新路径"
        );
        let _ = runtime.shutdown(false);
        std::fs::remove_dir_all(&root).ok();
    }

    /// 队列「查看参数/复制命令行」的预设任务使用分段预览模板（与参数面板
    /// 命令行模板同一 `generate_preview_plan` API）；
    /// 冲突预设回退普通计划，已有步骤（运行/失败/恢复）沿用步骤，重置清空后回到预览。
    #[test]
    fn task_command_text_uses_segment_preview_and_fallback() {
        // 无冲突分段预设：视频重编码 + 正常输出 + 分段 1 分钟。
        let mut preset = PresetV6::default();
        preset.video_encoder_type = ffmpegfreeui_rs_core::preset::VideoEncoderType::Video;
        preset.video_encoder_codec = "libx264".to_owned();
        preset.video_encoder_preset = "medium".to_owned();
        preset.video_quality_control_mode = ffmpegfreeui_rs_core::preset::QualityControlMode::Crf;
        preset.video_quality_param_name = "crf".to_owned();
        preset.video_quality_value = "23".to_owned();
        preset.audio_encoder_id = "aac.native".to_owned();
        preset.video_segment_minutes = 1;
        preset.output_container = "mkv".to_owned();
        let mut summary = TaskSummary {
            input: PathBuf::from("/videos/输入 片段.mp4"),
            output: PathBuf::from("/videos/输出 片段.mkv"),
            preset: Some(Arc::new(preset.clone())),
            ..summary_for_text_test()
        };
        let settings =
            CommandSettings::from_programs(FeatureProgramsTable::all_same("ffmpeg", "ffprobe"));
        let text = task_command_text(&summary, &settings);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "分段预览应为扫描/分段/合并 3 阶段：{text}");
        assert!(
            lines[0].starts_with("ffprobe ") && lines[0].contains("packet=pts_time"),
            "第 1 步应为 ffprobe 原片扫描：{}",
            lines[0]
        );
        assert!(
            lines[1].starts_with("ffmpeg ")
                && lines[1].contains("<分段>.mp4")
                && lines[1].contains("-ss <起点秒>")
                && lines[1].contains("-frames:v <帧数>")
                && lines[1].contains("-r <帧率>")
                && lines[1].contains("-video_track_timescale <时间基分母>"),
            "第 2 步应为分段编码模板且占位符原样保留：{}",
            lines[1]
        );
        assert!(
            lines[2].starts_with("ffmpeg ")
                && lines[2].contains("<分段清单>.ffconcat")
                && lines[2].contains("/videos/输出 片段.mkv"),
            "第 3 步应为带 <分段清单> 的合并命令：{}",
            lines[2]
        );

        // 最低时长 > 0：最前多一个「FFprobe 获取时长」阶段。
        preset.video_segment_min_minutes = 10;
        summary.preset = Some(Arc::new(preset.clone()));
        let text = task_command_text(&summary, &settings);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4, "最低时长探测 + 扫描 + 分段 + 合并：{text}");
        assert!(
            lines[0].starts_with("ffprobe ")
                && lines[0].contains("-show_entries format=duration")
                && lines[0].contains("输入 片段.mp4"),
            "第 1 步应为获取媒体总时长：{}",
            lines[0]
        );
        assert!(lines[1].contains("packet=pts_time"));
        assert!(lines[2].contains("<分段>.mp4"));
        assert!(lines[3].contains("<分段清单>.ffconcat"));

        // 冲突预设（剪辑区间）：命令行模板回退普通阶段，不显示分段占位符。
        let mut conflict_preset = preset.clone();
        conflict_preset.clip_method = ffmpegfreeui_rs_core::preset::EditMethod::Rough;
        conflict_preset.video_segment_min_minutes = 0;
        summary.preset = Some(Arc::new(conflict_preset.clone()));
        let fallback = task_command_text(&summary, &settings);
        assert!(
            !fallback.contains("<分段>") && !fallback.contains("<起点秒>"),
            "冲突预设必须回退普通计划：{fallback}"
        );
        let mut plain = conflict_preset.clone();
        plain.video_segment_minutes = 0;
        summary.preset = Some(Arc::new(plain));
        assert_eq!(
            fallback,
            task_command_text(&summary, &settings),
            "冲突回退结果应与关闭分段的普通计划一致"
        );

        // 已有步骤：显示真实步骤命令，不用预览；清空步骤（重置）后恢复预览。
        let mut preview_preset = preset.clone();
        preview_preset.video_segment_min_minutes = 0;
        summary.preset = Some(Arc::new(preview_preset));
        let preview = task_command_text(&summary, &settings);
        summary.step_commands = vec![
            "ffprobe -v error -i 片段.mp4".to_owned(),
            "ffmpeg -i 片段.mp4 -c:v libx264 分段.mp4".to_owned(),
            "ffmpeg -i 视频.ffconcat 输出.mkv".to_owned(),
        ];
        assert_eq!(
            task_command_text(&summary, &settings),
            summary.step_commands.join("\n"),
            "已有步骤（运行中/失败/停止恢复/完成后合并步）必须沿用步骤命令"
        );
        summary.step_commands.clear();
        assert_eq!(
            task_command_text(&summary, &settings),
            preview,
            "重置清空步骤后应恢复显示分段预览"
        );
    }

    /// `task_command_text` 测试用最小任务摘要（只关心预设/输入/输出/步骤）。
    fn summary_for_text_test() -> TaskSummary {
        TaskSummary {
            id: ffmpegfreeui_rs_core::queue::TaskId::from_string("task-preview"),
            name: "分段预览".to_owned(),
            input: PathBuf::new(),
            output: PathBuf::new(),
            output_auto_named: false,
            feature: FfmpegFeature::PrimaryEncode,
            state: TaskState::Pending,
            progress: ffmpegfreeui_rs_core::queue::progress::Progress::default(),
            current_step: -1,
            step_count: 0,
            step_display: String::new(),
            step_state: ffmpegfreeui_rs_core::queue::StepState::Pending,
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

    // ---- 真实 ffmpeg 分段门控矩阵（默认 #[ignore]） ----
    //
    // 运行方式（Linux 工作站已记录；Windows/macOS 未实机验证，仅 cross-check/标注）：
    //   FFMPEGFREEUI_RS_TEST_FFMPEG=1 scripts/cargo.sh test -p ffmpegfreeui-rs-app \
    //       --bin ffmpegfreeui-rs real_segment -- --ignored --nocapture --test-threads=1
    // 可选环境变量：
    //   FFMPEGFREEUI_RS_TEST_FFMPEG_BIN / FFMPEGFREEUI_RS_TEST_FFPROBE_BIN（默认 PATH 上 ffmpeg/ffprobe）
    //   FFMPEGFREEUI_RS_TEST_VIDEO_ENCODER（默认 libx264 优先，其次 libsvtav1）

    fn real_segment_gate() -> bool {
        if std::env::var("FFMPEGFREEUI_RS_TEST_FFMPEG").ok().as_deref() == Some("1") {
            return true;
        }
        eprintln!(
            "跳过真实 ffmpeg 分段门控测试：设置 FFMPEGFREEUI_RS_TEST_FFMPEG=1 后运行 --ignored --nocapture"
        );
        false
    }

    fn resolve_real_bin(key: &str, default: &str) -> std::path::PathBuf {
        let raw = std::env::var(key).unwrap_or_else(|_| default.to_owned());
        let path = std::path::Path::new(&raw);
        if path.is_absolute() {
            assert!(path.is_file(), "{key}={raw} 不是可执行文件");
            return path.to_path_buf();
        }
        let Some(found) = std::env::var_os("PATH").and_then(|paths| {
            std::env::split_paths(&paths)
                .map(|dir| dir.join(path))
                .find(|candidate| candidate.is_file())
        }) else {
            panic!("找不到真实可执行文件 {raw}（{key}）");
        };
        found
    }

    fn real_ffmpeg_bins() -> (std::path::PathBuf, std::path::PathBuf) {
        (
            resolve_real_bin("FFMPEGFREEUI_RS_TEST_FFMPEG_BIN", "ffmpeg"),
            resolve_real_bin("FFMPEGFREEUI_RS_TEST_FFPROBE_BIN", "ffprobe"),
        )
    }

    /// 真实 ffmpeg 测试设置：主要编码功能指向真实 ffmpeg/ffprobe 的软链接目录；
    /// 自动开始开启（等价用户点击开始）。
    fn real_ffmpeg_settings(root: &std::path::Path) -> Settings {
        let (ffmpeg, ffprobe) = real_ffmpeg_bins();
        let tools = root.join("real-tools");
        std::fs::create_dir_all(&tools).expect("创建真实工具目录");
        for (name, target) in [("ffmpeg", &ffmpeg), ("ffprobe", &ffprobe)] {
            let link = tools.join(name);
            if !link.exists() {
                std::os::unix::fs::symlink(target, &link).expect("创建工具软链接");
            }
        }
        let tools_text = tools.to_string_lossy().into_owned();
        let mut settings = test_settings();
        settings.queue.auto_start = true;
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&tools_text));
        settings
    }

    fn real_run_program(
        program: &std::path::Path,
        args: &[String],
        what: &str,
    ) -> Result<(), String> {
        let output = std::process::Command::new(program)
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|error| format!("{what} 启动失败：{error}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            return Err(format!(
                "{what} 失败（退出码 {:?}）：\n{}",
                output.status.code(),
                real_log_tail(&stderr)
            ));
        }
        Ok(())
    }

    fn real_make_source(
        ffmpeg: &std::path::Path,
        path: &std::path::Path,
        rate: &str,
        seconds: f64,
        stereo: bool,
    ) -> Result<(), String> {
        let mut args = vec![
            "-hide_banner".to_owned(),
            "-loglevel".to_owned(),
            "error".to_owned(),
            "-y".to_owned(),
            "-f".to_owned(),
            "lavfi".to_owned(),
            "-i".to_owned(),
            format!("testsrc2=size=64x64:rate={rate}:duration={seconds}"),
            "-f".to_owned(),
            "lavfi".to_owned(),
            "-i".to_owned(),
            format!("sine=frequency=440:duration={}", seconds + 1.0),
        ];
        if stereo {
            args.push("-ac".to_owned());
            args.push("2".to_owned());
        }
        args.extend([
            "-c:v".to_owned(),
            "mpeg4".to_owned(),
            "-q:v".to_owned(),
            "3".to_owned(),
            "-c:a".to_owned(),
            "aac".to_owned(),
            "-shortest".to_owned(),
            path.to_string_lossy().into_owned(),
        ]);
        real_run_program(ffmpeg, &args, &format!("生成真实测试源 {}", path.display()))
    }

    /// 生成 VFR 源（在第 `delay_at` 帧起时间戳偏移 0.5s；r_frame_rate 仍为常量）。
    fn real_make_vfr_source(
        ffmpeg: &std::path::Path,
        path: &std::path::Path,
        seconds: f64,
        delay_at: u32,
    ) -> Result<(), String> {
        let args = vec![
            "-hide_banner".to_owned(),
            "-loglevel".to_owned(),
            "error".to_owned(),
            "-y".to_owned(),
            "-f".to_owned(),
            "lavfi".to_owned(),
            "-i".to_owned(),
            format!("testsrc2=size=64x64:rate=30:duration={seconds}"),
            "-f".to_owned(),
            "lavfi".to_owned(),
            "-i".to_owned(),
            format!("sine=frequency=440:duration={}", seconds + 1.0),
            "-vf".to_owned(),
            format!("setpts=PTS+gte(N\\,{delay_at})*0.5/TB"),
            "-fps_mode".to_owned(),
            "vfr".to_owned(),
            "-c:v".to_owned(),
            "mpeg4".to_owned(),
            "-q:v".to_owned(),
            "3".to_owned(),
            "-c:a".to_owned(),
            "aac".to_owned(),
            "-shortest".to_owned(),
            path.to_string_lossy().into_owned(),
        ];
        real_run_program(
            ffmpeg,
            &args,
            &format!("生成 VFR 测试源 {}", path.display()),
        )
    }

    fn real_video_encoder(ffmpeg: &std::path::Path) -> String {
        if let Ok(value) = std::env::var("FFMPEGFREEUI_RS_TEST_VIDEO_ENCODER")
            && !value.trim().is_empty()
        {
            return value.trim().to_owned();
        }
        let output = std::process::Command::new(ffmpeg)
            .args(["-hide_banner", "-encoders"])
            .stdin(std::process::Stdio::null())
            .output()
            .expect("执行 ffmpeg -encoders");
        let text = String::from_utf8_lossy(&output.stdout);
        for candidate in ["libx264", "libsvtav1"] {
            if text
                .lines()
                .any(|line| line.split_whitespace().nth(1) == Some(candidate))
            {
                return candidate.to_owned();
            }
        }
        panic!("真实分段门控测试需要 libx264 或 libsvtav1（当前 ffmpeg 均不可用）");
    }

    #[allow(clippy::field_reassign_with_default)]
    fn real_segment_preset(
        encoder: &str,
        minutes: i32,
        min_minutes: i32,
        container: &str,
    ) -> PresetV6 {
        let mut preset = PresetV6::default();
        preset.output_container = container.to_owned();
        preset.video_encoder_type = VideoEncoderType::Video;
        preset.video_encoder_codec = encoder.to_owned();
        preset.video_encoder_preset = match encoder {
            "libx264" => "veryfast",
            "libsvtav1" => "10",
            _ => "",
        }
        .to_owned();
        preset.video_quality_control_mode = QualityControlMode::Crf;
        preset.video_quality_param_name = "-crf".to_owned();
        preset.video_quality_value = "40".to_owned();
        preset.audio_encoder_id = "aac.native".to_owned();
        preset.video_segment_minutes = minutes;
        preset.video_segment_min_minutes = min_minutes;
        preset
    }

    fn real_probe(ffprobe: &std::path::Path, path: &std::path::Path) -> Result<MediaInfo, String> {
        let argv = ffmpegfreeui_rs_core::probe::commands::media_info_args(path);
        let output = std::process::Command::new(ffprobe)
            .args(&argv)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|error| format!("ffprobe 探测 {} 启动失败：{error}", path.display()))?;
        if !output.status.success() {
            return Err(format!(
                "ffprobe 探测 {} 失败：\n{}",
                path.display(),
                real_log_tail(&String::from_utf8_lossy(&output.stderr))
            ));
        }
        parse_media_info_json(&String::from_utf8_lossy(&output.stdout))
            .map_err(|error| format!("解析 ffprobe 输出失败（{}）：{error}", path.display()))
    }

    fn real_count_frames(ffprobe: &std::path::Path, path: &std::path::Path) -> u64 {
        let argv = vec![
            "-v".to_owned(),
            "error".to_owned(),
            "-select_streams".to_owned(),
            "v:0".to_owned(),
            "-count_frames".to_owned(),
            "-show_entries".to_owned(),
            "stream=nb_read_frames".to_owned(),
            "-of".to_owned(),
            "default=noprint_wrappers=1:nokey=1".to_owned(),
            path.to_string_lossy().into_owned(),
        ];
        let output = std::process::Command::new(ffprobe)
            .args(&argv)
            .stdin(std::process::Stdio::null())
            .output()
            .expect("执行 ffprobe -count_frames");
        assert!(
            output.status.success(),
            "ffprobe 统计帧数失败（{}）：{}",
            path.display(),
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .find_map(|line| line.trim().parse::<u64>().ok())
            .unwrap_or_else(|| panic!("ffprobe 帧数输出无法解析：{}", path.display()))
    }

    fn real_log_tail(text: &str) -> String {
        let tail: Vec<&str> = text.lines().rev().take(12).collect();
        tail.into_iter().rev().collect::<Vec<_>>().join("\n")
    }

    fn real_summary_text(tasks: &[TaskSummary]) -> String {
        tasks
            .iter()
            .map(|task| {
                format!(
                    "{}={:?}/{:.0}%",
                    task.name,
                    task.state,
                    task.progress.percent * 100.0
                )
            })
            .collect::<Vec<_>>()
            .join("，")
    }

    fn drain_real_events(
        rx: &crossbeam_channel::Receiver<AppEvent>,
        latest: &mut Vec<TaskSummary>,
        log: &mut String,
    ) {
        while let Ok(event) = rx.try_recv() {
            if let AppEvent::Queue(CoreQueueEvent::Snapshot(summaries)) = event {
                *latest = summaries;
                continue;
            }
            if let AppEvent::Queue(CoreQueueEvent::TaskLog { entries, reset, .. }) = event {
                if reset {
                    log.clear();
                }
                for entry in entries {
                    log.push_str(&entry.text);
                    log.push('\n');
                }
            }
        }
    }

    fn wait_real_terminal(
        rx: &crossbeam_channel::Receiver<AppEvent>,
        timeout: Duration,
    ) -> Result<(Vec<TaskSummary>, String), String> {
        let deadline = std::time::Instant::now() + timeout;
        let mut latest = Vec::new();
        let mut log = String::new();
        let mut terminal_since: Option<std::time::Instant> = None;
        loop {
            drain_real_events(rx, &mut latest, &mut log);
            let all_terminal = !latest.is_empty()
                && latest.iter().all(|task| {
                    matches!(
                        task.state,
                        TaskState::Completed | TaskState::Error | TaskState::Stopped
                    )
                });
            if all_terminal {
                if terminal_since.is_none() {
                    terminal_since = Some(std::time::Instant::now());
                }
                let completed_any = latest.iter().any(|task| task.state == TaskState::Completed);
                let log_ready = if completed_any {
                    log.contains("任务完成")
                } else {
                    !log.is_empty()
                };
                let gathered = log_ready
                    || terminal_since
                        .is_some_and(|since| since.elapsed() >= Duration::from_millis(1000));
                if gathered {
                    return Ok((latest, log));
                }
            } else {
                terminal_since = None;
            }
            if std::time::Instant::now() >= deadline {
                return Err(format!(
                    "等待真实分段任务超时；快照：{}；日志尾部：{}",
                    real_summary_text(&latest),
                    real_log_tail(&log)
                ));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn real_start_runtime(
        settings: &Settings,
        data_root: &std::path::Path,
    ) -> (QueueRuntime, crossbeam_channel::Receiver<AppEvent>) {
        let paths = DataPaths::from_root(data_root);
        paths.ensure_dirs().expect("创建真实测试数据目录");
        let bus = AppBus::new();
        let rx = bus.event_receiver();
        let runtime = QueueRuntime::start(settings, &paths, &bus).expect("启动真实分段队列引擎");
        (runtime, rx)
    }

    fn real_run_segment(
        runtime: &QueueRuntime,
        rx: &crossbeam_channel::Receiver<AppEvent>,
        name: &str,
        input: &std::path::Path,
        output: &std::path::Path,
        preset: PresetV6,
        timeout: Duration,
    ) -> Result<(Vec<TaskSummary>, String), String> {
        runtime.queue.send(QueueCommand::AddPreset {
            name: name.to_owned(),
            input: input.to_path_buf(),
            output: output.to_path_buf(),
            output_auto_named: false,
            preset: Box::new(preset),
            allow_auto_start: true,
        });
        wait_real_terminal(rx, timeout)
    }

    fn real_segment_residues(dir: &std::path::Path) -> Vec<String> {
        fn walk(dir: &std::path::Path, depth: usize, output: &mut Vec<String>) {
            if depth > 8 {
                return;
            }
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let is_residue = path
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| name.starts_with(".3fui-") || name == "writing.mp4");
                if is_residue {
                    output.push(path.to_string_lossy().into_owned());
                }
                if path.is_dir() {
                    walk(&path, depth + 1, output);
                }
            }
        }
        let mut residues = Vec::new();
        walk(dir, 0, &mut residues);
        residues.sort();
        residues
    }

    /// 校验真实分段输出：存在、帧数一致、时长≈源、视频/音频流存在；返回探测结果。
    fn real_assert_segment_output(
        ffprobe: &std::path::Path,
        output: &std::path::Path,
        expected_frames: u64,
        expected_duration: f64,
    ) -> MediaInfo {
        assert!(output.is_file(), "分段输出不存在：{}", output.display());
        let size = std::fs::metadata(output)
            .map(|meta| meta.len())
            .unwrap_or(0);
        assert!(size > 0, "分段输出为空：{}", output.display());
        let media = real_probe(ffprobe, output).expect("探测分段输出");
        let duration = media
            .duration_seconds()
            .unwrap_or_else(|| panic!("分段输出缺少时长：{}", output.display()));
        assert!(
            (duration - expected_duration).abs() <= 1.0,
            "分段输出时长异常：{duration:.3}s（期望 {expected_duration:.3}s）"
        );
        let frames = real_count_frames(ffprobe, output);
        assert_eq!(
            frames,
            expected_frames,
            "分段输出帧数异常（{}）",
            output.display()
        );
        assert!(
            media.primary_video().is_some(),
            "分段输出缺少视频流：{}",
            output.display()
        );
        assert!(
            media.audio_streams().next().is_some(),
            "分段输出缺少音频流：{}",
            output.display()
        );
        media
    }

    fn real_assert_clean_output_dir(out_dir: &std::path::Path) {
        let residues = real_segment_residues(out_dir);
        assert!(
            residues.is_empty(),
            "分段成功输出后不得残留 .3fui-*/writing.mp4：{residues:?}"
        );
    }

    fn real_find_checkpoint_dir(out_dir: &std::path::Path) -> Option<std::path::PathBuf> {
        std::fs::read_dir(out_dir).ok().and_then(|entries| {
            entries.flatten().map(|entry| entry.path()).find(|path| {
                path.is_dir()
                    && path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with(".3fui-"))
            })
        })
    }

    /// 门控 1：基础两段 + 合并（61 帧/1 fps，源/输出帧数与时长、音频、无残留）。
    #[test]
    #[ignore = "真实 ffmpeg 门控：FFMPEGFREEUI_RS_TEST_FFMPEG=1 后 --ignored --nocapture（Linux 记录；Windows/macOS 未实机验证）"]
    fn real_segment_basic_two_segments_and_merge() {
        if !real_segment_gate() {
            return;
        }
        let (ffmpeg, ffprobe) = real_ffmpeg_bins();
        let encoder = real_video_encoder(&ffmpeg);
        eprintln!("[real-segment] basic ffmpeg={ffmpeg:?} encoder={encoder}");
        let root = temp_root("real-segment-basic");
        let media_dir = root.join("media");
        let out_dir = root.join("out");
        std::fs::create_dir_all(&media_dir).expect("创建素材目录");
        std::fs::create_dir_all(&out_dir).expect("创建输出目录");
        let settings = real_ffmpeg_settings(&root);
        let source = media_dir.join("输入 源片.mp4");
        let output = out_dir.join("分段 输出.mkv");
        real_make_source(&ffmpeg, &source, "1", 61.0, true).expect("生成 61 秒源");
        let source_frames = real_count_frames(&ffprobe, &source);
        assert_eq!(source_frames, 61, "源应为 61 帧");
        let (runtime, rx) = real_start_runtime(&settings, &root.join("data"));
        let preset = real_segment_preset(&encoder, 1, 0, "mkv");
        let result = real_run_segment(
            &runtime,
            &rx,
            "真实基础分段",
            &source,
            &output,
            preset,
            Duration::from_secs(180),
        );
        let (tasks, log) = match result {
            Ok(value) => value,
            Err(error) => {
                let _ = runtime.shutdown(true);
                panic!("真实基础分段失败：{error}");
            }
        };
        let _ = runtime.shutdown(true);
        assert_eq!(
            tasks.first().map(|task| task.state),
            Some(TaskState::Completed),
            "任务应完成：{}；日志尾部：{}",
            real_summary_text(&tasks),
            real_log_tail(&log)
        );
        assert!(
            log.contains("任务完成"),
            "日志应包含正常完成信息：{}",
            real_log_tail(&log)
        );
        let media = real_assert_segment_output(&ffprobe, &output, source_frames, 61.0);
        let video = media.primary_video().expect("视频流");
        eprintln!(
            "[real-segment] basic ok: frames={} duration={:?} time_base={:?} codec={:?}",
            real_count_frames(&ffprobe, &output),
            media.duration_seconds(),
            video.time_base,
            video.codec_name
        );
        real_assert_clean_output_dir(&out_dir);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 门控 2：帧率/重排矩阵（24/29.97/30/60/10 fps；默认 B 帧/GOP 设置）。
    #[test]
    #[ignore = "真实 ffmpeg 门控：FFMPEGFREEUI_RS_TEST_FFMPEG=1 后 --ignored --nocapture（Linux 记录；Windows/macOS 未实机验证）"]
    fn real_segment_frame_rate_matrix() {
        if !real_segment_gate() {
            return;
        }
        let (ffmpeg, ffprobe) = real_ffmpeg_bins();
        let encoder = real_video_encoder(&ffmpeg);
        eprintln!("[real-segment] frame-rate matrix ffmpeg={ffmpeg:?} encoder={encoder}");
        let rates = [
            ("24", "24"),
            ("29.97", "30000/1001"),
            ("30", "30"),
            ("60", "60"),
            ("10", "10"),
        ];
        for (label, rate) in rates {
            let root = temp_root(&format!("real-segment-fps-{label}"));
            let media_dir = root.join("media");
            let out_dir = root.join("out");
            std::fs::create_dir_all(&media_dir).expect("创建素材目录");
            std::fs::create_dir_all(&out_dir).expect("创建输出目录");
            let settings = real_ffmpeg_settings(&root);
            let source = media_dir.join(format!("源 {label}fps.mp4"));
            let output = out_dir.join(format!("输出 {label}fps.mkv"));
            real_make_source(&ffmpeg, &source, rate, 61.0, false)
                .unwrap_or_else(|error| panic!("生成 {label}fps 源失败：{error}"));
            let source_frames = real_count_frames(&ffprobe, &source);
            let (runtime, rx) = real_start_runtime(&settings, &root.join("data"));
            let preset = real_segment_preset(&encoder, 1, 0, "mkv");
            let result = real_run_segment(
                &runtime,
                &rx,
                &format!("真实帧率分段 {label}"),
                &source,
                &output,
                preset,
                Duration::from_secs(240),
            );
            let (tasks, log) = match result {
                Ok(value) => value,
                Err(error) => {
                    let _ = runtime.shutdown(true);
                    panic!("{label} fps 真实分段失败：{error}");
                }
            };
            let _ = runtime.shutdown(true);
            assert_eq!(
                tasks.first().map(|task| task.state),
                Some(TaskState::Completed),
                "{label} fps 任务应完成：{}；日志尾部：{}",
                real_summary_text(&tasks),
                real_log_tail(&log)
            );
            real_assert_segment_output(&ffprobe, &output, source_frames, 61.0);
            real_assert_clean_output_dir(&out_dir);
            eprintln!("[real-segment] fps {label} ({rate}) ok: source_frames={source_frames}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// 门控 3：短片（min>0）回退普通编码且不扫描；冲突预设启动失败且无残留/无输出。
    #[test]
    #[ignore = "真实 ffmpeg 门控：FFMPEGFREEUI_RS_TEST_FFMPEG=1 后 --ignored --nocapture（Linux 记录；Windows/macOS 未实机验证）"]
    fn real_segment_short_fallback_and_conflict_rejected() {
        if !real_segment_gate() {
            return;
        }
        let (ffmpeg, ffprobe) = real_ffmpeg_bins();
        let encoder = real_video_encoder(&ffmpeg);
        eprintln!("[real-segment] fallback/conflict ffmpeg={ffmpeg:?} encoder={encoder}");
        let root = temp_root("real-segment-fallback");
        let media_dir = root.join("media");
        let out_dir = root.join("out");
        std::fs::create_dir_all(&media_dir).expect("创建素材目录");
        std::fs::create_dir_all(&out_dir).expect("创建输出目录");
        let settings = real_ffmpeg_settings(&root);
        let source = media_dir.join("短片 源.mp4");
        real_make_source(&ffmpeg, &source, "10", 5.0, false).expect("生成 5 秒短源");
        let source_frames = real_count_frames(&ffprobe, &source);
        let (runtime, rx) = real_start_runtime(&settings, &root.join("data"));
        let short_output = out_dir.join("短片段 输出.mkv");
        let fallback_preset = real_segment_preset(&encoder, 1, 10, "mkv");
        let result = real_run_segment(
            &runtime,
            &rx,
            "真实短片回退",
            &source,
            &short_output,
            fallback_preset,
            Duration::from_secs(120),
        );
        let (tasks, log) = match result {
            Ok(value) => value,
            Err(error) => {
                let _ = runtime.shutdown(true);
                panic!("短片回退失败：{error}");
            }
        };
        assert_eq!(
            tasks.first().map(|task| task.state),
            Some(TaskState::Completed),
            "短片应回退普通编码并完成：{}",
            real_summary_text(&tasks)
        );
        assert!(
            log.contains("未达到分段时长要求，改用普通编码"),
            "应记录短片回退：{}",
            real_log_tail(&log)
        );
        assert!(
            !log.contains("检查原片帧时间戳"),
            "短片回退不得扫描原片：{}",
            real_log_tail(&log)
        );
        real_assert_segment_output(&ffprobe, &short_output, source_frames, 5.0);
        real_assert_clean_output_dir(&out_dir);

        // 冲突预设（剪辑区间 + 分段）：启动前拒绝，不产出输出、不残留检查点。
        let conflict_output = out_dir.join("冲突 输出.mkv");
        let mut conflict_preset = real_segment_preset(&encoder, 1, 0, "mkv");
        conflict_preset.clip_method = EditMethod::Rough;
        let result = real_run_segment(
            &runtime,
            &rx,
            "真实冲突分段",
            &source,
            &conflict_output,
            conflict_preset,
            Duration::from_secs(60),
        );
        let (tasks, log) = match result {
            Ok(value) => value,
            Err(error) => {
                let _ = runtime.shutdown(true);
                panic!("冲突分段测试未得到终态：{error}");
            }
        };
        let _ = runtime.shutdown(true);
        let conflict = tasks
            .iter()
            .find(|task| task.name.contains("真实冲突分段"))
            .unwrap_or_else(|| panic!("冲突任务应存在：{}", real_summary_text(&tasks)));
        assert_eq!(conflict.state, TaskState::Error, "冲突预设必须在启动前失败");
        assert!(
            log.contains("剪辑区间"),
            "失败日志应包含冲突语义（剪辑区间）：{}",
            real_log_tail(&log)
        );
        assert!(!conflict_output.exists(), "冲突任务不得产出输出文件");
        real_assert_clean_output_dir(&out_dir);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 门控 4：VFR 非法输入（min=0 拒绝且不残留；短片 min>0 回退普通编码）。
    #[test]
    #[ignore = "真实 ffmpeg 门控：FFMPEGFREEUI_RS_TEST_FFMPEG=1 后 --ignored --nocapture（Linux 记录；Windows/macOS 未实机验证）"]
    fn real_segment_vfr_rejected_min0_and_short_vfr_fallback() {
        if !real_segment_gate() {
            return;
        }
        let (ffmpeg, ffprobe) = real_ffmpeg_bins();
        let encoder = real_video_encoder(&ffmpeg);
        eprintln!("[real-segment] vfr ffmpeg={ffmpeg:?} encoder={encoder}");
        let root = temp_root("real-segment-vfr");
        let media_dir = root.join("media");
        let out_dir = root.join("out");
        std::fs::create_dir_all(&media_dir).expect("创建素材目录");
        std::fs::create_dir_all(&out_dir).expect("创建输出目录");
        let settings = real_ffmpeg_settings(&root);

        // min=0 的 VFR：扫描检测到帧时间戳偏离 → 拒绝分段，无输出/无检查点残留。
        let vfr_long = media_dir.join("VFR 长源.mp4");
        real_make_vfr_source(&ffmpeg, &vfr_long, 61.0, 900).expect("生成 VFR 长源");
        let (runtime, rx) = real_start_runtime(&settings, &root.join("data"));
        let vfr_output = out_dir.join("VFR 输出.mkv");
        let result = real_run_segment(
            &runtime,
            &rx,
            "真实 VFR 拒绝",
            &vfr_long,
            &vfr_output,
            real_segment_preset(&encoder, 1, 0, "mkv"),
            Duration::from_secs(120),
        );
        let (tasks, log) = match result {
            Ok(value) => value,
            Err(error) => {
                let _ = runtime.shutdown(true);
                panic!("VFR 分段未得到终态：{error}");
            }
        };
        let vfr_task = tasks
            .iter()
            .find(|task| task.name.contains("真实 VFR 拒绝"))
            .unwrap_or_else(|| panic!("VFR 任务应存在：{}", real_summary_text(&tasks)));
        assert_eq!(
            vfr_task.state,
            TaskState::Error,
            "min=0 的 VFR 必须拒绝分段"
        );
        assert!(
            log.contains("恒帧率") || log.contains("帧偏离"),
            "VFR 拒绝日志应说明帧时间戳偏离：{}",
            real_log_tail(&log)
        );
        assert!(!vfr_output.exists(), "VFR 拒绝不得产出输出");
        real_assert_clean_output_dir(&out_dir);

        // 短片 VFR + min>0：不扫描，回退普通编码成功。
        let vfr_short = media_dir.join("VFR 短片.mp4");
        real_make_vfr_source(&ffmpeg, &vfr_short, 5.0, 60).expect("生成 VFR 短片");
        let short_frames = real_count_frames(&ffprobe, &vfr_short);
        let short_output = out_dir.join("VFR 短片输出.mkv");
        let result = real_run_segment(
            &runtime,
            &rx,
            "真实 VFR 短片回退",
            &vfr_short,
            &short_output,
            real_segment_preset(&encoder, 1, 10, "mkv"),
            Duration::from_secs(120),
        );
        let (tasks, log) = match result {
            Ok(value) => value,
            Err(error) => {
                let _ = runtime.shutdown(true);
                panic!("VFR 短片回退失败：{error}");
            }
        };
        let _ = runtime.shutdown(true);
        let short_task = tasks
            .iter()
            .find(|task| task.name.contains("真实 VFR 短片回退"))
            .unwrap_or_else(|| panic!("VFR 短片任务应存在：{}", real_summary_text(&tasks)));
        assert_eq!(
            short_task.state,
            TaskState::Completed,
            "短片 VFR 应回退普通编码并完成"
        );
        assert!(
            log.contains("未达到分段时长要求，改用普通编码"),
            "短片 VFR 应记录回退：{}",
            real_log_tail(&log)
        );
        assert!(
            !log.contains("检查原片帧时间戳"),
            "短片 VFR 回退不得扫描：{}",
            real_log_tail(&log)
        );
        real_assert_segment_output(&ffprobe, &short_output, short_frames, 5.0);
        real_assert_clean_output_dir(&out_dir);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 门控 5：音频滤镜（合并时一次处理）+ 自动字幕 + 章节 + 元数据 + MKV 封面/附件。
    #[test]
    #[ignore = "真实 ffmpeg 门控：FFMPEGFREEUI_RS_TEST_FFMPEG=1 后 --ignored --nocapture（Linux 记录；Windows/macOS 未实机验证）"]
    fn real_segment_audio_chapters_metadata_cover_attachment() {
        if !real_segment_gate() {
            return;
        }
        let (ffmpeg, ffprobe) = real_ffmpeg_bins();
        let encoder = real_video_encoder(&ffmpeg);
        eprintln!("[real-segment] extras ffmpeg={ffmpeg:?} encoder={encoder}");
        let root = temp_root("real-segment-extras");
        let media_dir = root.join("media");
        let out_dir = root.join("out");
        std::fs::create_dir_all(&media_dir).expect("创建素材目录");
        std::fs::create_dir_all(&out_dir).expect("创建输出目录");
        let settings = real_ffmpeg_settings(&root);
        let source = media_dir.join("附加流 源片.mp4");
        real_make_source(&ffmpeg, &source, "1", 61.0, true).expect("生成 61 秒立体声源");
        let source_frames = real_count_frames(&ffprobe, &source);
        // 同名 SRT（自动混流字幕）。
        std::fs::write(
            media_dir.join("附加流 源片.srt"),
            "1\n00:00:01,000 --> 00:00:05,000\n分段字幕\n",
        )
        .expect("写同名 SRT");
        // 章节 ffmetadata 文件。
        let chapters = root.join("chapters.txt");
        std::fs::write(
            &chapters,
            ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=30000\ntitle=第一章\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=30000\nEND=61000\ntitle=第二章\n",
        )
        .expect("写章节文件");
        // 封面图（单帧 png）。
        let cover = root.join("cover.png");
        real_run_program(
            &ffmpeg,
            &[
                "-hide_banner".to_owned(),
                "-loglevel".to_owned(),
                "error".to_owned(),
                "-y".to_owned(),
                "-f".to_owned(),
                "lavfi".to_owned(),
                "-i".to_owned(),
                "color=c=red:s=32x32:d=0.1".to_owned(),
                "-frames:v".to_owned(),
                "1".to_owned(),
                cover.to_string_lossy().into_owned(),
            ],
            "生成封面图",
        )
        .expect("生成封面图");

        let mut preset = real_segment_preset(&encoder, 1, 0, "mkv");
        // 音频滤镜：立体声→单声道（aformat，由合并阶段一次处理）。
        preset.audio_channels = "mono".to_owned();
        // 元数据写入。
        preset.metadata_items = vec![MetadataItem {
            field_name: "title".to_owned(),
            value: "分段测试".to_owned(),
        }];
        // 章节来源 = 文本文档 + 保留章节。
        preset.chapter_option = ChapterOption::Keep;
        preset.chapter_source = ChapterSource::TextFile;
        preset.chapter_file_path = chapters.to_string_lossy().into_owned();
        // 自动混流同名 SRT 字幕。
        preset.stream_auto_mux_srt = true;
        // MKV 封面附件。
        preset.attachment_items = vec![AttachmentItem {
            attachment_type: AttachmentType::MkvCover,
            file_path: cover.to_string_lossy().into_owned(),
        }];
        assert!(
            ffmpegfreeui_rs_core::segment::conflict(&preset).is_none(),
            "附加流分段预设不应冲突"
        );
        let output = out_dir.join("附加流 输出.mkv");
        let (runtime, rx) = real_start_runtime(&settings, &root.join("data"));
        let result = real_run_segment(
            &runtime,
            &rx,
            "真实附加流分段",
            &source,
            &output,
            preset,
            Duration::from_secs(180),
        );
        let (tasks, log) = match result {
            Ok(value) => value,
            Err(error) => {
                let _ = runtime.shutdown(true);
                panic!("附加流分段失败：{error}");
            }
        };
        let _ = runtime.shutdown(true);
        assert_eq!(
            tasks.first().map(|task| task.state),
            Some(TaskState::Completed),
            "附加流分段应完成：{}；日志尾部：{}",
            real_summary_text(&tasks),
            real_log_tail(&log)
        );
        let media = real_assert_segment_output(&ffprobe, &output, source_frames, 61.0);
        let audio = media.audio_streams().next().expect("音频流");
        assert_eq!(
            audio.channels,
            Some(1),
            "音频滤镜（aformat=mono）应在合并时生效：{:?}",
            audio.channels
        );
        assert_eq!(
            media.chapters.len(),
            2,
            "应写入 2 个章节：{:?}",
            media.chapters
        );
        assert_eq!(
            media.chapters.first().and_then(|chapter| chapter.title()),
            Some("第一章"),
            "章节标题应保留"
        );
        assert_eq!(
            media.format.tags.get("title").map(String::as_str),
            Some("分段测试"),
            "元数据 title 应写入：{:?}",
            media.format.tags
        );
        let subtle_streams: Vec<&str> = media
            .streams
            .iter()
            .map(|stream| stream.codec_type.as_str())
            .collect();
        assert!(
            subtle_streams.contains(&"subtitle"),
            "自动混流字幕应存在：{subtle_streams:?}"
        );
        // FFmpeg 9 的 Matroska `-attach` 将封面写成 attached_pic 视频流（其它构建为
        // attachment 流）；两者都视为封面/附件存在。
        let has_cover = media
            .streams
            .iter()
            .any(|stream| stream.codec_type == "attachment" || stream.is_attached_pic());
        assert!(
            has_cover,
            "MKV 封面/附件应存在（attachment 或 attached_pic）：{subtle_streams:?}"
        );
        eprintln!(
            "[real-segment] extras ok: streams={subtle_streams:?} chapters={} channels={:?}",
            media.chapters.len(),
            audio.channels
        );
        real_assert_clean_output_dir(&out_dir);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 门控 6：检查点续编（第一段校验后停止 → 重置/重跑 → 复用已校验段、只编码余下段并合并）。
    #[test]
    #[ignore = "真实 ffmpeg 门控：FFMPEGFREEUI_RS_TEST_FFMPEG=1 后 --ignored --nocapture（Linux 记录；Windows/macOS 未实机验证）"]
    fn real_segment_checkpoint_stop_and_reuse() {
        if !real_segment_gate() {
            return;
        }
        let (ffmpeg, ffprobe) = real_ffmpeg_bins();
        let encoder = real_video_encoder(&ffmpeg);
        eprintln!("[real-segment] checkpoint ffmpeg={ffmpeg:?} encoder={encoder}");
        let root = temp_root("real-segment-checkpoint");
        let media_dir = root.join("media");
        let out_dir = root.join("out");
        std::fs::create_dir_all(&media_dir).expect("创建素材目录");
        std::fs::create_dir_all(&out_dir).expect("创建输出目录");
        let settings = real_ffmpeg_settings(&root);
        let source = media_dir.join("续编 源片.mp4");
        real_make_source(&ffmpeg, &source, "1", 61.0, false).expect("生成 61 秒源");
        let source_frames = real_count_frames(&ffprobe, &source);
        let output = out_dir.join("续编 输出.mkv");
        let (runtime, rx) = real_start_runtime(&settings, &root.join("data"));
        runtime.queue.send(QueueCommand::AddPreset {
            name: "真实续编".to_owned(),
            input: source.clone(),
            output: output.clone(),
            output_auto_named: false,
            preset: Box::new(real_segment_preset(&encoder, 1, 0, "mkv")),
            allow_auto_start: true,
        });

        // 等第一段校验完成、第二段开始编码（000001.mp4 出现）后停止。
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        let mut checkpoint: Option<std::path::PathBuf> = None;
        let mut latest = Vec::new();
        let mut log = String::new();
        loop {
            drain_real_events(&rx, &mut latest, &mut log);
            if checkpoint.is_none() {
                checkpoint = real_find_checkpoint_dir(&out_dir);
            }
            if let Some(folder) = checkpoint.as_ref()
                && folder.join("000001.mp4").is_file()
            {
                break;
            }
            if std::time::Instant::now() >= deadline {
                let _ = runtime.shutdown(true);
                panic!(
                    "等待第二段开始编码超时；快照：{}；日志尾部：{}",
                    real_summary_text(&latest),
                    real_log_tail(&log)
                );
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let task_id = latest
            .first()
            .map(|task| task.id.as_str().to_owned())
            .expect("任务应存在");
        runtime.queue.stop_tasks(std::slice::from_ref(&task_id));
        let stopped_deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            drain_real_events(&rx, &mut latest, &mut log);
            if latest
                .first()
                .is_some_and(|task| task.state == TaskState::Stopped)
            {
                break;
            }
            if std::time::Instant::now() >= stopped_deadline {
                let _ = runtime.shutdown(true);
                panic!(
                    "任务未在停止请求后进入已停止：{}；日志尾部：{}",
                    real_summary_text(&latest),
                    real_log_tail(&log)
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let folder = checkpoint.expect("检查点目录应存在");
        assert!(
            folder.join("000000.mp4").is_file(),
            "停止后第一段应保留在检查点目录：{}",
            folder.display()
        );
        assert!(
            folder.join("index.json").is_file(),
            "停止后索引应保留：{}",
            folder.display()
        );
        assert!(!output.exists(), "停止时不应产出最终输出");

        // 重置并重跑：复用已校验段，合并输出；成功清理检查点。
        runtime.queue.reset_tasks(std::slice::from_ref(&task_id));
        // 排空 reset 日志（TaskLog reset 会清空本地缓存）。
        std::thread::sleep(Duration::from_millis(80));
        drain_real_events(&rx, &mut latest, &mut log);
        log.clear();
        runtime.queue.start_tasks(&[task_id]);
        let result = wait_real_terminal(&rx, Duration::from_secs(180));
        let (tasks, log) = match result {
            Ok(value) => value,
            Err(error) => {
                let _ = runtime.shutdown(true);
                panic!("续编重跑失败：{error}");
            }
        };
        let _ = runtime.shutdown(true);
        assert_eq!(
            tasks.first().map(|task| task.state),
            Some(TaskState::Completed),
            "续编重跑应完成：{}；日志尾部：{}",
            real_summary_text(&tasks),
            real_log_tail(&log)
        );
        assert!(
            log.contains("复用检查点"),
            "重跑应复用已校验分段：{}",
            real_log_tail(&log)
        );
        real_assert_segment_output(&ffprobe, &output, source_frames, 61.0);
        real_assert_clean_output_dir(&out_dir);
        eprintln!(
            "[real-segment] checkpoint ok: reuse log={}",
            log.lines()
                .find(|line| line.contains("复用检查点"))
                .unwrap_or("?")
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 门控 6：检查点损坏恢复（索引损坏→重扫重编码；篡改段→不复用；成功后清理）。
    #[test]
    #[ignore = "真实 ffmpeg 门控：FFMPEGFREEUI_RS_TEST_FFMPEG=1 后 --ignored --nocapture（Linux 记录；Windows/macOS 未实机验证）"]
    fn real_segment_checkpoint_tamper_and_corrupt_index_recovery() {
        if !real_segment_gate() {
            return;
        }
        let (ffmpeg, ffprobe) = real_ffmpeg_bins();
        let encoder = real_video_encoder(&ffmpeg);
        eprintln!("[real-segment] checkpoint-tamper ffmpeg={ffmpeg:?} encoder={encoder}");
        let root = temp_root("real-segment-tamper");
        let media_dir = root.join("media");
        let out_dir = root.join("out");
        std::fs::create_dir_all(&media_dir).expect("创建素材目录");
        std::fs::create_dir_all(&out_dir).expect("创建输出目录");
        let settings = real_ffmpeg_settings(&root);
        let source = media_dir.join("篡改 源片.mp4");
        real_make_source(&ffmpeg, &source, "1", 61.0, false).expect("生成 61 秒源");
        let source_frames = real_count_frames(&ffprobe, &source);
        let output = out_dir.join("篡改 输出.mkv");
        let (runtime, rx) = real_start_runtime(&settings, &root.join("data"));
        runtime.queue.send(QueueCommand::AddPreset {
            name: "真实篡改恢复".to_owned(),
            input: source.clone(),
            output: output.clone(),
            output_auto_named: false,
            preset: Box::new(real_segment_preset(&encoder, 1, 0, "mkv")),
            allow_auto_start: true,
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(120);
        let mut checkpoint: Option<std::path::PathBuf> = None;
        let mut latest = Vec::new();
        let mut log = String::new();
        loop {
            drain_real_events(&rx, &mut latest, &mut log);
            if checkpoint.is_none() {
                checkpoint = real_find_checkpoint_dir(&out_dir);
            }
            if let Some(folder) = checkpoint.as_ref()
                && folder.join("000001.mp4").is_file()
            {
                break;
            }
            if std::time::Instant::now() >= deadline {
                let _ = runtime.shutdown(true);
                panic!(
                    "等待第二段开始编码超时；快照：{}；日志尾部：{}",
                    real_summary_text(&latest),
                    real_log_tail(&log)
                );
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        let task_id = latest
            .first()
            .map(|task| task.id.as_str().to_owned())
            .expect("任务应存在");
        runtime.queue.stop_tasks(std::slice::from_ref(&task_id));
        let stopped_deadline = std::time::Instant::now() + Duration::from_secs(30);
        loop {
            drain_real_events(&rx, &mut latest, &mut log);
            if latest
                .first()
                .is_some_and(|task| task.state == TaskState::Stopped)
            {
                break;
            }
            if std::time::Instant::now() >= stopped_deadline {
                let _ = runtime.shutdown(true);
                panic!(
                    "任务未在停止请求后进入已停止：{}",
                    real_summary_text(&latest)
                );
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let folder = checkpoint.expect("检查点目录应存在");
        // 损坏索引 + 篡改已校验段：重跑应先重扫原片，且不得复用被篡改段。
        std::fs::write(folder.join("index.json"), "{损坏的索引".as_bytes()).expect("写损坏索引");
        let segment0 = folder.join("000000.mp4");
        let mut bytes = std::fs::read(&segment0).expect("读取第一段");
        bytes.extend_from_slice(b"TAMPER");
        std::fs::write(&segment0, bytes).expect("篡改第一段");

        runtime.queue.reset_tasks(std::slice::from_ref(&task_id));
        std::thread::sleep(Duration::from_millis(80));
        drain_real_events(&rx, &mut latest, &mut log);
        log.clear();
        runtime.queue.start_tasks(&[task_id]);
        let result = wait_real_terminal(&rx, Duration::from_secs(180));
        let (tasks, log) = match result {
            Ok(value) => value,
            Err(error) => {
                let _ = runtime.shutdown(true);
                panic!("篡改/索引损坏恢复失败：{error}");
            }
        };
        let _ = runtime.shutdown(true);
        assert_eq!(
            tasks.first().map(|task| task.state),
            Some(TaskState::Completed),
            "索引损坏/段篡改后重跑应完成：{}；日志尾部：{}",
            real_summary_text(&tasks),
            real_log_tail(&log)
        );
        assert!(
            log.contains("检查点索引损坏") || log.contains("重新扫描"),
            "索引损坏应触发重扫：{}",
            real_log_tail(&log)
        );
        assert!(
            !log.contains("复用检查点"),
            "篡改段不得被复用：{}",
            real_log_tail(&log)
        );
        real_assert_segment_output(&ffprobe, &output, source_frames, 61.0);
        real_assert_clean_output_dir(&out_dir);
        eprintln!("[real-segment] checkpoint tamper/index recovery ok");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// 门控 6：容器边界（段临时 MP4 → 最终 mkv/mov/mp4；记录失败阶段/编码器）。
    #[test]
    #[ignore = "真实 ffmpeg 门控：FFMPEGFREEUI_RS_TEST_FFMPEG=1 后 --ignored --nocapture（Linux 记录；Windows/macOS 未实机验证）"]
    fn real_segment_container_matrix() {
        if !real_segment_gate() {
            return;
        }
        let (ffmpeg, ffprobe) = real_ffmpeg_bins();
        let encoder = real_video_encoder(&ffmpeg);
        eprintln!("[real-segment] container matrix ffmpeg={ffmpeg:?} encoder={encoder}");
        for container in ["mkv", "mov", "mp4"] {
            let root = temp_root(&format!("real-segment-container-{container}"));
            let media_dir = root.join("media");
            let out_dir = root.join("out");
            std::fs::create_dir_all(&media_dir).expect("创建素材目录");
            std::fs::create_dir_all(&out_dir).expect("创建输出目录");
            let settings = real_ffmpeg_settings(&root);
            let source = media_dir.join(format!("容器源 {container}.mp4"));
            let output = out_dir.join(format!("容器输出.{container}"));
            real_make_source(&ffmpeg, &source, "1", 61.0, false).expect("生成 61 秒源");
            let source_frames = real_count_frames(&ffprobe, &source);
            let (runtime, rx) = real_start_runtime(&settings, &root.join("data"));
            let preset = real_segment_preset(&encoder, 1, 0, container);
            let result = real_run_segment(
                &runtime,
                &rx,
                &format!("真实容器 {container}"),
                &source,
                &output,
                preset,
                Duration::from_secs(180),
            );
            let (tasks, log) = match result {
                Ok(value) => value,
                Err(error) => {
                    let _ = runtime.shutdown(true);
                    panic!("容器 {container} 分段失败：{error}");
                }
            };
            let _ = runtime.shutdown(true);
            // 已知容器/编码器限制：AV1 只能封装在 MP4/AVIF，MOV 头写入失败（不得静默回退）。
            let known_unsupported = encoder == "libsvtav1" && container == "mov";
            if known_unsupported {
                assert_eq!(
                    tasks.first().map(|task| task.state),
                    Some(TaskState::Error),
                    "libsvtav1 + mov 应作为已知不支持组合失败：{}；日志尾部：{}",
                    real_summary_text(&tasks),
                    real_log_tail(&log)
                );
                assert!(
                    log.contains("Could not write header")
                        || log.contains("only supported")
                        || log.contains("封装头"),
                    "失败日志应指向封装头/容器不支持：{}",
                    real_log_tail(&log)
                );
                assert!(
                    real_find_checkpoint_dir(&out_dir).is_some(),
                    "合并失败应保留 .3fui-* 分段以便重试：{:?}",
                    real_segment_residues(&out_dir)
                );
                eprintln!(
                    "[real-segment] container {container} + {encoder}: known unsupported (failed at merge, checkpoint retained)"
                );
                let _ = std::fs::remove_dir_all(&root);
                continue;
            }
            if tasks.first().map(|task| task.state) != Some(TaskState::Completed) {
                panic!(
                    "容器 {container} 未完成（编码器 {encoder}）：{}；日志尾部：{}",
                    real_summary_text(&tasks),
                    real_log_tail(&log)
                );
            }
            real_assert_segment_output(&ffprobe, &output, source_frames, 61.0);
            real_assert_clean_output_dir(&out_dir);
            eprintln!("[real-segment] container {container} ok: encoder={encoder}");
            let _ = std::fs::remove_dir_all(&root);
        }
    }

    /// `QueueWiring::snapshot_shared` 复用同一 `Arc<[TaskSummary]>`，
    /// 仅在引擎 Snapshot 事件到达后替换；`snapshot()` 保持兼容克隆语义。
    #[test]
    fn snapshot_shared_reuses_arc_until_snapshot_event() {
        let root = temp_root("snapshot-shared");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let bus = AppBus::new();
        let runtime = QueueRuntime::start(&test_settings(), &paths, &bus).expect("启动队列引擎");
        let first = runtime.queue.snapshot_shared();
        assert!(first.is_empty());
        let again = runtime.queue.snapshot_shared();
        assert!(
            Arc::ptr_eq(&first, &again),
            "无新 Snapshot 事件时应复用同一 Arc"
        );
        runtime
            .queue
            .add_command_line_task("共享快照任务", Vec::new(), false);
        assert!(
            wait_until(
                || runtime.queue.snapshot_shared().len() == 1,
                Duration::from_secs(3)
            ),
            "新 Snapshot 事件应替换共享快照"
        );
        let updated = runtime.queue.snapshot_shared();
        assert!(!Arc::ptr_eq(&first, &updated));
        assert_eq!(updated[0].name, "共享快照任务");
        assert!(Arc::ptr_eq(&updated, &runtime.queue.snapshot_shared()));
        assert_eq!(
            runtime.queue.snapshot().len(),
            1,
            "兼容 snapshot() 仍返回列表"
        );
        assert_eq!(runtime.queue.stats().pending, 1);
        let shutdown = runtime.shutdown(false);
        assert!(!shutdown.timed_out);
        std::fs::remove_dir_all(&root).ok();
    }

    /// 事件转发批次收集保持顺序并一次取出全部已排队事件；后续新事件留待下一批。
    #[test]
    fn event_forward_batch_preserves_order() {
        let (tx, rx) = crossbeam_channel::unbounded();
        for index in 0..5 {
            tx.send(QueueEvent::TaskUpdated(TaskId::from_string(format!(
                "task-{index}"
            ))))
            .expect("发送事件");
        }
        let first = rx.recv().expect("首条事件");
        let batch = drain_event_batch(&rx, first);
        assert_eq!(batch.len(), 5, "应把已排队的 5 条事件合并为一批");
        for (index, event) in batch.iter().enumerate() {
            match event {
                QueueEvent::TaskUpdated(id) => {
                    assert_eq!(id.as_str(), format!("task-{index}"), "批内顺序必须保持")
                }
                other => panic!("意外事件：{other:?}"),
            }
        }
        assert!(rx.try_recv().is_err(), "批后通道应为空");
        // 新事件到达后进入下一批（不丢事件、不阻塞）。
        tx.send(QueueEvent::QueueChanged).expect("发送后续事件");
        let next = rx.recv().expect("后续事件");
        assert_eq!(drain_event_batch(&rx, next), vec![QueueEvent::QueueChanged]);
    }
}

// ---------------------------------------------------------------------------
// Windows 专项：引擎配置必须注入原生平台能力（亲和性 / 回收站）
//
// 上方的 `mod tests` 是 `cfg(all(test, unix))`（依赖 sh/进程组），因此这里单独放
// Windows 也能跑的接线断言。
// ---------------------------------------------------------------------------

#[cfg(all(test, windows))]
mod windows_wiring_tests {
    use super::*;
    use crate::cli::parse_startup_args;

    #[test]
    fn build_engine_config_injects_native_recycle_and_affinity() {
        let root =
            std::env::temp_dir().join(format!("ffmpegfreeui-rs-wiring-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("创建临时数据目录");
        let paths = DataPaths::from_root(&root);
        let settings = Settings::default();
        let table = FeatureProgramsTable::all_same("ffmpeg", "ffprobe");
        let config = build_engine_config(&settings, &paths, &table);

        // 不注入时「删除到回收站」会退化为永久删除。
        assert!(
            config.recycle.is_some(),
            "Windows 必须注入原生回收站实现（SHFileOperationW）"
        );
        // core 不再 spawn taskset，能力必须由平台端口提供。
        assert!(
            config.process_control.supports_affinity(),
            "Windows 必须支持处理器核心绑定（SetProcessAffinityMask）"
        );

        // 注入的实现必须是可用的原生端口，且**不得谎报**：
        // 行为级铁证（`$Recycle.Bin` 的 `$I` 元数据命中）在
        // `crates/platform/tests/recycle_windows.rs` 里断言；这里只做接线层检查。
        let probe = root.join("回收站 探针.mp4");
        std::fs::write(&probe, b"x").expect("写临时文件");
        let recycle = config.recycle.as_ref().expect("回收站端口");
        let recycled = recycle(&probe);
        eprintln!(
            "[wiring] 回收站端口 recycled={recycled}；原路径仍存在={}",
            probe.exists()
        );
        if recycled {
            assert!(!probe.exists(), "回收站端口声称成功时原路径必须已消失");
        } else {
            // 低完整性/受限令牌无法写 `C:\$Recycle.Bin\<SID>` 时 shell32 会静默永久删除，
            // 端口如实返回 false，由引擎记录「回收站不可用，已回退永久删除」。
            // 此时原路径可能已被 shell 删掉，也可能是端口主动放弃——两种都不谎报。
            eprintln!("[wiring] 回收站端口返回 false：由引擎回退永久删除并如实记录原因");
        }
        let _ = std::fs::remove_file(&probe);

        std::fs::remove_dir_all(&root).ok();
    }

    /// `-i <输入> --preset-file <预设>` 建的队列任务必须声明「输出自动命名」，
    /// 否则输出路径为空 → 命令行以 `""` 结尾 → ffmpeg 立即失败。
    #[test]
    fn startup_preset_task_marks_output_auto_named() {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-wiring-startup-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).expect("创建临时数据目录");
        let paths = DataPaths::from_root(&root);
        let store = PresetStore::new(paths.preset_dir.clone());
        let args = parse_startup_args(&[
            "-i".to_owned(),
            "C:\\视频\\输入 文件.mkv".to_owned(),
            "--preset-file".to_owned(),
            "RTX50 AV1".to_owned(),
        ]);
        let (queue_tx, queue_rx) = crossbeam_channel::unbounded();
        let (event_tx, _event_rx) = crossbeam_channel::unbounded();
        let settings = Settings::default();
        let switches = QueueRuntimeSwitches::new(&settings);
        let warnings = handle_startup_args(&args, &queue_tx, &event_tx, &store, &switches);
        assert!(warnings.is_empty(), "内置预设不应告警：{warnings:?}");

        match queue_rx.try_recv().expect("启动参数应产生一条队列命令") {
            QueueCommand::AddPreset {
                input,
                output,
                output_auto_named,
                ..
            } => {
                assert_eq!(input, PathBuf::from("C:\\视频\\输入 文件.mkv"));
                assert!(
                    output.as_os_str().is_empty(),
                    "启动参数不提供输出路径（由引擎按预设命名）"
                );
                assert!(
                    output_auto_named,
                    "必须声明自动命名，否则空输出会导致 ffmpeg 立即失败"
                );
            }
            other => panic!("期望 AddPreset，实际 {other:?}"),
        }
        std::fs::remove_dir_all(&root).ok();
    }
}
