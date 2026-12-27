//! 服务运行时：启动队列引擎、事件总线、设置重载、保存与退出语义。
//!
//! [`ServiceRuntime::start`] 用 [`ServiceConfig`] 解析 8 功能程序路径、构造输出根策略、
//! 启动 core 单所有者引擎线程，并启动 service 事件泵：
//! - 把 `QueueEvent` 批量取出后发布为 [`ServiceEvent::Queue`]；
//! - 处理 `QueueSaved`（唤醒 [`QueueWiring::save_now`] 的同步等待）、`QueueLoadFailed`
//!   （生成 Error + QueueLoadFailed 日志事件）、`SelfRecoveryApplied`（生成 Notice/Error）；
//! - 更新共享任务快照（`QueueWiring::snapshot_shared` 复用同一 `Arc`）。
//!
//! 退出语义：
//! - [`ServiceRuntime::shutdown`]：`QueueCommand::Detach`（3FUI 默认退出语义，不杀运行中任务）；
//! - [`ServiceRuntime::shutdown_stop_running`]：`QueueCommand::Shutdown { stop_running: true }`
//!   （仅测试/明确需要停止任务的调用方）。
//!
//! `output_roots=None` 时与桌面旧行为完全一致；`Some` 时经
//! [`EngineConfig::with_output_roots`](ffmpegfreeui_rs_core::queue::EngineConfig::with_output_roots)
//! 交给引擎强制校验最终输出。

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use crossbeam_channel::{Receiver, Sender};
use ffmpegfreeui_rs_core::queue::{
    OutputRootError, OutputRoots, QueueCommand, QueueEngine, QueueEvent, TaskSummary,
};
use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
use ffmpegfreeui_rs_platform::ffmpeg::resolve_queue_programs;

use crate::events::{
    ServiceEvent, ServiceEventBus, queue_load_failed_events, self_recovery_applied_events,
};
use crate::queue::wiring::{
    QueueRuntimeSwitches, QueueWiring, SHUTDOWN_TIMEOUT, SaveSlot, ShutdownSummary,
    build_engine_config, drain_event_batch,
};

/// 服务运行时启动配置。
#[derive(Debug, Clone)]
pub struct ServiceConfig {
    /// 数据目录布局（队列持久化/预设/日志/临时目录）。
    pub data: DataPaths,
    /// 启动设置（引擎参数、8 功能路径、日志/自恢复/行为开关）。
    pub settings: Settings,
    /// 可执行文件目录（解析 8 功能 ffmpeg/ffprobe 的搜索起点）。
    pub exe_dir: PathBuf,
    /// 允许写入的输出根（`None` = 桌面不限制；`Some` = Web 媒体根，引擎强制校验）。
    pub output_roots: Option<Vec<PathBuf>>,
}

/// 服务运行时启动错误。
#[derive(Debug, thiserror::Error)]
pub enum ServiceError {
    /// 输出根配置无效（缺失/相对/非目录/无法规范化）。
    #[error("输出根配置无效：{0}")]
    InvalidOutputRoots(#[from] OutputRootError),
    /// 事件泵线程创建失败。
    #[error("启动服务事件线程失败：{0}")]
    ThreadSpawn(String),
}

/// 服务运行时：持有队列接线、事件总线与引擎事件泵线程。
pub struct ServiceRuntime {
    queue: QueueWiring,
    events: ServiceEventBus,
    settings: Settings,
    output_roots: Option<OutputRoots>,
    event_pump: Option<JoinHandle<()>>,
    finished_rx: Receiver<(usize, usize)>,
}

impl ServiceRuntime {
    /// 启动队列引擎并接线 service 事件总线（启动恢复由引擎静默完成）。
    ///
    /// 新解析接口（`resolve_queue_programs`）永不因“未找到/不可执行”失败，队列引擎
    /// 始终启动；错误仅来自无效输出根或事件线程创建失败。
    pub fn start(config: ServiceConfig) -> Result<Self, ServiceError> {
        let output_roots = match config.output_roots.as_ref() {
            Some(roots) => Some(OutputRoots::new(roots.iter().cloned())?),
            None => None,
        };
        let feature_programs =
            resolve_queue_programs(&config.settings.ffmpeg_versions, &config.exe_dir);
        let switches = QueueRuntimeSwitches::new(&config.settings, &config.exe_dir);
        let engine_roots = output_roots.as_ref().map(|roots| roots.roots().to_vec());
        // 启动恢复由引擎 `startup` 静默完成（v3 journal：加载/修复；旧格式不读取、
        // 归档失败保留原文件并广播 QueueLoadFailed），service 不提示「已恢复 N 个」。
        let engine_config = build_engine_config(
            &config.settings,
            &config.data,
            &feature_programs,
            engine_roots,
        );
        let (command_tx, event_rx) = QueueEngine::start(engine_config);
        let snapshot: Arc<Mutex<Arc<[TaskSummary]>>> =
            Arc::new(Mutex::new(Arc::from(Vec::<TaskSummary>::new())));
        let save_slot = Arc::new(SaveSlot::default());
        let queue = QueueWiring::new(
            command_tx,
            Arc::clone(&snapshot),
            switches.clone(),
            Arc::clone(&save_slot),
        );
        let events = ServiceEventBus::new();
        let (finished_tx, finished_rx) = crossbeam_channel::bounded(1);

        let pump_snapshot = Arc::clone(&snapshot);
        let pump_switches = switches;
        let pump_events = events.clone();
        let event_pump = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-service-events".to_owned())
            .spawn(move || {
                run_event_pump(
                    event_rx,
                    pump_snapshot,
                    save_slot,
                    pump_switches,
                    pump_events,
                    finished_tx,
                );
            })
            .map_err(|error| {
                // 事件泵未能启动：让引擎执行 Detach 退出，避免遗留线程。
                queue.send(QueueCommand::Detach);
                ServiceError::ThreadSpawn(error.to_string())
            })?;

        Ok(Self {
            queue,
            events,
            settings: config.settings,
            output_roots,
            event_pump: Some(event_pump),
            finished_rx,
        })
    }

    /// 队列接线句柄（快照/语义命令/设置重载）。
    pub fn queue(&self) -> &QueueWiring {
        &self.queue
    }

    /// 运行时设置重载：重解析 8 功能路径 + 下发 `ReloadSettings` + 自动开始/并发/日志/
    /// 失败清理/自恢复重载（委托 [`QueueWiring::reload_settings`]，与桌面设置页一致）。
    pub fn reload_settings(&self, settings: &Settings) {
        self.queue.reload_settings(settings);
    }

    /// 立即下发编码队列自恢复开关（`QueueCommand::SetSelfRecovery`）。
    pub fn set_self_recovery(&self, enabled: bool) {
        self.queue.set_self_recovery(enabled);
    }

    /// 退出前立即保存队列（`SaveQueueNow` → `QueueSaved` 同步等待）。
    pub fn save_now(&self) -> Result<(), String> {
        self.queue.save_now()
    }

    /// 退出语义：`ShutdownMode::Detach`（3FUI 默认退出语义）。
    ///
    /// 停止调度、停读管道、**不杀子进程**、立即保存队列（保留运行中状态与 `saved_process`），
    /// 下次启动由引擎按 PID starttime+boot_id 恢复为「断开」。
    pub fn shutdown(self) -> ShutdownSummary {
        self.shutdown_with(QueueCommand::Detach)
    }

    /// 退出语义：`Shutdown { stop_running: true }`（仅测试/明确需要停止任务的调用方）。
    ///
    /// 桌面退出与 Web 优雅关闭统一使用 [`Self::shutdown`]（Detach）。
    pub fn shutdown_stop_running(self) -> ShutdownSummary {
        self.shutdown_with(QueueCommand::Shutdown { stop_running: true })
    }

    /// 订阅 service 事件（多订阅者；首个订阅者补发启动前缓存事件）。
    pub fn subscribe(&self) -> Receiver<ServiceEvent> {
        self.events.subscribe()
    }

    /// 按批次订阅 service 事件（每个引擎事件批交付一次 `Vec<ServiceEvent>`）。
    ///
    /// 桌面事件适配层使用本入口以恢复「批内逐条应用、批末只发布一次快照」的合并语义；
    /// Web/其它单事件消费者继续使用 [`Self::subscribe`]。
    pub fn subscribe_batches(&self) -> Receiver<Vec<ServiceEvent>> {
        self.events.subscribe_batches()
    }

    /// 共享服务事件总线句柄（`QueueService`/Web `EventHub` 与运行时发布同一总线）。
    ///
    /// `ServiceEventBus` 克隆共享内部状态；返回 `Arc` 便于 `QueueService::new` 持有并发布
    /// 派生的任务/进度/日志/失败/批次事件，桌面适配线程与 Web SSE 泵同时订阅。
    pub fn event_bus(&self) -> Arc<ServiceEventBus> {
        Arc::new(self.events.clone())
    }

    /// 规范化后的输出根（`None` = 不限制输出位置）。
    pub fn output_roots(&self) -> Option<OutputRoots> {
        self.output_roots.clone()
    }

    /// 启动时设置快照。
    ///
    /// 运行期设置更新由调用方持有（SettingsService）并通过 [`Self::reload_settings`] /
    /// [`Self::set_self_recovery`] 下发；本方法返回启动配置，供初始化/展示读取。
    pub fn settings(&self) -> &Settings {
        &self.settings
    }

    /// 发送退出命令并回收事件泵，等待 `Finished`（带超时）。
    fn shutdown_with(mut self, command: QueueCommand) -> ShutdownSummary {
        self.queue.send(command);
        let finished = self.finished_rx.recv_timeout(SHUTDOWN_TIMEOUT);
        if let Some(handle) = self.event_pump.take() {
            handle.join().ok();
        }
        // 断开全部订阅者（app/web 适配线程在收完缓冲事件后退出）。
        self.events.close();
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

/// 引擎事件泵：批处理事件、同步保存槽、生成恢复/自恢复事件并发布到总线。
fn run_event_pump(
    event_rx: Receiver<QueueEvent>,
    snapshot: Arc<Mutex<Arc<[TaskSummary]>>>,
    save_slot: Arc<SaveSlot>,
    switches: QueueRuntimeSwitches,
    events: ServiceEventBus,
    finished_tx: Sender<(usize, usize)>,
) {
    while let Ok(first) = event_rx.recv() {
        let batch = drain_event_batch(&event_rx, first);
        let mut published = Vec::with_capacity(batch.len() + 2);
        for event in batch {
            match &event {
                QueueEvent::Finished { errors, completed } => {
                    let _ = finished_tx.send((*errors, *completed));
                }
                // 退出前立即保存的应答：唤醒保存等待者（`QueueWiring::save_now`）。
                QueueEvent::QueueSaved { error, .. } => {
                    save_slot.complete(error.clone().map_or(Ok(()), Err));
                }
                // 启动恢复/关闭清理失败：错误模态 + 日志事件（引擎不阻塞启动）。
                QueueEvent::QueueLoadFailed { path, error } => {
                    let enabled = switches.self_recovery_enabled.load(Ordering::Relaxed);
                    let (error_event, log_event) = queue_load_failed_events(error, path, enabled);
                    published.push(error_event);
                    published.push(log_event);
                }
                // 运行期自恢复开关结果：成功 Info 通知 / 失败错误模态。
                QueueEvent::SelfRecoveryApplied { enabled, error } => {
                    for mapped in self_recovery_applied_events(*enabled, error.as_deref()) {
                        published.push(mapped);
                    }
                }
                _ => {}
            }
            if let QueueEvent::Snapshot(tasks) = &event {
                let shared: Arc<[TaskSummary]> = Arc::from(tasks.clone());
                if let Ok(mut guard) = snapshot.lock() {
                    *guard = shared;
                }
            }
            published.push(ServiceEvent::Queue(event));
        }
        // 同一引擎事件批只向总线交付一次：批次订阅者据此批末仅重建/发布一次快照。
        events.publish_batch(published);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::events::{NoticeLevel, ServiceEvent, ServiceEventBus};
    use crate::queue::wiring::current_exe_dir;
    use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
    use ffmpegfreeui_rs_core::preset::{
        AttachmentItem, AttachmentType, ChapterOption, ChapterSource, EditMethod, MetadataItem,
        PresetV6, QualityControlMode, VideoEncoderType,
    };
    use ffmpegfreeui_rs_core::probe::{MediaInfo, parse_media_info_json};
    use ffmpegfreeui_rs_core::queue::{
        JournalLoad, OUTPUT_OUT_OF_ROOT_MESSAGE, QueueCommand, QueueEvent, TaskId, TaskState,
        TaskSummary, cache, load_journal,
    };
    use ffmpegfreeui_rs_core::settings::Settings;
    use std::path::{Path, PathBuf};
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("系统时间")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-service-{tag}-{}-{nanos}",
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
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if predicate() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        predicate()
    }

    /// 启动 service 运行时（桌面输出根 `None`）。
    fn start_runtime(settings: &Settings, paths: &DataPaths) -> ServiceRuntime {
        ServiceRuntime::start(ServiceConfig {
            data: paths.clone(),
            settings: settings.clone(),
            exe_dir: current_exe_dir(),
            output_roots: None,
        })
        .expect("启动服务运行时")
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

    #[test]
    fn runtime_with_output_roots_passes_roots_to_engine() {
        let root = temp_root("output-roots");
        let paths = DataPaths::from_root(root.join("data"));
        paths.ensure_dirs().expect("创建数据目录");
        let media = root.join("media");
        let outside = root.join("outside");
        std::fs::create_dir_all(&media).expect("创建媒体根");
        std::fs::create_dir_all(&outside).expect("创建根外目录");
        let canonical_media = std::fs::canonicalize(&media).expect("规范化媒体根");
        let runtime = ServiceRuntime::start(ServiceConfig {
            data: paths.clone(),
            settings: test_settings(),
            exe_dir: current_exe_dir(),
            output_roots: Some(vec![media.clone()]),
        })
        .expect("启动服务运行时");
        let roots = runtime.output_roots().expect("应持有输出根");
        assert_eq!(roots.roots(), std::slice::from_ref(&canonical_media));

        let events = runtime.subscribe();
        let outside_output = outside.join("out.mp4");
        runtime.queue().add_command_line_task_with_paths(
            "越界输出任务",
            PathBuf::new(),
            outside_output.clone(),
            vec!["-version".to_owned()],
            false,
        );
        assert!(
            wait_until(
                || runtime.queue().snapshot().len() == 1
                    && runtime.queue().snapshot()[0].state == TaskState::Error,
                Duration::from_secs(3)
            ),
            "输出根越界的任务应在创建时进入错误状态：{:?}",
            runtime.queue().snapshot()
        );
        let expected = outside_output.to_string_lossy().into_owned();
        let mut saw_root_log = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !saw_root_log {
            while let Ok(event) = events.try_recv() {
                if let ServiceEvent::Queue(QueueEvent::TaskLog { entries, .. }) = &event {
                    saw_root_log = entries.iter().any(|entry| {
                        entry.text.contains(OUTPUT_OUT_OF_ROOT_MESSAGE)
                            && entry.text.contains(&expected)
                    });
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(
            saw_root_log,
            "引擎必须按传入的输出根拒绝越界输出并写系统日志"
        );
        let summary = runtime.shutdown();
        assert!(!summary.timed_out, "退出超时");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn runtime_with_missing_output_root_returns_start_error() {
        let root = temp_root("invalid-roots");
        let paths = DataPaths::from_root(root.join("data"));
        paths.ensure_dirs().expect("创建数据目录");
        let missing = root.join("missing-media");
        let result = ServiceRuntime::start(ServiceConfig {
            data: paths,
            settings: test_settings(),
            exe_dir: current_exe_dir(),
            output_roots: Some(vec![missing.clone()]),
        });
        match result {
            Err(ServiceError::InvalidOutputRoots(error)) => {
                assert!(
                    error.to_string().contains(&missing.display().to_string()),
                    "启动错误应包含无效输出根路径：{error}"
                );
            }
            Err(other) => panic!("意外启动错误：{other}"),
            Ok(_) => panic!("缺失的输出根必须拒绝启动"),
        }
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn runtime_reload_settings_re_resolves_feature_programs_and_auto_start() {
        let root = temp_root("reload-settings");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let runtime = start_runtime(&test_settings(), &paths);
        runtime
            .queue()
            .add_command_line_task("设置重载任务", vec!["-version".to_owned()], false);
        assert!(
            wait_until(
                || runtime.queue().snapshot().len() == 1,
                Duration::from_secs(3)
            ),
            "任务未出现"
        );
        let id = runtime.queue().snapshot()[0].id.as_str().to_owned();
        assert!(!runtime.queue().snapshot()[0].allow_auto_start);

        let mut settings = test_settings();
        settings.queue.auto_start = true;
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::Quality, Some("/opt/quality"));
        runtime.reload_settings(&settings);
        let quality = runtime
            .queue()
            .command_settings()
            .feature_programs
            .get(FfmpegFeature::Quality)
            .clone();
        assert_eq!(quality.ffmpeg, PathBuf::from("/opt/quality/ffmpeg"));
        assert_eq!(quality.ffprobe, PathBuf::from("/opt/quality/ffprobe"));
        assert!(
            wait_until(
                || runtime.queue().snapshot()[0].allow_auto_start,
                Duration::from_secs(3)
            ),
            "设置重载未把自动开始应用到未处理任务"
        );
        assert!(
            runtime
                .queue()
                .command_line_text(&id)
                .is_some_and(|text| text.contains("-version")),
            "重载后仍应能复制任务命令行"
        );
        let summary = runtime.shutdown_stop_running();
        assert!(!summary.timed_out, "退出超时");
        std::fs::remove_dir_all(&root).ok();
    }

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

    #[test]
    #[cfg(unix)]
    fn runtime_shutdown_detach_preserves_running_task_and_saves_queue() {
        use std::os::unix::fs::PermissionsExt;

        let root = temp_root("shutdown-detach");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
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
        let runtime = start_runtime(&settings, &paths);
        runtime.queue().add_command_line_task(
            "Detach 长任务",
            vec!["-i".to_owned(), "x".to_owned()],
            false,
        );
        assert!(
            wait_until(
                || runtime.queue().snapshot().len() == 1,
                Duration::from_secs(3)
            ),
            "任务未出现"
        );
        let id = runtime.queue().snapshot()[0].id.as_str().to_owned();
        runtime.queue().start_tasks(&[id]);
        assert!(
            wait_until(
                || runtime.queue().snapshot()[0].state == TaskState::Running
                    && runtime.queue().snapshot()[0].pid.is_some(),
                Duration::from_secs(5)
            ),
            "任务未进入运行且记录 PID"
        );
        let pid = runtime.queue().snapshot()[0]
            .pid
            .expect("运行中任务必须有 PID");
        let _killer = ChildKiller::new(pid);
        let summary = runtime.shutdown();
        assert!(!summary.timed_out, "Detach 退出超时");
        assert!(
            process_alive(pid),
            "Detach 不得杀运行中的子进程（pid {pid} 必须仍存活）"
        );
        let loaded = load_journal(&ffmpegfreeui_rs_core::queue::queue_file_path(&paths));
        let tasks = match loaded {
            JournalLoad::Loaded(loaded) => loaded.file.to_tasks(),
            other => panic!("Detach 退出应写出有效 v3 队列：{other:?}"),
        };
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].state, TaskState::Running);
        assert_eq!(
            tasks[0].saved_process.as_ref().map(|saved| saved.pid),
            Some(pid)
        );
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn events_receive_notice_and_error_from_backend() {
        let bus = crate::events::ServiceEventBus::default();
        let first = bus.subscribe();
        let second = bus.subscribe();
        let sender = bus.clone();
        sender.publish(ServiceEvent::Notice {
            level: NoticeLevel::Info,
            text: "后端通知".to_owned(),
            key: None,
        });
        sender.publish(ServiceEvent::Error {
            title: "编码队列自恢复".to_owned(),
            text: "恢复编码队列失败：坏文件".to_owned(),
        });
        for receiver in [&first, &second] {
            assert!(matches!(
                receiver.recv_timeout(Duration::from_secs(1)),
                Ok(ServiceEvent::Notice {
                    level: NoticeLevel::Info,
                    ..
                })
            ));
            assert!(matches!(
                receiver.recv_timeout(Duration::from_secs(1)),
                Ok(ServiceEvent::Error { .. })
            ));
        }
        drop((first, second));

        let root = temp_root("events-backend");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let queue_path = ffmpegfreeui_rs_core::queue::persistence::queue_file_path(&paths);
        std::fs::write(&queue_path, "3FUI Queue Journal v3\n{ 坏队列文件\n")
            .expect("写坏 v3 队列文件");
        let runtime = start_runtime(&test_settings(), &paths);
        let events = runtime.subscribe();
        let mut saw_error = false;
        let mut saw_load_failed = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !(saw_error && saw_load_failed) {
            if let Ok(event) = events.recv_timeout(Duration::from_millis(100)) {
                match event {
                    ServiceEvent::Error { title, text } => {
                        assert_eq!(title, "编码队列自恢复");
                        assert!(text.starts_with("恢复编码队列失败："), "{text}");
                        saw_error = true;
                    }
                    ServiceEvent::QueueLoadFailed { message } => {
                        assert!(message.contains("恢复编码队列失败："), "{message}");
                        saw_load_failed = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_error, "后端应发出 Error 事件");
        assert!(saw_load_failed, "后端应发出 QueueLoadFailed 事件");
        let _ = runtime.shutdown();
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn event_pump_groups_queued_events_into_one_service_batch() {
        let (tx, rx) = crossbeam_channel::unbounded();
        for index in 0..4 {
            tx.send(QueueEvent::TaskUpdated(TaskId::from_string(format!(
                "task-{index}"
            ))))
            .expect("发送事件");
        }
        tx.send(QueueEvent::QueueChanged).expect("发送事件");
        tx.send(QueueEvent::BatchCompleted { has_error: false })
            .expect("发送事件");
        drop(tx);

        let bus = ServiceEventBus::new();
        let batches = bus.subscribe_batches();
        let snapshot = Arc::new(Mutex::new(Arc::from(Vec::<TaskSummary>::new())));
        let save_slot = Arc::new(crate::queue::wiring::SaveSlot::default());
        let switches =
            crate::queue::wiring::QueueRuntimeSwitches::new(&test_settings(), &current_exe_dir());
        let (finished_tx, _finished_rx) = crossbeam_channel::bounded(1);
        let pump_bus = bus.clone();
        let handle = std::thread::spawn(move || {
            run_event_pump(rx, snapshot, save_slot, switches, pump_bus, finished_tx)
        });

        let batch = batches
            .recv_timeout(Duration::from_secs(1))
            .expect("事件泵应交付一个批次");
        assert_eq!(
            batch.len(),
            6,
            "同一引擎批次 6 条事件必须合并为一个 service 批次"
        );
        assert!(matches!(
            batch.first(),
            Some(ServiceEvent::Queue(QueueEvent::TaskUpdated(_)))
        ));
        assert!(matches!(
            batch.get(4),
            Some(ServiceEvent::Queue(QueueEvent::QueueChanged))
        ));
        assert!(matches!(
            batch.last(),
            Some(ServiceEvent::Queue(QueueEvent::BatchCompleted {
                has_error: false
            }))
        ));
        handle.join().ok();
        assert!(batches.try_recv().is_err(), "批内事件不得被拆成多次发布");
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
        let settings = test_settings();
        let runtime = start_runtime(&settings, &paths);
        let queue = runtime.queue().clone();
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
        let shutdown = runtime.shutdown();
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
        let settings = test_settings();
        let runtime = start_runtime(&settings, &paths);
        let queue = runtime.queue().clone();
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
        let _ = runtime.shutdown();
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn engine_wiring_rename_auto_start_and_reload_settings() {
        if !can_start() {
            eprintln!("跳过：本机未找到 ffmpeg，无法启动队列引擎");
            return;
        }
        let root = temp_root("engine-reload");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let runtime = start_runtime(&test_settings(), &paths);
        let queue = runtime.queue().clone();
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
        let shutdown = runtime.shutdown_stop_running();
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
        let runtime = start_runtime(&test_settings(), &paths);
        assert_eq!(runtime.queue().snapshot().len(), 0);
        let shutdown = runtime.shutdown_stop_running();
        assert_eq!(shutdown.completed, 0);
        assert_eq!(shutdown.errors, 0);
        assert!(!shutdown.timed_out);
        std::fs::remove_dir_all(&root).ok();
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
        let runtime = start_runtime(&test_settings(), &paths);
        let queue = runtime.queue().clone();
        let events = runtime.subscribe();
        queue.add_command_line_task("事件任务", vec!["-version".to_owned()], false);
        let mut saw_event = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !saw_event {
            if let Ok(ServiceEvent::Queue(QueueEvent::Snapshot(tasks))) =
                events.recv_timeout(Duration::from_millis(100))
                && tasks.iter().any(|task| task.name == "事件任务")
            {
                saw_event = true;
            }
        }
        assert!(saw_event, "未转发队列快照事件到 ServiceEventBus");
        let _ = runtime.shutdown_stop_running();
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn save_now_persists_queue_file_before_quit() {
        if !can_start() {
            eprintln!("跳过：本机未找到 ffmpeg，无法启动队列引擎");
            return;
        }
        let root = temp_root("save-now");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let runtime = start_runtime(&test_settings(), &paths);
        let queue = runtime.queue().clone();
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
        let _ = runtime.shutdown();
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

        let runtime = start_runtime(&test_settings(), &paths);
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
                || runtime.queue().snapshot().len() == 1,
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
        let _ = runtime.shutdown();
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

        let runtime = start_runtime(&test_settings(), &paths);
        let outcome = runtime.queue().save_now();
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
        let _ = runtime.shutdown();
        std::fs::remove_dir_all(&root).ok();
    }

    /// 启动失败 Critical 模态的标题/前缀随自恢复开关
    /// （3FUI 6.6.11 `FormMain_v6.vb:89-91`：标题“编码队列自恢复”，启用“恢复编码队列失败：”，
    /// 关闭“删除编码队列缓存失败：”）。

    #[test]
    fn self_recovery_toggle_from_reload_settings_deletes_and_rebuilds_caches() {
        let root = temp_root("self-recovery-reload");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let mut settings = test_settings();
        let runtime = start_runtime(&settings, &paths);
        let queue = runtime.queue().clone();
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
        let shutdown = runtime.shutdown();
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
        let runtime = start_runtime(&settings, &paths);
        runtime
            .queue
            .add_command_line_task("不应恢复", vec!["-version".to_owned()], false);
        assert!(
            wait_until(
                || runtime.queue().snapshot().len() == 1,
                Duration::from_secs(3)
            ),
            "任务未出现"
        );
        runtime.queue().save_now().expect("初始保存应成功");
        let shutdown = runtime.shutdown();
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
        let runtime2 = start_runtime(&settings, &paths);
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
        runtime2
            .queue()
            .save_now()
            .expect("关闭状态立即保存直接成功");
        assert!(
            runtime2.queue().snapshot().is_empty(),
            "启动关闭不得恢复任务"
        );
        assert!(
            !queue_path.exists() && !backup_path.exists(),
            "关闭状态立即保存不得重建缓存"
        );
        let shutdown = runtime2.shutdown();
        assert!(!shutdown.timed_out);
        assert!(
            !queue_path.exists() && !backup_path.exists(),
            "关闭状态退出不得重建缓存"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    ///  复审(Important 3)：`AppCommand::Shutdown` 不得映射为停任务（改为 Detach）。

    #[test]
    fn detach_exit_preserves_pending_fields_and_does_not_write_legacy_cache() {
        if !can_start() {
            eprintln!("跳过：本机未找到 ffmpeg，无法启动队列引擎");
            return;
        }
        let root = temp_root("detach-pending-only");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let runtime = start_runtime(&test_settings(), &paths);
        let queue = runtime.queue().clone();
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

        let summary = runtime.shutdown();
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
        let runtime = start_runtime(&settings, &paths);
        let queue = runtime.queue().clone();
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
        let summary = runtime.shutdown();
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
        let runtime2 = start_runtime(&settings, &paths);
        assert!(
            wait_until(
                || runtime2.queue().snapshot().len() == 1,
                Duration::from_secs(3)
            ),
            "二次启动未恢复任务"
        );
        let restored = runtime2.queue().snapshot().remove(0);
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
        runtime2.queue().stop_tasks(&[restored_id]);
        assert!(
            wait_until(|| !process_alive(pid), Duration::from_secs(5)),
            "停止断开任务后进程必须真正终止（pid {pid} 仍存活）"
        );
        assert!(
            wait_until(
                || runtime2.queue().snapshot()[0].state == TaskState::Stopped,
                Duration::from_secs(5)
            ),
            "断开任务停止后应标记已停止"
        );
        let shutdown = runtime2.shutdown();
        assert!(!shutdown.timed_out, "二次退出超时");
        std::fs::remove_dir_all(&root).ok();
    }

    // ---------------- 功能表接线 ----------------

    /// `CommandSettings` 持有按功能解析出的程序表，不再保存单一路径/显示名。

    #[test]
    fn legacy_command_line_entry_points_default_to_primary() {
        let root = temp_root("command-line-feature");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let runtime = start_runtime(&test_settings(), &paths);
        let queue = runtime.queue().clone();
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
        let _ = runtime.shutdown();
        std::fs::remove_dir_all(&root).ok();
    }

    /// 复制命令行按任务功能取对应路径；设置重载更新命令设置（功能表）与引擎表。

    #[test]
    fn task_command_text_and_reload_use_task_feature_programs() {
        let root = temp_root("feature-command-text");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let mut settings = test_settings();
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::Quality, Some("/opt/quality"));
        let runtime = start_runtime(&settings, &paths);
        let queue = runtime.queue().clone();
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
        let _ = runtime.shutdown();
        std::fs::remove_dir_all(&root).ok();
    }

    /// 队列「查看参数/复制命令行」的预设任务使用分段预览模板（与参数面板
    /// 命令行模板同一 `generate_preview_plan` API）；
    /// 冲突预设回退普通计划，已有步骤（运行/失败/恢复）沿用步骤，重置清空后回到预览。

    #[test]
    fn snapshot_shared_reuses_arc_until_snapshot_event() {
        let root = temp_root("snapshot-shared");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let runtime = start_runtime(&test_settings(), &paths);
        let first = runtime.queue().snapshot_shared();
        assert!(first.is_empty());
        let again = runtime.queue().snapshot_shared();
        assert!(
            Arc::ptr_eq(&first, &again),
            "无新 Snapshot 事件时应复用同一 Arc"
        );
        runtime
            .queue
            .add_command_line_task("共享快照任务", Vec::new(), false);
        assert!(
            wait_until(
                || runtime.queue().snapshot_shared().len() == 1,
                Duration::from_secs(3)
            ),
            "新 Snapshot 事件应替换共享快照"
        );
        let updated = runtime.queue().snapshot_shared();
        assert!(!Arc::ptr_eq(&first, &updated));
        assert_eq!(updated[0].name, "共享快照任务");
        assert!(Arc::ptr_eq(&updated, &runtime.queue().snapshot_shared()));
        assert_eq!(
            runtime.queue().snapshot().len(),
            1,
            "兼容 snapshot() 仍返回列表"
        );
        assert_eq!(runtime.queue().stats().pending, 1);
        let shutdown = runtime.shutdown();
        assert!(!shutdown.timed_out);
        std::fs::remove_dir_all(&root).ok();
    }

    // ---- 真实 ffmpeg 分段门控矩阵（默认 #[ignore]） ----
    //
    // 运行方式（Linux 工作站已记录；Windows/macOS 未实机验证，仅 cross-check/标注）：
    //   FFMPEGFREEUI_RS_TEST_FFMPEG=1 scripts/cargo.sh test -p ffmpegfreeui-rs-service \
    //       --lib real_segment -- --ignored --nocapture --test-threads=1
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
        rx: &crossbeam_channel::Receiver<ServiceEvent>,
        latest: &mut Vec<TaskSummary>,
        log: &mut String,
    ) {
        while let Ok(event) = rx.try_recv() {
            let ServiceEvent::Queue(event) = event else {
                continue;
            };
            match event {
                QueueEvent::Snapshot(summaries) => *latest = summaries,
                QueueEvent::TaskLog { entries, reset, .. } => {
                    if reset {
                        log.clear();
                    }
                    for entry in entries {
                        log.push_str(&entry.text);
                        log.push('\n');
                    }
                }
                _ => {}
            }
        }
    }

    fn wait_real_terminal(
        rx: &crossbeam_channel::Receiver<ServiceEvent>,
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
    ) -> (ServiceRuntime, crossbeam_channel::Receiver<ServiceEvent>) {
        let paths = DataPaths::from_root(data_root);
        paths.ensure_dirs().expect("创建真实测试数据目录");
        let runtime = start_runtime(settings, &paths);
        let rx = runtime.subscribe();
        (runtime, rx)
    }

    fn real_run_segment(
        runtime: &ServiceRuntime,
        rx: &crossbeam_channel::Receiver<ServiceEvent>,
        name: &str,
        input: &std::path::Path,
        output: &std::path::Path,
        preset: PresetV6,
        timeout: Duration,
    ) -> Result<(Vec<TaskSummary>, String), String> {
        runtime.queue().send(QueueCommand::AddPreset {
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
                let _ = runtime.shutdown_stop_running();
                panic!("真实基础分段失败：{error}");
            }
        };
        let _ = runtime.shutdown_stop_running();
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
                    let _ = runtime.shutdown_stop_running();
                    panic!("{label} fps 真实分段失败：{error}");
                }
            };
            let _ = runtime.shutdown_stop_running();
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
                let _ = runtime.shutdown_stop_running();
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
                let _ = runtime.shutdown_stop_running();
                panic!("冲突分段测试未得到终态：{error}");
            }
        };
        let _ = runtime.shutdown_stop_running();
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
                let _ = runtime.shutdown_stop_running();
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
                let _ = runtime.shutdown_stop_running();
                panic!("VFR 短片回退失败：{error}");
            }
        };
        let _ = runtime.shutdown_stop_running();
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
                let _ = runtime.shutdown_stop_running();
                panic!("附加流分段失败：{error}");
            }
        };
        let _ = runtime.shutdown_stop_running();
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
        runtime.queue().send(QueueCommand::AddPreset {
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
                let _ = runtime.shutdown_stop_running();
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
        runtime.queue().stop_tasks(std::slice::from_ref(&task_id));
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
                let _ = runtime.shutdown_stop_running();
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
        runtime.queue().reset_tasks(std::slice::from_ref(&task_id));
        // 排空 reset 日志（TaskLog reset 会清空本地缓存）。
        std::thread::sleep(Duration::from_millis(80));
        drain_real_events(&rx, &mut latest, &mut log);
        log.clear();
        runtime.queue().start_tasks(&[task_id]);
        let result = wait_real_terminal(&rx, Duration::from_secs(180));
        let (tasks, log) = match result {
            Ok(value) => value,
            Err(error) => {
                let _ = runtime.shutdown_stop_running();
                panic!("续编重跑失败：{error}");
            }
        };
        let _ = runtime.shutdown_stop_running();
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
        runtime.queue().send(QueueCommand::AddPreset {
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
                let _ = runtime.shutdown_stop_running();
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
        runtime.queue().stop_tasks(std::slice::from_ref(&task_id));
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
                let _ = runtime.shutdown_stop_running();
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

        runtime.queue().reset_tasks(std::slice::from_ref(&task_id));
        std::thread::sleep(Duration::from_millis(80));
        drain_real_events(&rx, &mut latest, &mut log);
        log.clear();
        runtime.queue().start_tasks(&[task_id]);
        let result = wait_real_terminal(&rx, Duration::from_secs(180));
        let (tasks, log) = match result {
            Ok(value) => value,
            Err(error) => {
                let _ = runtime.shutdown_stop_running();
                panic!("篡改/索引损坏恢复失败：{error}");
            }
        };
        let _ = runtime.shutdown_stop_running();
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
                    let _ = runtime.shutdown_stop_running();
                    panic!("容器 {container} 分段失败：{error}");
                }
            };
            let _ = runtime.shutdown_stop_running();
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
}
