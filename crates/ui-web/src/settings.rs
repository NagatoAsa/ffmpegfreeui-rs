//! `HttpSettingsBackend`: browser-side [`SettingsBackend`] over same-origin
//! `/api/v1/settings` and `/api/v1/queue/recovery`.
//!
//! - `request_initial` -> `GET /settings` (stores the server baseline +
//!   revision, emits `Loaded`); a newer load supersedes an older in-flight one;
//! - `save_queue_and_behavior` -> whitelist-only diff PATCH with `If-Match`
//!   (no request when nothing Web-effective changed); success emits
//!   `Saved{settings, revision}`, updates the baseline and refreshes the queue
//!   bridge (`QueueBridge::reload_settings`);
//! - `409` emits `Conflict{current_revision}`, drops queued local edits and
//!   reloads `GET /settings` (the shell shows the conflict message and applies
//!   the reloaded server settings; nothing is auto-overwritten); `422` emits
//!   `FieldError{field, message}`; transport/500 failures emit `Failed{op}`
//!   and keep the baseline;
//! - `set_self_recovery` -> `PUT /queue/recovery {enabled}` with `If-Match`
//!   (falls back to `GET /queue/recovery` for the revision when no baseline is
//!   loaded yet); success emits `SelfRecovery{enabled, revision}` and refreshes
//!   the queue bridge;
//! - mutations (`PATCH` save / `PUT` recovery) are serialized so two requests
//!   never race on the same `If-Match` revision; pending saves/recoveries are
//!   coalesced to the latest value;
//! - local UI preferences (`theme`/`scale`/`font`/`animations`) live only in
//!   `localStorage` (`ffmpegfreeui.web.ui.v1`) via `UiSettings`; the backend
//!   never writes local `Settings.json`.
//!
//! Request/response/DTO/error mapping lives in the pure `core::settings`
//! module (`tests/settings_model.rs`).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use ffmpegfreeui_rs_core::settings::Settings;
use ffmpegfreeui_rs_ui::pages::queue;
use ffmpegfreeui_rs_ui::remote::settings::{SettingsBackend, SettingsEvent, UiSettings};
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, WebState};
use crate::core::queue::{HttpRequest, recovery_get_request, self_recovery_request};
use crate::core::settings::{self as model, SettingsCache, SettingsSnapshot};
use crate::js;

struct Inner {
    cache: SettingsCache,
    events: VecDeque<SettingsEvent>,
    /// Generation of the latest `GET /settings` start; stale loads are dropped.
    load_generation: u64,
    /// A 409-triggered reload is in flight (blocks queued mutations until the
    /// new baseline/revision is available).
    reload_in_flight: bool,
    /// One save/recovery request at a time so `If-Match` is serialized.
    mutation_in_flight: bool,
    /// Latest unsaved settings waiting for the in-flight mutation to finish.
    pending_save: Option<Settings>,
    /// Latest self-recovery target waiting for the in-flight mutation.
    pending_recovery: Option<bool>,
}

struct Shared {
    web: Arc<WebState>,
    inner: Mutex<Inner>,
}

/// Browser-side settings backend installed by the WebUI shell.
pub struct HttpSettingsBackend {
    shared: Arc<Shared>,
}

enum SaveOutcome {
    Saved(SettingsSnapshot),
    Conflict { current_revision: String },
    FieldError { field: String, message: String },
    Failed { message: String },
    Unauthenticated,
}

enum RecoveryOutcome {
    Done { enabled: bool, revision: String },
    Conflict { current_revision: String },
    Failed { message: String },
    Unauthenticated,
}

enum Mutation {
    Save(Settings),
    Recovery(bool),
}

impl HttpSettingsBackend {
    /// Create the backend around the shared browser session state.
    #[must_use]
    pub fn new(web: Arc<WebState>) -> Self {
        Self {
            shared: Arc::new(Shared {
                web,
                inner: Mutex::new(Inner {
                    cache: SettingsCache::new(),
                    events: VecDeque::new(),
                    load_generation: 0,
                    reload_in_flight: false,
                    mutation_in_flight: false,
                    pending_save: None,
                    pending_recovery: None,
                }),
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.shared
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_shared(shared: &Shared) -> MutexGuard<'_, Inner> {
        shared
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Start the next queued mutation (save first, then recovery) when idle.
    fn drive(shared: Arc<Shared>) {
        let next = {
            let mut inner = Self::lock_shared(&shared);
            if inner.mutation_in_flight || inner.reload_in_flight {
                return;
            }
            if let Some(settings) = inner.pending_save.take() {
                inner.mutation_in_flight = true;
                Mutation::Save(settings)
            } else if let Some(enabled) = inner.pending_recovery.take() {
                inner.mutation_in_flight = true;
                Mutation::Recovery(enabled)
            } else {
                return;
            }
        };
        match next {
            Mutation::Save(settings) => Self::start_save(shared, settings),
            Mutation::Recovery(enabled) => Self::start_recovery(shared, enabled),
        }
    }

    fn finish_mutation(shared: &Arc<Shared>) {
        {
            let mut inner = Self::lock_shared(shared);
            inner.mutation_in_flight = false;
        }
        Self::drive(Arc::clone(shared));
    }

    fn spawn_load(shared: Arc<Shared>, reload: bool) {
        let generation = {
            let mut inner = Self::lock_shared(&shared);
            inner.load_generation = inner.load_generation.wrapping_add(1);
            inner.reload_in_flight = reload;
            inner.load_generation
        };
        spawn_local(async move {
            let result = api::request(&shared.web, "GET", model::SETTINGS_PATH, None).await;
            let was_reload;
            let mut queue_settings = None;
            let mut resume = false;
            {
                let mut inner = Self::lock_shared(&shared);
                if inner.load_generation != generation {
                    return;
                }
                was_reload = inner.reload_in_flight;
                inner.reload_in_flight = false;
                if shared.web.is_authenticated() {
                    match result {
                        Ok(response) if response.is_success() => {
                            match model::parse_settings_response(&response.text) {
                                Ok(snapshot) => {
                                    let event = inner.cache.apply_loaded(snapshot.clone());
                                    inner.events.push_back(event);
                                    if was_reload {
                                        queue_settings = Some(snapshot.settings);
                                    }
                                    resume = was_reload;
                                }
                                Err(message) => {
                                    let event = inner.cache.failure_event("load", message);
                                    inner.events.push_back(event);
                                    resume = was_reload;
                                }
                            }
                        }
                        Ok(response) => {
                            let message =
                                model::parse_api_error(response.status, &response.text).message;
                            let event = inner.cache.failure_event("load", message);
                            inner.events.push_back(event);
                            resume = was_reload;
                        }
                        Err(error) => {
                            let event = inner.cache.failure_event("load", error);
                            inner.events.push_back(event);
                            resume = was_reload;
                        }
                    }
                } else {
                    // 401/session loss: clear queued local mutations; the shell
                    // resets AppState and reloads settings after re-login.
                    inner.pending_save = None;
                    inner.pending_recovery = None;
                }
            }
            if let Some(settings) = queue_settings
                && let Some(bridge) = queue::bridge()
            {
                bridge.reload_settings(&settings);
            }
            if resume {
                Self::drive(shared);
            }
        });
    }

    fn start_save(shared: Arc<Shared>, settings: Settings) {
        let plan = {
            let inner = Self::lock_shared(&shared);
            inner.cache.patch_plan(&settings)
        };
        let request = match plan {
            model::PatchPlan::Request(request) => request,
            model::PatchPlan::NoChanges => {
                Self::finish_mutation(&shared);
                return;
            }
            model::PatchPlan::NotLoaded => {
                {
                    let mut inner = Self::lock_shared(&shared);
                    let event = inner
                        .cache
                        .failure_event("save", "设置尚未加载完成，无法保存；请稍后重试");
                    inner.events.push_back(event);
                }
                Self::finish_mutation(&shared);
                return;
            }
        };
        spawn_local(async move {
            let outcome = Self::run_save(Arc::clone(&shared), request).await;
            Self::apply_save_outcome(shared, outcome);
        });
    }

    async fn run_save(shared: Arc<Shared>, request: HttpRequest) -> SaveOutcome {
        let headers: Vec<(&str, &str)> = request
            .if_match
            .as_deref()
            .map(|value| vec![("If-Match", value)])
            .unwrap_or_default();
        let result = api::request_with_headers(
            &shared.web,
            request.method,
            &request.path,
            request.body.as_deref(),
            &headers,
        )
        .await;
        if !shared.web.is_authenticated() {
            return SaveOutcome::Unauthenticated;
        }
        match result {
            Ok(response) if response.is_success() => {
                match model::parse_settings_response(&response.text) {
                    Ok(snapshot) => SaveOutcome::Saved(snapshot),
                    Err(message) => SaveOutcome::Failed { message },
                }
            }
            Ok(response) => match model::map_save_failure(response.status, &response.text) {
                model::SaveFailure::Conflict { current_revision } => {
                    SaveOutcome::Conflict { current_revision }
                }
                model::SaveFailure::FieldError { field, message } => {
                    SaveOutcome::FieldError { field, message }
                }
                model::SaveFailure::Failed { message } => SaveOutcome::Failed { message },
            },
            Err(error) => SaveOutcome::Failed { message: error },
        }
    }

    fn apply_save_outcome(shared: Arc<Shared>, outcome: SaveOutcome) {
        let mut queue_settings = None;
        let mut reload = false;
        let mut resume = true;
        {
            let mut inner = Self::lock_shared(&shared);
            inner.mutation_in_flight = false;
            match outcome {
                SaveOutcome::Saved(snapshot) => {
                    let event = inner.cache.apply_saved(snapshot.clone());
                    inner.events.push_back(event);
                    queue_settings = Some(snapshot.settings);
                }
                SaveOutcome::Conflict { current_revision } => {
                    inner
                        .events
                        .push_back(SettingsEvent::Conflict { current_revision });
                    // a 409 reloads the server settings; unsaved local
                    // edits are lost (never auto-overwritten) and the shell
                    // shows the conflict notice.
                    inner.pending_save = None;
                    inner.pending_recovery = None;
                    reload = true;
                    resume = false;
                }
                SaveOutcome::FieldError { field, message } => {
                    inner
                        .events
                        .push_back(SettingsEvent::FieldError { field, message });
                }
                SaveOutcome::Failed { message } => {
                    let event = inner.cache.failure_event("save", message);
                    inner.events.push_back(event);
                }
                SaveOutcome::Unauthenticated => {
                    inner.pending_save = None;
                    inner.pending_recovery = None;
                    resume = false;
                }
            }
        }
        if let Some(settings) = queue_settings
            && let Some(bridge) = queue::bridge()
        {
            bridge.reload_settings(&settings);
        }
        if reload {
            Self::spawn_load(shared, true);
        } else if resume {
            Self::drive(shared);
        }
    }

    fn start_recovery(shared: Arc<Shared>, enabled: bool) {
        spawn_local(async move {
            let outcome = Self::run_recovery(Arc::clone(&shared), enabled).await;
            Self::apply_recovery_outcome(shared, outcome);
        });
    }

    async fn run_recovery(shared: Arc<Shared>, enabled: bool) -> RecoveryOutcome {
        let mut revision = {
            let inner = Self::lock_shared(&shared);
            inner.cache.revision().map(str::to_owned)
        };
        if revision.is_none() {
            // No baseline yet: read the current revision from the recovery
            // endpoint (same fallback as the queue bridge).
            let request = recovery_get_request();
            let result = api::request(&shared.web, request.method, &request.path, None).await;
            if !shared.web.is_authenticated() {
                return RecoveryOutcome::Unauthenticated;
            }
            match result {
                Ok(response) if response.is_success() => {
                    match model::parse_recovery_response(&response.text) {
                        Ok(snapshot) => revision = Some(snapshot.revision),
                        Err(message) => return RecoveryOutcome::Failed { message },
                    }
                }
                Ok(response) => {
                    return RecoveryOutcome::Failed {
                        message: model::parse_api_error(response.status, &response.text).message,
                    };
                }
                Err(error) => return RecoveryOutcome::Failed { message: error },
            }
        }
        let request = self_recovery_request(enabled, revision.as_deref());
        let headers: Vec<(&str, &str)> = request
            .if_match
            .as_deref()
            .map(|value| vec![("If-Match", value)])
            .unwrap_or_default();
        let result = api::request_with_headers(
            &shared.web,
            request.method,
            &request.path,
            request.body.as_deref(),
            &headers,
        )
        .await;
        if !shared.web.is_authenticated() {
            return RecoveryOutcome::Unauthenticated;
        }
        match result {
            Ok(response) if response.is_success() => {
                match model::parse_recovery_response(&response.text) {
                    Ok(snapshot) => RecoveryOutcome::Done {
                        enabled: snapshot.enabled,
                        revision: snapshot.revision,
                    },
                    Err(message) => RecoveryOutcome::Failed { message },
                }
            }
            Ok(response) => match model::map_save_failure(response.status, &response.text) {
                model::SaveFailure::Conflict { current_revision } => {
                    RecoveryOutcome::Conflict { current_revision }
                }
                model::SaveFailure::FieldError { message, .. }
                | model::SaveFailure::Failed { message } => RecoveryOutcome::Failed { message },
            },
            Err(error) => RecoveryOutcome::Failed { message: error },
        }
    }

    fn apply_recovery_outcome(shared: Arc<Shared>, outcome: RecoveryOutcome) {
        let mut queue_settings = None;
        let mut reload = false;
        let mut resume = true;
        {
            let mut inner = Self::lock_shared(&shared);
            inner.mutation_in_flight = false;
            match outcome {
                RecoveryOutcome::Done { enabled, revision } => {
                    let event = inner.cache.apply_self_recovery(enabled, revision);
                    inner.events.push_back(event);
                    queue_settings = inner.cache.baseline().cloned();
                }
                RecoveryOutcome::Conflict { current_revision } => {
                    inner
                        .events
                        .push_back(SettingsEvent::Conflict { current_revision });
                    inner.pending_save = None;
                    inner.pending_recovery = None;
                    reload = true;
                    resume = false;
                }
                RecoveryOutcome::Failed { message } => {
                    let event = inner.cache.failure_event("self_recovery", message);
                    inner.events.push_back(event);
                }
                RecoveryOutcome::Unauthenticated => {
                    inner.pending_save = None;
                    inner.pending_recovery = None;
                    resume = false;
                }
            }
        }
        if let Some(settings) = queue_settings
            && let Some(bridge) = queue::bridge()
        {
            bridge.reload_settings(&settings);
        }
        if reload {
            Self::spawn_load(shared, true);
        } else if resume {
            Self::drive(shared);
        }
    }
}

impl SettingsBackend for HttpSettingsBackend {
    fn request_initial(&self) {
        if !self.shared.web.is_authenticated() {
            return;
        }
        Self::spawn_load(Arc::clone(&self.shared), false);
    }

    fn save_queue_and_behavior(&self, settings: &Settings) {
        {
            let mut inner = self.lock();
            // While a 409-triggered reload is in flight the in-memory settings
            // are stale; dropping saves here prevents an automatic PATCH from
            // overwriting the reloaded server baseline.
            if inner.reload_in_flight {
                return;
            }
            inner.pending_save = Some(settings.clone());
        }
        Self::drive(Arc::clone(&self.shared));
    }

    fn set_self_recovery(&self, enabled: bool) {
        {
            let mut inner = self.lock();
            if inner.reload_in_flight {
                return;
            }
            inner.pending_recovery = Some(enabled);
        }
        Self::drive(Arc::clone(&self.shared));
    }

    fn take_events(&self) -> Vec<SettingsEvent> {
        self.lock().events.drain(..).collect()
    }

    fn revision(&self) -> Option<String> {
        self.lock().cache.revision().map(str::to_owned)
    }

    fn load_local_ui(&self) -> Option<UiSettings> {
        js::local_storage_get(js::LOCAL_UI_KEY).and_then(|text| UiSettings::from_json(&text))
    }

    fn save_local_ui(&self, settings: &UiSettings) {
        js::local_storage_set(js::LOCAL_UI_KEY, &settings.to_json());
    }
}
