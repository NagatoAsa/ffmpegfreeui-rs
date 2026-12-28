//! pure settings-backend model tests (native, no wasm):
//!
//! - initial `GET /settings` sets the baseline + revision and emits `Loaded`
//!   (`initial_load_sets_baseline_and_revision`);
//! - PATCH diffs only changed whitelisted `queue.*`/Web-effective `behavior.*`
//!   fields — never `ui.*`, `self_recovery_enabled`, desktop-only behavior
//!   fields or unknown keys (`patch_only_changed_whitelisted_queue_and_behavior_fields`);
//! - no changes (including UI-preference-only or desktop-only changes) sends no
//!   request (`no_changes_sends_no_request`);
//! - `If-Match` is the current revision, and follows the revision returned by
//!   a successful save (`if_match_header_is_current_revision`);
//! - 409 reports `Conflict{current_revision}` and a reload updates the
//!   baseline + revision while keeping the unsaved local edits out of the
//!   server (`conflict_409_reloads_baseline_and_reports`);
//! - 422 maps the field + Chinese message (`field_422_maps_message`);
//! - network/500 failures keep the baseline (`network_error_keeps_baseline`);
//! - `PUT /queue/recovery` uses `If-Match` and updates revision + enabled
//!   (`self_recovery_put_updates_revision_and_enabled`);
//! - local UI prefs round-trip through `UiSettings` JSON without secrets
//!   (`local_ui_prefs_roundtrip_without_secrets`);
//! - desktop-only behavior fields are never submitted
//!   (`desktop_only_behavior_fields_not_submitted`);
//! - Web treats legacy `failed_output_delete = recycle_bin` as permanently
//!   (display/handle/save) and never submits 0
//!   (`web_treats_recycle_bin_as_permanently_and_never_submits_zero`).

use ffmpegfreeui_rs_core::settings::{
    FailedOutputDelete, Settings, TaskNameObfuscation, ThemeMode,
};
use ffmpegfreeui_rs_ui::remote::settings::{SettingsEvent, UiSettings};
use ffmpegfreeui_rs_ui_web::core::settings::{
    DESKTOP_ONLY_BEHAVIOR_FIELDS, LOCAL_UI_PREFS_KEY, PatchPlan, QUEUE_PATCH_FIELDS,
    SETTINGS_CONFLICT_MESSAGE, SaveFailure, SettingsCache, SettingsSnapshot,
    WEB_BEHAVIOR_PATCH_FIELDS, diff_patch, map_save_failure, parse_recovery_response,
    parse_settings_response,
};
use serde_json::{Value, json};

fn revision(ch: char) -> String {
    std::iter::repeat_n(ch, 64).collect()
}

fn baseline_settings() -> Settings {
    let mut settings = Settings::default();
    settings.queue.concurrency = 2;
    settings.queue.auto_start = false;
    settings.queue.refresh_interval_ms = 500;
    settings.queue.log_keep = 1000;
    settings.queue.progress_log_keep = 100;
    settings.queue.show_latest_log = false;
    settings.queue.log_performance = false;
    settings.queue.processor_affinity = "0,2".to_owned();
    settings.queue.self_recovery_enabled = true;
    // Web 端加载后的生效基线：没有回收站，已归一为彻底删除。
    settings.behavior.failed_output_delete = FailedOutputDelete::Permanently;
    settings.behavior.play_finished_sound = true;
    settings.behavior.task_name_obfuscation = TaskNameObfuscation::None;
    settings.ui.theme = ThemeMode::Light;
    settings.ui.scale = 1.25;
    settings.ui.font = "Noto Sans CJK SC".to_owned();
    settings.ui.animations = false;
    settings
}

fn snapshot_json(settings: &Settings, revision: &str) -> String {
    json!({ "settings": settings, "revision": revision }).to_string()
}

fn load(cache: &mut SettingsCache, settings: &Settings, revision: &str) -> SettingsEvent {
    let snapshot = parse_settings_response(&snapshot_json(settings, revision)).expect("parse");
    cache.apply_loaded(snapshot)
}

fn request_body(plan: &PatchPlan) -> Value {
    match plan {
        PatchPlan::Request(request) => serde_json::from_str(
            request
                .body
                .as_deref()
                .expect("PATCH request must carry a JSON body"),
        )
        .expect("PATCH body must be JSON"),
        PatchPlan::NoChanges => panic!("expected a request, got NoChanges"),
        PatchPlan::NotLoaded => panic!("expected a request, got NotLoaded"),
    }
}

fn all_queue_changed(settings: &mut Settings) {
    settings.queue.concurrency = 3;
    settings.queue.auto_start = true;
    settings.queue.refresh_interval_ms = 2000;
    settings.queue.log_keep = 500;
    settings.queue.progress_log_keep = 300;
    settings.queue.show_latest_log = true;
    settings.queue.log_performance = true;
    settings.queue.processor_affinity = "0,2,4".to_owned();
}

#[test]
fn initial_load_sets_baseline_and_revision() {
    let settings = baseline_settings();
    let rev = revision('a');
    let mut cache = SettingsCache::new();
    assert!(!cache.is_loaded());
    assert_eq!(cache.baseline(), None);
    assert_eq!(cache.revision(), None);

    let event = load(&mut cache, &settings, &rev);
    assert_eq!(
        event,
        SettingsEvent::Loaded {
            settings: settings.clone(),
            revision: rev.clone(),
        }
    );
    assert!(cache.is_loaded());
    assert_eq!(cache.baseline(), Some(&settings));
    assert_eq!(cache.revision(), Some(rev.as_str()));

    // A GET response is parsed from `{settings, revision}`; malformed or
    // revision-less bodies are rejected without touching the cache.
    let bad = parse_settings_response(&json!({ "settings": settings }).to_string());
    assert!(bad.is_err(), "missing revision must be rejected");
    let bad = parse_settings_response("{not json");
    assert!(bad.is_err(), "malformed body must be rejected");
    assert_eq!(cache.baseline(), Some(&settings));
    assert_eq!(cache.revision(), Some(rev.as_str()));
}

#[test]
fn web_treats_recycle_bin_as_permanently_and_never_submits_zero() {
    // 旧服务器/旧配置可能返回 recycle_bin 与已移除的死设置键。
    let server = json!({
        "settings": {
            "version": 2,
            "behavior": {
                "failed_output_delete": "recycle_bin",
                "play_finished_sound": false,
                "system_state_while_running": "prevent_display_sleep",
                "reset_panel_on_return": "overview",
                "task_name_obfuscation": "neko",
                "open_standalone_panel_in_preset_manager": true
            },
            "queue": {"concurrency": 2}
        },
        "revision": revision('a'),
    })
    .to_string();
    let snapshot = parse_settings_response(&server).expect("解析旧设置响应");
    assert_eq!(
        snapshot.settings.behavior.failed_output_delete,
        FailedOutputDelete::Permanently
    );
    assert!(
        !snapshot.settings.behavior.play_finished_sound,
        "其它行为字段不得回退默认"
    );
    assert_eq!(
        snapshot.settings.behavior.task_name_obfuscation,
        TaskNameObfuscation::Neko
    );
    assert_eq!(snapshot.settings.queue.concurrency, 2);
    let serialized = serde_json::to_string(&snapshot.settings).expect("序列化");
    assert!(!serialized.contains("reset_panel_on_return"));
    assert!(!serialized.contains("open_standalone_panel_in_preset_manager"));

    let mut cache = SettingsCache::new();
    let event = cache.apply_loaded(snapshot);
    let SettingsEvent::Loaded {
        settings: loaded,
        revision: loaded_revision,
    } = &event
    else {
        panic!("expected Loaded");
    };
    assert_eq!(
        loaded.behavior.failed_output_delete,
        FailedOutputDelete::Permanently
    );
    assert_eq!(loaded_revision, &revision('a'));

    // 旧配置按彻底删除显示/处理：不因“归一”而发出 0 或多余的 PATCH。
    let raw_legacy = Settings::from_json(
        r#"{"behavior":{"failed_output_delete":"recycle_bin","play_finished_sound":false,"task_name_obfuscation":"neko"},"queue":{"concurrency":2}}"#,
    )
    .expect("解析旧设置");
    assert_eq!(
        diff_patch(&raw_legacy, &raw_legacy),
        None,
        "旧值自身不应触发 PATCH"
    );
    let mut as_permanently = raw_legacy.clone();
    as_permanently.behavior.failed_output_delete = FailedOutputDelete::Permanently;
    assert_eq!(
        diff_patch(&raw_legacy, &as_permanently),
        None,
        "回收站按彻底删除处理，不应产生 1 的差异"
    );
    let mut as_do_nothing = raw_legacy.clone();
    as_do_nothing.behavior.failed_output_delete = FailedOutputDelete::DoNothing;
    let body = diff_patch(&raw_legacy, &as_do_nothing).expect("选择什么都不做应提交");
    assert_eq!(body, json!({"behavior": {"failed_output_delete": 2}}));

    // 页面若把旧值（recycle_bin）作为本地状态保存：对已归一基线不发 PATCH；选 2 只发 2。
    assert_eq!(cache.patch_plan(&raw_legacy), PatchPlan::NoChanges);
    let body = request_body(&cache.patch_plan(&as_do_nothing));
    assert_eq!(body, json!({"behavior": {"failed_output_delete": 2}}));
    assert!(!body.to_string().contains("\"failed_output_delete\":0"));

    // 服务器保存响应里的旧值同样按 Web 生效值归一，作为新基线。
    let saved = parse_settings_response(
        &json!({
            "settings": raw_legacy,
            "revision": revision('b'),
        })
        .to_string(),
    )
    .expect("解析保存响应");
    let event = cache.apply_saved(saved);
    let SettingsEvent::Saved {
        settings: saved_settings,
        ..
    } = &event
    else {
        panic!("expected Saved");
    };
    assert_eq!(
        saved_settings.behavior.failed_output_delete,
        FailedOutputDelete::Permanently
    );
    let mut concurrency_only = raw_legacy.clone();
    concurrency_only.queue.concurrency = 7;
    let body = request_body(&cache.patch_plan(&concurrency_only));
    assert_eq!(body, json!({"queue": {"concurrency": 7}}));
}

#[test]
fn patch_only_changed_whitelisted_queue_and_behavior_fields() {
    let settings = baseline_settings();
    let rev = revision('a');
    let mut cache = SettingsCache::new();
    load(&mut cache, &settings, &rev);

    // Every whitelisted queue field + both Web-effective behavior fields change;
    // ui.*, self_recovery_enabled, desktop-only behavior fields and other
    // settings (suppressed notices, custom encoders, ffmpeg versions) also
    // change locally and must never appear in the PATCH body.
    let mut next = settings.clone();
    all_queue_changed(&mut next);
    next.behavior.failed_output_delete = FailedOutputDelete::DoNothing;
    next.behavior.task_name_obfuscation = TaskNameObfuscation::Neko;
    next.behavior.play_finished_sound = false;
    next.behavior.system_state_while_running =
        ffmpegfreeui_rs_core::settings::SystemStateWhileRunning::PreventDisplaySleep;
    next.queue.self_recovery_enabled = false;
    next.ui.theme = ThemeMode::Dark;
    next.ui.scale = 2.0;
    next.ui.font = "Other Font".to_owned();
    next.ui.animations = true;
    next.suppressed_notices = vec!["notice.something".to_owned()];
    next.custom_video_encoders = Vec::new();

    let plan = cache.patch_plan(&next);
    let body = request_body(&plan);
    let root = body.as_object().expect("PATCH root is an object");
    assert_eq!(
        root.keys().cloned().collect::<Vec<_>>(),
        vec!["behavior".to_owned(), "queue".to_owned()],
        "only queue/behavior sections may be sent"
    );
    let queue = root["queue"].as_object().expect("queue object");
    for field in QUEUE_PATCH_FIELDS {
        assert!(
            queue.contains_key(field),
            "missing changed queue field {field}"
        );
    }
    assert_eq!(queue.len(), QUEUE_PATCH_FIELDS.len());
    assert_eq!(queue["concurrency"], json!(3));
    assert_eq!(queue["auto_start"], json!(true));
    assert_eq!(queue["refresh_interval_ms"], json!(2000));
    assert_eq!(queue["log_keep"], json!(500));
    assert_eq!(queue["progress_log_keep"], json!(300));
    assert_eq!(queue["show_latest_log"], json!(true));
    assert_eq!(queue["log_performance"], json!(true));
    assert_eq!(queue["processor_affinity"], json!("0,2,4"));

    let behavior = root["behavior"].as_object().expect("behavior object");
    assert_eq!(
        behavior.keys().cloned().collect::<Vec<_>>(),
        vec![
            "failed_output_delete".to_owned(),
            "task_name_obfuscation".to_owned(),
        ]
    );
    assert_eq!(
        behavior["failed_output_delete"],
        json!(2),
        "3FUI numeric enum"
    );
    assert_eq!(
        behavior["task_name_obfuscation"],
        json!(1),
        "3FUI numeric enum"
    );
    for forbidden in [
        "ui",
        "self_recovery_enabled",
        "play_finished_sound",
        "system_state_while_running",
        "reset_panel_on_return",
        "open_standalone_panel_in_preset_manager",
        "suppressed_notices",
        "custom_video_encoders",
        "ffmpeg_versions",
        "version",
    ] {
        assert!(
            !body.to_string().contains(forbidden),
            "PATCH body must not contain {forbidden}: {body}"
        );
    }

    // Only the changed field is sent (unchanged fields are omitted).
    let mut only_concurrency = settings.clone();
    only_concurrency.queue.concurrency = 9;
    let body = request_body(&cache.patch_plan(&only_concurrency));
    assert_eq!(
        body,
        json!({ "queue": { "concurrency": 9 } }),
        "only changed fields are submitted"
    );

    // Both behavior enums serialize to their 3FUI numeric values.
    let mut only_behavior = settings.clone();
    only_behavior.behavior.failed_output_delete = FailedOutputDelete::DoNothing;
    only_behavior.behavior.task_name_obfuscation = TaskNameObfuscation::Huaqiang;
    let body = request_body(&cache.patch_plan(&only_behavior));
    assert_eq!(
        body,
        json!({ "behavior": { "failed_output_delete": 2, "task_name_obfuscation": 2 } })
    );
    assert_eq!(
        WEB_BEHAVIOR_PATCH_FIELDS,
        ["failed_output_delete", "task_name_obfuscation"]
    );
}

#[test]
fn no_changes_sends_no_request() {
    let settings = baseline_settings();
    let rev = revision('a');
    let mut cache = SettingsCache::new();
    load(&mut cache, &settings, &rev);
    assert_eq!(cache.patch_plan(&settings.clone()), PatchPlan::NoChanges);
    assert_eq!(diff_patch(&settings, &settings), None);

    // UI preferences are local-only: changing only theme/scale/font/animations
    // never triggers a PATCH.
    let mut ui_only = settings.clone();
    ui_only.ui.theme = ThemeMode::Dark;
    ui_only.ui.scale = 0.75;
    ui_only.ui.font = "Local Font".to_owned();
    ui_only.ui.animations = !settings.ui.animations;
    assert_eq!(cache.patch_plan(&ui_only), PatchPlan::NoChanges);
    assert_eq!(diff_patch(&settings, &ui_only), None);

    // Settings outside the PATCH whitelist (FFmpeg versions, notices, custom
    // encoders) are also ignored by the queue/behavior save path.
    let mut other = settings.clone();
    other.ffmpeg_versions.custom_dirs = vec!["/opt/ffmpeg".to_owned()];
    other.suppressed_notices = vec!["notice.x".to_owned()];
    other.custom_video_encoders = vec![ffmpegfreeui_rs_core::settings::CustomVideoEncoder::new(
        "x", "libx",
    )];
    assert_eq!(cache.patch_plan(&other), PatchPlan::NoChanges);

    // Without a loaded baseline nothing can be PATCHed (the adapter reports an
    // explicit failure instead of guessing If-Match).
    let empty = SettingsCache::new();
    assert_eq!(empty.patch_plan(&settings), PatchPlan::NotLoaded);
    assert_eq!(empty.recovery_plan(true), None);
}

#[test]
fn if_match_header_is_current_revision() {
    let settings = baseline_settings();
    let rev = revision('a');
    let new_rev = revision('b');
    let mut cache = SettingsCache::new();
    load(&mut cache, &settings, &rev);

    let mut next = settings.clone();
    next.queue.concurrency = 4;
    let plan = cache.patch_plan(&next);
    let PatchPlan::Request(request) = plan else {
        panic!("changed settings must produce a PATCH request");
    };
    assert_eq!(request.method, "PATCH");
    assert_eq!(request.path, "/api/v1/settings");
    assert!(request.csrf, "PATCH is a mutation and must carry CSRF");
    assert_eq!(
        request.if_match.as_deref(),
        Some(rev.as_str()),
        "If-Match must be the currently loaded revision"
    );
    assert!(request.body.is_some());

    // A successful save moves the baseline + revision to the server response.
    let mut saved = next.clone();
    saved.queue.concurrency = 4;
    let response = parse_settings_response(&snapshot_json(&saved, &new_rev)).expect("parse");
    let event = cache.apply_saved(response);
    assert_eq!(
        event,
        SettingsEvent::Saved {
            settings: saved.clone(),
            revision: new_rev.clone(),
        }
    );
    assert_eq!(cache.revision(), Some(new_rev.as_str()));

    let mut again = saved.clone();
    again.queue.log_keep = 100;
    let PatchPlan::Request(request) = cache.patch_plan(&again) else {
        panic!("changed settings must produce a PATCH request");
    };
    assert_eq!(
        request.if_match.as_deref(),
        Some(new_rev.as_str()),
        "the next PATCH must use the revision returned by the save"
    );
    let body = request_body(&cache.patch_plan(&again));
    assert_eq!(body, json!({ "queue": { "log_keep": 100 } }));
}

#[test]
fn conflict_409_reloads_baseline_and_reports() {
    let settings = baseline_settings();
    let rev = revision('a');
    let server_new_rev = revision('c');
    let mut cache = SettingsCache::new();
    load(&mut cache, &settings, &rev);

    // Local unsaved edit (the server remained at `rev`).
    let mut local = settings.clone();
    local.queue.concurrency = 5;
    let conflict_body = json!({
        "error": {
            "code": "settings_revision_conflict",
            "message": "设置已被修改，请刷新后重试",
            "details": { "current_revision": server_new_rev }
        }
    })
    .to_string();
    let failure = map_save_failure(409, &conflict_body);
    assert_eq!(
        failure,
        SaveFailure::Conflict {
            current_revision: server_new_rev.clone(),
        }
    );
    assert_eq!(
        failure.clone().into_event("save"),
        SettingsEvent::Conflict {
            current_revision: server_new_rev.clone(),
        },
        "409 must be reported as Conflict carrying details.current_revision"
    );
    assert!(
        SETTINGS_CONFLICT_MESSAGE.contains("设置已被其他会话修改"),
        "the shell message must contain the fixed Chinese conflict phrase"
    );

    // The conflict itself does not overwrite the baseline with local edits;
    // the adapter then reloads `GET /settings` (simulated here) which updates
    // the baseline/revision. Unsaved local changes are dropped by the reload.
    assert_eq!(cache.baseline(), Some(&settings));
    assert_ne!(
        cache.baseline(),
        Some(&local),
        "unsaved local edits are never applied as the baseline"
    );
    assert_eq!(cache.revision(), Some(rev.as_str()));
    let mut server_changed = settings.clone();
    server_changed.queue.concurrency = 7;
    let reload = parse_settings_response(&snapshot_json(&server_changed, &server_new_rev))
        .expect("parse reload");
    let event = cache.apply_loaded(reload);
    assert_eq!(
        event,
        SettingsEvent::Loaded {
            settings: server_changed.clone(),
            revision: server_new_rev.clone(),
        }
    );
    assert_eq!(cache.baseline(), Some(&server_changed));
    assert_eq!(cache.revision(), Some(server_new_rev.as_str()));

    // After the reload, a PATCH uses the reloaded baseline + revision: the
    // previously unsaved local concurrency=5 is gone (state now holds the
    // reloaded server settings, concurrency=7), so only a fresh change is
    // submitted against the new baseline.
    let mut after_reload = server_changed.clone();
    after_reload.queue.auto_start = true;
    let body = request_body(&cache.patch_plan(&after_reload));
    assert_eq!(
        body,
        json!({ "queue": { "auto_start": true } }),
        "diff is computed against the reloaded server baseline"
    );
}

#[test]
fn field_422_maps_message() {
    let body = json!({
        "error": {
            "code": "invalid_settings_value",
            "message": "设置值无效（queue.concurrency）：仅接受 1..=10 的整数",
            "details": {
                "field": "queue.concurrency",
                "reason": "仅接受 1..=10 的整数"
            }
        }
    })
    .to_string();
    let failure = map_save_failure(422, &body);
    assert_eq!(
        failure,
        SaveFailure::FieldError {
            field: "queue.concurrency".to_owned(),
            message: "设置值无效（queue.concurrency）：仅接受 1..=10 的整数".to_owned(),
        }
    );
    assert_eq!(
        failure.into_event("save"),
        SettingsEvent::FieldError {
            field: "queue.concurrency".to_owned(),
            message: "设置值无效（queue.concurrency）：仅接受 1..=10 的整数".to_owned(),
        }
    );

    // `settings_field_not_writable` also maps to FieldError; if the server
    // omits the message, a Chinese fallback including the field is produced.
    let body = json!({
        "error": {
            "code": "settings_field_not_writable",
            "message": "",
            "details": { "field": "ui.theme" }
        }
    })
    .to_string();
    let failure = map_save_failure(422, &body);
    match failure {
        SaveFailure::FieldError { field, message } => {
            assert_eq!(field, "ui.theme");
            assert!(
                message.contains("ui.theme"),
                "fallback names the field: {message}"
            );
            assert!(!message.is_empty());
        }
        other => panic!("expected FieldError, got {other:?}"),
    }

    // Other statuses are failures, never field errors.
    let body = json!({
        "error": { "code": "internal", "message": "内部错误" }
    })
    .to_string();
    assert_eq!(
        map_save_failure(500, &body),
        SaveFailure::Failed {
            message: "内部错误".to_owned(),
        }
    );
    assert_eq!(
        map_save_failure(428, &body),
        SaveFailure::Failed {
            message: "内部错误".to_owned(),
        }
    );
}

#[test]
fn network_error_keeps_baseline() {
    let settings = baseline_settings();
    let rev = revision('a');
    let mut cache = SettingsCache::new();
    load(&mut cache, &settings, &rev);

    let mut local = settings.clone();
    local.queue.concurrency = 8;
    let event = cache.failure_event("save", "网络错误（/api/v1/settings）：Failed to fetch");
    assert_eq!(
        event,
        SettingsEvent::Failed {
            op: "save".to_owned(),
            message: "网络错误（/api/v1/settings）：Failed to fetch".to_owned(),
        }
    );
    assert_eq!(
        cache.baseline(),
        Some(&settings),
        "network errors must keep the last good baseline"
    );
    assert_eq!(
        cache.revision(),
        Some(rev.as_str()),
        "network errors must keep the revision"
    );

    // A 500/internal failure keeps the baseline too.
    let body = json!({
        "error": { "code": "internal", "message": "设置已保存，但运行时应用失败，请重启服务后重试" }
    })
    .to_string();
    assert_eq!(
        map_save_failure(500, &body).into_event("save"),
        SettingsEvent::Failed {
            op: "save".to_owned(),
            message: "设置已保存，但运行时应用失败，请重启服务后重试".to_owned(),
        }
    );
    assert_eq!(cache.baseline(), Some(&settings));
    assert_eq!(cache.revision(), Some(rev.as_str()));

    // The local change can still be retried against the intact baseline.
    let body = request_body(&cache.patch_plan(&local));
    assert_eq!(body, json!({ "queue": { "concurrency": 8 } }));
}

#[test]
fn self_recovery_put_updates_revision_and_enabled() {
    let settings = baseline_settings();
    let rev = revision('a');
    let new_rev = revision('d');
    let mut cache = SettingsCache::new();
    load(&mut cache, &settings, &rev);

    let request = cache
        .recovery_plan(false)
        .expect("loaded revision produces a recovery request");
    assert_eq!(request.method, "PUT");
    assert_eq!(request.path, "/api/v1/queue/recovery");
    assert!(request.csrf, "PUT is a mutation and must carry CSRF");
    assert_eq!(request.if_match.as_deref(), Some(rev.as_str()));
    let body: Value =
        serde_json::from_str(request.body.as_deref().expect("recovery body")).expect("JSON");
    assert_eq!(body, json!({ "enabled": false }));

    let snapshot =
        parse_recovery_response(&json!({ "enabled": false, "revision": new_rev }).to_string())
            .expect("parse recovery");
    assert!(!snapshot.enabled);
    assert_eq!(snapshot.revision, new_rev);
    let event = cache.apply_self_recovery(snapshot.enabled, snapshot.revision);
    assert_eq!(
        event,
        SettingsEvent::SelfRecovery {
            enabled: false,
            revision: new_rev.clone(),
        }
    );
    assert_eq!(cache.revision(), Some(new_rev.as_str()));
    assert_eq!(
        cache.baseline().map(|s| s.queue.self_recovery_enabled),
        Some(false),
        "the baseline follows the recovery endpoint result"
    );

    // Subsequent PATCH/recovery requests use the updated revision.
    let mut next = settings.clone();
    next.queue.auto_start = true;
    let PatchPlan::Request(request) = cache.patch_plan(&next) else {
        panic!("expected a PATCH request");
    };
    assert_eq!(request.if_match.as_deref(), Some(new_rev.as_str()));
    let request = cache.recovery_plan(true).expect("recovery request");
    assert_eq!(request.if_match.as_deref(), Some(new_rev.as_str()));
    let body: Value =
        serde_json::from_str(request.body.as_deref().expect("recovery body")).expect("JSON");
    assert_eq!(body, json!({ "enabled": true }));

    // Missing revision is rejected instead of sending an If-Match-less PUT.
    let empty = SettingsCache::new();
    assert_eq!(empty.recovery_plan(true), None);
    assert!(parse_recovery_response(&json!({ "enabled": true }).to_string()).is_err());
}

#[test]
fn local_ui_prefs_roundtrip_without_secrets() {
    assert_eq!(LOCAL_UI_PREFS_KEY, "ffmpegfreeui.web.ui.v1");

    let prefs = UiSettings {
        theme: ThemeMode::Light,
        scale: 1.5,
        font: "Noto Sans CJK SC".to_owned(),
        animations: false,
    };
    let text = prefs.to_json();
    let parsed: Value = serde_json::from_str(&text).expect("prefs JSON");
    let object = parsed.as_object().expect("prefs object");
    let mut keys: Vec<&str> = object.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(keys, ["animations", "font", "scale", "theme"]);
    assert_eq!(UiSettings::from_json(&text), Some(prefs.clone()));

    for forbidden in [
        "password",
        "token",
        "csrf",
        "data_dir",
        "data_root",
        "settings_file",
        "preset_dir",
        "cache_dir",
        "/data",
        "/web-data",
    ] {
        assert!(
            !text.contains(forbidden),
            "local UI prefs must not contain {forbidden}: {text}"
        );
    }

    // Extra/unknown fields received from older/newer storage are ignored and
    // never written back; secrets are not picked up even if present.
    let polluted = json!({
        "theme": "dark",
        "scale": 1.25,
        "font": "",
        "animations": true,
        "password": "secret-password",
        "csrf_token": "secret-token",
        "data_path": "/data/private"
    })
    .to_string();
    let parsed = UiSettings::from_json(&polluted).expect("tolerant parse");
    assert_eq!(
        parsed,
        UiSettings {
            theme: ThemeMode::Dark,
            scale: 1.25,
            font: String::new(),
            animations: true,
        }
    );
    let roundtrip = parsed.to_json();
    assert!(!roundtrip.contains("secret"));
    assert!(!roundtrip.contains("data_path"));

    // Missing fields fall back to defaults; non-object/bad JSON is rejected.
    let defaults = UiSettings::from_json("{}").expect("defaults");
    assert_eq!(defaults, UiSettings::default());
    assert_eq!(UiSettings::from_json("[]"), None);
    assert_eq!(UiSettings::from_json("not json"), None);
}

#[test]
fn desktop_only_behavior_fields_not_submitted() {
    let settings = baseline_settings();
    let rev = revision('a');
    let mut cache = SettingsCache::new();
    load(&mut cache, &settings, &rev);
    assert_eq!(
        DESKTOP_ONLY_BEHAVIOR_FIELDS,
        ["play_finished_sound", "system_state_while_running"]
    );

    // Changing only desktop-only behavior fields must not send a request.
    let mut desktop_only = settings.clone();
    desktop_only.behavior.play_finished_sound = false;
    desktop_only.behavior.system_state_while_running =
        ffmpegfreeui_rs_core::settings::SystemStateWhileRunning::Default;
    assert_eq!(cache.patch_plan(&desktop_only), PatchPlan::NoChanges);
    assert_eq!(diff_patch(&settings, &desktop_only), None);

    // Even alongside a real Web-effective change, desktop-only fields are
    // omitted from the body.
    let mut mixed = desktop_only.clone();
    mixed.behavior.failed_output_delete = FailedOutputDelete::DoNothing;
    mixed.queue.concurrency = 6;
    let body = request_body(&cache.patch_plan(&mixed));
    for field in DESKTOP_ONLY_BEHAVIOR_FIELDS {
        assert!(
            !body.to_string().contains(field),
            "desktop-only behavior field {field} must not be submitted: {body}"
        );
    }
    assert_eq!(
        body,
        json!({
            "queue": { "concurrency": 6 },
            "behavior": { "failed_output_delete": 2 }
        })
    );
}

#[test]
fn settings_snapshot_struct_is_reusable_for_conflict_reload() {
    // Regression guard for the adapter flow: conflict -> GET reload -> Loaded
    // event with the server's settings + revision.
    let settings = baseline_settings();
    let mut cache = SettingsCache::new();
    let snapshot = SettingsSnapshot {
        settings: settings.clone(),
        revision: revision('e'),
    };
    assert_eq!(
        cache.apply_loaded(snapshot),
        SettingsEvent::Loaded {
            settings,
            revision: revision('e'),
        }
    );
}
