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
use ffmpegfreeui_rs_core::command::{CommandStage, generate_plan};
use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::preset::builtin::builtin_presets;
use ffmpegfreeui_rs_core::preset::io::{PresetError, PresetStore};
use ffmpegfreeui_rs_core::queue::{
    EngineConfig, QueueCommand, QueueEngine, QueueEvent, RuntimeSettings, TaskId, TaskState,
    TaskSummary, format_process_name,
};
use ffmpegfreeui_rs_core::settings::{DataPaths, QUEUE_REFRESH_INTERVAL_OPTIONS_MS, Settings};
use ffmpegfreeui_rs_platform::engine_adapter::{platform_planner, platform_runner};
use ffmpegfreeui_rs_platform::ffmpeg::{FfmpegPaths, resolve as resolve_ffmpeg};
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

/// 命令行/查看参数展示所需的设置快照（3FUI 进程名）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommandSettings {
    /// ffmpeg 进程显示名（空 = `ffmpeg`）。
    pub ffmpeg_display: String,
    /// ffprobe 进程显示名（空 = `ffprobe`）。
    pub ffprobe_display: String,
}

impl CommandSettings {
    /// 由设置构造（3FUI `替代进程文件名` 导入映射到 `paths.ffmpeg`）。
    pub fn from_settings(settings: &Settings) -> Self {
        let ffmpeg = settings.paths.ffmpeg.trim();
        let ffprobe = settings.paths.ffprobe.trim();
        Self {
            ffmpeg_display: if ffmpeg.is_empty() { "ffmpeg" } else { ffmpeg }.to_owned(),
            ffprobe_display: if ffprobe.is_empty() {
                "ffprobe"
            } else {
                ffprobe
            }
            .to_owned(),
        }
    }
}

/// 队列接线句柄：持有引擎命令发送端与共享快照，可克隆给后台线程/UI。
#[derive(Clone)]
pub struct QueueWiring {
    command_tx: Sender<QueueCommand>,
    snapshot: Arc<Mutex<Vec<TaskSummary>>>,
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
}

impl QueueRuntimeSwitches {
    fn new(settings: &Settings) -> Self {
        Self {
            auto_start: Arc::new(AtomicBool::new(settings.queue.auto_start)),
            refresh_interval_ms: Arc::new(AtomicUsize::new(refresh_interval_ms(settings) as usize)),
            play_finished_sound: Arc::new(AtomicBool::new(settings.behavior.play_finished_sound)),
            command_settings: Arc::new(RwLock::new(CommandSettings::from_settings(settings))),
            log_keep: Arc::new(AtomicUsize::new(settings.queue.log_keep)),
            log_performance: Arc::new(AtomicBool::new(settings.queue.log_performance)),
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
        if let Ok(mut command_settings) = self.command_settings.write() {
            *command_settings = CommandSettings::from_settings(settings);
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
    /// ffmpeg 路径解析失败时返回 `None`（向总线发错误通知，UI 仍可启动）。
    pub fn start(settings: &Settings, paths: &DataPaths, app_bus: &AppBus) -> Option<Self> {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
            .unwrap_or_default();
        let ffmpeg = match resolve_ffmpeg(&settings.paths, &exe_dir) {
            Ok(ffmpeg) => ffmpeg,
            Err(error) => {
                app_bus.notice(NoticeLevel::Error, format!("队列引擎未启动：{error}"));
                return None;
            }
        };

        // 启动恢复由引擎 `startup` 静默完成（加载 QueueTasks.json / 迁移旧缓存
        // 坏文件保留并广播 QueueLoadFailed），app 不再窥视旧缓存、不再提示「已恢复 N 个」。
        let config = build_engine_config(settings, paths, &ffmpeg);
        let (command_tx, event_rx) = QueueEngine::start(config);
        let snapshot: Arc<Mutex<Vec<TaskSummary>>> = Arc::new(Mutex::new(Vec::new()));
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
        let event_forwarder = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-queue-events".to_owned())
            .spawn(move || {
                while let Ok(event) = event_rx.recv() {
                    match &event {
                        QueueEvent::Snapshot(tasks) => {
                            if let Ok(mut guard) = forward_snapshot.lock() {
                                *guard = tasks.clone();
                            }
                        }
                        QueueEvent::Finished { errors, completed } => {
                            let _ = finished_tx.send((*errors, *completed));
                        }
                        // 退出前立即保存的应答：唤醒 UI 线程(`QueueWiring::save_now`)。
                        QueueEvent::QueueSaved { error, .. } => {
                            forward_save_slot.complete(error.clone().map_or(Ok(()), Err));
                        }
                        // 3FUI `FormMain_v6.vb:57-61`：恢复持久化队列失败 →
                        // `ExOverlayMsgBox（Me, "恢复编码队列失败：" & 异常.Message, Critical, "恢复失败"）`。
                        // 引擎已保留原文件、不阻塞启动；app 经 UiEventSink 弹阻塞式 Critical 错误模态
                        // （标题「恢复失败」逐字，正文逐字前缀 + 引擎错误文本）。
                        QueueEvent::QueueLoadFailed { path, error } => {
                            eprintln!(
                                "[ffmpegfreeui-rs][错误] 恢复编码队列失败：{error}（{}）",
                                path.display()
                            );
                            if let Some(sink) = crate::ui_event_sink::ui_event_sink() {
                                sink.push(queue_load_failed_ui_event(error));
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
                    forward_bridge.apply_event(&event);
                    let _ = event_tx.send(AppEvent::Queue(event));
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
    /// 最新任务快照（每帧调用；内部 Mutex 低成本克隆）。
    pub fn snapshot(&self) -> Vec<TaskSummary> {
        self.snapshot
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    /// 队列统计（由快照派生）。
    pub fn stats(&self) -> QueueStats {
        let tasks = self.snapshot();
        let mut stats = QueueStats::default();
        for task in &tasks {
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
        self.snapshot()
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
            .snapshot()
            .into_iter()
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
        self.switches.apply(settings);
        let path = PathBuf::from(settings.paths.ffmpeg.trim());
        let probe_path = PathBuf::from(settings.paths.ffprobe.trim());
        self.send(QueueCommand::ReloadSettings(Box::new(RuntimeSettings {
            concurrency_setting: settings.queue.concurrency.saturating_sub(1),
            auto_start: settings.queue.auto_start,
            log_keep: settings.queue.log_keep,
            progress_log_keep: settings.queue.progress_log_keep,
            failed_output_delete: settings.behavior.failed_output_delete,
            // 空字符串保留引擎现有路径（设置页清空时回退自动探测需重启）。
            ffmpeg: if path.as_os_str().is_empty() {
                PathBuf::new()
            } else {
                path
            },
            ffprobe: if probe_path.as_os_str().is_empty() {
                PathBuf::new()
            } else {
                probe_path
            },
            ffmpeg_display: CommandSettings::from_settings(settings).ffmpeg_display,
            ffprobe_display: CommandSettings::from_settings(settings).ffprobe_display,
            affinity_cores: settings.queue.processor_affinity_cores(),
            task_name_obfuscation: settings.behavior.task_name_obfuscation,
        })));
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

    /// 添加现成命令行任务（携带输入/输出路径，供集成工具任务展示/定位/复制）。
    pub fn add_command_line_task_with_paths(
        &self,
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
            allow_auto_start: effective_auto_start,
        });
    }

    /// 复制任务命令行文本（供 UI「复制命令行」；`None` 表示无法重建）。
    pub fn command_line_text(&self, id: &str) -> Option<String> {
        let summary = self
            .snapshot()
            .into_iter()
            .find(|task| task.id.as_str() == id)?;
        let text = task_command_text(&summary, &self.command_settings());
        (!text.is_empty()).then_some(text)
    }
}

/// 按 3FUI `获取任务执行命令行文本` 生成一个任务的「实际命令行」：
///
/// - 已有步骤：直接用步骤快照（引擎已按实际进程名填充，未启动步骤按当前设置生成）；
/// - 预设任务：按当前输入/输出实时生成阶段化命令行（输出未分配时按预设计算）；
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
        let plan = generate_plan(preset, &summary.input, &output, None, "");
        let lines: Vec<String> = plan
            .stages
            .iter()
            .map(|stage| format_actual_command(settings, stage.stage, &stage.display))
            .collect();
        return lines.join("\n");
    }
    if let Some(argv) = summary.command_line_args.as_ref() {
        let display = ffmpegfreeui_rs_core::queue::display_argv(argv);
        return format_actual_command(settings, CommandStage::NormalSingle, &display);
    }
    String::new()
}

/// 3FUI `格式化实际执行命令行`：进程显示名 + 实际参数文本。
fn format_actual_command(settings: &CommandSettings, stage: CommandStage, display: &str) -> String {
    let program = if stage == CommandStage::ProbeDuration {
        settings.ffprobe_display.as_str()
    } else {
        settings.ffmpeg_display.as_str()
    };
    let program = format_process_name(program);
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
    ffmpeg: &FfmpegPaths,
) -> EngineConfig {
    let mut config = EngineConfig::new(platform_runner(), platform_planner(ffmpeg), paths.clone());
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
    config.ffmpeg = ffmpeg.ffmpeg.clone();
    config.ffprobe = ffmpeg.ffprobe.clone();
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
    // 3FUI 性能调度/功能设定：处理器核心（下次子进程启动生效）与任务名称混淆（入队时生效）。
    config.affinity_cores = settings.queue.processor_affinity_cores();
    config.task_name_obfuscation = settings.behavior.task_name_obfuscation;
    let command_settings = CommandSettings::from_settings(settings);
    config.ffmpeg_display = command_settings.ffmpeg_display;
    config.ffprobe_display = command_settings.ffprobe_display;
    if !settings.paths.work_dir.trim().is_empty() {
        config.work_dir = Some(PathBuf::from(settings.paths.work_dir.trim()));
    }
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

/// 3FUI `FormMain_v6.vb:57-61` 恢复持久化队列失败的 Critical 错误模态事件：
/// 标题逐字「恢复失败」，正文逐字「恢复编码队列失败：{引擎错误文本}」。
///
/// 引擎 `QueueLoadFailed.path` 用于日志；模态正文与 3FUI `ExOverlayMsgBox` 一致（只用异常消息）。
fn queue_load_failed_ui_event(error: &str) -> ffmpegfreeui_rs_ui::events::AppUiEvent {
    ffmpegfreeui_rs_ui::events::AppUiEvent::ShowErrorDialog {
        title: "恢复失败".to_owned(),
        message: format!("恢复编码队列失败：{error}"),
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
    use ffmpegfreeui_rs_core::queue::cache::PendingTaskCache;
    use ffmpegfreeui_rs_core::queue::{QueueEvent as CoreQueueEvent, cache};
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

    /// 需要本机 ffmpeg 可解析；解析失败时跳过（CI 无声环境）。
    fn can_start() -> bool {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
            .unwrap_or_default();
        resolve_ffmpeg(&Settings::default().paths, &exe_dir).is_ok()
    }

    /// 引擎配置必须注入平台进程控制端口：Windows 用 PID+创建时间+启动标识；其它平台保持默认。
    #[test]
    fn build_engine_config_injects_platform_process_control() {
        let root = temp_root("process-control");
        let paths = DataPaths::from_root(&root);
        let settings = test_settings();
        let ffmpeg = FfmpegPaths {
            ffmpeg: PathBuf::from("ffmpeg"),
            ffprobe: PathBuf::from("ffprobe"),
            ffplay: None,
        };
        let config = build_engine_config(&settings, &paths, &ffmpeg);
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
        // 退出：无运行任务 → wait 模式（引擎保存未处理缓存）。
        let shutdown = runtime.shutdown(false);
        assert!(!shutdown.timed_out, "等待引擎退出超时");
        let cache_path = cache::cache_file_path(&paths);
        assert!(cache_path.is_file(), "未处理任务缓存未保存");
        let bytes = std::fs::read(&cache_path).expect("读取缓存");
        let cached: PendingTaskCache = serde_json::from_slice(&bytes).expect("解析缓存");
        assert_eq!(cached.version, cache::CACHE_VERSION);
        assert_eq!(cached.tasks.len(), 1);
        assert_eq!(cached.tasks[0].name, "测试命令行任务");
        assert!(!cached.tasks[0].allow_auto_start);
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
        assert_eq!(queue.command_settings().ffmpeg_display, "ffmpeg");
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
        assert_eq!(command_settings.ffmpeg_display, "ffmpeg");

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

        let file = ffmpegfreeui_rs_core::queue::persistence::load_queue(&paths)
            .expect("加载队列文件")
            .expect("队列文件存在");
        assert_eq!(file.tasks.len(), 1);
        assert_eq!(file.tasks[0].name, "待保存任务");
        let _ = runtime.shutdown(false);
        std::fs::remove_dir_all(&root).ok();
    }

    /// 对齐上游 6.6.0：坏队列文件在加载时归档为 `.corrupt-*`，归档后保存可重建。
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
        let broken = "{ 坏队列文件";
        std::fs::write(&queue_path, broken).expect("写坏队列文件");

        let bus = AppBus::new();
        let runtime = QueueRuntime::start(&test_settings(), &paths, &bus).expect("启动队列引擎");
        runtime
            .queue
            .save_now()
            .expect("坏文件归档后保存应成功（空队列 → 删除主/备文件）");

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
        assert_eq!(
            std::fs::read_to_string(&archived[0]).expect("读取归档文件"),
            broken,
            "归档必须保留原始数据"
        );
        assert!(
            !queue_path.exists(),
            "空队列保存后主文件应被删除（归档后不再保留坏主文件）"
        );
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
        let broken = "{ 坏队列文件";
        std::fs::write(&queue_path, broken).expect("写坏队列文件");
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

    ///  复审：`QueueLoadFailed` 走 Critical 错误模态（非 toast）：
    /// 标题逐字「恢复失败」、正文「恢复编码队列失败：{引擎错误}」(3FUI `FormMain_v6.vb:57-61`)。
    #[test]
    fn queue_load_failed_emits_3fui_error_modal_event() {
        match queue_load_failed_ui_event("队列持久化文件格式或版本不受支持") {
            ffmpegfreeui_rs_ui::events::AppUiEvent::ShowErrorDialog { title, message } => {
                assert_eq!(title, "恢复失败", "标题必须逐字");
                assert_eq!(
                    message, "恢复编码队列失败：队列持久化文件格式或版本不受支持",
                    "正文必须逐字前缀 + 引擎错误文本"
                );
            }
            other => panic!("恢复失败必须是 ShowErrorDialog 模态事件：{other:?}"),
        }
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
        let file = ffmpegfreeui_rs_core::queue::persistence::load_queue(&paths)
            .expect("加载队列文件")
            .expect("队列文件存在");
        assert_eq!(file.tasks.len(), 1);
        assert_eq!(file.tasks[0].state, TaskState::Pending);
        assert!(
            file.tasks[0].allow_auto_start,
            "Detach 退出不得改写 Pending 的 allow_auto_start（旧 WaitRunning 会清零）"
        );
        assert!(
            !ffmpegfreeui_rs_core::queue::cache::cache_file_path(&paths).is_file(),
            "Detach 退出不得写旧 QueuePendingTasks_v6.json"
        );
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
        let fake_ffmpeg = root.join("fake-ffmpeg");
        let fake_ffprobe = root.join("fake-ffprobe");
        std::fs::write(&fake_ffmpeg, "#!/bin/sh\nsleep 60\n").expect("写假 ffmpeg");
        std::fs::write(&fake_ffprobe, "#!/bin/sh\nexit 0\n").expect("写假 ffprobe");
        for exe in [&fake_ffmpeg, &fake_ffprobe] {
            let mut permissions = std::fs::metadata(exe).expect("读取假程序").permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(exe, permissions).expect("设置假程序可执行");
        }
        let mut settings = test_settings();
        settings.paths.ffmpeg = fake_ffmpeg.to_string_lossy().into_owned();
        settings.paths.ffprobe = fake_ffprobe.to_string_lossy().into_owned();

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
        let file = ffmpegfreeui_rs_core::queue::persistence::load_queue(&paths)
            .expect("加载队列文件")
            .expect("队列文件存在");
        assert_eq!(file.tasks.len(), 1);
        assert_eq!(file.tasks[0].state, TaskState::Running);
        let saved = file.tasks[0]
            .restored
            .as_ref()
            .expect("Detach 前必须保存恢复进程身份");
        assert_eq!(saved.pid, pid);
        assert!(saved.start_ticks > 0, "必须保存 starttime 防 PID 复用");
        assert!(!saved.boot_id.is_empty(), "必须保存 boot_id");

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
        let ffmpeg = FfmpegPaths {
            ffmpeg: PathBuf::from("ffmpeg"),
            ffprobe: PathBuf::from("ffprobe"),
            ffplay: None,
        };
        let config = build_engine_config(&settings, &paths, &ffmpeg);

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
