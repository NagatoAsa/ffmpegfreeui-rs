//! 应用状态与启动装配（启动顺序）。
//!
//! [`AppState`] 持有路由/后续功能所需的共享服务：
//! - `runtime`：`ServiceRuntime`（关闭时 `take()` 后 `shutdown()` Detach；持有 `Mutex<Option<_>>`
//!   以便在 `Arc<AppState>` 共享期间消费）；
//! - `settings`：`SettingsService`（revision/PATCH 串行写；供设置页使用）；
//! - `ffmpeg`：共享 `FfmpegService`（与 `ToolService` 同一实例；单一能力/VMAF 缓存）；
//! - `media`：canonical 媒体根（输出根 = 媒体根）；
//! - `tools`：`ToolService`（供工具页使用）；
//! - `quality_page`：`QualityPageStore`（质量评测页 `<data>/QualityPage.json` 唯一写入者；
//!   与 `ToolService` 共享同一实例，供 `/api/v1/quality/page*` 与质量页面 sink 使用）；
//! - `monitor`：`MonitorService`（`GET /monitor` 采样与基准进程资源采样共用）；
//! - `benchmark`：`BenchmarkService`（基准运行生命周期/取消；关闭时 `shutdown`）；
//! - `presets`：`PresetService`（供预设/准备页使用）；
//! - `queue`：共享 `QueueService`（批次提交/request_id；队列视图与事件泵）；
//! - `hub`：SSE `EventHub`（环形缓冲/重放/`resync`/定向日志/订阅引用计数）；
//! - `event_pump`：SSE 事件泵线程（`ServiceEventBus` 首个订阅者；把
//!   `ServiceEvent::Queue` 应用到 `QueueService` 并在批末发布一次快照，同时把派生事件
//!   转换发布到 `hub`；`shutdown_runtime` 关闭总线后 join）；
//! - `auth`：`AuthService`（密码/会话/限速/审计；认证文件 `<data>/web-auth.json`）；
//! - `events`：`ServiceEventBus`（`EventHub` 订阅）；
//! - `shutdown`：`watch` 关闭通知（`begin_shutdown` 置 true；SSE 订阅并结束流）。
//! - `session_cleanup`：会话过期清理线程（定期 `cleanup_expired_sessions`，
//!   清理过期会话的日志订阅与 SSE 流；`shutdown_runtime`/`begin_shutdown` 停止并 join）。
//!
//! 启动顺序（`AppState::bootstrap`）：数据目录 `ensure_dirs` → 数据目录锁（失败 exit 1，
//! 尽力追加 `lock_failed` 审计）→ 可写探测（失败 exit 2）→ 设置载入/默认写入与 revision →
//! 认证校验（`AuthService::new`：缺密码/非回环 `--web-no-auth`/认证文件 IO 失败 → exit 2；
//! 密码变化/损坏重建会重哈希并审计）→ 媒体根解析 → 共享 FFmpeg/工具宿主/预设服务 →
//! `ServiceRuntime`（引擎/恢复；`output_roots=Some(媒体根)`）；质量评测页存储随媒体根
//! 创建并注入工具宿主（页面文件损坏/版本 >4 不阻止服务启动，仅在页面 API 上 blocked）。
//! 绑定监听由
//! [`crate::shutdown::run`] 在启动装配后执行（失败 exit 3）。

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

use ffmpegfreeui_rs_core::ffmpeg::FeatureProgramsTable;
use ffmpegfreeui_rs_core::preset::io::PresetStore;
use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
use ffmpegfreeui_rs_platform::data_dir_lock::{DataDirLock, LockError, lock_error_message};
use ffmpegfreeui_rs_platform::engine_adapter::{platform_feature_planner, platform_runner};
use ffmpegfreeui_rs_service::benchmark::BenchmarkService;
use ffmpegfreeui_rs_service::events::ServiceEventBus;
use ffmpegfreeui_rs_service::ffmpeg::FfmpegService;
use ffmpegfreeui_rs_service::media::MediaRoots;
use ffmpegfreeui_rs_service::monitor::{MonitorService, MonitorSource, PlatformMonitorSource};
use ffmpegfreeui_rs_service::presets::PresetService;
use ffmpegfreeui_rs_service::quality_page::QualityPageStore;
use ffmpegfreeui_rs_service::queue::{QueueService, ShutdownSummary};
use ffmpegfreeui_rs_service::runtime::{ServiceConfig, ServiceError, ServiceRuntime};
use ffmpegfreeui_rs_service::settings::SettingsService;
use ffmpegfreeui_rs_service::tools::{ToolProcess, ToolService};
use tokio::sync::watch;

use crate::LOG_PREFIX;
use crate::auth::audit::{AUDIT_LOG_FILE_NAME, AuditLog};
use crate::auth::{AuthError, AuthService};
use crate::config::WebConfig;
use crate::shutdown::StartupError;
use crate::sse::{DEFAULT_EVENT_HUB_CAPACITY, EventHub, EventPump, SnapshotProvider};

/// 会话过期清理线程的轮询间隔（秒级；测试直接调用 `cleanup_expired_sessions`）。
pub const SESSION_CLEANUP_INTERVAL: std::time::Duration = std::time::Duration::from_secs(60);

/// 启动装配结果：共享状态 + 数据目录锁；`lock` 必须存活到引擎停止之后（`run` 在关闭阶段
/// 5 释放；测试由 `AppGuard` 持有到 Drop）。
pub struct Bootstrap {
    /// 共享应用状态。
    pub state: Arc<AppState>,
    /// 数据目录独占锁（`<data>/.ffmpegfreeui-rs.lock`）。
    pub lock: DataDirLock,
}

/// Web 应用共享状态（`Arc<AppState>` 注入路由）。
pub struct AppState {
    /// 配置快照（static_dir/no_auth/allowed_origins 等；+ 读取 auth 配置）。
    pub config: WebConfig,
    /// 已解析数据目录（root/Settings.json/Preset_v6/tmp/Logs）。
    pub data: DataPaths,
    /// 服务运行时；关闭时 `shutdown_runtime()` 取走并执行 Detach。
    pub runtime: Mutex<Option<ServiceRuntime>>,
    /// 设置服务（revision + PATCH 串行写）。
    ///
    /// 用 `Arc<Mutex<_>>` 以便 SSE 快照 provider 读取当前并发数（与路由共享同一实例）。
    pub settings: Arc<Mutex<SettingsService>>,
    /// 共享 FFmpeg 版本/能力/VMAF 服务（与 `ToolService` 同一实例）。
    pub ffmpeg: Arc<Mutex<FfmpegService>>,
    /// 媒体根（canonical；输出根 = 媒体根）。
    pub media: Arc<MediaRoots>,
    /// 质量评测页存储（`<data>/QualityPage.json` 唯一写入者；与 `ToolService` 共享同一实例）。
    pub quality_page: Arc<QualityPageStore>,
    /// 集成工具宿主（供工具页使用）。
    pub tools: Arc<ToolService>,
    /// VMAF 逐模型检查 start/cancel 串行锁：避免并发启动两轮检查或与取消交错；
    /// 只在 `spawn_blocking` 能力预检之后、`ToolService::start_vmaf_model_check` 前后持有。
    pub vmaf_check_guard: tokio::sync::Mutex<()>,
    /// 监控服务：`GET /monitor` 用 `snapshot_at(&data.root)`；基准进程资源采样共用。
    pub monitor: Arc<MonitorService>,
    /// 基准测试服务：`/benchmark/runs*` 生命周期/取消；关闭阶段由
    /// [`Self::cancel_background_services`] 调用 `shutdown`（取消运行并清理临时目录）。
    pub benchmark: Arc<BenchmarkService>,
    /// 基准服务使用的 8 功能路径表（与共享 `FfmpegService` 同步：每次基准启动前刷新）。
    benchmark_programs: Arc<RwLock<FeatureProgramsTable>>,
    /// 预设服务（供预设/准备页使用）。
    pub presets: PresetService,
    /// 共享队列服务（与 `ServiceRuntime` 共享队列接线/事件总线/日志开关）。
    ///
    /// 用其 `submit_preset_batch` 生成 `request_id` 并发布 `ServiceEvent::Batch`；
    /// 继续用其视图/日志/事件泵（`apply_service_event`/`publish_snapshot`）。
    pub queue: Arc<QueueService>,
    /// SSE `EventHub`：环形缓冲/重放/`resync`/定向日志/订阅引用计数。
    pub hub: Arc<EventHub>,
    /// SSE 事件泵：`ServiceEventBus` 首个订阅者；承担原队列事件泵职责
    /// （应用 `ServiceEvent::Queue` 并在批末发布一次快照）并把派生事件转换发布到 `hub`。
    /// `shutdown_runtime` 关闭事件总线后 join 本线程。
    pub event_pump: Mutex<Option<EventPump>>,
    /// 认证服务（密码来源/Argon2id/`web-auth.json`/内存会话/登入限速/审计）。
    pub auth: AuthService,
    /// 服务事件总线（`EventHub` 订阅）。
    pub events: Arc<ServiceEventBus>,
    /// 关闭通知：`true` 表示进入优雅关闭（SSE 订阅并结束流）。
    pub shutdown: watch::Sender<bool>,
    /// 会话过期清理线程句柄（`begin_shutdown`/`shutdown_runtime` 停止并 join）。
    session_cleanup: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// 会话过期清理线程停止标志（与 `session_cleanup` 配合，`park_timeout` 后检查）。
    session_cleanup_stop: Arc<AtomicBool>,
}

impl AppState {
    /// 生产启动装配：媒体根从 `FFMPEGFREEUI_RS_WEB_MEDIA_ROOTS`（默认 `/media`）解析。
    pub fn bootstrap(config: WebConfig) -> Result<Bootstrap, StartupError> {
        Self::bootstrap_inner(config, None, AuthService::new, None)
    }

    /// 可注入媒体根的启动装配（测试/嵌入用；`None` = 从环境变量解析）。
    ///
    /// `Some(roots)` 时等价于 [`MediaRoots::from_roots`]；不改变任何启动校验/退出码语义。
    pub fn bootstrap_with_media_roots(
        config: WebConfig,
        media_roots: Option<Vec<PathBuf>>,
    ) -> Result<Bootstrap, StartupError> {
        Self::bootstrap_inner(config, media_roots, AuthService::new, None)
    }

    /// 测试/嵌入用启动装配：注入自定义 `AuthService` 构造（显式密码/低成本 Argon2），
    /// 其余启动顺序、校验与退出码语义与生产完全一致。
    pub fn bootstrap_with_media_roots_and_auth<F>(
        config: WebConfig,
        media_roots: Option<Vec<PathBuf>>,
        build_auth: F,
    ) -> Result<Bootstrap, StartupError>
    where
        F: FnOnce(&WebConfig, &DataPaths) -> Result<AuthService, AuthError>,
    {
        Self::bootstrap_inner(config, media_roots, build_auth, None)
    }

    /// 测试/嵌入用启动装配：注入监控采样源（其余启动顺序、校验与退出码语义与生产一致）。
    ///
    /// 用于以确定性 fake `MonitorSource` 覆盖 `GET /monitor` 契约（不改变 `MonitorService`
    /// 的数据目录——仍为本次启动的 Web 数据根；基准服务共享同一采样源）。
    pub fn bootstrap_with_monitor_source<F>(
        config: WebConfig,
        media_roots: Option<Vec<PathBuf>>,
        build_auth: F,
        monitor_source: Arc<dyn MonitorSource>,
    ) -> Result<Bootstrap, StartupError>
    where
        F: FnOnce(&WebConfig, &DataPaths) -> Result<AuthService, AuthError>,
    {
        Self::bootstrap_inner(config, media_roots, build_auth, Some(monitor_source))
    }

    fn bootstrap_inner<F>(
        config: WebConfig,
        media_roots: Option<Vec<PathBuf>>,
        build_auth: F,
        monitor_source: Option<Arc<dyn MonitorSource>>,
    ) -> Result<Bootstrap, StartupError>
    where
        F: FnOnce(&WebConfig, &DataPaths) -> Result<AuthService, AuthError>,
    {
        // 1) 数据目录 + ensure_dirs（失败视作数据目录不可写，exit 2）。
        let paths = DataPaths::from_root(config.data_root.clone());
        eprintln!("{LOG_PREFIX} 启动：数据目录 {}", paths.root.display());
        if let Err(error) = paths.ensure_dirs() {
            eprintln!(
                "{LOG_PREFIX} 无法创建数据目录 {}：{error}",
                paths.root.display()
            );
            return Err(StartupError::DataDirNotWritable {
                path: paths.root.clone(),
            });
        }

        // 2) 数据目录锁（失败 exit 1；stderr 由入口打印含路径的错误）。
        let lock = match DataDirLock::acquire(&paths.root) {
            Ok(lock) => lock,
            Err(error) => {
                let path = match &error {
                    LockError::Busy { path } | LockError::Io { path, .. } => path.clone(),
                };
                eprintln!("{LOG_PREFIX} {}", lock_error_message(&error));
                // 锁失败审计（`lock_failed`）：尽力追加，不取锁、不因审计失败改变退出码。
                AuditLog::new(paths.log_dir.join(AUDIT_LOG_FILE_NAME)).log(
                    "lock_failed",
                    "local",
                    "busy",
                    Some("data_dir_lock"),
                );
                return Err(StartupError::DataDirLocked { path });
            }
        };
        eprintln!("{LOG_PREFIX} 数据目录锁已获取：{}", lock.path().display());

        // 3) 启动校验数据目录可写（创建/写入/删除探测文件；失败 exit 2）。
        if let Err(error) = probe_data_dir_writable(&paths.root) {
            eprintln!(
                "{LOG_PREFIX} 数据目录不可写 {}：{error}",
                paths.root.display()
            );
            return Err(StartupError::DataDirNotWritable {
                path: paths.root.clone(),
            });
        }

        // 4) 载入/保存默认设置并计算 revision。
        let (settings_service, settings) = SettingsService::load(&paths)
            .map_err(|error| StartupError::Config(format!("无法载入设置：{error}")))?;
        eprintln!(
            "{LOG_PREFIX} 设置已载入：revision={}",
            settings_service.revision()
        );

        // 5) 认证校验（锁/设置之后、媒体根之前）：读取密码来源、校验/创建/重建
        //    web-auth.json（Argon2id）；`--web-no-auth` 仅允许回环绑定；失败 exit 2。
        let auth =
            build_auth(&config, &paths).map_err(|error| StartupError::Auth(error.to_string()))?;
        eprintln!(
            "{LOG_PREFIX} 认证已初始化（{}）",
            if auth.is_no_auth() {
                "无密码，仅回环"
            } else {
                "密码认证"
            }
        );

        // 6) 媒体根：显式注入优先；否则 FFMPEGFREEUI_RS_WEB_MEDIA_ROOTS（默认 /media）。
        let media = match media_roots {
            Some(roots) => MediaRoots::from_roots(&roots, &paths.root),
            None => MediaRoots::from_env(&paths.root),
        }
        .map_err(|error| StartupError::MediaRoots(error.to_string()))?;
        let media = Arc::new(media);
        eprintln!(
            "{LOG_PREFIX} 媒体根：{}",
            media
                .roots()
                .iter()
                .map(|root| root.display().to_string())
                .collect::<Vec<_>>()
                .join("、")
        );
        // 6.5) 质量评测页存储：加载 `<data>/QualityPage.json`（损坏/高版本仅 blocked，
        //      保留原文件且不阻止启动；读取 IO 失败只在页面 API 上返回 500）。
        let quality_page = QualityPageStore::load(&paths.root, Arc::clone(&media));

        // 7) 共享 FFmpeg 服务 + 功能路径表（工具宿主与能力/VMAF 探测共用同一实例）。
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|path| path.parent().map(Path::to_path_buf))
            .unwrap_or_default();
        let ffmpeg_service = FfmpegService::new(&settings.ffmpeg_versions, &exe_dir);
        let feature_programs = ffmpeg_service.feature_programs();
        let ffmpeg = Arc::new(Mutex::new(ffmpeg_service));

        // 8) 服务运行时：引擎/启动恢复；输出根强制为媒体根（web 特有）。
        let runtime = ServiceRuntime::start(ServiceConfig {
            data: paths.clone(),
            settings: settings.clone(),
            exe_dir,
            output_roots: Some(media.roots().to_vec()),
        })
        .map_err(|error| match error {
            ServiceError::InvalidOutputRoots(error) => StartupError::MediaRoots(error.to_string()),
            ServiceError::ThreadSpawn(error) => {
                StartupError::Config(format!("启动服务事件线程失败：{error}"))
            }
        })?;
        let events = runtime.event_bus();

        // 9) 工具宿主（与运行时共享队列接线/事件总线/FFmpeg 服务）。
        let tools = ToolService::new(
            Some(runtime.queue().clone()),
            Arc::clone(&ffmpeg),
            feature_programs.clone(),
            Arc::clone(&events),
            paths.tmp_dir.join("tools"),
            ToolProcess::platform(),
        );
        // 质量运行安装页面 sink：状态迁移/终态写入页面存储（Web 为质量页唯一写入者）。
        tools.install_quality_page_store(Arc::clone(&quality_page));
        // 10) 预设服务。
        let presets = PresetService::new(PresetStore::new(paths.preset_dir.clone()));
        // 10.5) 监控/基准服务：监控采样源可注入（默认平台实现，无 GPU 时 gpus 为空）；
        //       基准与监控共享同一 `MonitorService`（临时目录为 `<data>/tmp/benchmark-*`），
        //       并使用共享服务事件总线（失败错误事件进入 SSE）与当前 8 功能路径表。
        let monitor_source: Arc<dyn MonitorSource> =
            monitor_source.unwrap_or_else(|| Arc::new(PlatformMonitorSource::new()));
        let monitor = Arc::new(MonitorService::with_data_dir(
            monitor_source,
            paths.root.clone(),
        ));
        let benchmark_programs = Arc::new(RwLock::new(feature_programs.clone()));
        let benchmark = BenchmarkService::new(
            platform_runner(),
            platform_feature_planner(feature_programs),
            Arc::clone(&benchmark_programs),
            Arc::clone(&monitor),
            Arc::clone(&events),
        );
        // 11) 共享队列服务（入队/request_id 与批次事件；复用同一实例）。
        let queue = QueueService::new(
            runtime.queue().clone(),
            Arc::clone(&events),
            runtime.queue().log_keep(),
            runtime.queue().log_performance(),
        );
        // 12) SSE 事件中心：快照 provider 读取已发布队列视图 + 当前并发设置；
        //     日志订阅引用计数/事件泵共享同一 `QueueService`。
        let settings = Arc::new(Mutex::new(settings_service));
        let snapshot_queue = Arc::clone(&queue);
        let snapshot_settings = Arc::clone(&settings);
        let snapshot_provider: SnapshotProvider = Arc::new(move || {
            let concurrency = snapshot_settings
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .settings()
                .queue
                .concurrency;
            crate::routes::queue::snapshot_dto(
                &snapshot_queue,
                snapshot_queue.queue().auto_start_enabled(),
                concurrency,
            )
        });
        let hub = EventHub::new(
            DEFAULT_EVENT_HUB_CAPACITY,
            snapshot_provider,
            Arc::clone(&queue),
        );
        // 13) SSE 事件泵：`events` 首个订阅者；应用 `ServiceEvent::Queue`（原
        //     队列事件泵职责，批末发布一次快照）并转换派生事件发布到 SSE hub。
        //     必须在状态装配前启动并订阅，保证启动 backlog 与后续事件都能进入 hub。
        let event_pump = match EventPump::spawn(&events, Arc::clone(&hub), Arc::clone(&queue)) {
            Ok(pump) => pump,
            Err(error) => {
                // 事件泵无法启动：显式停止已启动的运行时，避免遗留引擎线程（返回 Err 时
                // `ServiceRuntime` 不会自动 Detach）。
                let _ = runtime.shutdown();
                return Err(StartupError::Config(format!(
                    "启动 SSE 事件泵失败：{error}"
                )));
            }
        };
        let cleanup_stop = Arc::new(AtomicBool::new(false));
        let (shutdown, _shutdown_rx) = watch::channel(false);

        eprintln!("{LOG_PREFIX} 服务运行时已启动（输出根=媒体根）");
        let state = Arc::new(Self {
            config,
            data: paths,
            runtime: Mutex::new(Some(runtime)),
            settings,
            ffmpeg,
            media,
            quality_page,
            tools,
            vmaf_check_guard: tokio::sync::Mutex::new(()),
            monitor,
            benchmark,
            benchmark_programs,
            presets,
            queue,
            hub,
            event_pump: Mutex::new(Some(event_pump)),
            auth,
            events,
            shutdown,
            session_cleanup: Mutex::new(None),
            session_cleanup_stop: Arc::clone(&cleanup_stop),
        });
        // 14) 会话过期清理线程：定期清理过期会话的日志订阅/引用计数与 SSE 流；
        //     启动失败不阻塞服务（登出/显式调用仍可清理）。
        let weak_state = Arc::downgrade(&state);
        match std::thread::Builder::new()
            .name("ffmpegfreeui-rs-web-session-cleanup".to_owned())
            .spawn(move || run_session_cleanup(weak_state, cleanup_stop))
        {
            Ok(handle) => {
                *state
                    .session_cleanup
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(handle);
            }
            Err(error) => {
                eprintln!("{LOG_PREFIX} [警告] 会话清理线程启动失败（登出仍清理订阅）：{error}");
            }
        }
        eprintln!("{LOG_PREFIX} 启动准备完成");
        Ok(Bootstrap { state, lock })
    }

    /// 设置写入后下发给运行时（重新解析 8 功能路径 + 重载自动开始/并发/日志等）。
    ///
    /// 设置已由调用方原子写盘并获得新 revision；运行时已被关闭/取走（`None`）时返回
    /// 错误说明（不 panic），由路由返回 500 `internal` 并在 details 说明设置已写。
    pub fn reload_settings(&self, settings: &Settings) -> Result<(), String> {
        let guard = self
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(runtime) = guard.as_ref() else {
            return Err("服务运行时已停止或未启动".to_owned());
        };
        runtime.reload_settings(settings);
        Ok(())
    }

    /// 下发编码队列自恢复开关（`/queue/recovery`）。
    ///
    /// 设置已由调用方原子写盘并获得新 revision；运行时已被关闭/取走（`None`）时返回
    /// 错误说明（不 panic），由路由返回 500 `internal` 并在 details 说明设置已写。
    pub fn set_self_recovery(&self, enabled: bool) -> Result<(), String> {
        let guard = self
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(runtime) = guard.as_ref() else {
            return Err("服务运行时已停止或未启动".to_owned());
        };
        runtime.set_self_recovery(enabled);
        Ok(())
    }

    /// 登出会话：删除内存会话并审计 `logout`。
    ///
    /// 同一生命周期点清理 `EventHub` 中该会话的日志订阅/引用计数并结束其 SSE 流
    /// （最后一方订阅离开时 `close_log_task`）。
    pub fn logout_session(&self, sid: &str) {
        self.hub.remove_session(sid);
        self.auth.logout(sid);
    }

    /// 清理已过期会话：删除 Auth 会话并清理 `EventHub` 中对应会话的日志订阅、
    /// 引用计数与 SSE 流（时钟可注入，供后台清理线程与测试调用）。
    pub fn cleanup_expired_sessions(&self, now: SystemTime) {
        self.auth.cleanup_expired(now);
        for sid in self.hub.session_ids() {
            // `session_at` 对已过期/已清理会话返回 `None`（并移除残留），据此清理 hub 状态。
            if self.auth.session_at(&sid, now).is_none() {
                self.hub.remove_session(&sid);
            }
        }
    }

    /// 立即保存队列（`SaveQueueNow`；失败不阻塞退出，由调用方记录）。
    pub fn save_now(&self) -> Result<(), String> {
        let guard = self
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match guard.as_ref() {
            Some(runtime) => runtime.save_now(),
            None => Ok(()),
        }
    }

    /// 用共享 `FfmpegService` 当前解析结果刷新基准服务的 8 功能路径表。
    ///
    /// `/ffmpeg/versions` 更新只修改共享 `FfmpegService`；基准服务持有独立 `RwLock` 表，
    /// 路由在每次启动基准前调用本方法，确保设置更新后下一次基准使用新解析的 ffmpeg。
    pub fn sync_benchmark_programs(&self) {
        let programs = self
            .ffmpeg
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .feature_programs();
        *self
            .benchmark_programs
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = programs;
    }

    /// 取消后台服务（基准运行 + 工具宿主运行/VMAF 检查/流探测 + 队列批处理/大小 worker；
    /// 关闭阶段 4 调用）。
    pub fn cancel_background_services(&self) {
        // 取消运行中的基准并 join 工作线程（清理临时目录；幂等）。
        self.benchmark.shutdown();
        self.tools.shutdown();
        self.queue.shutdown_workers();
    }

    /// 取走并停止运行时（`Detach`；不杀运行中任务）；已关闭/未启动时返回 `None`。
    pub fn shutdown_runtime(&self) -> Option<ShutdownSummary> {
        let runtime = self
            .runtime
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        let summary = runtime.map(ServiceRuntime::shutdown);
        // `ServiceRuntime::shutdown` 已关闭事件总线：回收 SSE/队列事件泵（通道耗尽后退出）。
        if let Some(pump) = self
            .event_pump
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            pump.join();
        }
        self.stop_session_cleanup();
        if summary.is_some() {
            // 审计 shutdown（不阻塞退出；写失败由 AuditLog 降级为 stderr 一次）。
            self.auth.audit_shutdown();
        }
        summary
    }

    /// 进入优雅关闭：置关闭通知为 `true`（SSE 流据此结束）。
    pub fn begin_shutdown(&self) {
        let _ = self.shutdown.send_replace(true);
        self.stop_session_cleanup();
    }

    /// 订阅关闭通知（当前值 + 后续变化；SSE 使用）。
    pub fn shutdown_signal(&self) -> watch::Receiver<bool> {
        self.shutdown.subscribe()
    }

    /// 是否已进入优雅关闭。
    pub fn is_shutting_down(&self) -> bool {
        *self.shutdown.borrow()
    }

    /// 停止并 join 会话过期清理线程（`begin_shutdown`/`shutdown_runtime` 调用；幂等）。
    fn stop_session_cleanup(&self) {
        self.session_cleanup_stop.store(true, Ordering::Release);
        let handle = self
            .session_cleanup
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(handle) = handle {
            handle.thread().unpark();
            handle.join().ok();
        }
    }
}

/// 会话过期清理循环：定期调用 `AppState::cleanup_expired_sessions`；停止标志置位后退出。
///
/// 仅持 `Weak<AppState>`（不阻止状态释放）；`park_timeout` 被 `unpark` 唤醒（关闭路径）。
fn run_session_cleanup(state: Weak<AppState>, stop: Arc<AtomicBool>) {
    loop {
        std::thread::park_timeout(SESSION_CLEANUP_INTERVAL);
        if stop.load(Ordering::Acquire) {
            break;
        }
        let Some(state) = state.upgrade() else {
            break;
        };
        state.cleanup_expired_sessions(SystemTime::now());
    }
}

/// 在数据目录根创建/写入/删除唯一探测文件；任何一步失败即数据目录不可写。
fn probe_data_dir_writable(data_root: &Path) -> std::io::Result<()> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    let probe = data_root.join(format!(
        ".ffmpegfreeui-rs-write-test-{}-{nanos}",
        std::process::id()
    ));
    let result = (|| -> std::io::Result<()> {
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)?;
        file.write_all(b"ok")?;
        drop(file);
        std::fs::remove_file(&probe)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&probe);
    }
    result
}
