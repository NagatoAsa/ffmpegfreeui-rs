//! 桌面启动适配：把 service 事件映射为 [`AppEvent`]/UI 通知与错误，构造队列服务/队列页桥，
//! 并消费 CLI/启动参数（`StartupArgs`/`StartupRequest`/`PanelPatch`）与 `AppCommand`。
//!
//! 队列引擎/队列接线/队列桥已迁至 service（`ServiceRuntime`/`QueueWiring`/`QueueService`）；
//! 本模块仅保留桌面适配：
//! - `ServiceEvent::Queue` → `QueueService::apply_event`（更新共享视图缓存）+ `AppEvent::Queue`；
//! - `ServiceEvent::{Notice,Error,Batch,...}` → UI 通知/错误模态/批量结果（`UiQueueBridge` 薄适配）；
//! - `AppCommand::HandleStartupArgs` → service 队列命令（`AddCommandLine`/`AddPreset`
//!   与自动命名语义保持不变）+ `AppEvent::PanelPatch`；
//! - `AppCommand::Shutdown` → `QueueCommand::Detach`（绝不走停任务退出路径）；
//! - `AppCommand::ReloadSettings` 保留为空操作（设置页经 `QueueBridge::reload_settings`
//!   直连 `QueueWiring::reload_settings`）。
//!
//! 工具宿主将迁移。

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;

use crossbeam_channel::Sender;
use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::preset::builtin::builtin_presets;
use ffmpegfreeui_rs_core::preset::io::{PresetError, PresetStore};
use ffmpegfreeui_rs_core::queue::{QueueCommand, QueueEvent};
use ffmpegfreeui_rs_core::settings::DataPaths;
#[cfg(test)]
use ffmpegfreeui_rs_core::settings::Settings;
use ffmpegfreeui_rs_service::events::{NoticeLevel as ServiceNoticeLevel, ServiceEvent};
use ffmpegfreeui_rs_service::queue::QueueService;
use ffmpegfreeui_rs_service::queue::wiring::{QueueWiring, ShutdownSummary};
#[cfg(test)]
use ffmpegfreeui_rs_service::runtime::ServiceConfig;
use ffmpegfreeui_rs_service::runtime::ServiceRuntime;
use ffmpegfreeui_rs_ui::events::AppUiEvent;

use crate::bus::{AppBus, AppCommand, AppEvent, NoticeLevel};
use crate::cli::{StartupArgs, StartupRequest};
use crate::ui_queue_bridge::{self, UiQueueBridge};

/// 构造桌面队列服务（共享 service 队列接线、运行时事件总线与日志开关）。
pub fn create_queue_service(runtime: &ServiceRuntime) -> Arc<QueueService> {
    let queue = runtime.queue();
    QueueService::new(
        queue.clone(),
        runtime.event_bus(),
        queue.log_keep(),
        queue.log_performance(),
    )
}

/// 构造桌面队列页桥（薄适配共享队列服务）。
pub fn create_queue_bridge(service: Arc<QueueService>) -> Arc<UiQueueBridge> {
    Arc::new(UiQueueBridge::new(service))
}

/// 队列适配线程句柄（事件转发 + 命令消费）与桥。
pub struct QueueAdapters {
    bridge: Arc<UiQueueBridge>,
    event_adapter: Option<JoinHandle<()>>,
    command_consumer: Option<JoinHandle<()>>,
    consumer_stop: Option<Sender<()>>,
}

impl QueueAdapters {
    /// 队列页桥。
    #[cfg(test)]
    pub fn bridge(&self) -> Arc<UiQueueBridge> {
        Arc::clone(&self.bridge)
    }

    /// 退出收尾：停桥 worker → `ServiceRuntime::shutdown`（Detach）→ 停命令消费/等事件线程。
    pub fn shutdown(self, runtime: ServiceRuntime) -> ShutdownSummary {
        self.finish(runtime, false)
    }

    fn finish(mut self, runtime: ServiceRuntime, stop_running: bool) -> ShutdownSummary {
        // 先停桥 worker：停止后不再向引擎发布，也不阻塞退出（慢 IO 线程有界等待后分离）。
        self.bridge.shutdown_workers();
        let summary = if stop_running {
            runtime.shutdown_stop_running()
        } else {
            runtime.shutdown()
        };
        if let Some(stop) = self.consumer_stop.take() {
            let _ = stop.send(());
        }
        if let Some(handle) = self.event_adapter.take() {
            handle.join().ok();
        }
        if let Some(handle) = self.command_consumer.take() {
            handle.join().ok();
        }
        summary
    }
}

/// 启动桌面队列适配线程：service 事件 → QueueService/AppBus/UI，AppCommand → service 队列命令。
///
/// 必须在 `ServiceRuntime::start` 之后、UI 启动之前调用；`runtime.subscribe_batches()`
/// 在首个订阅者创建时补发启动期间缓存的恢复/加载失败事件（合并为一条批次）。
pub fn spawn_queue_adapters(
    runtime: &ServiceRuntime,
    queue: QueueWiring,
    queue_service: Arc<QueueService>,
    bridge: Arc<UiQueueBridge>,
    paths: &DataPaths,
    app_bus: &AppBus,
) -> QueueAdapters {
    let service_events = runtime.subscribe_batches();
    let event_tx = app_bus.event_sender();
    let event_queue = queue.clone();
    let event_service = Arc::clone(&queue_service);
    let sound_enabled = queue.play_finished_sound();
    let event_adapter = std::thread::Builder::new()
        .name("ffmpegfreeui-rs-queue-events".to_owned())
        .spawn(move || {
            while let Ok(batch) = service_events.recv() {
                handle_service_batch(
                    batch,
                    &event_queue,
                    &event_service,
                    &event_tx,
                    &sound_enabled,
                );
            }
        })
        .expect("创建队列事件转发线程失败");

    let (consumer_stop, stop_rx) = crossbeam_channel::unbounded();
    let command_rx = app_bus.command_receiver();
    let command_event_tx = app_bus.event_sender();
    let preset_store = PresetStore::new(paths.preset_dir.clone());
    let command_consumer = std::thread::Builder::new()
        .name("ffmpegfreeui-rs-queue-commands".to_owned())
        .spawn(move || {
            loop {
                crossbeam_channel::select! {
                    recv(command_rx) -> message => match message {
                        Ok(command) => handle_app_command(
                            command,
                            &queue,
                            &command_event_tx,
                            &preset_store,
                        ),
                        Err(_) => break,
                    },
                    recv(stop_rx) -> _ => break,
                }
            }
        })
        .expect("创建队列命令消费线程失败");

    QueueAdapters {
        bridge,
        event_adapter: Some(event_adapter),
        command_consumer: Some(command_consumer),
        consumer_stop: Some(consumer_stop),
    }
}

/// 处理一个 service 事件批次：批内逐条应用到队列服务/AppBus，批末只重建并发布一次快照
/// （旧 app 事件转发线程「N 条事件 → 1 次 publish」语义；高频日志/进度不放大重建）。
fn handle_service_batch(
    events: Vec<ServiceEvent>,
    queue: &QueueWiring,
    service: &QueueService,
    event_tx: &Sender<AppEvent>,
    sound_enabled: &AtomicBool,
) {
    let mut had_queue_event = false;
    for event in events {
        if handle_service_event(event, queue, service, event_tx, sound_enabled) {
            had_queue_event = true;
        }
    }
    if had_queue_event {
        service.publish_snapshot();
    }
}

/// 单条 service 事件 → 队列服务缓存/AppBus/UI 通知（快照发布由批末统一完成）。
///
/// 返回是否处理了引擎队列事件（决定批末是否重建快照）。
fn handle_service_event(
    event: ServiceEvent,
    queue: &QueueWiring,
    service: &QueueService,
    event_tx: &Sender<AppEvent>,
    sound_enabled: &AtomicBool,
) -> bool {
    match event {
        ServiceEvent::Queue(queue_event) => {
            // 先更新队列服务缓存，再发布队列事件/AppEvent：保证看到共享快照的调用方与视图一致。
            match &queue_event {
                QueueEvent::Snapshot(_) => {
                    service.apply_snapshot_shared(queue.snapshot_shared());
                }
                _ => service.apply_event(&queue_event),
            }
            // 3FUI `检查全部完成提示`：按设置播放成功/错误提示音。
            if let QueueEvent::BatchCompleted { has_error } = &queue_event
                && sound_enabled.load(Ordering::Relaxed)
            {
                play_completion_sound(*has_error);
            }
            let _ = event_tx.send(AppEvent::Queue(queue_event));
            true
        }
        ServiceEvent::QueueLoadFailed { message } => {
            eprintln!("[ffmpegfreeui-rs][错误] {message}");
            false
        }
        ServiceEvent::Batch(outcome) => {
            // 批次结果 → UI `QueueBatchAddFinished`（未安装 sink 时降级为旧通知事件）。
            ui_queue_bridge::emit_batch_outcome(&outcome, event_tx);
            false
        }
        control @ (ServiceEvent::Notice { .. } | ServiceEvent::Error { .. }) => {
            match map_service_control_event(&control) {
                Some(ServiceControlEvent::AppEvent(app_event)) => {
                    let _ = event_tx.send(app_event);
                }
                Some(ServiceControlEvent::ErrorDialog { title, message }) => {
                    eprintln!("[ffmpegfreeui-rs][错误] {title}：{message}");
                    if let Some(sink) = crate::ui_event_sink::ui_event_sink() {
                        sink.push(AppUiEvent::ShowErrorDialog {
                            title,
                            message,
                            task_id: None,
                        });
                    }
                }
                None => {}
            }
            false
        }
        // 任务视图/进度/日志/失败派生事件供 Web SSE 与其它订阅者使用；桌面 UI 每帧读取
        // `QueueBridge::snapshot`（批末发布的共享视图），无需逐条转发。
        ServiceEvent::TaskUpdated(_)
        | ServiceEvent::TaskProgress(_)
        | ServiceEvent::TaskLog { .. }
        | ServiceEvent::TaskFailed(_) => false,
    }
}

/// service 控制事件在桌面端的映射结果。
#[derive(Debug, PartialEq)]
pub(crate) enum ServiceControlEvent {
    /// 走 `AppBus`（通知/启动参数等，由事件日志线程推入 UI sink）。
    AppEvent(AppEvent),
    /// 直接推入 UI sink 的阻塞式错误模态（与旧事件转发线程的 Error 行为一致）。
    ErrorDialog {
        /// 标题。
        title: String,
        /// 正文（简体中文，可多行）。
        message: String,
    },
}

/// 纯控制事件映射（Notice/Error → AppEvent / UI 错误模态；Queue/Batch 不在此处理）。
pub(crate) fn map_service_control_event(event: &ServiceEvent) -> Option<ServiceControlEvent> {
    match event {
        ServiceEvent::Notice { level, text, .. } => {
            Some(ServiceControlEvent::AppEvent(AppEvent::Notice {
                level: map_notice_level(*level),
                message: text.clone(),
            }))
        }
        ServiceEvent::Error { title, text } => Some(ServiceControlEvent::ErrorDialog {
            title: title.clone(),
            message: text.clone(),
        }),
        _ => None,
    }
}

fn map_notice_level(level: ServiceNoticeLevel) -> NoticeLevel {
    match level {
        ServiceNoticeLevel::Info => NoticeLevel::Info,
        ServiceNoticeLevel::Warning => NoticeLevel::Warning,
        ServiceNoticeLevel::Error => NoticeLevel::Error,
    }
}

/// 消费一条 `AppCommand`。
pub(crate) fn handle_app_command(
    command: AppCommand,
    queue: &impl QueueCommandSink,
    event_tx: &Sender<AppEvent>,
    preset_store: &PresetStore,
) {
    match command {
        AppCommand::HandleStartupArgs(args) => {
            let warnings = handle_startup_args(&args, queue, event_tx, preset_store);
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
            // 复审：app 退出统一 Detach（3FUI 默认不停止运行中任务）
            // 绝不走 `Shutdown{stop_running:true}` 杀任务路径；保留 Detach 作为兜底映射。
            queue.send_queue_command(shutdown_queue_command());
        }
    }
}

/// `AppCommand::Shutdown` 的队列命令映射（统一 Detach；不杀运行中任务）。
fn shutdown_queue_command() -> QueueCommand {
    QueueCommand::Detach
}

/// 队列命令接收目标（生产为 [`QueueWiring`]；测试可注入记录夹具直接断言命令）。
pub(crate) trait QueueCommandSink {
    fn auto_start_enabled(&self) -> bool;
    fn send_queue_command(&self, command: QueueCommand);
}

impl QueueCommandSink for QueueWiring {
    fn auto_start_enabled(&self) -> bool {
        QueueWiring::auto_start_enabled(self)
    }

    fn send_queue_command(&self, command: QueueCommand) {
        self.send(command);
    }
}

/// 启动参数 → 队列命令 + 面板补丁事件；返回警告文本列表。
fn handle_startup_args(
    args: &StartupArgs,
    queue: &impl QueueCommandSink,
    event_tx: &Sender<AppEvent>,
    preset_store: &PresetStore,
) -> Vec<String> {
    let mut warnings: Vec<String> = Vec::new();
    if let Some(request) = args.queue_request() {
        match request {
            StartupRequest::CommandLine { argv, task_name } => {
                let name = task_name.unwrap_or_else(|| format!("命令行任务 {}", argv.len()));
                queue.send_queue_command(QueueCommand::AddCommandLine {
                    name,
                    input: PathBuf::new(),
                    output: PathBuf::new(),
                    argv,
                    feature: FfmpegFeature::PrimaryEncode,
                    allow_auto_start: queue.auto_start_enabled(),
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
                    queue.send_queue_command(QueueCommand::AddPreset {
                        name,
                        input,
                        // 启动参数没有输出路径：必须声明「自动命名」，由引擎按预设的
                        // 输出容器/命名规则计算（3FUI `计算输出位置`）。
                        output: PathBuf::new(),
                        output_auto_named: true,
                        preset: Box::new(preset_data),
                        allow_auto_start: queue.auto_start_enabled(),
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

/// 解析启动参数中的预设：文件路径、开发者内置预设名、用户/社区预设名。
fn resolve_preset(spec: &str, store: &PresetStore) -> Result<PresetV6, String> {
    let spec = spec.trim();
    if spec.is_empty() {
        return Err("启动参数中的预设名为空".to_owned());
    }
    let path = std::path::Path::new(spec);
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
    let Some(sound) = candidates
        .iter()
        .find(|path| std::path::Path::new(path).is_file())
    else {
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

/// app 侧测试/兼容启动入口：组合 `ServiceRuntime` + 队列服务/桥 + 适配线程（生产 main 直接
/// 使用 `ServiceRuntime` + [`create_queue_service`] + [`create_queue_bridge`] +
/// [`spawn_queue_adapters`]）。
#[cfg(test)]
pub struct QueueRuntime {
    /// 队列接线（与旧 app `QueueRuntime::queue` 字段路径保持兼容）。
    pub queue: QueueWiring,
    queue_service: Arc<QueueService>,
    service: ServiceRuntime,
    adapters: Option<QueueAdapters>,
}

#[cfg(test)]
impl QueueRuntime {
    /// 启动队列引擎并接线 app 总线（始终成功；错误时记录日志并返回 `None` 以兼容旧入口）。
    pub fn start(settings: &Settings, paths: &DataPaths, app_bus: &AppBus) -> Option<Self> {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(PathBuf::from))
            .unwrap_or_default();
        let service = match ServiceRuntime::start(ServiceConfig {
            data: paths.clone(),
            settings: settings.clone(),
            exe_dir,
            output_roots: None,
        }) {
            Ok(service) => service,
            Err(error) => {
                eprintln!("[ffmpegfreeui-rs][错误] 队列引擎启动失败：{error}");
                return None;
            }
        };
        let queue_service = create_queue_service(&service);
        let bridge = create_queue_bridge(Arc::clone(&queue_service));
        let adapters = spawn_queue_adapters(
            &service,
            service.queue().clone(),
            Arc::clone(&queue_service),
            bridge,
            paths,
            app_bus,
        );
        let queue = service.queue().clone();
        Some(Self {
            queue,
            queue_service,
            service,
            adapters: Some(adapters),
        })
    }

    /// 队列页桥。
    pub fn bridge(&self) -> Arc<UiQueueBridge> {
        self.adapters.as_ref().expect("队列适配器存在").bridge()
    }

    /// 队列服务句柄（测试断言/注入事件用）。
    pub fn queue_service(&self) -> Arc<QueueService> {
        Arc::clone(&self.queue_service)
    }

    /// 测试用：独立事件总线的队列服务/桥（共享引擎接线，无运行时事件泵喂入，
    /// 便于确定性地注入 `QueueEvent` 验证映射，不与适配线程的启动快照竞争）。
    pub fn isolated_bridge(&self) -> (Arc<QueueService>, Arc<UiQueueBridge>) {
        let events = Arc::new(ffmpegfreeui_rs_service::events::ServiceEventBus::new());
        let service = QueueService::new(
            self.queue.clone(),
            events,
            self.queue.log_keep(),
            self.queue.log_performance(),
        );
        let bridge = Arc::new(UiQueueBridge::new(Arc::clone(&service)));
        (service, bridge)
    }

    /// 兼容旧 `QueueRuntime::shutdown(stop_running)`：`true` 停止运行中任务；`false` 走 Detach。
    pub fn shutdown(self, stop_running: bool) -> ShutdownSummary {
        self.shutdown_with(stop_running)
    }

    fn shutdown_with(mut self, stop_running: bool) -> ShutdownSummary {
        self.adapters
            .take()
            .expect("队列适配器存在")
            .finish(self.service, stop_running)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_core::queue::progress::Progress;
    use ffmpegfreeui_rs_core::queue::{
        JournalLoad, QueueCommand, QueueEvent, TaskId, load_journal,
    };
    use ffmpegfreeui_rs_core::settings::Settings;
    use ffmpegfreeui_rs_platform::ffmpeg::resolve_queue_programs;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    fn temp_root(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("系统时间")
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-startup-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).expect("创建临时目录");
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

    /// 队列命令记录夹具：不启动引擎即可直接断言 `AppCommand`/启动参数 → 队列命令映射。
    struct RecordingQueue {
        commands: Mutex<Vec<QueueCommand>>,
        auto_start: bool,
    }

    impl RecordingQueue {
        fn new(auto_start: bool) -> Self {
            Self {
                commands: Mutex::new(Vec::new()),
                auto_start,
            }
        }

        fn commands(&self) -> Vec<QueueCommand> {
            self.commands
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    impl QueueCommandSink for RecordingQueue {
        fn auto_start_enabled(&self) -> bool {
            self.auto_start
        }

        fn send_queue_command(&self, command: QueueCommand) {
            self.commands
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(command);
        }
    }

    /// 需要本机 ffmpeg 可解析；解析失败时跳过（CI 无声环境）。
    fn can_start() -> bool {
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(PathBuf::from))
            .unwrap_or_default();
        let table = resolve_queue_programs(&Settings::default().ffmpeg_versions, &exe_dir);
        let primary = table.get(FfmpegFeature::PrimaryEncode);
        primary.ffmpeg.is_absolute()
            && primary.ffmpeg.is_file()
            && primary.ffprobe.is_absolute()
            && primary.ffprobe.is_file()
    }

    #[test]
    fn startup_args_resolve_builtin_preset_and_clip_points() {
        let root = temp_root("startup-builtin");
        let paths = DataPaths::from_root(&root);
        let store = PresetStore::new(paths.preset_dir.clone());
        let args = crate::cli::parse_startup_args(&[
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
        let queue = RecordingQueue::new(false);
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let args = crate::cli::parse_startup_args(&[
            "-ffmpeg".to_owned(),
            "ffmpeg".to_owned(),
            "-i".to_owned(),
            "in.mp4".to_owned(),
            "-c".to_owned(),
            "copy".to_owned(),
            "out.mkv".to_owned(),
        ]);
        let warnings = handle_startup_args(&args, &queue, &event_tx, &store);
        assert!(
            warnings.is_empty(),
            "命令行启动参数不应产生警告：{warnings:?}"
        );
        let commands = queue.commands();
        assert_eq!(commands.len(), 1, "启动参数应恰好产生一条队列命令");
        match &commands[0] {
            QueueCommand::AddCommandLine {
                name,
                input,
                output,
                argv,
                feature,
                allow_auto_start,
            } => {
                assert!(!name.is_empty());
                assert!(input.as_os_str().is_empty());
                assert!(output.as_os_str().is_empty());
                assert_eq!(
                    argv,
                    &vec![
                        "-i".to_owned(),
                        "in.mp4".to_owned(),
                        "-c".to_owned(),
                        "copy".to_owned(),
                        "out.mkv".to_owned()
                    ]
                );
                assert_eq!(*feature, FfmpegFeature::PrimaryEncode);
                assert!(!allow_auto_start, "自动开始关闭时命令行任务不得自动开始");
            }
            other => panic!("期望 AddCommandLine，实际 {other:?}"),
        }
        assert!(event_rx.try_recv().is_err(), "无入出点时不发面板补丁");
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
        let runtime = QueueRuntime::start(&test_settings(), &paths, &bus).expect("启动队列引擎");
        let event_rx = bus.event_receiver();
        let startup = crate::cli::parse_startup_args(&[
            "-i".to_owned(),
            "/videos/in.mp4".to_owned(),
            "--preset-file".to_owned(),
            "RTX50 AV1".to_owned(),
            "--in-point".to_owned(),
            "1".to_owned(),
        ]);
        bus.send_command(AppCommand::HandleStartupArgs(startup));
        assert!(
            wait_until(
                || runtime.queue.snapshot().len() == 1,
                Duration::from_secs(3)
            ),
            "启动参数未生成任务"
        );
        // 事件流中应包含面板补丁与队列事件。
        let mut saw_patch = false;
        let mut saw_queue_event = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !(saw_patch && saw_queue_event) {
            match event_rx.recv_timeout(Duration::from_millis(100)) {
                Ok(AppEvent::PanelPatch(_)) => saw_patch = true,
                Ok(AppEvent::Queue(_)) => saw_queue_event = true,
                Ok(_) => {}
                Err(_) => {}
            }
        }
        assert!(saw_patch, "未收到面板补丁事件");
        assert!(saw_queue_event, "未收到队列事件");
        let shutdown = runtime.shutdown(false);
        assert!(!shutdown.timed_out);
        std::fs::remove_dir_all(&root).ok();
    }

    /// 事件适配批处理：N 条队列事件（日志/进度/快照）只重建/发布一次快照。
    #[test]
    fn service_event_batch_publishes_snapshot_once_for_many_events() {
        let root = temp_root("batch-publish");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(PathBuf::from))
            .unwrap_or_default();
        let runtime = ServiceRuntime::start(ServiceConfig {
            data: paths.clone(),
            settings: test_settings(),
            exe_dir,
            output_roots: None,
        })
        .expect("启动服务运行时");
        let bus = AppBus::new();
        let events = bus.event_receiver();
        let service = create_queue_service(&runtime);
        let sound_enabled = AtomicBool::new(false);

        let mut batch = vec![ServiceEvent::Queue(QueueEvent::Snapshot(Vec::new()))];
        let id = TaskId::from_string("task-batch");
        for version in 0..30u64 {
            batch.push(ServiceEvent::Queue(QueueEvent::TaskLog {
                id: id.clone(),
                entries: Vec::new(),
                version,
                structure_version: 1,
                reset: false,
                latest_progress: None,
            }));
            batch.push(ServiceEvent::Queue(QueueEvent::TaskProgress {
                id: id.clone(),
                progress: Box::new(Progress::default()),
            }));
        }
        let event_count = batch.len();
        assert_eq!(event_count, 61);
        let before = service.publish_count();
        handle_service_batch(
            batch,
            runtime.queue(),
            &service,
            &bus.event_sender(),
            &sound_enabled,
        );
        assert_eq!(
            service.publish_count() - before,
            1,
            "同一批 {event_count} 条事件只能重建/发布 1 次快照"
        );
        let mut forwarded = 0usize;
        while events.try_recv().is_ok() {
            forwarded += 1;
        }
        assert_eq!(
            forwarded, event_count,
            "批内每条队列事件仍须按序转发为 AppEvent::Queue"
        );

        let before = service.publish_count();
        handle_service_batch(
            vec![ServiceEvent::Queue(QueueEvent::QueueChanged)],
            runtime.queue(),
            &service,
            &bus.event_sender(),
            &sound_enabled,
        );
        assert_eq!(
            service.publish_count() - before,
            1,
            "单事件批次同样只发布 1 次快照"
        );
        let _ = runtime.shutdown();
        std::fs::remove_dir_all(&root).ok();
    }

    /// 复审(Important 3)：`AppCommand::Shutdown` 不得映射为停任务（改为 Detach）。
    #[test]
    fn app_shutdown_command_maps_to_detach_not_kill() {
        let root = temp_root("shutdown-detach");
        let paths = DataPaths::from_root(&root);
        let store = PresetStore::new(paths.preset_dir.clone());
        let queue = RecordingQueue::new(true);
        let (event_tx, _event_rx) = crossbeam_channel::unbounded();
        handle_app_command(AppCommand::Shutdown, &queue, &event_tx, &store);
        assert_eq!(
            queue.commands(),
            vec![QueueCommand::Detach],
            "AppCommand::Shutdown 必须直接映射为 QueueCommand::Detach（不杀运行中任务）"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// 端到端：`AppCommand::Shutdown` 经真实适配消费后以 Detach 退出，pending 字段保留并保存队列。
    #[test]
    fn app_shutdown_command_detaches_pending_task_and_saves_queue() {
        let root = temp_root("shutdown-detach-runtime");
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
        queue.set_task_auto_start(&id, true);
        assert!(
            wait_until(
                || queue.snapshot()[0].allow_auto_start,
                Duration::from_secs(3)
            ),
            "自动开始未启用"
        );
        bus.send_command(AppCommand::Shutdown);
        let queue_path = ffmpegfreeui_rs_core::queue::queue_file_path(&paths);
        let mut journal_ok = false;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !journal_ok {
            if let JournalLoad::Loaded(loaded) = load_journal(&queue_path) {
                let tasks = loaded.file.to_tasks();
                journal_ok = tasks.len() == 1
                    && tasks[0].state == ffmpegfreeui_rs_core::queue::TaskState::Pending
                    && tasks[0].allow_auto_start;
            }
            if !journal_ok {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        assert!(
            journal_ok,
            "AppCommand::Shutdown 必须以 Detach 退出：pending 任务 allow_auto_start 保留并保存队列"
        );
        let _ = runtime.shutdown(false);
        std::fs::remove_dir_all(&root).ok();
    }

    /// 新增：CLI 启动参数（命令行/预设/剪辑区间/未知预设）由 app 适配消费。
    #[test]
    fn startup_args_are_consumed_in_app_adapter() {
        let root = temp_root("startup-adapter");
        let paths = DataPaths::from_root(&root);
        paths.ensure_dirs().expect("创建数据目录");
        let bus = AppBus::new();
        let runtime = QueueRuntime::start(&test_settings(), &paths, &bus).expect("启动队列引擎");
        let events = bus.event_receiver();

        let cli_args = crate::cli::parse_startup_args(&[
            "-ffmpeg".to_owned(),
            "ffmpeg".to_owned(),
            "-i".to_owned(),
            "in.mp4".to_owned(),
            "-c".to_owned(),
            "copy".to_owned(),
            "out.mkv".to_owned(),
        ]);
        bus.send_command(AppCommand::HandleStartupArgs(cli_args));
        assert!(
            wait_until(
                || runtime.queue.snapshot().len() == 1,
                Duration::from_secs(3)
            ),
            "命令行启动参数未生成任务"
        );
        let snapshot = runtime.queue.snapshot();
        assert!(!snapshot[0].name.is_empty());
        assert_eq!(
            snapshot[0].command_line_args.as_deref(),
            Some(
                [
                    "-i".to_owned(),
                    "in.mp4".to_owned(),
                    "-c".to_owned(),
                    "copy".to_owned(),
                    "out.mkv".to_owned()
                ]
                .as_slice()
            )
        );

        let preset_args = crate::cli::parse_startup_args(&[
            "-i".to_owned(),
            "/videos/in.mp4".to_owned(),
            "--preset-file".to_owned(),
            "RTX50 AV1".to_owned(),
            "--in-point".to_owned(),
            "1".to_owned(),
        ]);
        bus.send_command(AppCommand::HandleStartupArgs(preset_args));
        assert!(
            wait_until(
                || runtime.queue.snapshot().len() == 2,
                Duration::from_secs(3)
            ),
            "预设启动参数未生成任务"
        );
        let preset_task = runtime
            .queue
            .snapshot()
            .into_iter()
            .find(|task| task.preset.is_some())
            .expect("应生成预设任务");
        assert_eq!(preset_task.preset.as_ref().expect("预设").clip_start, "1");
        let mut saw_patch = false;
        let mut saw_queue = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !(saw_patch && saw_queue) {
            match events.recv_timeout(Duration::from_millis(100)) {
                Ok(AppEvent::PanelPatch(_)) => saw_patch = true,
                Ok(AppEvent::Queue(_)) => saw_queue = true,
                Ok(_) => {}
                Err(_) => {}
            }
        }
        assert!(saw_patch, "未收到面板补丁事件");
        assert!(saw_queue, "未收到队列事件");

        let bad_args = crate::cli::parse_startup_args(&[
            "-i".to_owned(),
            "/videos/in.mp4".to_owned(),
            "--preset-file".to_owned(),
            "不存在的预设".to_owned(),
        ]);
        bus.send_command(AppCommand::HandleStartupArgs(bad_args));
        let mut saw_warning = false;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline && !saw_warning {
            if let Ok(AppEvent::Notice {
                level: NoticeLevel::Warning,
                message,
            }) = events.recv_timeout(Duration::from_millis(100))
                && message.contains("加载预设")
            {
                saw_warning = true;
            }
        }
        assert!(saw_warning, "未知预设应发 Warning 通知");
        let _ = runtime.shutdown(false);
        std::fs::remove_dir_all(&root).ok();
    }

    /// service Notice/Error 事件映射到桌面 AppEvent（通知 / 阻塞式错误模态）。
    #[test]
    fn service_notice_and_error_map_to_app_events() {
        let notice = ServiceEvent::Notice {
            level: ServiceNoticeLevel::Warning,
            text: "路径解析失败".to_owned(),
            key: Some("ffmpeg_missing".to_owned()),
        };
        assert_eq!(
            map_service_control_event(&notice),
            Some(ServiceControlEvent::AppEvent(AppEvent::Notice {
                level: NoticeLevel::Warning,
                message: "路径解析失败".to_owned(),
            }))
        );
        let error = ServiceEvent::Error {
            title: "编码队列自恢复".to_owned(),
            text: "恢复编码队列失败：坏文件".to_owned(),
        };
        assert_eq!(
            map_service_control_event(&error),
            Some(ServiceControlEvent::ErrorDialog {
                title: "编码队列自恢复".to_owned(),
                message: "恢复编码队列失败：坏文件".to_owned(),
            })
        );
        assert_eq!(
            map_service_control_event(&ServiceEvent::QueueLoadFailed {
                message: "日志".to_owned()
            }),
            None
        );
    }

    #[cfg(all(test, windows))]
    mod windows_startup_tests {
        use super::*;

        #[test]
        fn startup_preset_task_marks_output_auto_named() {
            let root = std::env::temp_dir()
                .join(format!("ffmpegfreeui-rs-startup-{}", std::process::id()));
            std::fs::create_dir_all(&root).expect("创建临时数据目录");
            let paths = DataPaths::from_root(&root);
            paths.ensure_dirs().ok();
            let store = PresetStore::new(paths.preset_dir.clone());
            let queue = RecordingQueue::new(true);
            let (event_tx, _event_rx) = crossbeam_channel::unbounded();
            let args = crate::cli::parse_startup_args(&[
                "-i".to_owned(),
                "C:\\视频\\输入 文件.mkv".to_owned(),
                "--preset-file".to_owned(),
                "RTX50 AV1".to_owned(),
            ]);
            let warnings = handle_startup_args(&args, &queue, &event_tx, &store);
            assert!(warnings.is_empty(), "内置预设不应告警：{warnings:?}");
            let commands = queue.commands();
            assert_eq!(commands.len(), 1);
            match &commands[0] {
                QueueCommand::AddPreset {
                    input,
                    output,
                    output_auto_named,
                    ..
                } => {
                    assert_eq!(input, &PathBuf::from("C:\\视频\\输入 文件.mkv"));
                    assert!(
                        output.as_os_str().is_empty(),
                        "启动参数不提供输出路径（由引擎按预设命名）"
                    );
                    assert!(
                        *output_auto_named,
                        "必须声明自动命名，否则空输出会导致 ffmpeg 立即失败"
                    );
                }
                other => panic!("期望 AddPreset，实际 {other:?}"),
            }
            std::fs::remove_dir_all(&root).ok();
        }
    }
}
