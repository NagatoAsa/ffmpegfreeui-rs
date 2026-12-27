//! HTTP/SSE implementation of the existing `QueueBridge` port (wasm-only).
//!
//! All queue state transitions and DTO/command mapping live in the pure,
//! native-tested [`crate::core::queue`] model; this module owns only transport:
//! - snapshots: `GET /queue` + SSE `snapshot`/`task`/`progress`;
//! - commands: `QueueUiCommand` -> REST via `QueueCache::command_to_request`
//!   (`POST /queue/actions`, `PUT /queue/order`, `PATCH /tasks/{id}`,
//!   `POST /queue/files`, `PUT /queue/recovery`);
//! - logs: `POST`/`DELETE /tasks/{id}/log`, SSE `log`, incremental
//!   `GET /tasks/{id}/log?after_seq=` on gaps and `resync`;
//! - batch results: server `request_id` correlation with the UI pending id;
//! - errors/notices: SSE `task_failed`/`error`/`notice`/`batch` and HTTP
//!   failures are pushed into the existing `AppUiEvent` sink;
//! - `set_self_recovery` -> `PUT /queue/recovery` (settings revision when the
//!   settings backend is installed, otherwise `GET /queue/recovery`);
//! - `reload_settings` -> refresh the queue snapshot; `save_queue_before_quit`
//!   is a no-op (the browser shell has no quit flow).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use ffmpegfreeui_rs_ui::events::{AppUiEvent, QueueBatchOrigin, UiNoticeLevel};
use ffmpegfreeui_rs_ui::pages::queue::{
    QueueBatchAddRequest, QueueBridge, QueueUiCommand, QueueUiSnapshot,
};
use ffmpegfreeui_rs_ui::pages::queue_log;
use ffmpegfreeui_rs_ui::remote;
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, WebState};
use crate::core::queue::{
    BatchSink, HttpRequest, PendingBatch, QueueCache, QueueFilesResponse, QueueRecoveryDto,
    QueueSnapshotDto, add_preset_files_request, batch_failure_events, parse_queue_response,
    parse_task_detail, parse_task_log, recovery_get_request, self_recovery_request,
    snapshot_request, task_log_after_seq_path, task_path,
};
use crate::core::session::{LogRefetch, ResyncPlan};

/// Per-session queue bridge backed by the remote API.
pub struct QueueBridgeHttp {
    web: Arc<WebState>,
    model: Arc<Mutex<QueueCache>>,
    snapshot_in_flight: Arc<AtomicBool>,
}

impl QueueBridgeHttp {
    /// Create a bridge bound to the shared browser state.
    #[must_use]
    pub fn new(web: Arc<WebState>) -> Self {
        Self {
            web,
            model: Arc::new(Mutex::new(QueueCache::new())),
            snapshot_in_flight: Arc::new(AtomicBool::new(false)),
        }
    }

    fn lock_model(&self) -> std::sync::MutexGuard<'_, QueueCache> {
        self.model
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Clear all client queue state (logout/session expiry). Server-side log
    /// subscriptions are already dropped by logout/session cleanup.
    pub fn reset(&self) {
        self.lock_model().reset();
        // The UI log window lives in egui temporary page state; bump the log
        // session generation so open log tabs clear `load_requested`/stale rows
        // and re-subscribe after the next login.
        queue_log::invalidate_session_log_state();
    }

    /// Clear the client-side log subscriptions/cache while keeping the cached
    /// queue snapshot. Used on session end when the queue cache is kept (e.g.
    /// explicit logout); the server session itself ends the subscriptions.
    pub fn clear_log_subscriptions(&self) {
        self.lock_model().clear_log_subscriptions();
        // Logout/401 drops server subscriptions: tell the queue page to reset
        // per-tab load markers so re-login re-POSTs `/tasks/{id}/log`.
        queue_log::invalidate_session_log_state();
    }

    /// Current UI snapshot shared with the queue page.
    #[must_use]
    pub fn snapshot_shared(&self) -> Arc<QueueUiSnapshot> {
        self.lock_model().snapshot_shared()
    }

    /// Number of tasks currently known to the browser.
    #[must_use]
    #[cfg_attr(not(feature = "e2e"), allow(dead_code))]
    pub fn task_count(&self) -> usize {
        self.lock_model().task_count()
    }

    /// Last snapshot error (if any).
    #[must_use]
    #[cfg_attr(not(feature = "e2e"), allow(dead_code))]
    pub fn last_error(&self) -> Option<String> {
        self.lock_model().last_error()
    }

    /// Whether at least one queue snapshot was applied.
    #[must_use]
    #[cfg_attr(not(feature = "e2e"), allow(dead_code))]
    pub fn is_loaded(&self) -> bool {
        self.lock_model().is_loaded()
    }

    /// Active log count (diagnostics).
    #[must_use]
    #[allow(dead_code)]
    pub fn active_log_count(&self) -> usize {
        self.lock_model().active_log_count()
    }

    /// Whether auto-start is enabled on the server.
    #[must_use]
    #[allow(dead_code)]
    pub fn auto_start(&self) -> bool {
        self.lock_model().auto_start()
    }

    /// Server concurrency setting.
    #[must_use]
    #[allow(dead_code)]
    pub fn concurrency(&self) -> u32 {
        self.lock_model().concurrency()
    }

    /// Fetch `GET /queue` and update the snapshot (no-op when unauthenticated or
    /// a refresh is already in flight).
    pub fn refresh_snapshot(&self) {
        if !self.web.is_authenticated() {
            return;
        }
        if self.snapshot_in_flight.swap(true, Ordering::AcqRel) {
            return;
        }
        self.lock_model().begin_refresh();
        let start_seq = self.lock_model().event_seq();
        let web = Arc::clone(&self.web);
        let model = Arc::clone(&self.model);
        let flag = Arc::clone(&self.snapshot_in_flight);
        spawn_local(async move {
            let epoch = web.auth_epoch();
            let result = fetch_snapshot(&web).await;
            if web.is_authenticated() && web.auth_epoch() == epoch {
                let mut cache = model
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                match result {
                    Ok(snapshot) => cache.apply_snapshot_after_events(snapshot, start_seq),
                    Err(message) => cache.record_snapshot_error(message),
                }
            }
            flag.store(false, Ordering::Release);
        });
    }

    /// Entry point for SSE events (called by the shell's EventSource callbacks).
    pub fn handle_sse_event(&self, event_name: &str, data: &str) {
        if !self.web.is_authenticated() {
            return;
        }
        let outcome = self.lock_model().apply_sse_event(event_name, data);
        for error in outcome.errors {
            log::warn!("SSE {event_name}: {error}");
        }
        for event in outcome.events {
            self.web.push_event(event);
        }
        if !outcome.resync.is_empty() {
            let web = Arc::clone(&self.web);
            let model = Arc::clone(&self.model);
            spawn_local(async move { resync_all(&web, &model, outcome.resync).await });
        }
    }

    fn ensure_authenticated(&self, action: &str) -> bool {
        if self.web.is_authenticated() {
            true
        } else {
            self.web.push_event(AppUiEvent::Notice {
                level: UiNoticeLevel::Warning,
                text: format!("请先登录后再{action}"),
            });
            false
        }
    }

    /// Execute one mapped REST request. `PATCH /tasks/{id}` responses are task
    /// DTOs and are merged into the cache right away; errors notify and refetch.
    fn spawn_request(&self, request: HttpRequest, context: &'static str) {
        if !self.ensure_authenticated(context) {
            return;
        }
        let web = Arc::clone(&self.web);
        let model = Arc::clone(&self.model);
        spawn_local(async move {
            let headers: Vec<(&str, &str)> = request
                .if_match
                .iter()
                .map(|value| ("If-Match", value.as_str()))
                .collect();
            let result = api::request_with_headers(
                &web,
                request.method,
                &request.path,
                request.body.as_deref(),
                &headers,
            )
            .await;
            if !web.is_authenticated() {
                return;
            }
            match result {
                Ok(response) if response.is_success() => {
                    if request.method == "PATCH" {
                        let outcome = model
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .apply_sse_event("task", &response.text);
                        for event in outcome.events {
                            web.push_event(event);
                        }
                    }
                }
                Ok(response) => {
                    report_action_error(&web, context, response.error_message());
                    refresh_snapshot_after_error(&web, &model).await;
                }
                Err(error) => {
                    report_action_error(&web, context, error);
                    refresh_snapshot_after_error(&web, &model).await;
                }
            }
        });
    }

    fn submit_batch(&self, request: QueueBatchAddRequest, sink: BatchSink) {
        if !self.ensure_authenticated("加入编码队列") {
            for event in batch_failure_events(&sink, "请先登录后再加入编码队列", None) {
                self.web.push_event(event);
            }
            return;
        }
        let pending = PendingBatch::from_request(&request, sink.clone());
        let http = add_preset_files_request(&request);
        let first_input = request.paths.first().cloned().unwrap_or_default();
        let web = Arc::clone(&self.web);
        let model = Arc::clone(&self.model);
        spawn_local(async move {
            let result = api::request(&web, http.method, &http.path, http.body.as_deref()).await;
            if !web.is_authenticated() {
                return;
            }
            match result {
                Ok(response) if response.is_success() => {
                    let server_id = match response.json::<QueueFilesResponse>() {
                        Ok(parsed) if parsed.request_id != 0 => parsed.request_id,
                        Ok(_) => {
                            for event in batch_failure_events(&sink, "未返回批次编号", None)
                            {
                                web.push_event(event);
                            }
                            return;
                        }
                        Err(error) => {
                            for event in batch_failure_events(&sink, &error, None) {
                                web.push_event(event);
                            }
                            return;
                        }
                    };
                    let events = model
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .register_batch_response(server_id, pending);
                    for event in events {
                        web.push_event(event);
                    }
                }
                Ok(response) => {
                    for event in
                        batch_failure_events(&sink, &response.error_message(), Some(&first_input))
                    {
                        web.push_event(event);
                    }
                }
                Err(error) => {
                    for event in batch_failure_events(&sink, &error, Some(&first_input)) {
                        web.push_event(event);
                    }
                }
            }
        });
    }

    fn request_log(&self, id: String) {
        if !self.ensure_authenticated("查看任务日志") {
            return;
        }
        // `RequestLog` is idempotent per the `QueueBridge` contract: repeated
        // opens of the same task must not raise the subscription refcount (the
        // UI snapshot may be throttled, so it can ask again for an open log).
        if self.lock_model().is_log_open(&id) {
            return;
        }
        let request = {
            let mut model = self.lock_model();
            if !model.subscribe_log(&id) {
                return;
            }
            model.mark_log_subscribing(&id);
            model
                .command_to_request(QueueUiCommand::RequestLog(id.clone()))
                .into_iter()
                .next()
        };
        let Some(request) = request else {
            self.lock_model().remove_log(&id);
            return;
        };
        let web = Arc::clone(&self.web);
        let model = Arc::clone(&self.model);
        spawn_local(async move {
            let result = api::request(&web, request.method, &request.path, None).await;
            if !web.is_authenticated() {
                let mut model = model
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                model.finish_log_subscribing(&id);
                model.remove_log(&id);
                return;
            }
            let parsed = match result {
                Ok(response) if response.is_success() => parse_task_log(&response.text),
                Ok(response) => Err(response.error_message()),
                Err(error) => Err(error),
            };
            let mut model = model
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            model.finish_log_subscribing(&id);
            match parsed {
                Ok(log) => model.apply_log_payload(&id, &log.entries, log.next_seq),
                Err(message) => {
                    model.remove_log(&id);
                    drop(model);
                    report_action_error(&web, "加载任务日志失败", message);
                }
            }
        });
    }

    fn close_log_task(&self, id: String) {
        let request = {
            let mut model = self.lock_model();
            if !model.unsubscribe_log(&id) {
                return;
            }
            model
                .command_to_request(QueueUiCommand::CloseLogTask(id.clone()))
                .into_iter()
                .next()
        };
        let Some(request) = request else {
            return;
        };
        if !self.web.is_authenticated() {
            return;
        }
        let web = Arc::clone(&self.web);
        spawn_local(async move {
            // The session may end while the request is in flight; the server
            // drops subscriptions with the session, so failures are diagnostic.
            if let Err(error) = api::request(&web, request.method, &request.path, None).await {
                log::warn!("unsubscribe log failed: {error}");
            }
        });
    }

    fn close_all_logs(&self) {
        let requests: Vec<HttpRequest> = {
            let mut model = self.lock_model();
            let ids = model.close_all_logs();
            ids.iter()
                .filter_map(|id| {
                    model
                        .command_to_request(QueueUiCommand::CloseLogTask(id.clone()))
                        .into_iter()
                        .next()
                })
                .collect()
        };
        if requests.is_empty() || !self.web.is_authenticated() {
            return;
        }
        let web = Arc::clone(&self.web);
        spawn_local(async move {
            for request in requests {
                if let Err(error) = api::request(&web, request.method, &request.path, None).await {
                    log::warn!("unsubscribe log failed: {error}");
                }
            }
        });
    }

    fn request_task_detail(&self, task_id: &str) {
        if !self.web.is_authenticated() {
            return;
        }
        if !self.lock_model().begin_task_detail(task_id) {
            return;
        }
        let task_id = task_id.to_owned();
        let web = Arc::clone(&self.web);
        let model = Arc::clone(&self.model);
        spawn_local(async move {
            let path = task_path(&task_id);
            let result = api::request(&web, "GET", &path, None).await;
            if !web.is_authenticated() {
                model
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .cancel_task_detail(&task_id);
                return;
            }
            let parsed = match result {
                Ok(response) if response.is_success() => parse_task_detail(&response.text),
                Ok(response) => Err(response.error_message()),
                Err(error) => Err(error),
            };
            match parsed {
                Ok(detail) => {
                    model
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .apply_task_detail(detail);
                }
                Err(message) => {
                    model
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner())
                        .cancel_task_detail(&task_id);
                    report_action_error(&web, "加载任务参数失败", message);
                }
            }
        });
    }

    fn set_self_recovery_request(&self, enabled: bool) {
        if !self.ensure_authenticated("设置编码队列自恢复") {
            return;
        }
        let revision = remote::settings::settings_backend().and_then(|backend| backend.revision());
        let web = Arc::clone(&self.web);
        spawn_local(async move {
            let revision = match revision {
                Some(revision) => Some(revision),
                None => {
                    // The settings backend supplies the revision;
                    // before it is installed, read it from the recovery endpoint.
                    let request = recovery_get_request();
                    let result = api::request(&web, request.method, &request.path, None).await;
                    match result {
                        Ok(response) if response.is_success() => {
                            match response.json::<QueueRecoveryDto>() {
                                Ok(recovery) if !recovery.revision.is_empty() => {
                                    Some(recovery.revision)
                                }
                                Ok(_) => {
                                    report_action_error(
                                        &web,
                                        ffmpegfreeui_rs_ui::components::notice::SAVE_QUEUE_RECOVERY_FAILED,
                                        "未返回设置修订号".to_owned(),
                                    );
                                    return;
                                }
                                Err(error) => {
                                    report_action_error(&web, "读取编码队列自恢复设置失败", error);
                                    return;
                                }
                            }
                        }
                        Ok(response) => {
                            report_action_error(
                                &web,
                                "读取编码队列自恢复设置失败",
                                response.error_message(),
                            );
                            return;
                        }
                        Err(error) => {
                            report_action_error(&web, "读取编码队列自恢复设置失败", error);
                            return;
                        }
                    }
                }
            };
            let request = self_recovery_request(enabled, revision.as_deref());
            let headers: Vec<(&str, &str)> = request
                .if_match
                .iter()
                .map(|value| ("If-Match", value.as_str()))
                .collect();
            let result = api::request_with_headers(
                &web,
                request.method,
                &request.path,
                request.body.as_deref(),
                &headers,
            )
            .await;
            if !web.is_authenticated() {
                return;
            }
            match result {
                Ok(response) if response.is_success() => {}
                Ok(response) => report_action_error(
                    &web,
                    ffmpegfreeui_rs_ui::components::notice::SAVE_QUEUE_RECOVERY_FAILED,
                    response.error_message(),
                ),
                Err(error) => report_action_error(
                    &web,
                    ffmpegfreeui_rs_ui::components::notice::SAVE_QUEUE_RECOVERY_FAILED,
                    error,
                ),
            }
        });
    }
}

impl QueueBridge for QueueBridgeHttp {
    fn snapshot(&self) -> QueueUiSnapshot {
        self.lock_model().snapshot()
    }

    fn snapshot_shared(&self) -> Arc<QueueUiSnapshot> {
        QueueBridgeHttp::snapshot_shared(self)
    }

    fn send(&self, command: QueueUiCommand) {
        match command {
            QueueUiCommand::AddFiles { paths } => {
                self.web.push_event(AppUiEvent::Notice {
                    level: UiNoticeLevel::Warning,
                    text: format!("请从媒体根选择文件（收到 {} 个路径）", paths.len()),
                });
            }
            QueueUiCommand::AddPresetFiles { paths, preset_json } => {
                let request =
                    QueueBatchAddRequest::new(paths, preset_json, QueueBatchOrigin::Queue, false)
                        .with_request_id(0);
                self.submit_batch(request, BatchSink::Direct);
            }
            QueueUiCommand::RequestLog(id) => self.request_log(id),
            QueueUiCommand::CloseLogTask(id) => self.close_log_task(id),
            QueueUiCommand::CloseLog => self.close_all_logs(),
            other => {
                let context = command_context(&other);
                let requests = self.lock_model().command_to_request(other);
                for request in requests {
                    self.spawn_request(request, context);
                }
            }
        }
    }

    fn add_preset_files(&self, request: QueueBatchAddRequest) {
        let sink = BatchSink::for_request(&request);
        self.submit_batch(request, sink);
    }

    fn set_self_recovery(&self, enabled: bool) {
        self.set_self_recovery_request(enabled);
    }

    fn reload_settings(&self, _settings: &ffmpegfreeui_rs_core::settings::Settings) {
        // The server applied the saved settings already; refresh the snapshot
        // so concurrency / auto-start follow GET /queue.
        self.refresh_snapshot();
    }

    fn request_task_detail(&self, task_id: &str) {
        QueueBridgeHttp::request_task_detail(self, task_id);
    }

    fn is_loaded(&self) -> bool {
        QueueBridgeHttp::is_loaded(self)
    }

    fn save_queue_before_quit(&self) -> Result<(), String> {
        // The browser shell has no quit flow; service lifecycle belongs to the
        // container manager. Queue persistence is server-side and continuous.
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Async helpers
// ---------------------------------------------------------------------------

async fn fetch_snapshot(web: &Arc<WebState>) -> Result<QueueSnapshotDto, String> {
    let request = snapshot_request();
    let response = api::request(web, request.method, &request.path, None).await?;
    if !response.is_success() {
        return Err(response.error_message());
    }
    parse_queue_response(&response.text)
}

/// Fetch + apply a snapshot outside the in-flight guard (used after an action
/// fails, to correct any stale UI state).
async fn refresh_snapshot_after_error(web: &Arc<WebState>, model: &Arc<Mutex<QueueCache>>) {
    if !web.is_authenticated() {
        return;
    }
    let start_seq = model
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .event_seq();
    if let Ok(snapshot) = fetch_snapshot(web).await {
        model
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .apply_snapshot_after_events(snapshot, start_seq);
    }
}

async fn resync_all(web: &Arc<WebState>, model: &Arc<Mutex<QueueCache>>, plan: ResyncPlan) {
    if !web.is_authenticated() {
        return;
    }
    if plan.fetch_snapshot {
        let start_seq = model
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .event_seq();
        if let Ok(snapshot) = fetch_snapshot(web).await {
            model
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .apply_snapshot_after_events(snapshot, start_seq);
        }
    }
    // Incremental after_seq resume for every open log (cursors planned by
    // `core::session::plan_resync` or the log-gap state machine in
    // `core::queue`). The server returns only seq > after_seq and advances
    // next_seq, matching the SSE `log` event contract.
    for LogRefetch { task_id, after_seq } in plan.log_requests {
        if !web.is_authenticated() {
            break;
        }
        let path = task_log_after_seq_path(&task_id, after_seq);
        if let Ok(response) = api::request(web, "GET", &path, None).await
            && response.is_success()
            && let Ok(log) = parse_task_log(&response.text)
        {
            model
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .apply_log_payload(&task_id, &log.entries, log.next_seq);
        }
    }
}

fn command_context(command: &QueueUiCommand) -> &'static str {
    match command {
        QueueUiCommand::Start(_) => "开始任务失败",
        QueueUiCommand::Pause(_) => "暂停任务失败",
        QueueUiCommand::Resume(_) => "恢复任务失败",
        QueueUiCommand::Stop(_) => "停止任务失败",
        QueueUiCommand::Remove(_) => "移除任务失败",
        QueueUiCommand::Reset(_) => "重置任务失败",
        QueueUiCommand::Reorder { .. } | QueueUiCommand::ReorderAll(_) => "调整队列顺序",
        QueueUiCommand::SetAutoStart { .. } => "设置任务自动开始",
        QueueUiCommand::Rename { .. } => "重命名任务",
        QueueUiCommand::ApplyPreset { .. } => "应用预设失败",
        QueueUiCommand::AddFiles { .. } | QueueUiCommand::AddPresetFiles { .. } => {
            "加入编码队列失败"
        }
        QueueUiCommand::RequestLog(_) => "加载任务日志失败",
        QueueUiCommand::CloseLogTask(_) | QueueUiCommand::CloseLog => "关闭任务日志失败",
    }
}

fn report_action_error(web: &WebState, context: &str, message: String) {
    if !web.is_authenticated() {
        return;
    }
    web.push_event(AppUiEvent::Notice {
        level: UiNoticeLevel::Error,
        text: format!("{context}：{}", api::truncate(&message, 240)),
    });
}
