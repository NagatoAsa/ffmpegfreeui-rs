//! Pure browser-shell session model (no wasm dependencies).
//!
//! The wasm shell (`crate::api::WebState`, `crate::shell::WebApp`) delegates its
//! auth/CSRF/SSE decisions to these types/functions so the transitions are
//! unit-tested natively. Nothing here performs I/O.

use std::collections::BTreeMap;

/// Browser session/auth state shared by the shell and the queue bridge.
#[derive(Debug, Clone, Default)]
pub struct AuthState {
    /// Initial `/auth/session` check completed.
    pub session_checked: bool,
    /// A session cookie is active and a CSRF token is available.
    pub authenticated: bool,
    /// CSRF token for mutating requests (never rendered/persisted).
    pub(crate) csrf_token: Option<String>,
    /// A login request is currently in flight.
    pub login_in_flight: bool,
    /// Last login/session error message.
    pub auth_error: Option<String>,
    /// Monotonic session epoch; async tasks captured under an older epoch must
    /// not publish stale data after logout/login/expiry.
    pub(crate) epoch: u64,
}

impl AuthState {
    /// Login/session check succeeded with a CSRF token.
    pub fn set_authenticated(&mut self, csrf: String) {
        self.session_checked = true;
        self.authenticated = true;
        self.csrf_token = Some(csrf);
        self.login_in_flight = false;
        self.auth_error = None;
        self.epoch = self.epoch.wrapping_add(1);
    }

    /// Explicit logout or initial unauthenticated state.
    pub fn clear_session(&mut self, error: Option<String>) {
        self.session_checked = true;
        self.authenticated = false;
        self.csrf_token = None;
        self.login_in_flight = false;
        self.auth_error = error;
        self.epoch = self.epoch.wrapping_add(1);
    }

    /// Authenticated request returned 401: expire the local session and tell
    /// the user once. Returns whether a session was actually active (so
    /// repeated 401s do not re-notify). The shell keeps `AppState` and the
    /// current page so the user can resume after logging in again.
    pub fn mark_session_expired(&mut self, context: &str) -> bool {
        if !self.authenticated {
            self.session_checked = true;
            return false;
        }
        self.session_checked = true;
        self.authenticated = false;
        self.csrf_token = None;
        self.login_in_flight = false;
        self.auth_error = Some(format!("会话已失效（{context}），请重新登录"));
        self.epoch = self.epoch.wrapping_add(1);
        true
    }

    /// Replace the CSRF token after a `csrf_failed` refresh; only while logged in.
    pub fn replace_csrf(&mut self, csrf: String) {
        if self.authenticated {
            self.csrf_token = Some(csrf);
        }
    }

    /// Current CSRF token, if any.
    #[must_use]
    pub fn csrf(&self) -> Option<String> {
        self.csrf_token.clone()
    }

    /// Whether a session is currently active.
    #[must_use]
    pub fn is_authenticated(&self) -> bool {
        self.authenticated
    }

    /// Session epoch captured by async work before it starts.
    #[must_use]
    pub fn auth_epoch(&self) -> u64 {
        self.epoch
    }
}

/// What the shell should render: a minimal session check, the login page only,
/// or the full authenticated app shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellView {
    /// `/auth/session` has not completed yet.
    Checking,
    /// Unauthenticated: only the login page is rendered (no top bar/sidebar).
    Login,
    /// Authenticated: top bar + navigation + page content.
    App,
}

/// Decide what the browser shell renders from the auth state.
#[must_use]
pub fn shell_view(auth: &AuthState) -> ShellView {
    if !auth.session_checked {
        ShellView::Checking
    } else if auth.authenticated {
        ShellView::App
    } else {
        ShellView::Login
    }
}

/// Why the browser session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEnd {
    /// Explicit logout (`POST /auth/logout`): end this browser session only.
    Logout,
    /// A request returned 401: the server session expired.
    Unauthorized,
}

/// Browser-local side effects the shell applies when a session ends.
///
/// The plan deliberately has no service/queue stop action: the service and the
/// server-side queue keep running (container lifecycle owns them). `Logout` is
/// the explicit top-bar logout; `Unauthorized` covers 401 expiry (including a
/// closed SSE stream whose session revalidation returned 401).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionCleanup {
    /// Close the `EventSource` and drop its listener closures.
    pub close_sse: bool,
    /// Clear client-side log subscriptions/caches
    /// (`QueueBridgeHttp::clear_log_subscriptions`).
    pub clear_log_subscriptions: bool,
    /// Drop the cached queue snapshot (`QueueBridgeHttp::reset`); the server
    /// queue is untouched.
    pub reset_queue_cache: bool,
    /// Stop/close the DOM player (`HtmlPlayer::close`).
    pub close_player: bool,
    /// Clear the password input (both explicit logout and 401 expiry).
    pub clear_password: bool,
    /// Reset `AppState` (page/drafts/dialogs) for a clean login page; 401 keeps
    /// `AppState` so the user can resume where they were.
    pub reset_app_state: bool,
}

/// Cleanup plan for a session end; the shell applies every flag it sets.
#[must_use]
pub fn session_cleanup(end: SessionEnd) -> SessionCleanup {
    match end {
        SessionEnd::Logout => SessionCleanup {
            close_sse: true,
            clear_log_subscriptions: true,
            // Explicit logout only ends the session: the client queue cache
            // (and the server-side queue) is kept for the next login.
            reset_queue_cache: false,
            close_player: true,
            clear_password: true,
            reset_app_state: true,
        },
        SessionEnd::Unauthorized => SessionCleanup {
            close_sse: true,
            clear_log_subscriptions: true,
            reset_queue_cache: true,
            close_player: true,
            clear_password: true,
            reset_app_state: false,
        },
    }
}

/// Connection state of the browser `EventSource`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum SseStatus {
    /// No stream (logged out / closed).
    #[default]
    Disconnected,
    /// Creating/connecting the stream.
    Connecting,
    /// Stream open.
    Open,
    /// Transport error; the browser retries automatically.
    Reconnecting,
    /// Could not create the stream at all (message included).
    Failed(String),
}

impl SseStatus {
    /// Human-readable label for the top bar.
    #[must_use]
    pub fn label(&self) -> String {
        match self {
            SseStatus::Disconnected => "未连接".to_owned(),
            SseStatus::Connecting => "连接中".to_owned(),
            SseStatus::Open => "open".to_owned(),
            SseStatus::Reconnecting => "重连中".to_owned(),
            SseStatus::Failed(message) => format!("创建失败：{message}"),
        }
    }

    /// Stable code used by the e2e state snapshot.
    #[must_use]
    pub fn code(&self) -> &'static str {
        match self {
            SseStatus::Disconnected => "disconnected",
            SseStatus::Connecting => "connecting",
            SseStatus::Open => "open",
            SseStatus::Reconnecting => "reconnecting",
            SseStatus::Failed(_) => "failed",
        }
    }
}

/// Server-sent event routing (mirrors the 9 event names of `/api/v1/events`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SseRoute {
    /// Queue snapshot.
    Snapshot,
    /// Single task state change.
    Task,
    /// Task progress.
    Progress,
    /// Task log lines.
    Log,
    /// Notice → notification.
    Notice,
    /// Error frame → blocking error dialog.
    Error,
    /// Task failure → error dialog.
    TaskFailed,
    /// Batch enqueue result.
    Batch,
    /// Dropped events / server restart → refetch queue + open logs.
    Resync,
    /// Unknown event name (ignored with a log line).
    Unknown,
}

/// All server event names the shell listens to; `resync` triggers a refetch.
pub const SSE_EVENT_NAMES: [&str; 9] = [
    "snapshot",
    "task",
    "progress",
    "log",
    "task_failed",
    "notice",
    "error",
    "batch",
    "resync",
];

/// Map an SSE event name to its route.
#[must_use]
pub fn sse_route(event_name: &str) -> SseRoute {
    match event_name {
        "snapshot" => SseRoute::Snapshot,
        "task" => SseRoute::Task,
        "progress" => SseRoute::Progress,
        "log" => SseRoute::Log,
        "notice" => SseRoute::Notice,
        "error" => SseRoute::Error,
        "task_failed" => SseRoute::TaskFailed,
        "batch" => SseRoute::Batch,
        "resync" => SseRoute::Resync,
        _ => SseRoute::Unknown,
    }
}

/// REST refetch plan for an SSE route (`resync` refetches queue/tasks + open logs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SseEffects {
    /// Refetch the queue/task snapshot (`GET /queue`).
    pub queue: bool,
    /// Refetch every open task log (`GET /tasks/{id}/log?after_seq=`).
    pub open_logs: bool,
}

/// Refetch effects for a route.
#[must_use]
pub fn sse_refetch(route: SseRoute) -> SseEffects {
    match route {
        SseRoute::Resync => SseEffects {
            queue: true,
            open_logs: true,
        },
        _ => SseEffects::default(),
    }
}

/// Refetch effects for an event name (used by `plan_resync` in the production
/// `QueueBridgeHttp::handle_sse_event` resync path).
#[must_use]
pub fn sse_effects(event_name: &str) -> SseEffects {
    sse_refetch(sse_route(event_name))
}

/// Open task log state used to plan a `resync` refetch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenLogState {
    /// Task id whose log is currently open/subscribed.
    pub task_id: String,
    /// Highest log sequence already cached client-side (`0` = none).
    pub last_entry_seq: u64,
    /// Server cursor: next sequence number to be assigned (`0` = unknown).
    pub next_seq: u64,
}

impl OpenLogState {
    /// `after_seq` for `GET /tasks/{id}/log?after_seq=`:
    /// the larger of the last cached entry seq and `next_seq - 1` (saturating),
    /// matching the SSE `log` event contract (`next_seq` advances on delivery).
    #[must_use]
    pub fn after_seq(&self) -> u64 {
        self.last_entry_seq.max(self.next_seq.saturating_sub(1))
    }
}

/// One task-log refetch request (`GET /tasks/{task_id}/log?after_seq=...`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogRefetch {
    /// Task id.
    pub task_id: String,
    /// Incremental resume cursor (`after_seq`).
    pub after_seq: u64,
}

/// REST refetch plan for one SSE event, applied by `QueueBridgeHttp`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ResyncPlan {
    /// Refetch the queue/task snapshot (`GET /queue`).
    pub fetch_snapshot: bool,
    /// Incremental log refetches for every open task log.
    pub log_requests: Vec<LogRefetch>,
}

impl ResyncPlan {
    /// Whether the plan performs any REST refetch.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        !self.fetch_snapshot && self.log_requests.is_empty()
    }
}

/// Plan the resync REST refetches for an SSE event name.
///
/// Production `QueueBridgeHttp::handle_sse_event` calls this for the `resync`
/// route: `sse_effects("resync")` requests the queue snapshot and every open
/// task log; open logs are resolved to `after_seq` cursors here.
#[must_use]
pub fn plan_resync(event_name: &str, open_logs: &[OpenLogState]) -> ResyncPlan {
    let effects = sse_effects(event_name);
    ResyncPlan {
        fetch_snapshot: effects.queue,
        log_requests: if effects.open_logs {
            open_logs
                .iter()
                .map(|state| LogRefetch {
                    task_id: state.task_id.clone(),
                    after_seq: state.after_seq(),
                })
                .collect()
        } else {
            Vec::new()
        },
    }
}

/// Gap-aware resync plan for callers that track the minimum unconfirmed
/// `after_seq` cursor per open log.
///
/// Unlike [`plan_resync`] (which derives `max(last cached seq, next_seq - 1)`
/// for logs without known gaps), the caller supplies cursors that stay at the
/// earliest missing/unconfirmed sequence until a successful refetch confirms
/// it, so a failed gap fill does not lose older gaps.
#[must_use]
pub fn plan_resync_with_cursors(event_name: &str, open_logs: &[(String, u64)]) -> ResyncPlan {
    let effects = sse_effects(event_name);
    ResyncPlan {
        fetch_snapshot: effects.queue,
        log_requests: if effects.open_logs {
            open_logs
                .iter()
                .map(|(task_id, after_seq)| LogRefetch {
                    task_id: task_id.clone(),
                    after_seq: *after_seq,
                })
                .collect()
        } else {
            Vec::new()
        },
    }
}

/// Decision for one HTTP response in `api::request`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RequestOutcome {
    /// Return the response to the caller as-is.
    Done,
    /// Authenticated 401: expire the local session and return the response.
    SessionExpired,
    /// CSRF failure on a mutation: refresh the token and retry exactly once.
    RefreshCsrf,
}

/// Pure request outcome classification shared with `api::request`.
///
/// - 401 on an authenticated, non-auth endpoint → [`RequestOutcome::SessionExpired`];
/// - 403 `csrf_failed` on a mutating request → [`RequestOutcome::RefreshCsrf`] only
///   before the single retry (`already_retried = false`).
#[must_use]
pub fn request_outcome(
    status: u16,
    error_code: Option<&str>,
    mutating: bool,
    auth_path: bool,
    authenticated: bool,
    already_retried: bool,
) -> RequestOutcome {
    if status == 401 && !auth_path && authenticated {
        return RequestOutcome::SessionExpired;
    }
    if status == 403 && mutating && error_code == Some("csrf_failed") && !already_retried {
        return RequestOutcome::RefreshCsrf;
    }
    RequestOutcome::Done
}

/// Top-level keys of `window.__ffmpegfreeuiE2E.state()` (initial set;
/// later tasks fill the `tools`/`player`/`probe`/`monitor`/`benchmark` slots).
pub const E2E_STATE_KEYS: &[&str] = &[
    "page",
    "route",
    "view",
    "auth",
    "sse_status",
    "sse_events",
    "notices",
    "pending",
    "queue_summary",
    "settings_revision",
    "tools",
    "player",
    "probe",
    "monitor",
    "benchmark",
    "ports",
    "pixels_per_point",
];

/// e2e `pending` block: in-flight shell requests (later adapter tasks extend
/// this with their own pending operations).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PendingState {
    /// Login request in flight.
    pub login: bool,
    /// Status/data refresh in flight.
    pub refresh: bool,
}

impl PendingState {
    /// Convert to ordered `(key, bool)` pairs for the e2e snapshot.
    #[must_use]
    pub fn as_pairs(&self) -> BTreeMap<&'static str, bool> {
        BTreeMap::from([("login", self.login), ("refresh", self.refresh)])
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_state_transitions_and_epoch() {
        let mut auth = AuthState::default();
        assert_eq!(auth.auth_epoch(), 0);
        assert_eq!(shell_view(&auth), ShellView::Checking);

        auth.set_authenticated("csrf-1".to_owned());
        assert_eq!(shell_view(&auth), ShellView::App);
        assert_eq!(auth.csrf().as_deref(), Some("csrf-1"));
        assert_eq!(auth.auth_epoch(), 1);
        assert!(!auth.login_in_flight);
        assert!(auth.auth_error.is_none());

        auth.replace_csrf("csrf-2".to_owned());
        assert_eq!(auth.csrf().as_deref(), Some("csrf-2"));

        assert!(auth.mark_session_expired("GET /queue"));
        assert_eq!(shell_view(&auth), ShellView::Login);
        assert!(auth.csrf().is_none());
        assert_eq!(auth.auth_epoch(), 2);
        assert!(
            auth.auth_error
                .as_deref()
                .is_some_and(|e| e.contains("GET /queue"))
        );

        // Not authenticated: repeated 401 does not re-notify or bump the epoch.
        assert!(!auth.mark_session_expired("GET /queue"));
        assert_eq!(auth.auth_epoch(), 2);
        assert_eq!(shell_view(&auth), ShellView::Login);

        // CSRF replacement is ignored while logged out.
        auth.replace_csrf("csrf-3".to_owned());
        assert!(auth.csrf().is_none());

        auth.set_authenticated("csrf-4".to_owned());
        auth.clear_session(Some("bye".to_owned()));
        assert_eq!(shell_view(&auth), ShellView::Login);
        assert_eq!(auth.auth_error.as_deref(), Some("bye"));
        assert!(auth.session_checked);
    }

    #[test]
    fn session_cleanup_flags() {
        let logout = session_cleanup(SessionEnd::Logout);
        assert!(logout.close_sse);
        assert!(logout.clear_log_subscriptions);
        assert!(
            !logout.reset_queue_cache,
            "explicit logout keeps the client queue cache (and the server queue)"
        );
        assert!(logout.close_player);
        assert!(logout.clear_password);
        assert!(
            logout.reset_app_state,
            "explicit logout returns to a clean AppState"
        );

        let expired = session_cleanup(SessionEnd::Unauthorized);
        assert!(expired.close_sse);
        assert!(expired.clear_log_subscriptions);
        assert!(expired.reset_queue_cache);
        assert!(expired.close_player);
        assert!(
            expired.clear_password,
            "401 expiry clears the password input"
        );
        assert!(
            !expired.reset_app_state,
            "401 keeps AppState/page for resuming"
        );
    }

    #[test]
    fn resync_plan_refetches_snapshot_and_open_log_cursors() {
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
        assert!(plan.fetch_snapshot);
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
            ]
        );
        // No open logs: the snapshot is still refetched, no log requests.
        let empty = plan_resync("resync", &[]);
        assert!(empty.fetch_snapshot);
        assert!(empty.log_requests.is_empty());
        // Non-resync events never produce REST refetches.
        for name in SSE_EVENT_NAMES {
            if name != "resync" {
                let other = plan_resync(name, &open_logs);
                assert!(other.is_empty(), "{name} must not plan REST refetches");
            }
        }
        assert!(plan_resync("unknown-event", &open_logs).is_empty());
    }

    #[test]
    fn sse_routes_and_effects() {
        assert_eq!(sse_route("snapshot"), SseRoute::Snapshot);
        assert_eq!(sse_route("task"), SseRoute::Task);
        assert_eq!(sse_route("progress"), SseRoute::Progress);
        assert_eq!(sse_route("log"), SseRoute::Log);
        assert_eq!(sse_route("notice"), SseRoute::Notice);
        assert_eq!(sse_route("error"), SseRoute::Error);
        assert_eq!(sse_route("task_failed"), SseRoute::TaskFailed);
        assert_eq!(sse_route("batch"), SseRoute::Batch);
        assert_eq!(sse_route("resync"), SseRoute::Resync);
        assert_eq!(sse_route("other"), SseRoute::Unknown);
        for name in SSE_EVENT_NAMES {
            assert_ne!(sse_route(name), SseRoute::Unknown);
        }
        assert_eq!(
            sse_refetch(SseRoute::Resync),
            SseEffects {
                queue: true,
                open_logs: true
            }
        );
        for route in [
            SseRoute::Snapshot,
            SseRoute::Task,
            SseRoute::Progress,
            SseRoute::Log,
            SseRoute::Notice,
            SseRoute::Error,
            SseRoute::TaskFailed,
            SseRoute::Batch,
            SseRoute::Unknown,
        ] {
            assert_eq!(sse_refetch(route), SseEffects::default());
        }
    }

    #[test]
    fn request_outcome_classification() {
        assert_eq!(
            request_outcome(401, Some("unauthenticated"), false, false, true, false),
            RequestOutcome::SessionExpired
        );
        assert_eq!(
            request_outcome(401, Some("invalid_credentials"), true, true, true, false),
            RequestOutcome::Done
        );
        assert_eq!(
            request_outcome(401, Some("unauthenticated"), false, false, false, false),
            RequestOutcome::Done
        );
        assert_eq!(
            request_outcome(403, Some("csrf_failed"), true, false, true, false),
            RequestOutcome::RefreshCsrf
        );
        assert_eq!(
            request_outcome(403, Some("csrf_failed"), true, false, true, true),
            RequestOutcome::Done
        );
        assert_eq!(
            request_outcome(403, Some("csrf_failed"), false, false, true, false),
            RequestOutcome::Done
        );
        assert_eq!(
            request_outcome(403, Some("origin_not_allowed"), true, false, true, false),
            RequestOutcome::Done
        );
        assert_eq!(
            request_outcome(200, None, true, false, true, false),
            RequestOutcome::Done
        );
    }

    #[test]
    fn sse_status_codes_and_labels() {
        assert_eq!(SseStatus::default(), SseStatus::Disconnected);
        assert_eq!(SseStatus::Disconnected.label(), "未连接");
        assert_eq!(SseStatus::Connecting.label(), "连接中");
        assert_eq!(SseStatus::Open.label(), "open");
        assert_eq!(SseStatus::Reconnecting.label(), "重连中");
        assert_eq!(SseStatus::Failed("x".to_owned()).label(), "创建失败：x");
        assert_eq!(SseStatus::Open.code(), "open");
        assert_eq!(SseStatus::Failed("x".to_owned()).code(), "failed");
    }

    #[test]
    fn pending_state_pairs() {
        let pending = PendingState {
            login: true,
            refresh: false,
        };
        let pairs = pending.as_pairs();
        assert_eq!(pairs.get("login"), Some(&true));
        assert_eq!(pairs.get("refresh"), Some(&false));
        assert_eq!(pairs.len(), 2);
    }
}
