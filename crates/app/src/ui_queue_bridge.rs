//! 桌面队列页适配器（薄适配 service `QueueService` 的 `QueueBridge` 实现）。
//!
//! 本模块只做三件事（不复制任何队列缓存/批处理/大小查询逻辑）：
//! - `QueueView → QueueUiSnapshot` 映射（`snapshot`/`snapshot_shared` 复用已映射的 `Arc`）；
//! - UI 命令 `QueueUiCommand` → `QueueService` 语义方法；
//! - `ServiceEvent → AppUiEvent` 的通知/批次结果映射辅助（事件线程在 `startup` 调用）。
//!
//! 队列状态、日志缓冲（会话单调 `seq`）、批处理 FIFO worker、大小查询 worker、视图缓存与
//! 派生事件都在 `ffmpegfreeui_rs_service::queue::QueueService` 中；桌面每帧读取快照仍走内存
//! 缓存（无阻塞 IO）。

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use crossbeam_channel::Sender;
use ffmpegfreeui_rs_core::queue::log::LogCategory;
use ffmpegfreeui_rs_core::queue::{TaskFailureSummary, TaskState};
use ffmpegfreeui_rs_core::settings::Settings;
use ffmpegfreeui_rs_ui::events::{AppUiEvent, QueueBatchAddOutcome, QueueBatchOrigin};
use ffmpegfreeui_rs_ui::pages::queue::{
    QueueBatchAddRequest, QueueBridge, QueueFailureUi, QueueLogEntryUi, QueueLogLevel, QueueLogUi,
    QueuePerformanceUi, QueueStats, QueueTaskState, QueueTaskUi, QueueUiCommand, QueueUiSnapshot,
};

use ffmpegfreeui_rs_service::events::{
    BatchOrigin, BatchOutcome, BatchOutcomeKind, NoticeLevel as ServiceNoticeLevel,
};
use ffmpegfreeui_rs_service::queue::view::{
    LogEntryView, QueueStatsView, QueueView, TaskLogView, TaskPerformanceView, TaskView,
};
use ffmpegfreeui_rs_service::queue::{BatchRequest, QueueService};

use crate::bus::{AppEvent, NoticeLevel};

/// 桌面队列页桥（实现 `ffmpegfreeui_rs_ui::pages::queue::QueueBridge`）。
pub struct UiQueueBridge {
    service: Arc<QueueService>,
    /// 已映射的 UI 快照（按 service `QueueView` 的 `Arc` 指针失效；每帧复用，不重复映射）。
    mapped: Mutex<Option<(Arc<QueueView>, Arc<QueueUiSnapshot>)>>,
}

impl UiQueueBridge {
    /// 以共享队列服务创建桥。
    #[must_use]
    pub fn new(service: Arc<QueueService>) -> Self {
        Self {
            service,
            mapped: Mutex::new(None),
        }
    }

    /// 停止批量/大小 worker（退出或运行时关闭；幂等，不阻塞慢 IO）。
    pub fn shutdown_workers(&self) {
        self.service.shutdown_workers();
    }

    fn map_shared(&self, view: Arc<QueueView>) -> Arc<QueueUiSnapshot> {
        let mut mapped = self
            .mapped
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some((cached_view, snapshot)) = mapped.as_ref()
            && Arc::ptr_eq(cached_view, &view)
        {
            return Arc::clone(snapshot);
        }
        let snapshot = Arc::new(map_queue_view(&view));
        *mapped = Some((view, Arc::clone(&snapshot)));
        snapshot
    }
}

impl QueueBridge for UiQueueBridge {
    fn snapshot(&self) -> QueueUiSnapshot {
        (*self.snapshot_shared()).clone()
    }

    fn snapshot_shared(&self) -> Arc<QueueUiSnapshot> {
        let view = self.service.snapshot_shared();
        self.map_shared(view)
    }

    fn send(&self, command: QueueUiCommand) {
        match command {
            QueueUiCommand::Start(ids) => self.service.start_tasks(&ids),
            QueueUiCommand::Pause(ids) => self.service.pause_tasks(&ids),
            QueueUiCommand::Resume(ids) => self.service.resume_tasks(&ids),
            QueueUiCommand::Stop(ids) => self.service.stop_tasks(&ids),
            QueueUiCommand::Remove(ids) => self.service.remove_tasks(&ids),
            QueueUiCommand::Reset(ids) => self.service.reset_tasks(&ids),
            QueueUiCommand::Reorder { id, to_index } => {
                self.service.reorder_to_index(&id, to_index);
            }
            QueueUiCommand::ReorderAll(ids) => self.service.reorder(&ids),
            QueueUiCommand::SetAutoStart { id, enabled } => {
                self.service.set_task_auto_start(&id, enabled);
            }
            QueueUiCommand::Rename { id, name } => self.service.rename_task(&id, name),
            QueueUiCommand::ApplyPreset { ids, preset_json } => {
                self.service.apply_preset_json(&ids, &preset_json);
            }
            QueueUiCommand::AddFiles { paths } => {
                self.service.notice(
                    ServiceNoticeLevel::Warning,
                    format!("拖入 {} 个文件失败：当前预设数据无效", paths.len()),
                );
            }
            QueueUiCommand::AddPresetFiles { paths, preset_json } => {
                // 旧 UI 命令（无来源/编号）：按队列来源异步批量添加，编号由服务生成。
                self.service.add_preset_files(
                    paths.into_iter().map(PathBuf::from).collect(),
                    Some(preset_json),
                );
            }
            QueueUiCommand::RequestLog(id) => self.service.request_log(&id),
            QueueUiCommand::CloseLogTask(id) => self.service.close_log_task(&id),
            QueueUiCommand::CloseLog => self.service.close_logs(),
        }
    }

    fn add_preset_files(&self, request: QueueBatchAddRequest) {
        self.service.submit_batch(map_batch_request(request));
    }

    fn set_self_recovery(&self, enabled: bool) {
        self.service.set_self_recovery(enabled);
    }

    fn reload_settings(&self, settings: &Settings) {
        // 设置页保存后即时生效：更新队列共享开关 + 下发引擎 ReloadSettings。
        self.service.reload_settings(settings);
    }

    fn save_queue_before_quit(&self) -> Result<(), String> {
        // 3FUI `FormClosing → 立即保存队列()`：同步等引擎 `SaveQueueNow` 应答；
        // 失败文本由引擎错误决定，UI 按 3FUI :152-158 弹「保存编码队列失败：{err}」并可取消退出。
        self.service.save_now()
    }
}

/// `QueueBatchAddRequest` → service `BatchRequest`（UI 类型到 service 类型的机械映射）。
fn map_batch_request(request: QueueBatchAddRequest) -> BatchRequest {
    BatchRequest {
        paths: request.paths.into_iter().map(PathBuf::from).collect(),
        preset_json: Some(request.preset_json),
        preset: None,
        origin: map_batch_origin_to_service(request.origin),
        check_missing: request.check_missing,
        allow_auto_start: true,
        request_id: request.request_id,
    }
}

fn map_batch_origin_to_service(origin: QueueBatchOrigin) -> BatchOrigin {
    match origin {
        QueueBatchOrigin::Prepare => BatchOrigin::Prepare,
        QueueBatchOrigin::Queue => BatchOrigin::Queue,
    }
}

fn map_batch_origin(origin: BatchOrigin) -> QueueBatchOrigin {
    match origin {
        BatchOrigin::Prepare => QueueBatchOrigin::Prepare,
        BatchOrigin::Queue => QueueBatchOrigin::Queue,
    }
}

/// service 批处理呈现语义 → UI `QueueBatchAddOutcome`。
pub(crate) fn map_batch_outcome(kind: &BatchOutcomeKind) -> QueueBatchAddOutcome {
    match kind {
        BatchOutcomeKind::Added { count } => QueueBatchAddOutcome::Added { count: *count },
        BatchOutcomeKind::MissingFile { path } => {
            QueueBatchAddOutcome::MissingFile { path: path.clone() }
        }
        BatchOutcomeKind::Failed { message } => QueueBatchAddOutcome::Failed {
            message: message.clone(),
        },
        BatchOutcomeKind::Rejected { title, message } => QueueBatchAddOutcome::Rejected {
            title: title.clone(),
            message: message.clone(),
        },
    }
}

/// 把 `ServiceEvent::Batch` 映射为 UI 批量结果（未安装 UI sink 时降级为旧通知事件）。
pub(crate) fn emit_batch_outcome(outcome: &BatchOutcome, event_tx: &Sender<AppEvent>) {
    let ui_outcome = map_batch_outcome(&outcome.kind);
    let origin = map_batch_origin(outcome.origin);
    if let Some(sink) = crate::ui_event_sink::ui_event_sink() {
        sink.push(AppUiEvent::QueueBatchAddFinished {
            request_id: outcome.request_id,
            origin,
            outcome: ui_outcome,
        });
        return;
    }
    let (level, message) = match &ui_outcome {
        QueueBatchAddOutcome::Added { count } => {
            (NoticeLevel::Info, format!("已添加 {count} 个任务"))
        }
        QueueBatchAddOutcome::MissingFile { path } => {
            (NoticeLevel::Warning, format!("找不到文件：{path}"))
        }
        QueueBatchAddOutcome::Failed { message } => {
            (NoticeLevel::Warning, format!("加入编码队列失败：{message}"))
        }
        QueueBatchAddOutcome::Rejected { title, message } => {
            (NoticeLevel::Error, format!("{title}：{message}"))
        }
    };
    let _ = event_tx.send(AppEvent::Notice { level, message });
}

/// `QueueView` → UI `QueueUiSnapshot`（纯机械字段映射；不复制缓存逻辑）。
pub(crate) fn map_queue_view(view: &QueueView) -> QueueUiSnapshot {
    QueueUiSnapshot {
        tasks: view.tasks.iter().map(map_task).collect(),
        stats: map_stats(view.stats),
        log: view.log.as_ref().map(map_log),
        logs: view
            .logs
            .iter()
            .map(|(task_id, log)| (task_id.clone(), map_log(log)))
            .collect(),
        input_paths: view.input_paths.clone(),
        presets: view.presets.clone(),
        progress_texts: view.progress_texts.clone(),
        current_stages: view.current_stages.clone(),
        estimate_size_over_input: view.estimate_size_over_input.clone(),
    }
}

fn map_stats(stats: QueueStatsView) -> QueueStats {
    QueueStats {
        total: stats.total,
        pending: stats.pending,
        running: stats.running,
        paused: stats.paused,
        completed: stats.completed,
        stopped: stats.stopped,
        error: stats.error,
    }
}

fn map_task(task: &TaskView) -> QueueTaskUi {
    QueueTaskUi {
        id: task.id.clone(),
        name: task.name.clone(),
        state: map_task_state(task.state),
        disconnected: task.disconnected,
        progress: task.progress,
        speed_text: task.speed_text.clone(),
        output_size_text: task.output_size_text.clone(),
        estimate_size_text: task.estimate_size_text.clone(),
        size_over_input: task.size_over_input,
        quality_text: task.quality_text.clone(),
        bitrate_text: task.bitrate_text.clone(),
        remaining_text: task.remaining_text.clone(),
        elapsed_text: task.elapsed_text.clone(),
        latest_log: task.latest_log.clone(),
        log_is_error: task.log_is_error,
        auto_start: task.auto_start,
        can_start: task.can_start,
        can_pause: task.can_pause,
        can_resume: task.can_resume,
        can_stop: task.can_stop,
        can_remove: task.can_remove,
        can_reset: task.can_reset,
        can_sort: task.can_sort,
        output_path: task.output_path.clone(),
        command_line: task.command_line.clone(),
        parameter_overview: task.parameter_overview.clone(),
        failure: task.failure.as_ref().map(map_failure),
    }
}

fn map_task_state(state: TaskState) -> QueueTaskState {
    match state {
        TaskState::Pending => QueueTaskState::Pending,
        TaskState::Running => QueueTaskState::Running,
        TaskState::Paused => QueueTaskState::Paused,
        TaskState::Completed => QueueTaskState::Completed,
        TaskState::Stopped => QueueTaskState::Stopped,
        TaskState::Error => QueueTaskState::Error,
    }
}

fn map_failure(failure: &TaskFailureSummary) -> QueueFailureUi {
    match failure {
        TaskFailureSummary::SpawnFailed => QueueFailureUi::SpawnFailed,
        TaskFailureSummary::StageExit {
            exit_code,
            advice,
            key_log,
            stage_display,
            is_probe,
        } => QueueFailureUi::StageExit {
            exit_code: *exit_code,
            advice: advice.clone(),
            key_log: key_log.clone(),
            stage_display: stage_display.clone(),
            is_probe: *is_probe,
        },
    }
}

fn map_log(log: &TaskLogView) -> QueueLogUi {
    QueueLogUi {
        task_id: log.task_id.clone(),
        task_name: log.task_name.clone(),
        version: log.version,
        structure_version: log.structure_version,
        entries: log.entries.iter().map(map_log_entry).collect(),
        performance: map_performance(&log.performance),
    }
}

fn map_log_entry(entry: &LogEntryView) -> QueueLogEntryUi {
    QueueLogEntryUi {
        time_text: entry.time.clone(),
        stage: entry.stage.clone(),
        text: entry.text.clone(),
        level: map_log_level(entry.category),
        is_error: entry.is_error,
    }
}

fn map_log_level(category: LogCategory) -> QueueLogLevel {
    match category {
        LogCategory::System => QueueLogLevel::System,
        LogCategory::Progress => QueueLogLevel::Progress,
        LogCategory::Error => QueueLogLevel::Error,
        LogCategory::Output => QueueLogLevel::Output,
    }
}

fn map_performance(performance: &TaskPerformanceView) -> QueuePerformanceUi {
    QueuePerformanceUi {
        cpu_percent: performance.cpu_percent,
        memory_text: performance.memory_text.clone(),
        gpu_text: performance.gpu_text.clone(),
        process_text: performance.process_text.clone(),
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)]

    use super::*;
    use crate::bus::AppBus;
    use crate::startup::QueueRuntime;
    use ffmpegfreeui_rs_core::preset::{EditMethod, PresetV6, VideoEncoderType};
    use ffmpegfreeui_rs_core::queue::log::LogEntry;
    use ffmpegfreeui_rs_core::queue::progress::Progress;
    use ffmpegfreeui_rs_core::queue::{
        QueueEvent, StepState, TaskFailureSummary, TaskId, TaskState, TaskSummary,
    };
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
    use ffmpegfreeui_rs_ui::events::UiEventSink;
    use std::sync::OnceLock;
    use std::time::{Duration, Instant, SystemTime};

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("系统时间")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-adapter-{tag}-{}-{nanos}",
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

    fn summary_for(state: TaskState) -> TaskSummary {
        TaskSummary {
            id: TaskId::from_string("task-1"),
            name: "任务 1".to_owned(),
            input: PathBuf::from("/videos/in.mp4"),
            output: PathBuf::new(),
            output_auto_named: false,
            feature: ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature::PrimaryEncode,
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

    fn mkv_preset() -> PresetV6 {
        let mut preset = PresetV6::default();
        preset.output_container = "mkv".to_owned();
        preset
    }

    fn segment_preset() -> PresetV6 {
        let mut preset = PresetV6::default();
        preset.video_encoder_type = VideoEncoderType::Video;
        preset.video_encoder_codec = "libx264".to_owned();
        preset.video_segment_minutes = 1;
        preset.output_container = "mkv".to_owned();
        preset
    }

    /// 共享 UI 事件 sink（app 全局 sink 每进程只能安装一次；批量结果测试串行化）。
    fn adapter_test_sink() -> &'static Arc<crate::ui_event_sink::AppUiEventSink> {
        static SINK: OnceLock<Arc<crate::ui_event_sink::AppUiEventSink>> = OnceLock::new();
        SINK.get_or_init(|| {
            let sink = Arc::new(crate::ui_event_sink::AppUiEventSink::new());
            let _ = crate::ui_event_sink::install_ui_event_sink(Arc::clone(&sink));
            sink
        })
    }

    fn adapter_test_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn wait_batch_ui_event(
        sink: &crate::ui_event_sink::AppUiEventSink,
        request_id: u64,
        timeout: Duration,
    ) -> Option<(u64, QueueBatchOrigin, QueueBatchAddOutcome)> {
        let deadline = Instant::now() + timeout;
        loop {
            while let Some(event) = UiEventSink::try_recv(sink) {
                if let AppUiEvent::QueueBatchAddFinished {
                    request_id: id,
                    origin,
                    outcome,
                } = event
                    && id == request_id
                {
                    return Some((id, origin, outcome));
                }
            }
            if Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// 断开任务（3FUI 展示策略）：大小列用恢复输出大小、时间列用冻结总耗时；
    /// 进度/效率/质量/比特率由 UI helper 清空。
    #[test]
    fn disconnected_task_uses_saved_size_and_frozen_total_elapsed() {
        use ffmpegfreeui_rs_core::queue::progress::format_compact_time;
        use ffmpegfreeui_rs_ui::pages::queue::{
            format_bitrate_text, format_progress_text, format_quality_text,
            format_remaining_elapsed, format_size_estimate, format_speed_text,
        };

        let root = temp_root("disconnected");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let bus = AppBus::new();
        let runtime = QueueRuntime::start(&test_settings(), &paths, &bus).expect("启动队列引擎");
        let (service, bridge) = runtime.isolated_bridge();
        let mut summary = summary_for(TaskState::Running);
        summary.disconnected = true;
        summary.executing = true;
        summary.pid = Some(4321);
        summary.elapsed = Duration::from_secs(65);
        summary.progress.size_kb = 2048;
        summary.progress.size_text = "2.0 MB".to_owned();
        summary.progress.percent = 0.42;
        summary.progress.percent_text = "42.0%".to_owned();
        summary.progress.speed_text = "2.5x".to_owned();
        summary.progress.quality = "q=24".to_owned();
        summary.progress.bitrate_text = "1500 kbps".to_owned();
        service.apply_event(&QueueEvent::Snapshot(vec![summary]));

        let snapshot = bridge.snapshot();
        let task = snapshot.tasks.first().expect("应有任务");
        assert!(task.disconnected);
        assert_eq!(task.output_size_text, "2.0 MB");
        assert_eq!(
            task.elapsed_text,
            format_compact_time(65.0),
            "断开任务总耗时 = 已保存耗时 + 计时器（冻结）"
        );
        // 3FUI 展示策略：`{size} 断开` / `{mm:ss} 断开`，数值列清空。
        assert_eq!(format_size_estimate(task), "2.0 MB 断开");
        assert_eq!(
            format_remaining_elapsed(task),
            format!("{} 断开", format_compact_time(65.0))
        );
        assert!(
            format_progress_text(task, "42.0%").is_empty(),
            "断开任务进度必须清空"
        );
        assert!(format_speed_text(task).is_empty(), "断开任务效率必须清空");
        assert!(format_quality_text(task).is_empty(), "断开任务质量必须清空");
        assert!(
            format_bitrate_text(task).is_empty(),
            "断开任务比特率必须清空"
        );
        let _ = runtime.shutdown(false);
        std::fs::remove_dir_all(&root).ok();
    }

    /// 断开任务恢复输出大小只有 KB 数值（无文本）时用 `format_size` 兜底。
    #[test]
    fn disconnected_task_without_size_text_falls_back_to_progress_kb() {
        use ffmpegfreeui_rs_core::queue::progress::format_size;
        use ffmpegfreeui_rs_ui::pages::queue::format_size_estimate;

        let root = temp_root("disconnected-kb");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let bus = AppBus::new();
        let runtime = QueueRuntime::start(&test_settings(), &paths, &bus).expect("启动队列引擎");
        let (service, bridge) = runtime.isolated_bridge();
        let mut summary = summary_for(TaskState::Paused);
        summary.disconnected = true;
        summary.elapsed = Duration::from_secs(5);
        summary.progress.size_kb = 1024;
        service.apply_event(&QueueEvent::Snapshot(vec![summary]));
        let snapshot = bridge.snapshot();
        let task = snapshot.tasks.first().expect("应有任务");
        assert_eq!(task.output_size_text, format_size(1024));
        assert_eq!(
            format_size_estimate(task),
            format!("{} 断开", format_size(1024))
        );
        let _ = runtime.shutdown(false);
        std::fs::remove_dir_all(&root).ok();
    }

    /// UI 退出确认框「立即保存队列」走 `QueueBridge::save_queue_before_quit`
    /// → `QueueService::save_now` → 引擎 `SaveQueueNow`（失败文本可让 UI 取消退出）。
    #[test]
    fn save_queue_before_quit_uses_engine_save_now() {
        let root = temp_root("save-before-quit");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let bus = AppBus::new();
        let runtime = QueueRuntime::start(&test_settings(), &paths, &bus).expect("启动队列引擎");
        let bridge = runtime.bridge();
        // 空队列且无待写变化：立即保存成功且不写盘（v3 无变化不写；空检查点只在有变化时写）。
        bridge.save_queue_before_quit().expect("空队列保存应成功");
        assert!(
            !ffmpegfreeui_rs_core::queue::queue_file_path(&paths).exists(),
            "空队列无变化保存不得凭空写文件"
        );

        runtime
            .queue
            .add_command_line_task("退出保存任务", vec!["-version".to_owned()], false);
        assert!(
            wait_until(
                || runtime.queue.snapshot().len() == 1,
                Duration::from_secs(3)
            ),
            "任务未出现"
        );
        bridge.save_queue_before_quit().expect("退出前保存应成功");
        match ffmpegfreeui_rs_core::queue::load_journal(
            &ffmpegfreeui_rs_core::queue::queue_file_path(&paths),
        ) {
            ffmpegfreeui_rs_core::queue::JournalLoad::Loaded(loaded) => {
                let tasks = loaded.file.to_tasks();
                assert_eq!(tasks.len(), 1);
                assert_eq!(tasks[0].name, "退出保存任务");
            }
            other => panic!("退出前保存应写出有效 v3 队列：{other:?}"),
        }

        let shutdown = runtime.shutdown(false);
        assert!(!shutdown.timed_out, "引擎退出超时");
        std::fs::remove_dir_all(&root).ok();
    }

    /// 核心失败瞬态摘要 → UI 失败摘要机械透传（StageExit 全字段 / SpawnFailed / None）。
    #[test]
    fn task_ui_maps_failure_summary_to_queue_failure_ui() {
        let root = temp_root("failure-map");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let bus = AppBus::new();
        let runtime = QueueRuntime::start(&test_settings(), &paths, &bus).expect("启动队列引擎");
        let (service, bridge) = runtime.isolated_bridge();

        let mut summary = summary_for(TaskState::Error);
        summary.failure = Some(TaskFailureSummary::StageExit {
            exit_code: Some(1),
            advice: "检查编码参数".to_owned(),
            key_log: Some("Error while decoding".to_owned()),
            stage_display: "编码".to_owned(),
            is_probe: true,
        });
        service.apply_event(&QueueEvent::Snapshot(vec![summary]));
        let snapshot = bridge.snapshot();
        let task = snapshot.tasks.first().expect("应有任务");
        assert_eq!(
            task.failure,
            Some(QueueFailureUi::StageExit {
                exit_code: Some(1),
                advice: "检查编码参数".to_owned(),
                key_log: Some("Error while decoding".to_owned()),
                stage_display: "编码".to_owned(),
                is_probe: true,
            })
        );

        let mut spawn_summary = summary_for(TaskState::Error);
        spawn_summary.failure = Some(TaskFailureSummary::SpawnFailed);
        service.apply_event(&QueueEvent::Snapshot(vec![spawn_summary]));
        let snapshot = bridge.snapshot();
        assert_eq!(
            snapshot.tasks.first().expect("应有任务").failure,
            Some(QueueFailureUi::SpawnFailed),
            "SpawnFailed 应透传到 UI 失败摘要"
        );

        let clear_summary = summary_for(TaskState::Pending);
        service.apply_event(&QueueEvent::Snapshot(vec![clear_summary]));
        let snapshot = bridge.snapshot();
        assert_eq!(snapshot.tasks.first().expect("应有任务").failure, None);
        let _ = runtime.shutdown(false);
        std::fs::remove_dir_all(&root).ok();
    }

    /// 适配测试：桌面桥保留任务、日志、进度与通知语义（全部来自 service 视图/事件）。
    #[test]
    fn app_adapter_preserves_tasks_logs_progress_and_notices() {
        let root = temp_root("adapter-preserve");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let bus = AppBus::new();
        let events = bus.event_receiver();
        let runtime = QueueRuntime::start(&test_settings(), &paths, &bus).expect("启动队列引擎");
        let bridge = runtime.bridge();
        let service = runtime.queue_service();

        // 任务：引擎快照 → 适配线程 → QueueService → 桌面 QueueUiSnapshot。
        runtime
            .queue
            .add_command_line_task("适配任务", vec!["-version".to_owned()], false);
        assert!(
            wait_until(
                || bridge
                    .snapshot()
                    .tasks
                    .first()
                    .is_some_and(|task| task.name == "适配任务"),
                Duration::from_secs(3)
            ),
            "桌面桥未映射出引擎任务"
        );
        let task_id = bridge.snapshot().tasks[0].id.clone();

        // 进度：TaskProgress 事件 → 视图 → UI 字段（百分比不二次缩放）。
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
            id: TaskId::from_string(task_id.clone()),
            progress: Box::new(progress),
        });
        let snapshot = bridge.snapshot();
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

        // 日志：UI 命令 RequestLog → 服务请求集合；TaskLog 事件 → logs 映射（级别/错误/时间）。
        bridge.send(QueueUiCommand::RequestLog(task_id.clone()));
        let entry = LogEntry {
            seq: 1,
            time: SystemTime::now(),
            stage: "编码".to_owned(),
            text: "frame= 1\n第二行".to_owned(),
            category: LogCategory::Error,
            is_error: true,
        };
        service.apply_event(&QueueEvent::TaskLog {
            id: TaskId::from_string(task_id.clone()),
            entries: vec![entry],
            version: 1,
            structure_version: 1,
            reset: false,
            latest_progress: None,
        });
        let snapshot = bridge.snapshot();
        let log = snapshot
            .logs
            .get(&task_id)
            .expect("已请求任务日志应映射进 snapshot.logs");
        assert_eq!(log.task_id, task_id);
        assert_eq!(log.task_name, "适配任务");
        assert_eq!(log.version, 1);
        assert_eq!(log.structure_version, 1);
        assert_eq!(log.entries.len(), 1);
        assert_eq!(log.entries[0].stage, "编码");
        assert_eq!(log.entries[0].text, "frame= 1 第二行", "换行折成空格");
        assert_eq!(log.entries[0].level, QueueLogLevel::Error);
        assert!(log.entries[0].is_error);
        assert!(snapshot.log.is_some(), "兼容单日志字段应映射首个已请求任务");
        assert_eq!(snapshot.stats.total, 1);

        // 通知：AddFiles（旧桥的预设无效提示）→ service Notice → AppEvent::Notice。
        bridge.send(QueueUiCommand::AddFiles {
            paths: vec!["a.mp4".to_owned(), "b.mp4".to_owned()],
        });
        let mut notice: Option<String> = None;
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && notice.is_none() {
            if let Ok(AppEvent::Notice {
                level: NoticeLevel::Warning,
                message,
            }) = events.recv_timeout(Duration::from_millis(100))
            {
                notice = Some(message);
            }
        }
        assert_eq!(
            notice.as_deref(),
            Some("拖入 2 个文件失败：当前预设数据无效"),
            "AddFiles 通知必须保持旧文案与 Warning 等级"
        );

        let shutdown = runtime.shutdown(false);
        assert!(!shutdown.timed_out, "引擎退出超时");
        std::fs::remove_dir_all(&root).ok();
    }

    /// 适配批处理结果：service `Batch` → UI `QueueBatchAddFinished`（成功/拒绝/失败），
    /// 拒绝不额外发送通知；走真实批量 worker 与引擎任务创建。
    #[test]
    fn app_adapter_maps_batch_outcomes_to_ui_events() {
        let _guard = adapter_test_lock();
        let root = temp_root("adapter-batch");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let input = root.join("批量输入.mp4");
        std::fs::write(&input, b"fake media").expect("写输入");
        let input_dir = root.join("冲突目录");
        std::fs::create_dir_all(&input_dir).expect("创建目录");
        std::fs::write(input_dir.join("会展开.mp4"), b"media").expect("写输入");
        let bus = AppBus::new();
        let events = bus.event_receiver();
        let runtime = QueueRuntime::start(&test_settings(), &paths, &bus).expect("启动队列引擎");
        let bridge = runtime.bridge();
        let sink = adapter_test_sink();
        while UiEventSink::try_recv(&**sink).is_some() {}

        // 成功：Added(1)（真实任务入队）。
        let preset_json = serde_json::to_string(&mkv_preset()).expect("序列化预设");
        bridge.add_preset_files(
            QueueBatchAddRequest::new(
                vec![input.to_string_lossy().into_owned()],
                preset_json,
                QueueBatchOrigin::Queue,
                false,
            )
            .with_request_id(42),
        );
        let result = wait_batch_ui_event(sink, 42, Duration::from_secs(3));
        assert_eq!(
            result,
            Some((
                42,
                QueueBatchOrigin::Queue,
                QueueBatchAddOutcome::Added { count: 1 }
            )),
            "成功后应产生一次 Added(1) 结果事件"
        );
        assert!(
            wait_until(
                || runtime.queue.snapshot().len() == 1,
                Duration::from_secs(3)
            ),
            "批量请求未在引擎中创建任务"
        );

        // 分段冲突：只产生一条 Rejected 结果（不弹错误模态/不额外通知）。
        let mut conflict = segment_preset();
        conflict.clip_method = EditMethod::Rough;
        conflict.output_container.clear();
        let conflict_json = serde_json::to_string(&conflict).expect("序列化预设");
        bridge.add_preset_files(
            QueueBatchAddRequest::new(
                vec![input_dir.to_string_lossy().into_owned()],
                conflict_json,
                QueueBatchOrigin::Queue,
                false,
            )
            .with_request_id(81),
        );
        let expected = ffmpegfreeui_rs_core::segment::SegmentConflict::ClipRange.message();
        let result = wait_batch_ui_event(sink, 81, Duration::from_secs(3));
        assert_eq!(
            result,
            Some((
                81,
                QueueBatchOrigin::Queue,
                QueueBatchAddOutcome::Rejected {
                    title: "无法分段编码".to_owned(),
                    message: expected,
                }
            )),
            "分段冲突必须映射为 Rejected（标题/正文与旧桥一致）"
        );
        std::thread::sleep(Duration::from_millis(80));
        assert!(
            UiEventSink::try_recv(&**sink).is_none(),
            "拒绝不得额外推送错误/通知类 UI 事件（只呈现一次批量结果）"
        );
        assert!(
            events
                .try_iter()
                .all(|event| !matches!(event, AppEvent::Notice { .. })),
            "拒绝不得额外发送 AppEvent 通知"
        );
        assert!(runtime.queue.snapshot().len() == 1, "冲突时零任务加入");

        // 预设无效：Failed 结果（错误文案保持旧桥通道）。
        bridge.add_preset_files(
            QueueBatchAddRequest::new(
                vec![input.to_string_lossy().into_owned()],
                "{不是合法预设".to_owned(),
                QueueBatchOrigin::Queue,
                false,
            )
            .with_request_id(82),
        );
        let result = wait_batch_ui_event(sink, 82, Duration::from_secs(3));
        match result {
            Some((82, QueueBatchOrigin::Queue, QueueBatchAddOutcome::Failed { message })) => {
                assert!(
                    message.contains("预设数据无效"),
                    "无效预设应报告 Failed：{message}"
                );
            }
            other => panic!("无效预设应报告 Failed：{other:?}"),
        }

        let shutdown = runtime.shutdown(false);
        assert!(!shutdown.timed_out, "引擎退出超时");
        std::fs::remove_dir_all(&root).ok();
    }
}
