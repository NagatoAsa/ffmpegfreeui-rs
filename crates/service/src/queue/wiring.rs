//! 队列引擎接线（自 app `queue_wiring` 迁移）。
//!
//! 职责：
//! - 构造引擎配置（`platform::engine_adapter` 生产端口、功能程序表、输出根）并暴露
//!   [`ServiceRuntime`](crate::runtime::ServiceRuntime) 启动单所有者引擎线程；
//! - 提供线程安全的查询/命令 API（快照、开始/暂停/恢复/停止/移除/重置/排序/复制命令行）；
//! - 运行期设置重载（8 功能路径 + 自动开始/并发/日志/自恢复）与退出保存/Detach 语义。
//!
//! 本模块不依赖 app/UI/网络/异步；事件转发与启动参数消费在 service `runtime` 与
//! app `startup` 适配层。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender};
use ffmpegfreeui_rs_core::ffmpeg::{FeatureProgramsTable, FfmpegFeature};
use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::queue::{
    BatchPresetSpec, EngineConfig, QueueCommand, TaskId, TaskState, TaskSummary,
};
use ffmpegfreeui_rs_core::settings::{DataPaths, QUEUE_REFRESH_INTERVAL_OPTIONS_MS, Settings};
use ffmpegfreeui_rs_platform::engine_adapter::{platform_feature_planner, platform_runner};
use ffmpegfreeui_rs_platform::ffmpeg::resolve_queue_programs;
use ffmpegfreeui_rs_platform::process::platform_process_control;

#[cfg(test)]
pub(crate) use super::command::current_exe_dir;
pub(crate) use super::command::to_task_ids;
pub use super::command::{CommandSettings, task_command_text};

/// 退出等待完成的上限（引擎在无运行任务时可立即结束）。
pub(crate) const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// 退出前立即保存队列的等待上限（`SaveQueueNow` → `QueueSaved`）。
///
/// 引擎保存是纯本地原子写（毫秒级），2s 仅用于防止引擎线程已异常退出时 UI 永久阻塞。
pub const SAVE_QUEUE_TIMEOUT: Duration = Duration::from_secs(2);

/// 队列接线句柄：持有引擎命令发送端与共享快照，可克隆给后台线程/UI。
#[derive(Clone)]
pub struct QueueWiring {
    pub(crate) command_tx: Sender<QueueCommand>,
    /// 当前队列摘要（共享只读；事件线程整批替换，`snapshot_shared` 只克隆 Arc）。
    pub(crate) snapshot: Arc<Mutex<Arc<[TaskSummary]>>>,
    pub(crate) switches: QueueRuntimeSwitches,
    /// 退出前保存的同步等待槽（`SaveQueueNow` → `QueueSaved`）。
    pub(crate) save_slot: Arc<SaveSlot>,
}

/// 退出前保存的同步等待槽：UI 线程发 `SaveQueueNow` 后阻塞等待引擎应答。
///
/// 事件转发线程收到 `QueueEvent::QueueSaved` 时写入结果并唤醒等待者；
/// `save_now` 用 [`SAVE_QUEUE_TIMEOUT`] 兜底，避免引擎已退出时永久阻塞。
#[derive(Default)]
pub(crate) struct SaveSlot {
    outcome: Mutex<Option<Result<(), String>>>,
    ready: Condvar,
}

impl SaveSlot {
    /// 清空上一轮结果（每次保存前调用，避免读到旧应答）。
    pub(crate) fn reset(&self) {
        if let Ok(mut guard) = self.outcome.lock() {
            *guard = None;
        }
    }

    /// 事件转发线程调用：写入保存结果并唤醒等待者。
    pub(crate) fn complete(&self, outcome: Result<(), String>) {
        if let Ok(mut guard) = self.outcome.lock() {
            *guard = Some(outcome);
            self.ready.notify_all();
        }
    }

    /// 等待保存结果；超时返回 `None`。
    pub(crate) fn wait(&self, timeout: Duration) -> Option<Result<(), String>> {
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
    /// 功能程序路径解析起点（`ServiceConfig::exe_dir`；不再每次读取 `current_exe`）。
    exe_dir: Arc<PathBuf>,
}

impl QueueRuntimeSwitches {
    pub(crate) fn new(settings: &Settings, exe_dir: &Path) -> Self {
        let exe_dir = Arc::new(exe_dir.to_path_buf());
        Self {
            auto_start: Arc::new(AtomicBool::new(settings.queue.auto_start)),
            refresh_interval_ms: Arc::new(AtomicUsize::new(refresh_interval_ms(settings) as usize)),
            play_finished_sound: Arc::new(AtomicBool::new(settings.behavior.play_finished_sound)),
            command_settings: Arc::new(RwLock::new(CommandSettings::from_settings(
                settings,
                exe_dir.as_path(),
            ))),
            log_keep: Arc::new(AtomicUsize::new(settings.queue.log_keep)),
            log_performance: Arc::new(AtomicBool::new(settings.queue.log_performance)),
            self_recovery_enabled: Arc::new(AtomicBool::new(settings.queue.self_recovery_enabled)),
            exe_dir,
        }
    }

    fn exe_dir(&self) -> &Path {
        self.exe_dir.as_path()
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
            *command_settings = CommandSettings::from_settings(settings, self.exe_dir());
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

/// 取出一个事件批：首条 + 已排队事件（保持通道顺序），批末由调用方统一处理/发布。
pub(crate) fn drain_event_batch(
    rx: &Receiver<ffmpegfreeui_rs_core::queue::QueueEvent>,
    first: ffmpegfreeui_rs_core::queue::QueueEvent,
) -> Vec<ffmpegfreeui_rs_core::queue::QueueEvent> {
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

impl QueueWiring {
    /// 由 service runtime 构造接线句柄（字段共享给事件线程/保存槽）。
    pub(crate) fn new(
        command_tx: Sender<QueueCommand>,
        snapshot: Arc<Mutex<Arc<[TaskSummary]>>>,
        switches: QueueRuntimeSwitches,
        save_slot: Arc<SaveSlot>,
    ) -> Self {
        Self {
            command_tx,
            snapshot,
            switches,
            save_slot,
        }
    }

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

    /// 当前全局自动开始开关（启动参数消费方据此决定新任务是否自动开始）。
    pub fn auto_start_enabled(&self) -> bool {
        self.switches.auto_start.load(Ordering::Relaxed)
    }

    /// 当前任务日志保留行数开关（供 app 队列桥构造/共享；设置重载即时更新）。
    pub fn log_keep(&self) -> Arc<AtomicUsize> {
        Arc::clone(&self.switches.log_keep)
    }

    /// 当前任务日志性能计数器开关（供 app 队列桥构造/共享；设置重载即时更新）。
    pub fn log_performance(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.switches.log_performance)
    }

    /// 当前批次完成提示音开关（供 app 事件适配/设置重载共享）。
    pub fn play_finished_sound(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.switches.play_finished_sound)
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

    /// 运行时设置重载：更新共享开关、重解析 8 功能路径并下发引擎命令。
    ///
    /// 设置页保存成功后经 `UiQueueBridge::reload_settings`（`QueueBridge` 全局桥）调用，
    /// 即时生效、无需重启引擎。
    pub fn reload_settings(&self, settings: &Settings) {
        let previous_self_recovery = self.switches.self_recovery_enabled.load(Ordering::Relaxed);
        self.switches.apply(settings);
        let feature_programs =
            resolve_queue_programs(&settings.ffmpeg_versions, self.switches.exe_dir());
        self.send(QueueCommand::ReloadSettings(Box::new(
            ffmpegfreeui_rs_core::queue::RuntimeSettings {
                concurrency_setting: settings.queue.concurrency.saturating_sub(1),
                auto_start: settings.queue.auto_start,
                log_keep: settings.queue.log_keep,
                progress_log_keep: settings.queue.progress_log_keep,
                failed_output_delete: settings.behavior.failed_output_delete,
                feature_programs,
                affinity_cores: settings.queue.processor_affinity_cores(),
                task_name_obfuscation: settings.behavior.task_name_obfuscation,
            },
        )));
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

/// 构造引擎配置（settings → EngineConfig）。
pub(crate) fn build_engine_config(
    settings: &Settings,
    paths: &DataPaths,
    feature_programs: &FeatureProgramsTable,
    output_roots: Option<Vec<PathBuf>>,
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
    if let Some(roots) = output_roots {
        config = config.with_output_roots(roots);
    }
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_core::ffmpeg::FeatureProgramsTable;
    use ffmpegfreeui_rs_core::queue::{QueueEvent, TaskId};
    use ffmpegfreeui_rs_core::settings::Settings;
    use std::path::PathBuf;

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("系统时间")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-wiring-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).expect("创建临时数据目录");
        root
    }

    /// 引擎配置必须注入平台进程控制端口：Windows 用 PID+创建时间+启动标识；其它平台保持默认。
    #[test]
    fn build_engine_config_injects_platform_process_control() {
        let root = temp_root("process-control");
        let paths = DataPaths::from_root(&root);
        let mut settings = Settings::default();
        settings.queue.auto_start = false;
        settings.queue.refresh_interval_ms = 200;
        let table = FeatureProgramsTable::all_same("ffmpeg", "ffprobe");
        let config = build_engine_config(&settings, &paths, &table, None);
        assert_eq!(
            config.feature_programs, table,
            "引擎配置必须持有按功能解析出的程序表"
        );
        assert!(
            config.output_roots.is_none(),
            "桌面输出根保持 None（不限制输出位置）"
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
    fn runtime_switches_apply_settings_saved_from_settings_page() {
        // 设置页保存后 `QueueWiring::reload_settings` 会调用 `QueueRuntimeSwitches::apply`；
        // 这里直接验证桥接开关（队列页刷新间隔、日志缓冲上限、性能计数器、提示音）
        // 能被新设置即时更新（无需重启引擎）。
        let exe_dir = current_exe_dir();
        let switches = QueueRuntimeSwitches::new(&Settings::default(), &exe_dir);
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
            resolve_queue_programs(&settings.ffmpeg_versions, &exe_dir)
        );

        // 非 3FUI 5 档的旧值回退默认 1000ms（队列页/桥的运行时语义一致）。
        settings.queue.refresh_interval_ms = 250;
        switches.apply(&settings);
        assert_eq!(switches.refresh_interval_ms.load(Ordering::Relaxed), 1000);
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
// ---------------------------------------------------------------------------

#[cfg(all(test, windows))]
mod windows_wiring_tests {
    use super::*;
    use ffmpegfreeui_rs_core::ffmpeg::FeatureProgramsTable;
    use ffmpegfreeui_rs_core::settings::Settings;

    #[test]
    fn build_engine_config_injects_native_recycle_and_affinity() {
        let root =
            std::env::temp_dir().join(format!("ffmpegfreeui-rs-wiring-{}", std::process::id()));
        std::fs::create_dir_all(&root).expect("创建临时数据目录");
        let paths = DataPaths::from_root(&root);
        let settings = Settings::default();
        let table = FeatureProgramsTable::all_same("ffmpeg", "ffprobe");
        let config = build_engine_config(&settings, &paths, &table, None);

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
}
