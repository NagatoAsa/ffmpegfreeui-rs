//! Production browser shell for the egui WebUI.
//!
//! - login page only while unauthenticated (no top bar/sidebar/window controls);
//! - top bar with product/version, service/SSE status, refresh/reconnect/logout;
//! - shared `ui::shell` navigation/notifications/error dialogs/theme;
//! - session lifecycle: CSRF in memory, 401 → login page keeping `AppState`,
//!   single CSRF refresh+retry, logout ends the browser session only;
//! - SSE via `EventSource(..., {withCredentials:true})` routed through the pure
//!   `core::session` model to `QueueBridgeHttp`;
//! - `UiCommand` handling delegates to installed ports and reports an explicit
//!   error when an adapter is not installed yet (no silent drops);
//! - `BrowserOps` and the DOM-player cleanup hooks are installed at startup.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender};
use std::time::Duration;

use eframe::egui;
use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
use ffmpegfreeui_rs_ui::background::Background;
use ffmpegfreeui_rs_ui::events::{
    AppUiEvent, FfmpegCommand, MemoryUiEventSink, NotificationLevel, QueueBatchAddOutcome,
    QueueBatchOrigin, UiCommand, UiNoticeLevel, ffmpeg_command, install_ui_event_sink,
};
use ffmpegfreeui_rs_ui::remote;
use ffmpegfreeui_rs_ui::shell::{nav, overlays, web};
use ffmpegfreeui_rs_ui::state::{
    AppState, BatchAddCompletion, BatchAddTipAnchor, Page, ParamPage, SettingsPage,
};
use ffmpegfreeui_rs_ui::theme::Theme;
use ffmpegfreeui_rs_ui::{pages, widgets};
use serde_json::{Value, json};
use wasm_bindgen::JsCast;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::spawn_local;
use web_sys::{Event, EventSource, MessageEvent};

use crate::api::{self, SessionResponse, WebState, WebStatus};
use crate::core::route::{page_from_search, page_query, route_for};
#[cfg(feature = "e2e")]
use crate::core::session::PendingState;
use crate::core::session::{
    AuthState, SSE_EVENT_NAMES, SessionCleanup, SessionEnd, ShellView, SseStatus, session_cleanup,
    shell_view,
};
use crate::core::settings::SETTINGS_CONFLICT_MESSAGE;
use crate::queue_bridge::QueueBridgeHttp;
use crate::{dom, js};

/// The production browser WebUI shell (wasm32 only).
pub struct WebApp {
    state: AppState,
    cmd_tx: Sender<UiCommand>,
    cmd_rx: Receiver<UiCommand>,
    background: Background,
    web: Arc<WebState>,
    queue: Arc<QueueBridgeHttp>,
    password: String,
    sse: Option<EventSource>,
    sse_closures: Vec<Closure<dyn FnMut(Event)>>,
    /// Generation passed to `FfmpegBackend::request_capabilities` (diagnostics
    /// only; the backend drops stale generations).
    ffmpeg_capability_generation: u64,
    last_periodic_refresh: f64,
    was_authenticated: bool,
    /// Set when the user clicks the top-bar logout button; the next auth-loss
    /// transition then applies `SessionEnd::Logout` cleanup instead of 401.
    logout_requested: bool,
    last_route: String,
    last_page: Page,
    last_view: Option<ShellView>,
    last_ui_prefs: String,
    /// Last monitor polling activation passed to `MonitorBackend::set_active`.
    last_monitor_active: bool,
    /// Last benchmark page activation (active + tab visible) passed to the
    /// benchmark backend so timeout clocks pause off-page/background.
    last_benchmark_active: bool,
}

impl WebApp {
    /// Create the shell: load localStorage UI prefs, resolve the deep link,
    /// install ports, and start the session check.
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        // 1. Web-only UI preferences from localStorage (never password/token).
        let mut settings = Settings::default();
        if let Some(prefs) = js::local_storage_get(js::LOCAL_UI_KEY)
            .and_then(|text| remote::settings::UiSettings::from_json(&text))
        {
            settings.ui.theme = prefs.theme;
            settings.ui.scale = prefs.scale;
            settings.ui.font = prefs.font;
            settings.ui.animations = prefs.animations;
        }

        let mut state = AppState::new(DataPaths::from_root("/web-data"), settings);
        // 2. Deep link: `?page=queue`, `?page=settings/ffmpeg-versions`, ...
        if let Some(route) = page_from_search(&js::current_search()) {
            let _ = state.apply_page_id(&route);
        }
        // 3. Theme/fonts from the (possibly restored) UI prefs.
        ffmpegfreeui_rs_ui::theme::install_fonts(&cc.egui_ctx, &state.settings.ui.font);
        overlays::apply_theme(&cc.egui_ctx, &mut state);
        let last_ui_prefs = ui_prefs_json(&state);

        // 4. Ports: UI event sink, queue bridge, FileSource, BrowserOps, DOM-player cleanup.
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel();
        let ui_sink = Arc::new(MemoryUiEventSink::new());
        let _ = install_ui_event_sink(ui_sink.clone());
        let web = Arc::new(WebState::new(ui_sink));
        let queue = Arc::new(QueueBridgeHttp::new(Arc::clone(&web)));
        let _ = pages::queue::install_bridge(queue.clone());
        // monitor polling (`/monitor`) and benchmark tracking (`/benchmark/runs`).
        let _ = crate::monitor::HttpMonitorBackend::install(Arc::clone(&web));
        let _ = crate::benchmark::HttpBenchmarkBackend::install(Arc::clone(&web));
        let settings_backend: Arc<dyn remote::settings::SettingsBackend> =
            Arc::new(crate::settings::HttpSettingsBackend::new(Arc::clone(&web)));
        let _ = remote::settings::install_settings_backend(settings_backend);
        let ffmpeg_backend: Arc<dyn remote::ffmpeg::FfmpegBackend> =
            Arc::new(crate::ffmpeg::HttpFfmpegBackend::new(Arc::clone(&web)));
        let _ = remote::ffmpeg::install_ffmpeg_backend(ffmpeg_backend);
        let files: Arc<dyn remote::files::FileSource> =
            Arc::new(crate::files::HttpFileSource::new(Arc::clone(&web)));
        let _ = remote::files::install_file_source(files);
        dom::install_browser_ops(Arc::clone(&web));
        dom::install_player_cleanup();
        // HTML `<video>`/`<audio>` player over `/api/v1/media`.
        let _ = crate::player::DomPlayer::install(Arc::clone(&web));
        let presets: Arc<dyn remote::presets::PresetBackend> =
            Arc::new(crate::presets::HttpPresetBackend::new(Arc::clone(&web)));
        let _ = remote::presets::install_preset_backend(presets);
        // tools host over `/api/v1/tools/*` (probe/plan/run/runs/cancel).
        let tools_host = crate::tools::HttpToolsHost::new(Arc::clone(&web), Arc::clone(&queue));
        let _ = pages::tools::install_host(tools_host);
        // crop clip previews (and the probe endpoint reused).
        let _ = crate::probe::HttpProbeBackend::install(Arc::clone(&web));

        // 5. Session check + initial data + SSE on the first authenticated frame.
        spawn_local(check_session(
            Arc::clone(&web),
            Arc::clone(&queue),
            cc.egui_ctx.clone(),
        ));

        let last_page = state.page;
        Self {
            state,
            cmd_tx,
            cmd_rx,
            background: Background::new(),
            web,
            queue,
            password: String::new(),
            sse: None,
            sse_closures: Vec::new(),
            ffmpeg_capability_generation: 0,
            last_periodic_refresh: 0.0,
            was_authenticated: false,
            logout_requested: false,
            last_route: String::new(),
            last_page,
            last_view: None,
            last_ui_prefs,
            last_monitor_active: false,
            last_benchmark_active: false,
        }
    }

    /// Persist localStorage UI preferences when the theme/scale/font/animations change.
    fn sync_ui_prefs(&mut self) {
        let prefs = ui_prefs_json(&self.state);
        if prefs != self.last_ui_prefs {
            js::local_storage_set(js::LOCAL_UI_KEY, &prefs);
            self.last_ui_prefs = prefs;
        }
    }

    /// Re-apply the theme when settings (theme/animations/scale) change.
    fn sync_theme(&mut self, ctx: &egui::Context) {
        let desired = Theme::for_mode_ctx(ctx, self.state.settings.ui.theme);
        let zoom_drift = (ctx.zoom_factor() - self.state.scale).abs() > f32::EPSILON;
        if desired.palette != self.state.theme.palette
            || self.state.settings.ui.animations != self.state.theme.animations
            || zoom_drift
        {
            overlays::apply_theme(ctx, &mut self.state);
        }
    }

    /// Apply the browser-local side effects of a session end (logout or 401).
    /// Every flag of the plan is applied; the service/queue are never stopped
    /// from the browser (the plan has no stop action).
    fn apply_session_cleanup(&mut self, cleanup: SessionCleanup) {
        if cleanup.close_sse {
            self.close_sse();
        }
        if cleanup.clear_log_subscriptions {
            // Server-side subscriptions end with the session; drop the client
            // cache so a later login resubscribes cleanly.
            self.queue.clear_log_subscriptions();
        }
        if cleanup.reset_queue_cache {
            // Client cache only: the server queue keeps running.
            self.queue.reset();
        }
        if cleanup.close_player {
            dom::close_player();
        }
        // stop polling/caches for tools; the server queue/tool runs are
        // not stopped by logging out of the browser session.
        crate::tools::on_session_end();
        // drop cached monitor samples/error and reset the monitor page;
        // the server-side benchmark run is not stopped by logging out.
        crate::monitor::on_session_end();
        self.state.sample = None;
        self.state.process_sample = None;
        self.state.monitor_error = None;
        self.last_monitor_active = false;
        if cleanup.reset_app_state {
            crate::benchmark::on_session_end();
        }
        // drop cached crop clip previews (in-flight calls resolve with
        // an explicit error so a kept crop dialog never spins forever).
        crate::probe::on_session_end();
        if cleanup.clear_password {
            self.password.clear();
        }
        if cleanup.reset_app_state {
            self.reset_app_state();
        }
    }

    /// Reset `AppState` (page/drafts/dialogs) for a clean login page while
    /// keeping the browser-local UI preferences (theme/scale/font/animations).
    fn reset_app_state(&mut self) {
        let settings = self.state.settings.clone();
        let theme = self.state.theme;
        let scale = self.state.scale;
        let mut fresh = AppState::new(DataPaths::from_root("/web-data"), settings);
        fresh.theme = theme;
        fresh.scale = scale;
        self.state = fresh;
    }

    /// Apply an `AppUiEvent` from the bridge/SSE into existing UI state.
    fn apply_ui_event(&mut self, event: AppUiEvent) {
        match event {
            AppUiEvent::Notice { level, text } => {
                self.state.notify(notice_level(level), text);
            }
            AppUiEvent::ShowErrorDialog {
                title,
                message,
                task_id,
            } => {
                if let Some(task_id) = task_id {
                    self.state.error_dialog = Some(
                        ffmpegfreeui_rs_ui::events::ErrorDialog::new(title, message)
                            .with_task_id(task_id),
                    );
                } else {
                    self.state.show_error_dialog(title, message);
                }
            }
            AppUiEvent::ShowInfoDialog { title, message } => {
                self.state.show_message_dialog(title, message);
            }
            AppUiEvent::QueueBatchAddFinished {
                request_id,
                origin,
                outcome,
            } => self.apply_batch_finished(request_id, origin, outcome),
            // Browser shell: panel patches/startup args/desktop shutdown requests
            // have no meaning here; the service lifecycle belongs to the container.
            AppUiEvent::PanelPatch(_)
            | AppUiEvent::StartupArgsReceived { .. }
            | AppUiEvent::ShutdownRequested { .. } => {}
        }
    }

    fn apply_batch_finished(
        &mut self,
        request_id: u64,
        origin: QueueBatchOrigin,
        outcome: QueueBatchAddOutcome,
    ) {
        // refresh the queue snapshot after a batch result so the new
        // tasks/failures are visible immediately (not only after the SSE task
        // events or the periodic refresh).
        self.queue.refresh_snapshot();
        match self.state.complete_batch_add(request_id, origin, outcome) {
            BatchAddCompletion::Ignored | BatchAddCompletion::Quiet => {}
            BatchAddCompletion::Notice(tip) => {
                let anchor = match tip.anchor {
                    BatchAddTipAnchor::PrepareList => self.state.prepare_list_anchor,
                    BatchAddTipAnchor::QueueList => self.state.queue_list_anchor,
                };
                self.state
                    .notify_timed_at(tip.level, anchor, tip.text, tip.ttl);
            }
            BatchAddCompletion::ErrorDialog { title, message } => {
                self.state.show_error_dialog(title, message);
            }
        }
    }

    fn drain_ui_events(&mut self) {
        while let Some(event) = self.web.try_recv_event() {
            self.apply_ui_event(event);
        }
    }

    /// Drain `SettingsBackend` events (initial/reload/save/conflict/field
    /// errors/self-recovery/transport failures).
    fn drain_settings_events(&mut self) {
        let Some(backend) = remote::settings::settings_backend() else {
            return;
        };
        for event in backend.take_events() {
            self.apply_settings_event(event);
        }
    }

    /// Apply one settings event:
    /// - `Loaded`: adopt the server settings as the new baseline, preserving
    ///   the browser-local UI preferences (theme/scale/font/animations) which
    ///   are never taken from the server;
    /// - `Saved`: backend already moved its baseline/revision; keep the latest
    ///   in-memory values (they may contain edits made while the PATCH was in
    ///   flight);
    /// - `Conflict`: show the fixed "设置已被其他会话修改" notice; the backend
    ///   reloads `GET /settings` and the following `Loaded` replaces unsaved
    ///   local edits (no auto-overwrite);
    /// - `FieldError`: show the 422 field message;
    /// - `SelfRecovery`: update the local toggle + notice;
    /// - `Failed`: show an explicit Chinese error (load/save/self_recovery).
    fn apply_settings_event(&mut self, event: remote::settings::SettingsEvent) {
        use remote::settings::SettingsEvent;
        // Any settings revision update (Loaded/Saved/SelfRecovery) must reach
        // the FFmpeg backend's `If-Match` baseline; the helper never emits
        // events or overwrites local unsaved FFmpeg edits.
        let _ = remote::ffmpeg::sync_ffmpeg_settings_event(&event);
        match event {
            SettingsEvent::Loaded { settings, .. } => {
                self.apply_server_settings(settings);
            }
            SettingsEvent::Saved { .. } => {}
            SettingsEvent::Conflict { current_revision } => {
                let text = if current_revision.is_empty() {
                    SETTINGS_CONFLICT_MESSAGE.to_owned()
                } else {
                    format!(
                        "{SETTINGS_CONFLICT_MESSAGE}（当前版本：{}）",
                        api::truncate(&current_revision, 12)
                    )
                };
                self.state.notify(NotificationLevel::Warning, text);
            }
            SettingsEvent::FieldError { field, message } => {
                let text = if field.is_empty() || message.contains(&field) {
                    format!("设置保存失败：{message}")
                } else {
                    format!("设置保存失败（{field}）：{message}")
                };
                self.state.notify(NotificationLevel::Error, text);
            }
            SettingsEvent::SelfRecovery { enabled, .. } => {
                self.state.settings.queue.self_recovery_enabled = enabled;
                self.state.info(if enabled {
                    "编码队列自恢复已启用"
                } else {
                    "编码队列自恢复已禁用"
                });
            }
            SettingsEvent::Failed { op, message } => {
                let prefix = match op.as_str() {
                    "load" => "加载设置失败",
                    "save" => "保存设置失败",
                    "self_recovery" => {
                        ffmpegfreeui_rs_ui::components::notice::SAVE_QUEUE_RECOVERY_FAILED
                    }
                    _ => "设置操作失败",
                };
                self.state
                    .notify(NotificationLevel::Error, format!("{prefix}：{message}"));
            }
        }
    }

    /// Adopt server settings from `Loaded`, keeping browser-local UI prefs.
    fn apply_server_settings(&mut self, mut settings: Settings) {
        settings.ui.theme = self.state.settings.ui.theme;
        settings.ui.scale = self.state.settings.ui.scale;
        settings.ui.font = self.state.settings.ui.font.clone();
        settings.ui.animations = self.state.settings.ui.animations;
        // Track the server FFmpeg baseline separately from local unsaved edits.
        self.state.ffmpeg_versions_baseline = settings.ffmpeg_versions.clone();
        self.state.settings = settings;
    }

    /// Notify that a Web adapter port is not installed yet (explicit, never silent).
    fn notify_adapter_missing(&mut self, feature: &str) {
        self.state.notify(
            NotificationLevel::Error,
            format!("功能暂不可用：{feature}，操作未发送"),
        );
    }

    /// Save settings through the settings port (or report that it is not installed).
    fn persist_settings_via_backend(&mut self) -> bool {
        match remote::settings::settings_backend() {
            Some(backend) => {
                backend.save_queue_and_behavior(&self.state.settings);
                true
            }
            None => {
                self.notify_adapter_missing("设置保存");
                false
            }
        }
    }

    /// Whether the FFmpeg version-management settings page is visible.
    fn ffmpeg_page_visible(&self) -> bool {
        self.state.page == Page::Settings
            && self.state.settings_page == SettingsPage::FfmpegVersions
    }

    /// pass the monitor activation signal (authenticated + monitor page
    /// + browser tab visible + not paused) to the monitor port, and expose the
    /// last sampling error to the monitor page status line.
    fn sync_monitor_activation(&mut self, auth: &AuthState) {
        let active = crate::monitor::monitor_polling_enabled(
            auth.authenticated,
            self.state.page == Page::Monitor,
            document_visible(),
            pages::monitor::is_paused(),
        );
        if active != self.last_monitor_active {
            self.last_monitor_active = active;
            if let Some(backend) = remote::monitor::monitor_backend() {
                backend.set_active(active);
            }
        }
        self.state.monitor_error = crate::monitor::last_error();
    }

    /// fix: benchmark client-side timeouts only accumulate while the
    /// benchmark card's page (参数面板 → 视频参数 | 编码器) is active AND the
    /// browser tab is visible; leaving the page or backgrounding pauses them.
    fn sync_benchmark_activation(&mut self, auth: &AuthState) {
        let active = auth.authenticated
            && self.state.page == Page::ParameterPanel
            && self.state.param_page == ParamPage::VideoEncoder
            && document_visible();
        if active != self.last_benchmark_active {
            self.last_benchmark_active = active;
            crate::benchmark::set_active(active);
        }
    }

    /// Save FFmpeg version settings through the FFmpeg port (or report that it
    /// is not installed).
    fn persist_ffmpeg_versions_via_backend(&mut self) -> bool {
        match remote::ffmpeg::ffmpeg_backend() {
            Some(backend) => {
                backend.save_versions(&self.state.settings.ffmpeg_versions);
                true
            }
            None => {
                self.notify_adapter_missing("FFmpeg 版本保存");
                false
            }
        }
    }

    /// Request Primary FFmpeg capabilities through the FFmpeg port.
    fn request_ffmpeg_capabilities(&mut self) {
        let Some(backend) = remote::ffmpeg::ffmpeg_backend() else {
            self.notify_adapter_missing("FFmpeg 能力探测");
            return;
        };
        self.ffmpeg_capability_generation = self.ffmpeg_capability_generation.wrapping_add(1);
        let generation = self.ffmpeg_capability_generation;
        self.state.capabilities_probing = true;
        backend.request_capabilities(FfmpegFeature::PrimaryEncode, generation);
    }

    /// Handle an FFmpeg backend command mapped from `UiCommand`.
    fn handle_ffmpeg_command(&mut self, command: FfmpegCommand) {
        let Some(backend) = remote::ffmpeg::ffmpeg_backend() else {
            self.notify_adapter_missing(match command {
                FfmpegCommand::Recheck => "FFmpeg 能力探测",
                FfmpegCommand::Scan { .. } => "FFmpeg 版本扫描",
            });
            return;
        };
        match command {
            FfmpegCommand::Recheck => {
                backend.request_state();
                self.request_ffmpeg_capabilities();
            }
            FfmpegCommand::Scan { generation } => {
                if generation != self.state.ffmpeg_versions.generation
                    || !self.state.ffmpeg_versions.scan_started
                {
                    return;
                }
                // Always scan the current in-memory custom dirs (the user may
                // have just added/removed a dir before the save response).
                let dirs = self.state.settings.ffmpeg_versions.custom_dirs.clone();
                backend.scan(generation, &dirs);
            }
        }
    }

    /// Drain `FfmpegBackend` events: apply server state to `AppState`, refresh
    /// queue/settings/capabilities after a save, and rescan when new server
    /// dirs/paths arrive while the version page is visible.
    fn drain_ffmpeg_events(&mut self) {
        let Some(backend) = remote::ffmpeg::ffmpeg_backend() else {
            return;
        };
        for event in backend.take_events() {
            let is_state = matches!(event, remote::ffmpeg::FfmpegEvent::State { .. });
            let outcome = self.state.apply_ffmpeg_event(event);
            if outcome.versions_saved {
                if let Some(bridge) = pages::queue::bridge() {
                    bridge.reload_settings(&self.state.settings);
                }
                if let Some(settings) = remote::settings::settings_backend() {
                    // `/ffmpeg/versions` changes the Settings.json revision;
                    // refresh the settings baseline so the next PATCH uses the
                    // current `If-Match` instead of hitting a stale 409.
                    settings.request_initial();
                }
            }
            if outcome.request_capabilities {
                self.request_ffmpeg_capabilities();
            }
            if (is_state || outcome.versions_saved) && self.ffmpeg_page_visible() {
                // Server state/version settings changed: rescan so the entry
                // list follows the saved custom dirs (e.g. after remove).
                let generation = self.state.ffmpeg_versions.start_scan();
                let _ = self
                    .cmd_tx
                    .send(UiCommand::ScanFfmpegVersions { generation });
            }
        }
    }

    /// Handle page commands. Browser-mapped commands delegate to ports; when a
    /// port is not installed (later tasks) the user gets an explicit error
    /// instead of the command being dropped silently.
    fn drain_commands(&mut self) {
        while let Ok(command) = self.cmd_rx.try_recv() {
            if let Some(ffmpeg_command) = ffmpeg_command(&command) {
                self.handle_ffmpeg_command(ffmpeg_command);
                continue;
            }
            match command {
                UiCommand::Notify {
                    level,
                    text,
                    anchor,
                } => {
                    if let Some(anchor) = anchor {
                        self.state.notify_at(level, anchor, text);
                    } else {
                        self.state.notify(level, text);
                    }
                }
                UiCommand::SaveSettings => {
                    let _ = self.persist_settings_via_backend();
                    if self.ffmpeg_page_visible() {
                        let _ = self.persist_ffmpeg_versions_via_backend();
                    }
                }
                UiCommand::ApplyQueueSelfRecovery => {
                    let enabled = self.state.settings.queue.self_recovery_enabled;
                    match remote::settings::settings_backend() {
                        Some(backend) => backend.set_self_recovery(enabled),
                        None => self.notify_adapter_missing("编码队列自恢复开关"),
                    }
                }
                // FFmpeg commands are mapped above by `ffmpeg_command`.
                UiCommand::RecheckFfmpeg | UiCommand::ScanFfmpegVersions { .. } => {}
            }
        }
    }

    /// Close the SSE stream and drop its listener closures.
    fn close_sse(&mut self) {
        if let Some(source) = self.sse.take() {
            source.close();
        }
        self.sse_closures.clear();
        self.web.update_status(|status| {
            if status.sse_status != SseStatus::Disconnected {
                status.sse_status = SseStatus::Disconnected;
            }
        });
    }

    /// Open the SSE stream while authenticated; close it otherwise.
    fn open_or_close_sse(&mut self, ctx: &egui::Context) {
        if !self.web.is_authenticated() {
            if self.sse.is_some() || !self.sse_closures.is_empty() {
                self.close_sse();
            }
            return;
        }
        if self.sse.is_some() {
            return;
        }
        let source = match js::open_event_source(api::EVENTS) {
            Ok(source) => source,
            Err(message) => {
                self.web.update_status(|status| {
                    status.sse_status = SseStatus::Failed(api::truncate(&message, 80));
                });
                return;
            }
        };

        // Transport open.
        let web = Arc::clone(&self.web);
        let queue = Arc::clone(&self.queue);
        let repaint = ctx.clone();
        let on_open = Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
            web.update_status(|status| status.sse_status = SseStatus::Open);
            // Recover from a reconnect where snapshot delivery may have raced the
            // initial connection; harmless duplicate on the first open.
            queue.refresh_snapshot();
            repaint.request_repaint();
        });
        let _ = source.add_event_listener_with_callback("open", on_open.as_ref().unchecked_ref());
        self.sse_closures.push(on_open);

        // Transport error (EventSource retries automatically; server-sent
        // `event: error` frames are MessageEvents handled by the named listener).
        // A CLOSED EventSource (readyState 2) will not retry: this happens when
        // the event stream is rejected (e.g. 401 after a server restart with
        // in-memory sessions), so revalidate the session and return to login.
        let web = Arc::clone(&self.web);
        let repaint = ctx.clone();
        let source_for_error = source.clone();
        let on_error = Closure::<dyn FnMut(Event)>::new(move |event: Event| {
            let value: &JsValue = event.as_ref();
            if value.dyn_ref::<MessageEvent>().is_some() {
                return;
            }
            if source_for_error.ready_state() == 2 {
                let web = Arc::clone(&web);
                let repaint = repaint.clone();
                spawn_local(async move {
                    match api::request(&web, "GET", api::AUTH_SESSION, None).await {
                        Ok(response) if response.is_success() => {
                            // Session still valid: let the user reopen the stream.
                            web.update_status(|status| {
                                status.sse_status =
                                    SseStatus::Failed("连接已关闭，请点击重连".to_owned());
                            });
                        }
                        Ok(response) if response.status == 401 => {
                            web.mark_session_expired("/api/v1/events");
                        }
                        Ok(_) | Err(_) => {
                            web.update_status(|status| {
                                status.sse_status = SseStatus::Reconnecting;
                            });
                        }
                    }
                    repaint.request_repaint();
                });
            } else {
                web.update_status(|status| status.sse_status = SseStatus::Reconnecting);
            }
            repaint.request_repaint();
        });
        let _ = source.add_event_listener_with_callback("error", on_error.as_ref().unchecked_ref());
        self.sse_closures.push(on_error);

        // All 9 server event names from the pure session model. Transport `error`
        // above ignores MessageEvent; this listener handles only the server-sent
        // `error` data frame.
        for event_name in SSE_EVENT_NAMES {
            let web = Arc::clone(&self.web);
            let queue = Arc::clone(&self.queue);
            let repaint = ctx.clone();
            let callback = Closure::<dyn FnMut(Event)>::new(move |event: Event| {
                let value: &JsValue = event.as_ref();
                let Some(message) = value.dyn_ref::<MessageEvent>() else {
                    return;
                };
                let data = message.data().as_string().unwrap_or_default();
                web.update_status(|status| {
                    status.sse_events = status.sse_events.saturating_add(1);
                    status.sse_last = Some(format!(
                        "{event_name}: {}",
                        if data.is_empty() {
                            "(empty)".to_owned()
                        } else {
                            api::truncate(&data, 140)
                        }
                    ));
                });
                // `resync` refetches the queue snapshot and every open task log
                // (QueueBridgeHttp::handle_sse_event → resync_all).
                queue.handle_sse_event(event_name, &data);
                // quality metric summaries arrive as `notice` SSE
                // events (the frozen run DTO carries no metric results).
                if event_name == "notice" {
                    crate::tools::handle_sse_notice(&data);
                }
                repaint.request_repaint();
            });
            let _ = source
                .add_event_listener_with_callback(event_name, callback.as_ref().unchecked_ref());
            self.sse_closures.push(callback);
        }

        self.web
            .update_status(|status| status.sse_status = SseStatus::Connecting);
        self.sse = Some(source);
    }

    fn maybe_spawn_periodic_refresh(&mut self, ctx: &egui::Context) {
        let now = ctx.input(|input| input.time);
        if now - self.last_periodic_refresh < 2.0 {
            return;
        }
        let auth = self.web.auth_view();
        let status = self.web.status_view();
        if auth.authenticated && !status.refresh_in_flight {
            self.last_periodic_refresh = now;
            spawn_local(load_all(Arc::clone(&self.web), ctx.clone(), false));
            self.queue.refresh_snapshot();
        }
    }

    /// Notifications / error dialogs / confirm modal using the shared shell.
    /// Desktop quit actions are dropped without rendering (never constructed in
    /// the browser shell); confirm modals are only shown in the app view.
    fn show_overlays(&mut self, ctx: &egui::Context, view: ShellView) {
        let mut settings_changed = overlays::show_notifications(ctx, &mut self.state);
        settings_changed |= overlays::show_error_dialogs(ctx, &mut self.state);
        if settings_changed {
            let _ = self.persist_settings_via_backend();
        }
        if view != ShellView::App {
            return;
        }
        if let Some(dialog) = self.state.confirm.clone() {
            if !overlays::confirm_action_allowed(dialog.action) {
                // Desktop quit/lifecycle action: drop without constructing/showing.
                self.state.confirm = None;
                return;
            }
            match overlays::web_confirm(ctx, &dialog) {
                Some(true) => {
                    self.state.confirm = None;
                    match dialog.action {
                        ffmpegfreeui_rs_ui::events::ConfirmAction::FreeMemory => {
                            ctx.forget_all_images();
                            self.state.info("已清理图像/纹理缓存");
                        }
                        ffmpegfreeui_rs_ui::events::ConfirmAction::SuppressQueueSelfRecoveryNotice => {
                            if self.state.suppress_self_recovery_startup_notice() {
                                let _ = self.persist_settings_via_backend();
                            }
                        }
                        // Quit actions are filtered above; other actions are no-ops.
                        _ => {}
                    }
                }
                Some(false) => {
                    self.state.confirm = None;
                }
                None => {}
            }
        }
    }

    /// Keep the tab title and URL (`?page=`) in sync; stop the DOM player when
    /// leaving the player page.
    fn sync_document(&mut self, auth: &AuthState) {
        let view = shell_view(auth);
        let route = current_route(&self.state);
        let route_changed = route != self.last_route;
        let view_changed = Some(view) != self.last_view;
        if !route_changed && !view_changed {
            return;
        }
        if view == ShellView::App {
            if self.last_page == Page::Player && self.state.page != Page::Player {
                dom::close_player();
            }
            // Also rewrite the URL when the view changes (e.g. after re-login
            // following logout, where the reset AppState page differs from the
            // page in the address bar).
            if route_changed || view_changed {
                let _ = js::replace_url_query(&page_query(&route));
            }
        }
        let title = match view {
            ShellView::Checking => format!("{} WebUI", ffmpegfreeui_rs_core::PRODUCT_NAME),
            ShellView::Login => format!("登录 — {} WebUI", ffmpegfreeui_rs_core::PRODUCT_NAME),
            ShellView::App => format!(
                "{} — {} WebUI",
                nav::page_title(self.state.page),
                ffmpegfreeui_rs_core::PRODUCT_NAME
            ),
        };
        js::set_document_title(&title);
        self.last_route = route;
        self.last_view = Some(view);
        if view == ShellView::App {
            self.last_page = self.state.page;
        }
    }

    /// Publish `window.__ffmpegfreeuiE2E.state()` (e2e builds only).
    #[cfg(feature = "e2e")]
    fn update_e2e_state(&self, ctx: &egui::Context, auth: &AuthState, status: &WebStatus) {
        let snapshot = self.queue.snapshot_shared();
        let running_or_paused = pages::queue::running_or_paused_count(&snapshot.tasks);
        let notices: Vec<Value> = self
            .state
            .notifications
            .iter()
            .map(|notice| {
                json!({
                    "level": format!("{:?}", notice.level),
                    "text": notice.text,
                })
            })
            .collect();
        let pending = PendingState {
            login: auth.login_in_flight,
            refresh: status.refresh_in_flight,
        };
        let route = current_route(&self.state);
        let view = match shell_view(auth) {
            ShellView::Checking => "checking",
            ShellView::Login => "login",
            ShellView::App => "app",
        };
        let player = remote::player::html_player();
        let settings_revision =
            remote::settings::settings_backend().and_then(|backend| backend.revision());
        let settings_ui = serde_json::to_value(&self.state.settings.ui).unwrap_or(Value::Null);
        let settings_queue =
            serde_json::to_value(&self.state.settings.queue).unwrap_or(Value::Null);
        let settings_behavior =
            serde_json::to_value(&self.state.settings.behavior).unwrap_or(Value::Null);
        // FFmpeg version page state for the no-FFmpeg/mount e2e scenarios.
        let ffmpeg_resolved: Vec<Value> = ffmpegfreeui_rs_core::ffmpeg::ALL_FFMPEG_FEATURES
            .iter()
            .map(|feature| {
                let paths = self
                    .state
                    .ffmpeg_feature_paths
                    .as_ref()
                    .map(|table| table.get(*feature));
                let ffmpeg = paths
                    .as_ref()
                    .map(|paths| paths.ffmpeg.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let ffprobe = paths
                    .as_ref()
                    .map(|paths| paths.ffprobe.to_string_lossy().into_owned())
                    .unwrap_or_default();
                json!({
                    "feature": feature.id(),
                    "ffmpeg": ffmpeg,
                    "ffprobe": ffprobe,
                    "available": !ffmpeg.is_empty() || !ffprobe.is_empty(),
                })
            })
            .collect();
        let ffmpeg_state = json!({
            "available": self.state.ffmpeg_available(),
            "unavailable_message": self.state.ffmpeg_unconfigured_hint(),
            "custom_dirs": self.state.settings.ffmpeg_versions.custom_dirs,
            "feature_assignments": self.state.settings.ffmpeg_versions.feature_assignments,
            "resolved": ffmpeg_resolved,
            "capabilities": {
                "loaded": self.state.capabilities.is_some(),
                "error": self.state.capabilities_error,
                "probing": self.state.capabilities_probing,
                "disabled_reason": self.state.capabilities_disabled_reason(),
            },
            "scan": {
                "scanning": self.state.ffmpeg_versions.scanning,
                "error": self.state.ffmpeg_versions.error,
                "entries": self.state.ffmpeg_versions.entries.iter().map(|entry| json!({
                    "folder": entry.folder,
                    "group": format!("{:?}", entry.group),
                    "version": entry.version,
                    "available": entry.available,
                    "components": entry.components.iter().map(|component| component.base_name()).collect::<Vec<_>>(),
                })).collect::<Vec<_>>(),
            },
            "selected": self.state.ffmpeg_versions.selected,
            "path_input": self.state.ffmpeg_versions.path_input,
        });
        let snapshot_json = json!({
            "page": route,
            "route": route,
            "view": view,
            "auth": {
                "session_checked": auth.session_checked,
                "authenticated": auth.authenticated,
                "login_in_flight": auth.login_in_flight,
                "error": auth.auth_error,
            },
            "sse_status": status.sse_status.code(),
            "sse_events": status.sse_events,
            "notices": notices,
            "pending": pending.as_pairs(),
            "queue_summary": {
                "loaded": self.queue.is_loaded(),
                "count": self.queue.task_count(),
                "running_or_paused": running_or_paused,
                "error": self.queue.last_error(),
            },
            // Detailed queue/log state for real UI assertions (actions,
            // rename/apply-preset, log window SSE resync, restart).
            "queue": queue_e2e_json(&snapshot),
            "error_dialog": self.state.error_dialog.as_ref().map(|dialog| json!({
                "title": dialog.title,
                "message": dialog.message,
                "confirm_text": dialog.confirm_text,
                "task_id": dialog.task_id,
            })),
            "settings_revision": settings_revision,
            // server settings baseline state for settings-page smoke
            // assertions (server queue/behavior values + browser-local UI prefs).
            "settings": {
                "revision": settings_revision.clone(),
                "ui": settings_ui,
                "queue": settings_queue,
                "behavior": settings_behavior,
            },
            // FFmpeg version/feature/capability state (no-mount + mount scenarios).
            "ffmpeg": ffmpeg_state,
            // tools host state (capabilities/probes/run trackers).
            "tools": crate::tools::state_for_e2e(),
            "player": {
                "installed": player.is_some(),
                "status": player.map(|player| format!("{:?}", player.status().state)),
            },
            // probe page structured state (loading/error/formatted JSON).
            "probe": crate::probe::state_for_e2e(),
            // monitor polling/mapping/pause state + benchmark run state.
            "monitor": crate::monitor::state_for_e2e(),
            "benchmark": crate::benchmark::state_for_e2e(&self.state.benchmark),
            "ports": {
                "browser_ops": remote::browser::browser_ops().is_some(),
                "queue_bridge": true,
                "settings": remote::settings::settings_backend().is_some(),
                "ffmpeg": remote::ffmpeg::ffmpeg_backend().is_some(),
                "files": remote::files::file_source().is_some(),
                "presets": remote::presets::preset_backend().is_some(),
                "probe": remote::probe::probe_backend().is_some(),
                "monitor": remote::monitor::monitor_backend().is_some(),
                "benchmark": remote::benchmark::benchmark_backend().is_some(),
                "player": remote::player::html_player().is_some(),
            },
            // file-picker remote state (prepare page picker) for e2e assertions.
            "file_picker": self.state.file_picker.as_ref().map(|picker| {
                json!({
                    "owner": format!("{:?}", self.state.file_picker_owner),
                    "remote": picker.is_remote(),
                    "loading": picker.is_loading(),
                    "current_dir": picker.current_dir().to_string_lossy(),
                    "error": picker.error(),
                    "entries": picker.entries().iter().map(|entry| entry.name.clone()).collect::<Vec<_>>(),
                    "selected": picker.selected_paths().iter().map(|path| path.to_string_lossy().into_owned()).collect::<Vec<_>>(),
                    "save_mode": picker.is_save_mode(),
                    "confirm_enabled": picker.confirm_enabled(),
                })
            }),
            // Prepared file names and real media-root sizes only.
            // The Web prepare page keeps the native toolbar+table+hint layout; no
            // preset picker/auto-start/result-row state is exposed.
            "prepare": {
                "files": self
                    .state
                    .prepared_files
                    .iter()
                    .map(|file| file.name.clone())
                    .collect::<Vec<_>>(),
                "files_detail": self
                    .state
                    .prepared_files
                    .iter()
                    .map(|file| json!({
                        "name": file.name,
                        "path": file.path.to_string_lossy(),
                        "size": file.size_bytes,
                    }))
                    .collect::<Vec<_>>(),
            },
            // parameter-panel previews/edits and crop clip-preview state.
            "param": {
                "page": format!("{:?}", self.state.param_page),
                "modified": self.state.preset_modified,
                "selected_preset": self.state.selected_preset_name,
                "preset": {
                    "output_container": self.state.preset.output_container,
                    "output_location": self.state.preset.output_location,
                    "output_location_structure_root": self.state.preset.output_location_structure_root,
                    "video_encoder_codec": self.state.preset.video_encoder_codec,
                    "video_resolution_crop_params": self.state.preset.video_resolution_crop_params,
                    "subtitle_fonts_dir": self.state.preset.subtitle_fonts_dir,
                    "stream_video_map": self.state.preset.stream_video_map,
                    "stream_audio_map": self.state.preset.stream_audio_map,
                    "stream_subtitle_map": self.state.preset.stream_subtitle_map,
                    "extra_save_output_location": self.state.preset.extra_save_output_location,
                },
                "overview": ffmpegfreeui_rs_ui::pages::preset_panel::preset_overview_lines(
                    &self.state.preset
                )
                .iter()
                .map(|line| line.text.clone())
                .collect::<Vec<_>>(),
                "command": ffmpegfreeui_rs_ui::pages::preset_panel::preset_command_preview(
                    &self.state.preset
                ),
                "crop": crop_preview_json(&ctx),
                "stream_selector": stream_selector_summary(&self.state),
            },
            "preset_manager": {
                "source": format!("{:?}", self.state.preset_source),
                "selected": self.state.selected_preset_name,
                "name_input": self.state.preset_name_input,
                "list": self
                    .state
                    .preset_list
                    .iter()
                    .map(|entry| entry.name.clone())
                    .collect::<Vec<_>>(),
                "modified": self.state.preset_modified,
                "list_dirty": self.state.preset_list_dirty,
            },
            "pixels_per_point": ctx.pixels_per_point(),
        });
        crate::e2e::set_state(snapshot_json.to_string());
    }
}

/// Serialize the queue UI snapshot and subscribed log caches for e2e
/// assertions (e2e builds only).
#[cfg(feature = "e2e")]
fn queue_e2e_json(snapshot: &ffmpegfreeui_rs_ui::pages::queue::QueueUiSnapshot) -> Value {
    use ffmpegfreeui_rs_ui::pages::queue::{QueueFailureUi, QueueLogLevel, QueueTaskState};
    let task_state = |state: QueueTaskState| match state {
        QueueTaskState::Pending => "pending",
        QueueTaskState::Running => "running",
        QueueTaskState::Paused => "paused",
        QueueTaskState::Completed => "completed",
        QueueTaskState::Stopped => "stopped",
        QueueTaskState::Error => "error",
    };
    let log_level = |level: QueueLogLevel| match level {
        QueueLogLevel::System => "system",
        QueueLogLevel::Output => "output",
        QueueLogLevel::Progress => "progress",
        QueueLogLevel::Error => "error",
    };
    let tasks: Vec<Value> = snapshot
        .tasks
        .iter()
        .map(|task| {
            json!({
                "id": task.id,
                "name": task.name,
                "state": task_state(task.state),
                "progress": task.progress,
                "auto_start": task.auto_start,
                "can_start": task.can_start,
                "can_pause": task.can_pause,
                "can_resume": task.can_resume,
                "can_stop": task.can_stop,
                "can_remove": task.can_remove,
                "can_reset": task.can_reset,
                "input_path": snapshot.input_paths.get(&task.id),
                "output_path": task.output_path,
                "latest_log": task.latest_log,
                "log_is_error": task.log_is_error,
                "progress_text": snapshot.progress_texts.get(&task.id),
                "command_line": task.command_line,
                "failure": task.failure.as_ref().map(|failure| match failure {
                    QueueFailureUi::SpawnFailed => json!({"kind": "spawn_failed"}),
                    QueueFailureUi::StageExit {
                        exit_code,
                        advice,
                        key_log,
                        stage_display,
                        is_probe,
                    } => json!({
                        "kind": "stage_exit",
                        "exit_code": exit_code,
                        "advice": advice,
                        "key_log": key_log,
                        "stage_display": stage_display,
                        "is_probe": is_probe,
                    }),
                }),
            })
        })
        .collect();
    let stats = snapshot.effective_stats();
    let mut logs = serde_json::Map::new();
    for (task_id, log) in &snapshot.logs {
        let entries: Vec<Value> = log
            .entries
            .iter()
            .map(|entry| {
                json!({
                    "text": entry.text,
                    "stage": entry.stage,
                    "level": log_level(entry.level),
                    "is_error": entry.is_error,
                })
            })
            .collect();
        logs.insert(
            task_id.clone(),
            json!({
                "task_id": log.task_id,
                "line_count": entries.len(),
                "entries": entries,
            }),
        );
    }
    json!({
        "tasks": tasks,
        "stats": {
            "total": stats.total,
            "pending": stats.pending,
            "running": stats.running,
            "paused": stats.paused,
            "completed": stats.completed,
            "stopped": stats.stopped,
            "error": stats.error,
        },
        "logs": logs,
    })
}

/// Serialize the crop dialog's remote clip-preview snapshot (e2e).
#[cfg(feature = "e2e")]
fn crop_preview_json(ctx: &egui::Context) -> Value {
    use ffmpegfreeui_rs_ui::pages::preset_panel::filters_dialogs::crop::preview_snapshot;
    let snapshot = preview_snapshot(ctx);
    json!({
        "loading": snapshot.loading,
        "has_image": snapshot.has_image,
        "width": snapshot.width,
        "height": snapshot.height,
        "error": snapshot.error,
        "source": snapshot.source,
        "timestamp": snapshot.timestamp,
    })
}

/// Summarize the visual stream selector state for e2e assertions.
#[cfg(feature = "e2e")]
fn stream_selector_summary(state: &ffmpegfreeui_rs_ui::state::AppState) -> Value {
    use ffmpegfreeui_rs_ui::pages::preset_panel::stream_selector::StreamProbeSnapshot;
    let snapshot = state.stream_selector.snapshot();
    let (status, video, audio, subtitle) = match &snapshot {
        StreamProbeSnapshot::Idle => ("idle".to_owned(), 0, 0, 0),
        StreamProbeSnapshot::Loading => ("loading".to_owned(), 0, 0, 0),
        StreamProbeSnapshot::Ready(data) => (
            "ready".to_owned(),
            data.video.len(),
            data.audio.len(),
            data.subtitle.len(),
        ),
        StreamProbeSnapshot::EmptyOutput => ("empty_output".to_owned(), 0, 0, 0),
        StreamProbeSnapshot::Error(message) => (format!("error: {message}"), 0, 0, 0),
        StreamProbeSnapshot::Cancelled => ("cancelled".to_owned(), 0, 0, 0),
    };
    json!({
        "open": state.stream_selector.open,
        "status": status,
        "video": video,
        "audio": audio,
        "subtitle": subtitle,
    })
}

impl eframe::App for WebApp {
    fn as_any_mut(&mut self) -> Option<&mut dyn std::any::Any> {
        Some(&mut *self)
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();

        // E2E: rebuild the visible control anchors each frame.
        #[cfg(feature = "e2e")]
        ffmpegfreeui_rs_ui::e2e::clear();

        self.drain_ui_events();
        // FFmpeg version page visibility: entering starts a server scan,
        // leaving cancels the page scan state (generation/cancel state machine
        // is shared with the native app).
        let version_manager_visible = self.web.is_authenticated() && self.ffmpeg_page_visible();
        if let Some(command) = self
            .state
            .sync_ffmpeg_versions_visibility(version_manager_visible)
        {
            let _ = self.cmd_tx.send(command);
        }
        self.drain_commands();
        self.drain_settings_events();
        self.drain_ffmpeg_events();
        self.state.expire_batch_add_pending();
        self.sync_ui_prefs();
        // beforeunload guard only while unsaved preset edits exist
        // (no-op unless BrowserOps is installed; fires on transitions).
        remote::browser::sync_dirty_guard(self.state.preset_modified);
        self.sync_theme(&ctx);

        let auth = self.web.auth_view();
        if self.was_authenticated && !auth.authenticated {
            // Explicit logout (top-bar button) and 401 expiry share the same
            // local cleanup mechanics but differ in the plan: 401 keeps the
            // AppState/page and queue cache so the user can resume; logout
            // resets the page and keeps only the queue cache (server queue
            // keeps running in both cases).
            let end = if self.logout_requested {
                SessionEnd::Logout
            } else {
                SessionEnd::Unauthorized
            };
            self.logout_requested = false;
            let cleanup = session_cleanup(end);
            self.apply_session_cleanup(cleanup);
        } else if self.logout_requested && !auth.authenticated {
            self.logout_requested = false;
        }
        self.was_authenticated = auth.authenticated;

        self.sync_monitor_activation(&auth);
        self.sync_benchmark_activation(&auth);
        self.open_or_close_sse(&ctx);
        self.maybe_spawn_periodic_refresh(&ctx);

        let theme = self.state.theme;
        let status = self.web.status_view();
        self.background.ensure_textures(&ctx);
        self.background.paint(ui, &theme);

        let view = shell_view(&auth);
        if view != ShellView::App {
            pages::preset_panel::manager::reset_transient_state(&ctx);
        }
        // 注入共享 Web 壳视图模型；ui-web 只负责把会话状态映射过去。
        match shared_shell_view(view) {
            web::WebShellView::Checking => web::show_checking(ui, &theme),
            web::WebShellView::Login => {
                let submit = web::show_login_page(
                    ui,
                    &theme,
                    &mut self.password,
                    auth.login_in_flight,
                    auth.auth_error.as_deref(),
                );
                if submit && !auth.login_in_flight {
                    let password = std::mem::take(&mut self.password);
                    spawn_local(do_login(
                        Arc::clone(&self.web),
                        Arc::clone(&self.queue),
                        ctx.clone(),
                        password,
                    ));
                }
            }
            web::WebShellView::App => {
                if let Some(backend) = remote::presets::preset_backend() {
                    pages::preset_panel::manager::apply_preset_events(
                        &mut self.state,
                        &ctx,
                        backend.as_ref(),
                    );
                }
                let running_or_paused =
                    pages::queue::running_or_paused_count(&self.queue.snapshot_shared().tasks);
                let topbar = web_topbar_status(&status);
                let actions = web::show_app(
                    ui,
                    &mut self.state,
                    &self.cmd_tx,
                    &topbar,
                    running_or_paused,
                );
                if actions.refresh {
                    self.last_periodic_refresh = ui.ctx().input(|input| input.time);
                    spawn_local(load_all(Arc::clone(&self.web), ctx.clone(), true));
                    request_initial_data();
                    self.queue.refresh_snapshot();
                }
                if actions.reconnect {
                    self.close_sse();
                    self.open_or_close_sse(&ctx);
                }
                if actions.logout {
                    self.logout_requested = true;
                    spawn_local(do_logout(Arc::clone(&self.web), ctx.clone()));
                }
            }
        }
        self.show_overlays(&ctx, view);
        self.sync_document(&auth);
        #[cfg(feature = "e2e")]
        self.update_e2e_state(&ctx, &auth, &status);

        ctx.request_repaint_after(Duration::from_millis(250));
    }
}

// ---------------------------------------------------------------------------
// Session / status tasks
// ---------------------------------------------------------------------------

/// Map browser status into the shared Web shell's top-bar view model.
fn web_topbar_status(status: &WebStatus) -> web::WebTopbarStatus {
    web::WebTopbarStatus {
        health: status.health.clone(),
        health_error: status
            .health_error
            .as_deref()
            .map(|error| api::truncate(error, 40)),
        sse_status: status.sse_status.label().to_owned(),
        sse_events: status.sse_events,
        refresh_in_flight: status.refresh_in_flight,
    }
}

/// Map the session model's view into the shared Web shell view enum.
fn shared_shell_view(view: ShellView) -> web::WebShellView {
    match view {
        ShellView::Checking => web::WebShellView::Checking,
        ShellView::Login => web::WebShellView::Login,
        ShellView::App => web::WebShellView::App,
    }
}

fn notice_level(level: UiNoticeLevel) -> NotificationLevel {
    match level {
        UiNoticeLevel::Info => NotificationLevel::Info,
        UiNoticeLevel::Warning => NotificationLevel::Warning,
        UiNoticeLevel::Error => NotificationLevel::Error,
    }
}

/// Request initial data from ports installed by later adapter tasks. Called at
/// startup/login/refresh so those tasks do not need to modify the shell.
fn request_initial_data() {
    if let Some(backend) = remote::settings::settings_backend() {
        backend.request_initial();
    }
    if let Some(backend) = remote::ffmpeg::ffmpeg_backend() {
        backend.request_state();
        backend.request_capabilities(FfmpegFeature::PrimaryEncode, 0);
    }
    // refresh `/tools/capabilities` (VMAF models/HDR/CUDA) after
    // login/refresh; `refresh_vmaf_models` invalidates + re-requests.
    if let Some(host) = pages::tools::host() {
        host.refresh_vmaf_models();
    }
}

/// Initial `/auth/session` check, then status + queue refresh.
async fn check_session(web: Arc<WebState>, queue: Arc<QueueBridgeHttp>, ctx: egui::Context) {
    match api::request(&web, "GET", api::AUTH_SESSION, None).await {
        Ok(response) if response.is_success() => match response.json::<SessionResponse>() {
            Ok(session) => match session.csrf_token.filter(|token| !token.is_empty()) {
                Some(csrf) => web.set_authenticated(csrf),
                None => web.clear_session(Some("会话响应缺少 csrf_token".to_owned())),
            },
            Err(error) => web.clear_session(Some(error)),
        },
        Ok(response) if response.status == 401 => web.clear_session(None),
        Ok(response) => web.clear_session(Some(response.error_message())),
        Err(error) => web.clear_session(Some(error)),
    }
    load_all(Arc::clone(&web), ctx.clone(), true).await;
    request_initial_data();
    if web.is_authenticated() {
        queue.refresh_snapshot();
    }
    ctx.request_repaint();
}

/// Password login (`POST /auth/login`), then status + queue refresh.
async fn do_login(
    web: Arc<WebState>,
    queue: Arc<QueueBridgeHttp>,
    ctx: egui::Context,
    password: String,
) {
    let auth = web.auth_view();
    if auth.login_in_flight {
        return;
    }
    web.update_auth(|auth| {
        auth.login_in_flight = true;
        auth.auth_error = None;
    });
    let body = json!({ "password": password }).to_string();
    let mut logged_in = false;
    match api::request(&web, "POST", api::AUTH_LOGIN, Some(&body)).await {
        Ok(response) if response.is_success() => match response.json::<SessionResponse>() {
            Ok(session) => match session.csrf_token.filter(|token| !token.is_empty()) {
                Some(csrf) => {
                    web.set_authenticated(csrf);
                    logged_in = true;
                }
                None => web.update_auth(|auth| {
                    auth.login_in_flight = false;
                    auth.session_checked = true;
                    auth.auth_error = Some("登录响应缺少 csrf_token".to_owned());
                }),
            },
            Err(error) => web.update_auth(|auth| {
                auth.login_in_flight = false;
                auth.session_checked = true;
                auth.auth_error = Some(error);
            }),
        },
        Ok(response) => {
            // 401 invalid_credentials / 429 rate_limited arrive with Chinese server
            // messages (e.g. 「密码错误」「请求过于频繁，请稍后重试」).
            let message = response.error_message();
            web.update_auth(|auth| {
                auth.login_in_flight = false;
                auth.session_checked = true;
                auth.auth_error = Some(message);
            });
        }
        Err(error) => web.update_auth(|auth| {
            auth.login_in_flight = false;
            auth.session_checked = true;
            auth.auth_error = Some(error);
        }),
    }
    ctx.request_repaint();
    if logged_in {
        load_all(Arc::clone(&web), ctx.clone(), true).await;
        request_initial_data();
        queue.refresh_snapshot();
        ctx.request_repaint();
    }
}

/// Session logout: `POST /auth/logout` then clear only the browser session. The
/// service/queue keep running server-side; the SSE cleanup happens in the shell
/// transition (close stream + listeners, DOM player, client queue cache).
async fn do_logout(web: Arc<WebState>, ctx: egui::Context) {
    let _ = api::request(&web, "POST", api::AUTH_LOGOUT, Some("{}")).await;
    web.clear_session(None);
    ctx.request_repaint();
}

/// Refresh public health and (for full refreshes, while authenticated) files
/// roots/about. FFmpeg state/scan/capabilities are loaded through
/// `FfmpegBackend`, never by direct fetches here.
async fn load_all(web: Arc<WebState>, ctx: egui::Context, full: bool) {
    if !web.try_begin_refresh() {
        return;
    }

    match api::request(&web, "GET", api::HEALTHZ, None).await {
        Ok(response) if response.is_success() => {
            let value = response.value();
            let status_text = value["status"].as_str().unwrap_or("ok");
            let version = value["version"].as_str().unwrap_or("?");
            web.update_status(|status| {
                status.health = Some(format!("{status_text} v{version}"));
                status.health_error = None;
            });
        }
        Ok(response) => {
            let message = response.error_message();
            web.update_status(|status| status.health_error = Some(message));
        }
        Err(error) => web.update_status(|status| status.health_error = Some(error)),
    }

    if full && web.is_authenticated() {
        let epoch = web.auth_epoch();
        let mut fs_roots: Option<Vec<String>> = None;
        let mut about: Option<Value> = None;
        let mut applied_meta = false;

        'meta: {
            // GET /fs/roots -> {roots:[..]}
            match api::request(&web, "GET", api::FS_ROOTS, None).await {
                Ok(response) if response.is_success() => {
                    fs_roots = Some(
                        response.value()["roots"]
                            .as_array()
                            .map(|items| {
                                items
                                    .iter()
                                    .filter_map(Value::as_str)
                                    .map(str::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default(),
                    );
                    applied_meta = true;
                }
                Ok(response) if response.status == 401 => break 'meta,
                Ok(_) | Err(_) => {}
            }

            // GET /about
            match api::request(&web, "GET", api::ABOUT, None).await {
                Ok(response) if response.is_success() => {
                    about = Some(response.value());
                    applied_meta = true;
                }
                Ok(response) if response.status == 401 => break 'meta,
                Ok(_) | Err(_) => {}
            }
        }

        if web.is_authenticated() && web.auth_epoch() == epoch {
            web.update_status(|status| {
                if let Some(roots) = fs_roots {
                    status.fs_roots = roots;
                }
                if let Some(about) = about {
                    status.about = Some(about);
                }
                if applied_meta {
                    status.meta_generation = status.meta_generation.wrapping_add(1);
                }
            });
        }
    }

    web.end_refresh();
    ctx.request_repaint();
}

// ---------------------------------------------------------------------------
// Helpers (route + UI prefs)
// ---------------------------------------------------------------------------

/// Current page route (`page` or `page/subpage` for pages with secondary nav).
fn current_route(state: &AppState) -> String {
    match state.page {
        Page::Settings => route_for("settings", Some(state.settings_page.id())),
        Page::ParameterPanel => route_for("preset-panel", Some(state.param_page.id())),
        Page::Tools => route_for("tools", Some(state.tools_page.id())),
        page => route_for(page.id(), None),
    }
}

/// Whether the browser tab is visible (`document.visibilityState === "visible"`).
///
/// Uses `Reflect` so the fixed web-sys feature set does not need the
/// `VisibilityState` binding; when unavailable the tab is treated as visible.
fn document_visible() -> bool {
    let Some(window) = web_sys::window() else {
        return true;
    };
    let Some(document) = window.document() else {
        return true;
    };
    js_sys::Reflect::get(&document, &JsValue::from_str("visibilityState"))
        .ok()
        .and_then(|value| value.as_string())
        .is_none_or(|state| state == "visible")
}

/// Serialized Web-only UI preferences for localStorage.
fn ui_prefs_json(state: &AppState) -> String {
    remote::settings::UiSettings {
        theme: state.settings.ui.theme,
        scale: state.settings.ui.scale,
        font: state.settings.ui.font.clone(),
        animations: state.settings.ui.animations,
    }
    .to_json()
}
