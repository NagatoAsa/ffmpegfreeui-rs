//! 队列页 UI 桥实现（24）。
//!
//! 实现 `ffmpegfreeui_rs_ui::pages::queue::QueueBridge`：
//! - `snapshot()`：由 [`QueueWiring`] 的引擎快照 + 本适配层维护的日志/命令行缓存生成
//!   `QueueUiSnapshot`（每帧调用，全部走内存缓存，无阻塞 IO）；
//! - `send()`：`QueueUiCommand` → 引擎 `QueueCommand`（通过 [`QueueWiring`] 语义化方法）；
//! - 引擎 `QueueEvent::TaskLog` 由事件转发线程推入本桥的按任务日志缓冲，供
//!   `RequestLog(id)` 打开日志窗口时读取全量有界日志 起支持同时请求多个任务
//!   （`requested_logs`），快照按 task_id 提供 `logs` 映射供单窗口多 Tab 展示；
//! - 3FUI 6.5.2 对齐：视图参数总览（`preset::overview::render_overview`）、实际命令行
//!   （步骤快照/设置进程名）、大小超输入标记、暂停冻结耗时、完成 `(xx%)`、
//!   最新原始日志行（仅运行/暂停/错误）、按 `log_keep` 限制的日志缓冲与结构版本重建。

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::Sender;
use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::preset::overview::{overview_text, render_overview};
use ffmpegfreeui_rs_core::queue::log::{LatestProgress, LogCategory, LogEntry};
use ffmpegfreeui_rs_core::queue::progress::{Progress, format_compact_time, format_size};
use ffmpegfreeui_rs_core::queue::{QueueEvent, TaskState, TaskSummary};
use ffmpegfreeui_rs_core::settings::Settings;
use ffmpegfreeui_rs_platform::monitor::Monitor;
use ffmpegfreeui_rs_ui::pages::queue::{
    PERFORMANCE_NO_PROCESS, PERFORMANCE_UNAVAILABLE, QueueBridge, QueueLogEntryUi, QueueLogLevel,
    QueueLogUi, QueuePerformanceUi, QueueTaskState, QueueTaskUi, QueueUiCommand, QueueUiSnapshot,
};

use crate::bus::{AppEvent, NoticeLevel};
use crate::queue_wiring::{QueueWiring, task_command_text};

/// 队列页桥生产实现。
pub struct UiQueueBridge {
    queue: QueueWiring,
    event_tx: Sender<AppEvent>,
    state: Mutex<BridgeState>,
    /// 每任务日志缓冲上限（0 = 不限制；跟随 3FUI 设置「任务日志保留行数」）。
    log_keep: Arc<AtomicUsize>,
    /// 任务日志窗口性能计数器可见性（设置「任务日志性能计数器」）。
    log_performance: Arc<AtomicBool>,
}

#[derive(Default)]
struct BridgeState {
    logs: HashMap<String, TaskLogCache>,
    /// 最近一次 `TaskProgress` 事件（引擎共享快照只在结构变化时更新，进度必须由桥合并）。
    progress: HashMap<String, Progress>,
    /// 运行中任务的本地耗时（暂停时冻结）。
    timers: HashMap<String, ElapsedTracker>,
    /// 已请求日志的任务 id（多 Tab：可同时查看多个任务；`RequestLog` 幂等插入）。
    requested_logs: BTreeSet<String>,
    /// 任务级展示缓存（命令行/参数总览/预设 JSON；按修订号失效）。
    task_cache: HashMap<String, TaskUiCache>,
    /// 性能计数器采样器（仅日志窗口打开时惰性创建）。
    monitor: Option<Monitor>,
    /// 按任务 id 的性能计数器缓存（1s 节流；多 Tab 各自采样）。
    last_performance: HashMap<String, (Instant, QueuePerformanceUi)>,
}

impl BridgeState {
    /// 请求任务日志（幂等；首次请求清掉该任务性能缓存以便立即采样）。
    fn request_log(&mut self, task_id: impl Into<String>) {
        let task_id = task_id.into();
        if self.requested_logs.insert(task_id.clone()) {
            self.last_performance.remove(&task_id);
        }
    }

    /// 关闭单个任务日志（其它已请求任务不受影响）。
    fn close_log_task(&mut self, task_id: &str) {
        self.requested_logs.remove(task_id);
        self.last_performance.remove(task_id);
    }

    /// 关闭全部任务日志（日志窗口关闭）。
    fn close_logs(&mut self) {
        self.requested_logs.clear();
        self.last_performance.clear();
    }
}

#[derive(Default)]
struct TaskLogCache {
    entries: VecDeque<QueueLogEntryUi>,
    /// 最近一条可展示的原始进度行（来自 `entries` 中的 `LogCategory::Progress` 条目，
    /// 或引擎独立于进度日志保留设置维护的 `TaskLog.latest_progress`）。
    ///
    /// 与 `entries` 分开保存：ffmpeg 可能在进度行之后继续输出 metadata/普通信息，
    /// 或桥的保留行数上限把旧进度行裁掉；队列卡片底行仍应显示最近一条原始进度。
    last_progress: Option<QueueLogEntryUi>,
    version: u64,
    structure_version: u64,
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
    command_line: String,
    parameter_overview: String,
    preset_json: String,
}

impl UiQueueBridge {
    /// 创建桥（`event_tx` 用于把操作结果以通知事件发给 UI）。
    pub fn new(
        queue: QueueWiring,
        event_tx: Sender<AppEvent>,
        log_keep: Arc<AtomicUsize>,
        log_performance: Arc<AtomicBool>,
    ) -> Self {
        Self {
            queue,
            event_tx,
            state: Mutex::new(BridgeState::default()),
            log_keep,
            log_performance,
        }
    }

    /// 事件转发线程调用：维护任务日志/进度缓存。
    pub fn apply_event(&self, event: &QueueEvent) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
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
                apply_log_event(
                    cache,
                    entries,
                    latest_progress.as_ref(),
                    *version,
                    *structure_version,
                    *reset,
                    cap,
                );
            }
            QueueEvent::TaskProgress { id, progress } => {
                // 引擎的共享快照只在结构/状态变化时更新；进度事件必须在此缓存，
                // 否则 UI 会直到任务结束（快照刷新）才显示任何实时数据。
                state
                    .progress
                    .insert(id.as_str().to_owned(), (**progress).clone());
            }
            QueueEvent::Snapshot(tasks) => {
                for task in tasks {
                    let task_id = task.id.as_str().to_owned();
                    match task.state {
                        TaskState::Completed | TaskState::Error => {
                            // 终态进度以快照中的最终值为准，移除实时缓存。
                            state.progress.remove(&task_id);
                            state.timers.remove(&task_id);
                        }
                        TaskState::Pending | TaskState::Stopped => {
                            state.progress.remove(&task_id);
                            state.timers.remove(&task_id);
                        }
                        TaskState::Running | TaskState::Paused => {}
                    }
                }
            }
            _ => {}
        }
    }

    fn notify(&self, message: impl Into<String>) {
        self.notify_level(NoticeLevel::Warning, message);
    }

    fn notify_level(&self, level: NoticeLevel, message: impl Into<String>) {
        let _ = self.event_tx.send(AppEvent::Notice {
            level,
            message: message.into(),
        });
    }

    /// 用参数面板预设批量创建队列任务（准备文件页「加入编码队列」/任务菜单添加文件/拖放）。
    ///
    /// 3FUI `添加来自参数面板的文件`（`编码队列_v6.vb:327-344`）：目录递归展开、
    /// 校验预设（常规输出模式必须有后缀）、每个文件一个任务。
    fn add_preset_files(&self, paths: &[String], preset_json: &str) {
        if paths.is_empty() {
            return;
        }
        let preset = match serde_json::from_str::<PresetV6>(preset_json) {
            Ok(preset) => preset,
            Err(error) => {
                self.notify(format!("加入编码队列失败：预设数据无效（{error}）"));
                return;
            }
        };
        if preset.output_file_param_usage
            == ffmpegfreeui_rs_core::preset::OutputFileParamUsage::Normal
            && preset.output_container.trim().is_empty()
        {
            // 3FUI `验证可添加任务` 原文。
            self.notify(
                "常规输出模式需要填写输出后缀，ffmpeg 需要后缀来决定封装。\n\n\
                 请先在 参数面板 -> 输出文件设置 中填写后缀，再加入编码队列。",
            );
            return;
        }
        let expanded = expand_input_paths(paths);
        let mut added = 0usize;
        for input in expanded {
            let display_name = input
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| input.to_string_lossy().into_owned());
            self.queue
                .add_preset_task(display_name, input, preset.clone(), true);
            added += 1;
        }
        if added > 0 {
            // 3FUI `已添加 {count} 个任务` 浮动提示。
            self.notify_level(NoticeLevel::Info, format!("已添加 {added} 个任务"));
        }
    }

    /// 任务性能计数器（3FUI `更新任务性能计数器`；1s 节流，仅日志窗口打开时采样）。
    fn performance_ui(
        &self,
        summary: Option<&TaskSummary>,
        state: &mut BridgeState,
    ) -> QueuePerformanceUi {
        if !self.log_performance.load(Ordering::Relaxed) {
            return QueuePerformanceUi::default();
        }
        let Some(summary) = summary else {
            return QueuePerformanceUi {
                process_text: PERFORMANCE_NO_PROCESS.to_owned(),
                ..QueuePerformanceUi::default()
            };
        };
        let Some(pid) = summary.pid else {
            return QueuePerformanceUi {
                process_text: PERFORMANCE_NO_PROCESS.to_owned(),
                ..QueuePerformanceUi::default()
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
            Some(sample) => QueuePerformanceUi {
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
            None => QueuePerformanceUi {
                process_text: PERFORMANCE_UNAVAILABLE.to_owned(),
                ..QueuePerformanceUi::default()
            },
        };
        state
            .last_performance
            .insert(task_id, (Instant::now(), ui.clone()));
        ui
    }

    /// 更新任务展示缓存（命令行/参数总览/预设 JSON）。
    fn task_cache(&self, summary: &TaskSummary, preset_json: Option<&str>) -> TaskUiCache {
        let settings = self.queue.command_settings();
        let command_line = task_command_text(summary, &settings);
        let parameter_overview = if summary.preset.is_some() {
            summary
                .preset
                .as_ref()
                .map(|preset| overview_text(&render_overview(preset, true)))
                .unwrap_or_default()
        } else if summary.command_line_args.is_some() {
            // 3FUI `Form_v6_编码队列_查看参数.vb:19-21`：命令行任务显示「命令行任务：名称」。
            format!("命令行任务：{}", summary.name)
        } else {
            "没有可显示的任务参数".to_owned()
        };
        TaskUiCache {
            revision: summary.revision,
            name: summary.name.clone(),
            command_line,
            parameter_overview,
            preset_json: preset_json.unwrap_or_default().to_owned(),
        }
    }
}

impl QueueBridge for UiQueueBridge {
    fn snapshot(&self) -> QueueUiSnapshot {
        let summaries = self.queue.snapshot();
        let mut tasks: Vec<QueueTaskUi> = Vec::with_capacity(summaries.len());
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        let mut input_paths: HashMap<String, String> = HashMap::new();
        let mut presets: HashMap<String, String> = HashMap::new();
        let mut progress_texts: HashMap<String, String> = HashMap::new();
        let mut current_stages: HashMap<String, String> = HashMap::new();
        let mut estimate_size_over_input: HashSet<String> = HashSet::new();
        for summary in &summaries {
            let id = summary.id.as_str().to_owned();
            let preset_json = summary
                .preset
                .as_ref()
                .and_then(|preset| serde_json::to_string(preset).ok());
            let cache_stale = state.task_cache.get(&id).is_none_or(|cache| {
                cache.revision != summary.revision || cache.name != summary.name
            });
            if cache_stale {
                let cache = self.task_cache(summary, preset_json.as_deref());
                state.task_cache.insert(id.clone(), cache);
            }
            let cache = state.task_cache.get(&id).cloned().unwrap_or_default();
            if !summary.input.as_os_str().is_empty() {
                input_paths.insert(id.clone(), summary.input.to_string_lossy().into_owned());
            }
            if !cache.preset_json.is_empty() {
                presets.insert(id.clone(), cache.preset_json.clone());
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
            let elapsed_text = elapsed_text_for(&mut state, summary, &id);
            let (latest_log, log_is_error) = latest_log_for(summary, state.logs.get(&id));
            let task = task_ui(
                summary,
                &cache.command_line,
                &cache.parameter_overview,
                latest_log,
                log_is_error,
                &progress,
                elapsed_text,
                &mut estimate_size_over_input,
            );
            tasks.push(task);
        }
        // 清理已不在队列中的请求（任务移除后不再保留过期请求与性能缓存）。
        let present: HashSet<String> = summaries
            .iter()
            .map(|summary| summary.id.as_str().to_owned())
            .collect();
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
        let mut performance: HashMap<String, QueuePerformanceUi> = HashMap::new();
        for summary in &summaries {
            let task_id = summary.id.as_str();
            if state.requested_logs.contains(task_id) {
                performance.insert(
                    task_id.to_owned(),
                    self.performance_ui(Some(summary), &mut state),
                );
            }
        }
        let logs = assemble_logs(&state.requested_logs, &summaries, &state, &performance);
        // 兼容单日志字段：取第一个已请求任务（既有单日志调用方/截图与测试使用）。
        let log = state
            .requested_logs
            .iter()
            .next()
            .and_then(|task_id| logs.get(task_id).cloned());
        let stats = ffmpegfreeui_rs_ui::pages::queue::QueueStats::from_tasks(&tasks);
        drop(state);
        QueueUiSnapshot {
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

    fn send(&self, command: QueueUiCommand) {
        match command {
            QueueUiCommand::Start(ids) => self.queue.start_tasks(&ids),
            QueueUiCommand::Pause(ids) => self.queue.pause_tasks(&ids),
            QueueUiCommand::Resume(ids) => self.queue.resume_tasks(&ids),
            QueueUiCommand::Stop(ids) => self.queue.stop_tasks(&ids),
            QueueUiCommand::Remove(ids) => self.queue.remove_tasks(&ids),
            QueueUiCommand::Reset(ids) => self.queue.reset_tasks(&ids),
            QueueUiCommand::Reorder { id, to_index } => self.queue.reorder_to_index(&id, to_index),
            QueueUiCommand::ReorderAll(ids) => self.queue.reorder(&ids),
            QueueUiCommand::SetAutoStart { id, enabled } => {
                self.queue.set_task_auto_start(&id, enabled);
            }
            QueueUiCommand::Rename { id, name } => self.queue.rename_task(&id, name),
            QueueUiCommand::ApplyPreset { ids, preset_json } => {
                match serde_json::from_str::<PresetV6>(&preset_json) {
                    Ok(preset) => self.queue.apply_preset_tasks(&ids, preset),
                    Err(error) => self.notify(format!("应用参数面板失败：预设数据无效（{error}）")),
                }
            }
            QueueUiCommand::AddFiles { paths } => {
                self.notify(format!("拖入 {} 个文件失败：当前预设数据无效", paths.len()));
            }
            QueueUiCommand::AddPresetFiles { paths, preset_json } => {
                self.add_preset_files(&paths, &preset_json)
            }
            QueueUiCommand::RequestLog(id) => {
                if let Ok(mut state) = self.state.lock() {
                    state.request_log(id);
                }
            }
            QueueUiCommand::CloseLogTask(id) => {
                if let Ok(mut state) = self.state.lock() {
                    state.close_log_task(&id);
                }
            }
            QueueUiCommand::CloseLog => {
                if let Ok(mut state) = self.state.lock() {
                    state.close_logs();
                }
            }
        }
    }

    fn reload_settings(&self, settings: &Settings) {
        // 设置页保存后即时生效：更新桥共享开关 + 下发引擎 ReloadSettings。
        self.queue.reload_settings(settings);
    }

    fn save_queue_before_quit(&self) -> Result<(), String> {
        //  / 3FUI `FormClosing → 立即保存队列()`：同步等引擎 `SaveQueueNow` 应答
        // 失败文本由引擎错误决定，UI 按 3FUI :152-158 弹「保存编码队列失败：{err}」并可取消退出。
        self.queue.save_now()
    }
}

/// 递归展开目录（3FUI `Directory.GetFiles(..., AllDirectories)`）；普通文件原样保留。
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

fn collect_files_recursive(dir: &Path, output: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files_recursive(&path, output);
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

/// 3FUI `默认时间文本` + `格式化旧版耗时`（完成时）。
fn elapsed_text_for(state: &mut BridgeState, summary: &TaskSummary, id: &str) -> String {
    // 断开任务（3FUI `恢复进程仍在运行`）无法读取实时输出：总耗时用「已保存耗时 + 计时器」
    // 的冻结值（`TaskSummary::elapsed`，引擎恢复时含 saved_elapsed），不再本地累加。
    if summary.disconnected {
        state.timers.remove(id);
        return format_compact_time(summary.elapsed.as_secs_f64());
    }
    match summary.state {
        TaskState::Pending => String::new(),
        TaskState::Completed => format!("耗时 {}", format_old_elapsed(summary.elapsed)),
        TaskState::Running => {
            let tracker = state
                .timers
                .entry(id.to_owned())
                .or_insert_with(|| ElapsedTracker::running(summary.elapsed));
            if tracker.since.is_none() {
                *tracker = ElapsedTracker::running(summary.elapsed);
            }
            format_compact_time(tracker.elapsed().as_secs_f64())
        }
        TaskState::Paused => {
            let tracker = state
                .timers
                .entry(id.to_owned())
                .or_insert_with(|| ElapsedTracker::paused(summary.elapsed));
            tracker.freeze();
            format_compact_time(tracker.elapsed().as_secs_f64())
        }
        TaskState::Stopped | TaskState::Error => {
            state.timers.remove(id);
            format_compact_time(summary.elapsed.as_secs_f64())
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
fn is_displayable_progress(entry: &QueueLogEntryUi) -> bool {
    entry.level == QueueLogLevel::Progress && !entry.is_error && !entry.text.trim().is_empty()
}

#[allow(clippy::too_many_arguments)]
fn task_ui(
    summary: &TaskSummary,
    command_line: &str,
    parameter_overview: &str,
    latest_log: Option<String>,
    log_is_error: bool,
    progress: &Progress,
    elapsed_text: String,
    estimate_size_over_input: &mut HashSet<String>,
) -> QueueTaskUi {
    let state = task_state_ui(summary.state);
    let percent = progress.percent.clamp(0.0, 1.0) as f32;
    let executing = summary.executing;
    // 输入大小缺失时读输入文件元数据（3FUI 运行前已缓存，这里兜底）。
    let input_size = if summary.input_size > 0 {
        summary.input_size
    } else {
        std::fs::metadata(&summary.input)
            .map(|metadata| metadata.len())
            .unwrap_or(0)
    };
    let (output_size_text, size_over_input, estimate_over) = match summary.state {
        TaskState::Completed => completed_size_text(summary, input_size),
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
    QueueTaskUi {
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
        can_sort: !executing && !state.is_active(),
        output_path: (!summary.output.as_os_str().is_empty())
            .then(|| summary.output.to_string_lossy().into_owned()),
        command_line: command_line.to_owned(),
        parameter_overview: parameter_overview.to_owned(),
    }
}

/// 完成任务的输出大小（3FUI `设置完成输出大小`：实际文件大小 + `(xx%)`）。
fn completed_size_text(summary: &TaskSummary, input_size: u64) -> (String, bool, bool) {
    if let Ok(metadata) = std::fs::metadata(&summary.output)
        && metadata.is_file()
    {
        let output_bytes = metadata.len();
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
    // 3FUI 兜底：输出文件不存在时用进度里的输出大小（无百分比）。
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

fn task_state_ui(state: TaskState) -> QueueTaskState {
    match state {
        TaskState::Pending => QueueTaskState::Pending,
        TaskState::Running => QueueTaskState::Running,
        TaskState::Paused => QueueTaskState::Paused,
        TaskState::Completed => QueueTaskState::Completed,
        TaskState::Stopped => QueueTaskState::Stopped,
        TaskState::Error => QueueTaskState::Error,
    }
}

/// 合并一次 `TaskLog` 事件（结构版本变化时清空重建；上限跟随 `log_keep`）。
///
/// `latest_progress` 是引擎独立于「进度日志保留」设置维护的最近一条完整原始进度行：
/// 即使进度日志关闭/被裁剪（`entries` 中没有进度条目），它仍会更新队列卡片底行。
fn apply_log_event(
    cache: &mut TaskLogCache,
    entries: &[LogEntry],
    latest_progress: Option<&LatestProgress>,
    version: u64,
    structure_version: u64,
    reset: bool,
    cap: usize,
) {
    if reset || cache.structure_version != structure_version {
        cache.entries.clear();
        cache.last_progress = None;
    }
    for entry in entries {
        let entry = log_entry_ui(entry);
        if is_displayable_progress(&entry) {
            cache.last_progress = Some(entry.clone());
        }
        cache.entries.push_back(entry);
    }
    // 引擎的独立进度记录优先：`reset`/结构变化清空后若事件仍携带进度则恢复底行
    // （例如运行中把「进度日志保留」改为关闭）；普通输出事件不会清除已有进度。
    if let Some(progress) = latest_progress {
        cache.last_progress = Some(latest_progress_ui(progress));
    }
    if cap > 0 {
        while cache.entries.len() > cap {
            cache.entries.pop_front();
        }
    }
    cache.version = version;
    cache.structure_version = structure_version;
}

/// 引擎独立进度记录 → 日志窗口/卡片底行条目（始终为进度级别，非错误）。
fn latest_progress_ui(progress: &LatestProgress) -> QueueLogEntryUi {
    QueueLogEntryUi {
        time_text: format_log_time(progress.time),
        stage: progress.stage.clone(),
        text: progress.text.replace(['\r', '\n'], " "),
        level: QueueLogLevel::Progress,
        is_error: false,
    }
}

fn log_entry_ui(entry: &LogEntry) -> QueueLogEntryUi {
    QueueLogEntryUi {
        time_text: format_log_time(entry.time),
        stage: entry.stage.clone(),
        text: entry.text.replace(['\r', '\n'], " "),
        level: log_level_ui(entry.category),
        is_error: entry.is_error,
    }
}

fn log_level_ui(category: LogCategory) -> QueueLogLevel {
    match category {
        LogCategory::System => QueueLogLevel::System,
        LogCategory::Progress => QueueLogLevel::Progress,
        LogCategory::Error => QueueLogLevel::Error,
        _ => QueueLogLevel::Output,
    }
}

fn format_log_time(time: SystemTime) -> String {
    ffmpegfreeui_rs_core::queue::log::format_wall_time_hms(time)
}

/// 由桥缓存生成单个任务日志快照。
///
/// 已请求但尚未产生日志的任务返回空日志（版本 0），UI 据此区分「加载中」（快照无该任务）
/// 与「该任务暂无日志」（已请求、空内容），不会一直停在加载态。
fn task_log_ui_from(state: &BridgeState, task_id: &str, task_name: &str) -> QueueLogUi {
    let cache = state.logs.get(task_id);
    QueueLogUi {
        task_id: task_id.to_owned(),
        task_name: task_name.to_owned(),
        version: cache.map_or(0, |cache| cache.version),
        structure_version: cache.map_or(0, |cache| cache.structure_version),
        entries: cache
            .map(|cache| cache.entries.iter().cloned().collect())
            .unwrap_or_default(),
        performance: QueuePerformanceUi::default(),
    }
}

/// 组装按任务 id 的日志快照（多 Tab）：仅包含「已请求且仍在队列中」的任务。
fn assemble_logs(
    requested: &BTreeSet<String>,
    summaries: &[TaskSummary],
    state: &BridgeState,
    performance: &HashMap<String, QueuePerformanceUi>,
) -> HashMap<String, QueueLogUi> {
    let mut logs = HashMap::with_capacity(requested.len());
    for task_id in requested {
        let Some(summary) = summaries
            .iter()
            .find(|summary| summary.id.as_str() == task_id)
        else {
            continue;
        };
        let mut log = task_log_ui_from(state, task_id, &summary.name);
        log.performance = performance.get(task_id).cloned().unwrap_or_default();
        logs.insert(task_id.clone(), log);
    }
    logs
}

#[cfg(test)]
#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 测试里逐字段设置更直观

    use super::*;
    use crate::bus::AppBus;
    use crate::queue_wiring::CommandSettings;
    use crate::queue_wiring::QueueRuntime;
    use ffmpegfreeui_rs_core::preset::PresetV6;
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("系统时间")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-bridge-{tag}-{}-{nanos}",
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
            id: ffmpegfreeui_rs_core::queue::TaskId::from_string("task-1"),
            name: "任务 1".to_owned(),
            input: PathBuf::from("/videos/in.mp4"),
            output: PathBuf::new(),
            output_auto_named: false,
            state,
            progress: Progress::default(),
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
            command_line_args: None,
        }
    }

    fn summary_for_id(id: &str, state: TaskState) -> TaskSummary {
        let mut summary = summary_for(state);
        summary.id = ffmpegfreeui_rs_core::queue::TaskId::from_string(id);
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
    }

    /// 多任务日志请求幂等、可单独关闭；`CloseLog` 清空全部。
    #[test]
    fn requested_logs_support_multiple_tasks_and_individual_close() {
        let mut state = BridgeState::default();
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
        let mut state = BridgeState::default();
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
            QueuePerformanceUi {
                cpu_percent: Some(12.5),
                ..QueuePerformanceUi::default()
            },
        );
        let logs = assemble_logs(&state.requested_logs, &summaries, &state, &performance);
        assert_eq!(logs.len(), 2);
        assert_eq!(logs["task-a"].entries[0].text, "a-log");
        assert_eq!(logs["task-a"].task_name, "任务 task-a");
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
        let state = BridgeState::default();
        let log = task_log_ui_from(&state, "task-a", "任务 A");
        assert_eq!(log.task_id, "task-a");
        assert_eq!(log.task_name, "任务 A");
        assert_eq!(log.version, 0);
        assert_eq!(log.structure_version, 0);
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
        let mut preset = PresetV6::default();
        preset.output_container = "mkv".to_owned();
        preset.custom_full_command = "-c copy".to_owned();
        let mut summary = summary_for(TaskState::Pending);
        summary.preset = Some(preset.clone());
        summary.output = PathBuf::from("/videos/out.mkv");
        summary.revision = 1;
        let settings = CommandSettings::from_settings(&Settings::default());
        let text = task_command_text(&summary, &settings);
        assert!(text.contains("ffmpeg"), "命令行应含进程名：{text}");
        assert!(text.contains("-c copy"), "命令行应含预设参数：{text}");
        let overview = overview_text(&render_overview(&preset, true));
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
        let task = task_ui(
            &summary,
            "",
            "",
            None,
            false,
            &summary.progress,
            "耗时 1 分 2 秒".to_owned(),
            &mut estimate,
        );
        assert_eq!(task.output_size_text, "2 KB (50%)");
        assert!(!task.size_over_input);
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
        let task = task_ui(
            &running,
            "",
            "",
            None,
            false,
            &running.progress,
            "1s".to_owned(),
            &mut estimate,
        );
        assert!(!task.size_over_input);
        assert!(estimate.contains("task-1"), "预估 2KB > 输入 1KB 应标黄");
        running.progress.size_kb = 2;
        let mut estimate = HashSet::new();
        let task = task_ui(
            &running,
            "",
            "",
            None,
            false,
            &running.progress,
            "1s".to_owned(),
            &mut estimate,
        );
        assert!(task.size_over_input, "实际 2KB > 输入 1KB 应标红");

        // 错误任务可停止/可移除/可重置；暂停中不可移除/不可排序。
        let error = summary_for(TaskState::Error);
        let task = task_ui(
            &error,
            "",
            "",
            None,
            true,
            &error.progress,
            String::new(),
            &mut HashSet::new(),
        );
        assert!(task.can_stop && task.can_remove && task.can_reset);
        let mut paused = summary_for(TaskState::Paused);
        paused.executing = true;
        let task = task_ui(
            &paused,
            "",
            "",
            None,
            false,
            &paused.progress,
            "3s".to_owned(),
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
        let task = task_ui(
            &paused,
            "",
            "",
            None,
            false,
            &paused.progress,
            "2s".to_owned(),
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
        let task = task_ui(
            &running,
            "",
            "",
            None,
            false,
            &running.progress,
            "10s".to_owned(),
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
            let task = task_ui(
                &summary,
                "",
                "",
                None,
                false,
                &summary.progress,
                elapsed.to_owned(),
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
        let task = task_ui(
            &no_eta,
            "",
            "",
            None,
            false,
            &no_eta.progress,
            "2s".to_owned(),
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
        assert_eq!(cache.entries[1].level, QueueLogLevel::Output);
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
                .all(|entry| entry.level != QueueLogLevel::Progress),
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
        assert_eq!(cache.entries[0].level, QueueLogLevel::Output);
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
    /// 进度行经 `LogBuffer` → 引擎 `TaskLog` → 事件转发线程 → `UiQueueBridge` 后必须成为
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
        let fake_ffmpeg = root.join("fake-ffmpeg");
        let fake_ffprobe = root.join("fake-ffprobe");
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
        settings.paths.ffmpeg = fake_ffmpeg.to_string_lossy().into_owned();
        settings.paths.ffprobe = fake_ffprobe.to_string_lossy().into_owned();

        let bus = AppBus::new();
        let runtime = QueueRuntime::start(&settings, &paths, &bus).expect("启动队列引擎");
        let bridge = runtime.bridge();
        runtime
            .queue
            .add_command_line_task("进度底行", Vec::new(), false);
        assert!(
            wait_until(
                || runtime.queue.snapshot().len() == 1,
                Duration::from_secs(3)
            ),
            "任务未出现在快照中"
        );
        let id = runtime.queue.snapshot()[0].id.as_str().to_owned();
        runtime.queue.start_tasks(std::slice::from_ref(&id));
        assert!(
            wait_until(
                || runtime
                    .queue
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
                    let state = bridge.state.lock().expect("桥状态锁");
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
        let snapshot = bridge.snapshot();
        let task = snapshot.tasks.first().expect("应有任务");
        assert_eq!(
            task.latest_log.as_deref(),
            Some(ISSUE_PROGRESS),
            "默认 progress_log_keep=0 时底行仍必须显示完整原始进度行，而不是 handler_name（实际：{:?}）",
            task.latest_log
        );

        // 进度日志保留行为不变：默认关闭时进度条目仍不得出现在日志窗口，普通输出正常保留。
        bridge.send(QueueUiCommand::RequestLog(id.clone()));
        assert!(
            wait_until(
                || bridge
                    .snapshot()
                    .log
                    .as_ref()
                    .is_some_and(|log| !log.entries.is_empty()),
                Duration::from_secs(3)
            ),
            "RequestLog 后应能取到任务日志"
        );
        let log = bridge.snapshot().log.expect("日志窗口数据");
        assert!(
            log.entries
                .iter()
                .all(|entry| entry.level != QueueLogLevel::Progress),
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

        let shutdown = runtime.shutdown(true);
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
        let fake_ffmpeg = root.join("fake-ffmpeg");
        let fake_ffprobe = root.join("fake-ffprobe");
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
        settings.paths.ffmpeg = fake_ffmpeg.to_string_lossy().into_owned();
        settings.paths.ffprobe = fake_ffprobe.to_string_lossy().into_owned();

        let bus = AppBus::new();
        let runtime = QueueRuntime::start(&settings, &paths, &bus).expect("启动队列引擎");
        let bridge = runtime.bridge();
        runtime
            .queue
            .add_command_line_task("进度保留开启", Vec::new(), false);
        assert!(
            wait_until(
                || runtime.queue.snapshot().len() == 1,
                Duration::from_secs(3)
            ),
            "任务未出现在快照中"
        );
        let id = runtime.queue.snapshot()[0].id.as_str().to_owned();
        runtime.queue.start_tasks(std::slice::from_ref(&id));
        assert!(
            wait_until(
                || {
                    let state = bridge.state.lock().expect("桥状态锁");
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
        let snapshot = bridge.snapshot();
        let task = snapshot.tasks.first().expect("应有任务");
        assert_eq!(
            task.latest_log.as_deref(),
            Some(ISSUE_PROGRESS),
            "进度保留开启时底行仍显示完整原始进度行"
        );
        bridge.send(QueueUiCommand::RequestLog(id.clone()));
        assert!(
            wait_until(
                || bridge
                    .snapshot()
                    .log
                    .as_ref()
                    .is_some_and(|log| !log.entries.is_empty()),
                Duration::from_secs(3)
            ),
            "RequestLog 后应能取到任务日志"
        );
        let log = bridge.snapshot().log.expect("日志窗口数据");
        assert!(
            log.entries
                .iter()
                .any(|entry| entry.level == QueueLogLevel::Progress && entry.text == ISSUE_PROGRESS),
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

        let shutdown = runtime.shutdown(true);
        assert!(!shutdown.timed_out, "引擎退出超时");
        std::fs::remove_dir_all(&root).ok();
    }

    /// 真实 FFmpeg（环境变量门控）：默认 `progress_log_keep=0` 下，真实 ffmpeg 的原始进度行
    /// 仍成为运行中队列卡片底行（Issue #10），完成后底行清空。
    ///
    /// 运行：
    /// `FFMPEGFREEUI_RS_TEST_FFMPEG=1 scripts/cargo.sh test -p ffmpegfreeui-rs-app \
    ///     --bin ffmpegfreeui-rs real_ffmpeg_progress_bottom_line_with_default_settings \
    ///     -- --ignored --nocapture`
    #[test]
    #[ignore = "需要真实 ffmpeg：设置 FFMPEGFREEUI_RS_TEST_FFMPEG=1 后运行 --ignored"]
    #[cfg(unix)]
    fn real_ffmpeg_progress_bottom_line_with_default_settings() {
        if std::env::var("FFMPEGFREEUI_RS_TEST_FFMPEG").ok().as_deref() != Some("1") {
            eprintln!("跳过真实 ffmpeg 测试：设置 FFMPEGFREEUI_RS_TEST_FFMPEG=1 后运行 --ignored");
            return;
        }
        let root = temp_root("real-ffmpeg-bottom");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let settings = test_settings();
        assert_eq!(
            settings.queue.progress_log_keep, 0,
            "默认设置必须关闭进度日志保留"
        );
        let bus = AppBus::new();
        let Some(runtime) = QueueRuntime::start(&settings, &paths, &bus) else {
            panic!("FFMPEGFREEUI_RS_TEST_FFMPEG=1 但未解析到本机 ffmpeg/ffprobe");
        };
        let bridge = runtime.bridge();
        // 真实 ffmpeg：3 秒 testsrc 按原生帧率（-re）实时产出，输出到 null 封装器，
        // stderr 持续打印真实 FFmpeg 进度行（frame/fps/q/size/time/bitrate/speed/elapsed）。
        runtime.queue.add_command_line_task(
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
            wait_until(
                || runtime.queue.snapshot().len() == 1,
                Duration::from_secs(3)
            ),
            "任务未出现在快照中"
        );
        let id = runtime.queue.snapshot()[0].id.as_str().to_owned();
        runtime.queue.start_tasks(std::slice::from_ref(&id));
        // 运行中观察底行：必须出现真实 FFmpeg 原始进度行（完整字段）。
        let mut observed: Option<String> = None;
        assert!(
            wait_until(
                || {
                    let snapshot = bridge.snapshot();
                    let Some(task) = snapshot.tasks.first() else {
                        return false;
                    };
                    if task.state != QueueTaskState::Running {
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
            bridge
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
                || runtime
                    .queue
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
                    let snapshot = bridge.snapshot();
                    if let Some(task) = snapshot.tasks.first()
                        && task.state == QueueTaskState::Completed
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
        let shutdown = runtime.shutdown(false);
        assert!(!shutdown.timed_out, "引擎退出超时");
        std::fs::remove_dir_all(&root).ok();
    }

    /// 回归（用户反馈）：准备文件页「加入编码队列」经桥发送 `AddPresetFiles` 后，
    /// 引擎中必须真的出现任务；此前只写 UI 本地占位状态，任务列表永远为空。
    #[test]
    fn add_preset_files_creates_queue_tasks() {
        let root = temp_root("add-preset");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let input = root.join("输入 片段.mp4");
        std::fs::write(&input, b"fake media").expect("写测试输入文件");
        let bus = AppBus::new();
        let Some(runtime) = QueueRuntime::start(&test_settings(), &paths, &bus) else {
            eprintln!("跳过：本机未找到 ffmpeg，无法启动队列引擎");
            return;
        };
        let bridge = UiQueueBridge::new(
            runtime.queue.clone(),
            bus.event_sender(),
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(500)),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        );
        let mut preset = PresetV6::default();
        // 3FUI `验证可添加任务`：常规输出模式必须填写输出后缀，否则拒绝加入队列。
        preset.output_container = "mkv".to_owned();
        let preset_json = serde_json::to_string(&preset).expect("序列化预设");
        bridge.send(QueueUiCommand::AddPresetFiles {
            paths: vec![input.to_string_lossy().into_owned()],
            preset_json,
        });
        assert!(
            wait_until(
                || !runtime.queue.snapshot().is_empty(),
                Duration::from_secs(3)
            ),
            "AddPresetFiles 未在引擎中创建任务"
        );
        let summary = runtime.queue.snapshot()[0].clone();
        assert!(
            summary.name.contains("输入"),
            "任务名应来自文件名，实际：{}",
            summary.name
        );
        assert!(
            runtime
                .queue
                .command_line_text(summary.id.as_str())
                .is_some_and(|text| text.contains("输入 片段.mp4")),
            "命令行应包含输入文件"
        );
        let shutdown = runtime.shutdown(false);
        assert!(!shutdown.timed_out, "引擎退出超时");
        std::fs::remove_dir_all(&root).ok();
    }

    /// 回归（用户反馈：编码任务实时信息一直为空/进度 0%）：`TaskProgress` 事件必须
    /// 合并进桥快照（引擎的共享快照只在结构变化时更新），并且百分比不能二次除以 100。
    #[test]
    fn task_progress_events_update_bridge_snapshot() {
        let root = temp_root("progress-merge");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let bus = AppBus::new();
        let Some(runtime) = QueueRuntime::start(&test_settings(), &paths, &bus) else {
            eprintln!("跳过：本机未找到 ffmpeg，无法启动队列引擎");
            return;
        };
        let bridge = runtime.bridge();
        runtime
            .queue
            .add_command_line_task("进度任务", vec!["-version".to_owned()], false);
        assert!(
            wait_until(
                || !runtime.queue.snapshot().is_empty(),
                Duration::from_secs(3)
            ),
            "任务未出现在快照中"
        );
        let task_id = runtime.queue.snapshot()[0].id.clone();
        let progress = ffmpegfreeui_rs_core::queue::progress::Progress {
            percent: 0.5,
            speed_text: "2.0x".to_owned(),
            size_text: "10 MB".to_owned(),
            estimate_text: "20 MB".to_owned(),
            quality: "28".to_owned(),
            bitrate_text: "1500 kbps".to_owned(),
            eta_text: "1m00s".to_owned(),
            ..ffmpegfreeui_rs_core::queue::progress::Progress::default()
        };
        bridge.apply_event(&QueueEvent::TaskProgress {
            id: task_id,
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
        // 3FUI `默认时间文本`：未处理任务不显示剩余/已用（进度事件本身仍被合并）。
        assert!(task.remaining_text.is_empty());
        assert!(task.elapsed_text.is_empty());
        let shutdown = runtime.shutdown(false);
        assert!(!shutdown.timed_out, "引擎退出超时");
        std::fs::remove_dir_all(&root).ok();
    }

    /// 回归（用户反馈：任务失败后没有日志可查）：失败任务的 ffmpeg 错误输出必须能
    /// 通过 `RequestLog` 从桥里取到（UI 修复行选中后即可打开日志窗口）。
    #[test]
    fn failed_task_logs_are_available_through_bridge() {
        let root = temp_root("failed-log");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let bus = AppBus::new();
        let mut settings = test_settings();
        settings.queue.auto_start = true;
        let Some(runtime) = QueueRuntime::start(&settings, &paths, &bus) else {
            eprintln!("跳过：本机未找到 ffmpeg，无法启动队列引擎");
            return;
        };
        // 用 runtime 自带的桥（生产路径：事件转发线程会把日志同步进桥缓存）。
        let bridge = runtime.bridge();
        // 用命令行任务制造真实失败（非法参数 → ffmpeg exit != 0）。
        runtime.queue.add_command_line_task(
            "失败任务",
            vec!["-hide_banner".to_owned(), "-bad_option".to_owned()],
            true,
        );
        assert!(
            wait_until(
                || {
                    runtime
                        .queue
                        .snapshot()
                        .iter()
                        .any(|task| matches!(task.state, TaskState::Error | TaskState::Completed))
                },
                Duration::from_secs(5)
            ),
            "失败任务未进入终态"
        );
        let summary = runtime
            .queue
            .snapshot()
            .into_iter()
            .find(|task| task.name == "失败任务")
            .expect("失败任务应存在");
        bridge.send(QueueUiCommand::RequestLog(summary.id.as_str().to_owned()));
        assert!(
            wait_until(
                || bridge
                    .snapshot()
                    .log
                    .as_ref()
                    .is_some_and(|log| !log.entries.is_empty()),
                Duration::from_secs(3)
            ),
            "RequestLog 后应能取到任务日志"
        );
        let log = bridge.snapshot().log.expect("日志窗口数据");
        assert!(
            log.entries.iter().any(|entry| entry.is_error),
            "失败任务日志应包含错误行：{:?}",
            log.entries
        );
        let shutdown = runtime.shutdown(false);
        assert!(!shutdown.timed_out, "引擎退出超时");
        std::fs::remove_dir_all(&root).ok();
    }

    /// 无效预设 JSON / 不存在文件：不建任务、不 panic（错误通过通知回 UI）。
    #[test]
    fn add_preset_files_rejects_invalid_input() {
        let root = temp_root("add-preset-invalid");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let bus = AppBus::new();
        let Some(runtime) = QueueRuntime::start(&test_settings(), &paths, &bus) else {
            eprintln!("跳过：本机未找到 ffmpeg，无法启动队列引擎");
            return;
        };
        let bridge = UiQueueBridge::new(
            runtime.queue.clone(),
            bus.event_sender(),
            std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(500)),
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true)),
        );
        bridge.send(QueueUiCommand::AddPresetFiles {
            paths: vec!["/不存在/的文件.mp4".to_owned()],
            preset_json: "{不是合法预设".to_owned(),
        });
        std::thread::sleep(Duration::from_millis(150));
        assert!(runtime.queue.snapshot().is_empty(), "无效输入不应创建任务");
        let shutdown = runtime.shutdown(false);
        assert!(!shutdown.timed_out, "引擎退出超时");
        std::fs::remove_dir_all(&root).ok();
    }

    ///  / 3FUI `编码队列展示策略_v6.vb:25-32`：断开任务
    /// - 大小列用「恢复输出大小」（进度已由引擎回填）；
    /// - 时间列用「已保存耗时 + 计时器」冻结总耗时（不再本地累加）；
    /// - 进度/效率/质量/比特率由 UI helper 清空。
    #[test]
    fn disconnected_task_uses_saved_size_and_frozen_total_elapsed() {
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

        let mut state = BridgeState::default();
        let elapsed_text = elapsed_text_for(&mut state, &summary, "task-1");
        assert_eq!(
            elapsed_text,
            format_compact_time(65.0),
            "断开任务总耗时 = 已保存耗时 + 计时器（冻结）"
        );
        assert!(state.timers.is_empty(), "断开任务不得创建本地累加计时器");

        let mut estimate = HashSet::new();
        let task = task_ui(
            &summary,
            "",
            "",
            None,
            false,
            &summary.progress,
            elapsed_text,
            &mut estimate,
        );
        assert!(task.disconnected);
        assert_eq!(task.output_size_text, "2.0 MB");
        // 3FUI 展示策略：`{size} 断开` / `{mm:ss} 断开`，数值列清空。
        assert_eq!(
            ffmpegfreeui_rs_ui::pages::queue::format_size_estimate(&task),
            "2.0 MB 断开"
        );
        assert_eq!(
            ffmpegfreeui_rs_ui::pages::queue::format_remaining_elapsed(&task),
            format!("{} 断开", format_compact_time(65.0))
        );
        assert!(
            ffmpegfreeui_rs_ui::pages::queue::format_progress_text(&task, "42.0%").is_empty(),
            "断开任务进度必须清空"
        );
        assert!(
            ffmpegfreeui_rs_ui::pages::queue::format_speed_text(&task).is_empty(),
            "断开任务效率必须清空"
        );
        assert!(
            ffmpegfreeui_rs_ui::pages::queue::format_quality_text(&task).is_empty(),
            "断开任务质量必须清空"
        );
        assert!(
            ffmpegfreeui_rs_ui::pages::queue::format_bitrate_text(&task).is_empty(),
            "断开任务比特率必须清空"
        );
    }

    /// 断开任务恢复输出大小只有 KB 数值（无文本）时用 `format_size` 兜底。
    #[test]
    fn disconnected_task_without_size_text_falls_back_to_progress_kb() {
        let mut summary = summary_for(TaskState::Paused);
        summary.disconnected = true;
        summary.elapsed = Duration::from_secs(5);
        summary.progress.size_kb = 1024;
        let mut state = BridgeState::default();
        let elapsed_text = elapsed_text_for(&mut state, &summary, "task-1");
        let mut estimate = HashSet::new();
        let task = task_ui(
            &summary,
            "",
            "",
            None,
            false,
            &summary.progress,
            elapsed_text,
            &mut estimate,
        );
        assert_eq!(task.output_size_text, format_size(1024));
        assert_eq!(
            ffmpegfreeui_rs_ui::pages::queue::format_size_estimate(&task),
            format!("{} 断开", format_size(1024))
        );
    }

    /// UI 退出确认框「立即保存队列」走 `QueueBridge::save_queue_before_quit`
    /// → `QueueWiring::save_now` → 引擎 `SaveQueueNow`（失败文本可让 UI 取消退出）。
    #[test]
    fn save_queue_before_quit_uses_engine_save_now() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, AtomicUsize};

        let root = temp_root("bridge-save-before-quit");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let bus = AppBus::new();
        let Some(runtime) = QueueRuntime::start(&test_settings(), &paths, &bus) else {
            eprintln!("跳过：本机未找到 ffmpeg，无法启动队列引擎");
            return;
        };
        let bridge = UiQueueBridge::new(
            runtime.queue.clone(),
            bus.event_sender(),
            Arc::new(AtomicUsize::new(500)),
            Arc::new(AtomicBool::new(true)),
        );
        // 空队列：保存成功并删除持久化文件（3FUI `任务.Count = 0 → File.Delete`）。
        bridge.save_queue_before_quit().expect("空队列保存应成功");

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
        let file = ffmpegfreeui_rs_core::queue::persistence::load_queue(&paths)
            .expect("加载队列文件")
            .expect("队列文件存在");
        assert_eq!(file.tasks.len(), 1);
        assert_eq!(file.tasks[0].name, "退出保存任务");

        let shutdown = runtime.shutdown(false);
        assert!(!shutdown.timed_out, "引擎退出超时");
        std::fs::remove_dir_all(&root).ok();
    }

    /// 旧 `QueuePendingTasks_v6.json` 由引擎启动时静默迁移（无「已恢复 N 个」提示）
    /// 迁移后立即写新 `QueueTasks.json` 并删除旧缓存（3FUI `:204/:209-213`）。
    #[test]
    fn startup_migrates_legacy_pending_cache_silently() {
        use ffmpegfreeui_rs_core::queue::cache::{self, PendingTask, PendingTaskCache};

        let root = temp_root("legacy-migration");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let legacy = PendingTaskCache {
            version: cache::CACHE_VERSION,
            saved_at_secs: 0,
            tasks: vec![PendingTask {
                name: "旧缓存任务".to_owned(),
                input: PathBuf::from("/videos/in.mp4"),
                output: PathBuf::new(),
                output_auto_named: false,
                preset: None,
                command_line: Some(vec!["-version".to_owned()]),
                allow_auto_start: true,
            }],
        };
        let legacy_path = cache::cache_file_path(&paths);
        std::fs::write(
            &legacy_path,
            serde_json::to_vec_pretty(&legacy).expect("序列化旧缓存"),
        )
        .expect("写旧缓存");

        let bus = AppBus::new();
        let events = bus.event_receiver();
        let Some(runtime) = QueueRuntime::start(&test_settings(), &paths, &bus) else {
            eprintln!("跳过：本机未找到 ffmpeg，无法启动队列引擎");
            return;
        };
        assert!(
            wait_until(
                || runtime.queue.snapshot().len() == 1,
                Duration::from_secs(3)
            ),
            "旧缓存未迁移入队"
        );
        let summary = runtime.queue.snapshot().remove(0);
        assert_eq!(summary.name, "旧缓存任务");
        assert_eq!(summary.state, TaskState::Pending);
        assert!(
            !summary.allow_auto_start,
            "迁移任务不允许自动启动（3FUI 加载未处理缓存语义）"
        );
        // 静默恢复：不得出现「已恢复 N 个…」等启动提示。
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            match events.recv_timeout(Duration::from_millis(50)) {
                Ok(AppEvent::Notice { message, .. }) => {
                    assert!(!message.contains("已恢复"), "静默恢复不得提示：{message}");
                }
                Ok(_) => {}
                Err(_) => {}
            }
        }
        assert!(!legacy_path.is_file(), "迁移后必须删除旧缓存");
        let queue_file = ffmpegfreeui_rs_core::queue::persistence::load_queue(&paths)
            .expect("加载新队列文件")
            .expect("迁移后应立即写新格式");
        assert_eq!(queue_file.tasks.len(), 1);
        let shutdown = runtime.shutdown(false);
        assert!(!shutdown.timed_out);
        std::fs::remove_dir_all(&root).ok();
    }
}
