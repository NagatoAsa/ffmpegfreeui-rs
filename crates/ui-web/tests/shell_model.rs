//! pure shell-model tests (native, no wasm): session expiry, logout,
//! SSE resync refetch, CSRF retry-once, deep-link routes and e2e state keys.

use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
use ffmpegfreeui_rs_ui::state::{AppState, Page};
use ffmpegfreeui_rs_ui_web::core::route::{page_from_search, page_query, route_for};
use ffmpegfreeui_rs_ui_web::core::session::{
    AuthState, E2E_STATE_KEYS, LogRefetch, OpenLogState, RequestOutcome, SSE_EVENT_NAMES,
    SessionEnd, ShellView, SseRoute, SseStatus, plan_resync, request_outcome, session_cleanup,
    shell_view, sse_effects, sse_route,
};

#[test]
fn session_401_moves_to_login_and_keeps_state() {
    let mut auth = AuthState::default();
    assert_eq!(shell_view(&auth), ShellView::Checking);

    auth.set_authenticated("csrf-token-1".to_owned());
    assert_eq!(shell_view(&auth), ShellView::App);
    let epoch = auth.auth_epoch();

    // An authenticated request hit 401: only the session expires; the shell
    // returns to the login page and keeps the app state for resuming.
    assert!(auth.mark_session_expired("GET /api/v1/queue"));
    assert_eq!(shell_view(&auth), ShellView::Login);
    assert!(!auth.authenticated);
    assert!(auth.session_checked);
    assert!(auth.csrf().is_none(), "CSRF token must be dropped on 401");
    assert!(
        auth.auth_error
            .as_deref()
            .is_some_and(|error| error.contains("会话已失效")),
        "401 should tell the user the session expired: {:?}",
        auth.auth_error
    );
    assert!(auth.auth_epoch() > epoch, "stale async work must be fenced");

    let cleanup = session_cleanup(SessionEnd::Unauthorized);
    assert!(
        !cleanup.reset_app_state,
        "401 must keep the AppState/page/drafts for resuming"
    );
    assert!(
        cleanup.clear_password,
        "401 clears the password input (a secret is not recoverable page state)"
    );
    assert!(cleanup.close_sse, "401 closes the SSE stream");
    assert!(cleanup.clear_log_subscriptions);
    assert!(
        cleanup.reset_queue_cache,
        "401 drops the stale client queue cache (server queue untouched)"
    );

    // Already-unauthenticated requests are not reported as a new expiry.
    assert!(!auth.mark_session_expired("GET /api/v1/queue"));
}

#[test]
fn logout_clears_session_keeps_queue() {
    let mut auth = AuthState::default();
    auth.set_authenticated("csrf-token-1".to_owned());
    let epoch = auth.auth_epoch();

    // Explicit logout: POST /auth/logout then clear the local session.
    auth.clear_session(None);
    assert_eq!(shell_view(&auth), ShellView::Login);
    assert!(!auth.authenticated);
    assert!(auth.session_checked);
    assert!(auth.csrf().is_none());
    assert!(auth.auth_error.is_none(), "logout is not an error");
    assert!(auth.auth_epoch() > epoch);

    let cleanup = session_cleanup(SessionEnd::Logout);
    assert!(cleanup.close_sse);
    assert!(cleanup.clear_log_subscriptions);
    assert!(cleanup.clear_password);
    assert!(
        !cleanup.reset_queue_cache,
        "logout only ends the browser session: the client queue cache is kept; \
         the server queue keeps running and the model has no stop action"
    );
    assert!(
        cleanup.reset_app_state,
        "explicit logout returns to a clean AppState/page for the next login"
    );
}

#[test]
fn sse_resync_triggers_refetch() {
    assert_eq!(sse_route("resync"), SseRoute::Resync);
    let effects = sse_effects("resync");
    assert!(effects.queue, "resync must refetch the queue/task snapshot");
    assert!(effects.open_logs, "resync must refetch every open task log");

    // Exercise `plan_resync`, which production
    // `QueueBridgeHttp::handle_sse_event` calls in its `Resync` arm: the plan
    // must refetch the snapshot and every open log at its real `after_seq`
    // cursor (`max(last cached seq, next_seq - 1)`), matching the queue
    // bridge's incremental log resume.
    let open_logs = vec![
        OpenLogState {
            task_id: "task-a".to_owned(),
            last_entry_seq: 12,
            next_seq: 10,
        },
        OpenLogState {
            task_id: "task-b".to_owned(),
            last_entry_seq: 0,
            next_seq: 8,
        },
        OpenLogState {
            task_id: "task-c".to_owned(),
            last_entry_seq: 5,
            next_seq: 0,
        },
    ];
    let plan = plan_resync("resync", &open_logs);
    assert!(
        plan.fetch_snapshot,
        "resync must refetch the queue/task snapshot"
    );
    assert_eq!(
        plan.log_requests,
        vec![
            LogRefetch {
                task_id: "task-a".to_owned(),
                after_seq: 12
            },
            LogRefetch {
                task_id: "task-b".to_owned(),
                after_seq: 7
            },
            LogRefetch {
                task_id: "task-c".to_owned(),
                after_seq: 5
            },
        ],
        "resync must resume every open log from its last known sequence"
    );
    // No open logs: the snapshot is still refetched, no log requests.
    let plan = plan_resync("resync", &[]);
    assert!(plan.fetch_snapshot && plan.log_requests.is_empty());

    // Only resync refetches; ordinary events are applied incrementally.
    for name in SSE_EVENT_NAMES {
        assert_ne!(
            sse_route(name),
            SseRoute::Unknown,
            "missing route for {name}"
        );
        if name != "resync" {
            let effects = sse_effects(name);
            assert!(
                !effects.queue && !effects.open_logs,
                "{name} must not refetch"
            );
            assert!(
                plan_resync(name, &open_logs).is_empty(),
                "{name} must not plan REST refetches"
            );
        }
    }
    assert_eq!(sse_route("unknown-event"), SseRoute::Unknown);
    assert_eq!(SSE_EVENT_NAMES.len(), 9);
    assert!(SSE_EVENT_NAMES.contains(&"resync"));
    assert!(SSE_EVENT_NAMES.contains(&"snapshot"));

    // SSE status labels never panic and expose a stable code for e2e.
    assert_eq!(SseStatus::Disconnected.code(), "disconnected");
    assert_eq!(SseStatus::Connecting.code(), "connecting");
    assert_eq!(SseStatus::Open.code(), "open");
    assert_eq!(SseStatus::Reconnecting.code(), "reconnecting");
    assert_eq!(SseStatus::Failed("boom".to_owned()).code(), "failed");
    assert_eq!(SseStatus::Open.label(), "open");
    assert!(
        SseStatus::Failed("boom".to_owned())
            .label()
            .contains("boom")
    );
}

#[test]
fn csrf_retry_once_on_csrf_failed() {
    let mut auth = AuthState::default();
    auth.set_authenticated("old-token".to_owned());

    // First 403 csrf_failed on a mutating authenticated request → refresh+retry.
    let first = request_outcome(
        403,
        Some("csrf_failed"),
        true,
        false,
        auth.is_authenticated(),
        false,
    );
    assert_eq!(first, RequestOutcome::RefreshCsrf);
    auth.replace_csrf("new-token".to_owned());
    assert_eq!(auth.csrf().as_deref(), Some("new-token"));

    // A second csrf_failed after the retry is final: exactly one retry.
    let retry = request_outcome(
        403,
        Some("csrf_failed"),
        true,
        false,
        auth.is_authenticated(),
        true,
    );
    assert_eq!(retry, RequestOutcome::Done);
    // CSRF refresh only applies to mutations; GET/HEAD never refresh.
    assert_eq!(
        request_outcome(403, Some("csrf_failed"), false, false, true, false),
        RequestOutcome::Done
    );
    // 401 on an authenticated non-auth request expires the local session.
    assert_eq!(
        request_outcome(401, Some("unauthenticated"), false, false, true, false),
        RequestOutcome::SessionExpired
    );
    // 401 from the login/logout routes is a normal response, not an expiry.
    assert_eq!(
        request_outcome(401, Some("invalid_credentials"), true, true, true, false),
        RequestOutcome::Done
    );
    // 401 before login is not reported as a new session expiry.
    assert_eq!(
        request_outcome(401, Some("unauthenticated"), false, false, false, false),
        RequestOutcome::Done
    );
}

#[test]
fn deep_link_routes_round_trip_param_subpages() {
    for route in [
        "start",
        "queue",
        "settings/ffmpeg-versions",
        "preset-panel/output",
        "tools/quality",
    ] {
        let query = page_query(route);
        assert_eq!(query, format!("?page={route}"));
        assert_eq!(page_from_search(&query).as_deref(), Some(route));
        assert_eq!(
            page_from_search(&format!("{query}&status=1")).as_deref(),
            Some(route)
        );
    }
    assert_eq!(page_from_search("?page="), None);
    assert_eq!(page_from_search(""), None);
    assert_eq!(
        route_for("settings", Some("ffmpeg-versions")),
        "settings/ffmpeg-versions"
    );
    assert_eq!(
        route_for("preset-panel", Some("output")),
        "preset-panel/output"
    );
    assert_eq!(route_for("tools", Some("quality")), "tools/quality");
    assert_eq!(route_for("queue", None), "queue");
    assert_eq!(route_for("queue", Some("ignored")), "queue");
    assert_eq!(route_for("settings", None), "settings");
    assert_eq!(route_for("tools", Some("")), "tools");
    // Web 不提供调试播放器：深链静默回退默认页（不导航、不提示、不报错）。
    let mut state = AppState::new(DataPaths::from_root("/web-data"), Settings::default());
    assert!(!state.apply_web_page_id("player"));
    assert_eq!(state.page, Page::Start, "?page=player 必须回退起始页");
    assert!(!state.apply_web_page_id("PLAYER"));
    assert!(!state.apply_web_page_id("player/extra"));
    assert_eq!(state.page, Page::Start);
    assert!(state.apply_web_page_id("queue"));
    assert_eq!(state.page, Page::Queue, "其它深链保持可用");
    // 桌面原生仍可进入调试播放器（共享解析不改桌面行为）。
    assert!(state.apply_page_id("player"));
    assert_eq!(state.page, Page::Player);
}

#[test]
fn e2e_state_exposes_required_keys() {
    for key in [
        "page",
        "auth",
        "sse_status",
        "notices",
        "pending",
        "queue_summary",
        "settings_revision",
        "tools",
        "probe",
        "monitor",
        "benchmark",
    ] {
        assert!(
            E2E_STATE_KEYS.contains(&key),
            "window.__ffmpegfreeuiE2E.state() must expose `{key}`"
        );
    }
    assert!(
        !E2E_STATE_KEYS.contains(&"player"),
        "WebUI 已移除调试播放器，e2e 状态不得再暴露 player"
    );
}
