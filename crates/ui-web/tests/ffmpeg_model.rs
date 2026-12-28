//! pure FFmpeg backend model + UI state tests (native, no wasm):
//!
//! - `GET /ffmpeg` maps `resolved`/`custom_dirs`/`feature_assignments`/revision
//!   (`state_maps_resolved_paths_and_assignments`);
//! - scan results with a stale generation are ignored by the model and the
//!   page scan state machine (`scan_result_ignores_stale_generation`);
//! - `PUT /ffmpeg/versions` carries `custom_dirs`/`feature_assignments` and
//!   `If-Match`, and a successful save updates the cached state/revision
//!   (`save_versions_sends_if_match_and_updates_state`);
//! - `409` is reported as a Chinese failure without applying server state
//!   (`conflict_409_reported_not_applied`);
//! - an empty `resolved` list reports FFmpeg as unavailable with the
//!   no-mount guidance (`missing_ffmpeg_state_reports_unavailable`);
//! - capability errors disable tools with a Chinese reason
//!   (`capabilities_error_disables_tools_with_reason`);
//! - container path input accepts absolute directories and rejects empty or
//!   relative input (`container_path_input_accepts_absolute_dir_and_rejects_empty`);
//! - `UiCommand::{RecheckFfmpeg,ScanFfmpegVersions}` map to the FFmpeg backend
//!   command model used by the browser shell.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use ffmpegfreeui_rs_core::ffmpeg::{ALL_FFMPEG_FEATURES, FfmpegComponent, FfmpegFeature};
use ffmpegfreeui_rs_core::settings::{DataPaths, FfmpegVersionSettings, Settings};
use ffmpegfreeui_rs_ui::events::{
    FfmpegCommand, FfmpegVersionScanResult, NotificationLevel, UiCommand, ffmpeg_command,
};
use ffmpegfreeui_rs_ui::pages::settings_ffmpeg_versions::validate_container_path_input;
use ffmpegfreeui_rs_ui::remote::ffmpeg::{
    FfmpegBackend, FfmpegEvent, FfmpegStateData, install_ffmpeg_backend, sync_ffmpeg_settings_event,
};
use ffmpegfreeui_rs_ui::remote::settings::SettingsEvent;
use ffmpegfreeui_rs_ui::state::{
    AppState, FFMPEG_NO_BINARY_MESSAGE, FfmpegEventOutcome, with_ffmpeg_permission_hint,
};
use ffmpegfreeui_rs_ui_web::core::ffmpeg::{
    FfmpegModel, SaveFailure, SavePlan, ScanEntry, ScanGroup, capabilities_request,
    map_save_failure, parse_capabilities_response, parse_scan_response, parse_state_response,
    scan_request, strip_scan_error_prefix,
};
use serde_json::{Value, json};

fn revision(ch: char) -> String {
    std::iter::repeat_n(ch, 64).collect()
}

fn state_body(
    revision: &str,
    custom_dirs: &[&str],
    assignments: &[(&str, &str)],
    resolved: &[(&str, &str, &str)],
) -> String {
    let resolved: Vec<Value> = resolved
        .iter()
        .map(|(feature, ffmpeg, ffprobe)| {
            json!({ "feature": feature, "ffmpeg": ffmpeg, "ffprobe": ffprobe })
        })
        .collect();
    let mut assignments_map = serde_json::Map::new();
    for (feature, dir) in assignments {
        assignments_map.insert((*feature).to_owned(), Value::String((*dir).to_owned()));
    }
    json!({
        "custom_dirs": custom_dirs,
        "feature_assignments": Value::Object(assignments_map),
        "resolved": resolved,
        "revision": revision,
    })
    .to_string()
}

fn resolved_row(feature: FfmpegFeature, dir: &str) -> (&'static str, String, String) {
    (
        feature.id(),
        format!("{dir}/ffmpeg"),
        format!("{dir}/ffprobe"),
    )
}

fn full_state_body(revision: &str) -> String {
    let primary = resolved_row(FfmpegFeature::PrimaryEncode, "/opt/ffmpeg");
    let media = resolved_row(FfmpegFeature::MediaInfo, "/opt/ffmpeg");
    let debug = resolved_row(FfmpegFeature::DebugPlayer, "/opt/debug");
    let concat = resolved_row(FfmpegFeature::Concat, "/opt/concat");
    let mux = resolved_row(FfmpegFeature::Mux, "/opt/mux");
    let extract = resolved_row(FfmpegFeature::Extract, "/opt/extract");
    let quality = resolved_row(FfmpegFeature::Quality, "/opt/quality");
    let bitrate = resolved_row(FfmpegFeature::Bitrate, "/opt/bitrate");
    let rows = [
        (&primary.0, primary.1.as_str(), primary.2.as_str()),
        (&media.0, media.1.as_str(), media.2.as_str()),
        (&debug.0, debug.1.as_str(), debug.2.as_str()),
        (&concat.0, concat.1.as_str(), concat.2.as_str()),
        (&mux.0, mux.1.as_str(), mux.2.as_str()),
        (&extract.0, extract.1.as_str(), extract.2.as_str()),
        (&quality.0, quality.1.as_str(), quality.2.as_str()),
        (&bitrate.0, bitrate.1.as_str(), bitrate.2.as_str()),
    ];
    let rows: Vec<Value> = rows
        .iter()
        .map(|(feature, ffmpeg, ffprobe)| {
            json!({ "feature": feature, "ffmpeg": ffmpeg, "ffprobe": ffprobe })
        })
        .collect();
    json!({
        "custom_dirs": ["/opt/ffmpeg", "/opt/mux"],
        "feature_assignments": {
            "primary_encode": "/opt/ffmpeg",
            "mux": "/opt/mux",
        },
        "resolved": rows,
        "revision": revision,
    })
    .to_string()
}

fn app_state(root: &str) -> AppState {
    AppState::new(DataPaths::from_root(root), Settings::default())
}

#[test]
fn state_maps_resolved_paths_and_assignments() {
    let rev = revision('a');
    let body = full_state_body(&rev);

    let snapshot = parse_state_response(&body).expect("state response parses");
    assert_eq!(snapshot.revision, rev);
    assert_eq!(
        snapshot.data.custom_dirs,
        vec!["/opt/ffmpeg".to_owned(), "/opt/mux".to_owned()]
    );
    assert_eq!(
        snapshot
            .data
            .feature_assignments
            .get("primary_encode")
            .map(String::as_str),
        Some("/opt/ffmpeg")
    );
    assert_eq!(
        snapshot
            .data
            .feature_assignments
            .get("mux")
            .map(String::as_str),
        Some("/opt/mux")
    );
    // Every one of the 8 features is mapped to its resolved ffmpeg/ffprobe paths.
    for feature in ALL_FFMPEG_FEATURES {
        let dir = match feature {
            FfmpegFeature::PrimaryEncode | FfmpegFeature::MediaInfo => "/opt/ffmpeg",
            FfmpegFeature::DebugPlayer => "/opt/debug",
            FfmpegFeature::Concat => "/opt/concat",
            FfmpegFeature::Mux => "/opt/mux",
            FfmpegFeature::Extract => "/opt/extract",
            FfmpegFeature::Quality => "/opt/quality",
            FfmpegFeature::Bitrate => "/opt/bitrate",
        };
        let programs = snapshot.data.resolved.get(feature);
        assert_eq!(programs.ffmpeg, PathBuf::from(format!("{dir}/ffmpeg")));
        assert_eq!(programs.ffprobe, PathBuf::from(format!("{dir}/ffprobe")));
    }

    let mut model = FfmpegModel::new();
    assert!(!model.is_loaded());
    assert_eq!(model.state(), None);
    assert_eq!(model.revision(), None);
    let expected = snapshot.data.clone();
    let event = model.apply_state(snapshot);
    assert_eq!(
        event,
        FfmpegEvent::State {
            data: expected.clone(),
        }
    );
    assert!(model.is_loaded());
    assert_eq!(model.state(), Some(&expected));
    assert_eq!(model.revision(), Some(rev.as_str()));

    let mut state = app_state("/tmp/ffmpeg-model-state-map");
    let outcome = state.apply_ffmpeg_event(event);
    assert_eq!(
        outcome,
        FfmpegEventOutcome {
            state_applied: true,
            versions_saved: false,
            request_capabilities: true,
        }
    );
    assert_eq!(
        state.settings.ffmpeg_versions.custom_dirs,
        vec!["/opt/ffmpeg".to_owned(), "/opt/mux".to_owned()]
    );
    assert_eq!(
        state
            .settings
            .ffmpeg_versions
            .assigned_dir(FfmpegFeature::PrimaryEncode),
        Some("/opt/ffmpeg")
    );
    assert_eq!(
        state
            .settings
            .ffmpeg_versions
            .assigned_dir(FfmpegFeature::Mux),
        Some("/opt/mux")
    );
    let primary = state.ffmpeg_paths.as_ref().expect("primary paths applied");
    assert_eq!(primary.ffmpeg, PathBuf::from("/opt/ffmpeg/ffmpeg"));
    assert_eq!(primary.ffprobe, PathBuf::from("/opt/ffmpeg/ffprobe"));
    assert_eq!(primary.ffplay, None);
    let table = state
        .ffmpeg_feature_paths
        .as_ref()
        .expect("8-feature table applied");
    assert_eq!(
        table.get(FfmpegFeature::MediaInfo).ffprobe,
        PathBuf::from("/opt/ffmpeg/ffprobe")
    );
    assert_eq!(
        table.get(FfmpegFeature::Bitrate).ffprobe,
        PathBuf::from("/opt/bitrate/ffprobe")
    );
    assert_eq!(
        table.get(FfmpegFeature::Bitrate).ffmpeg,
        PathBuf::from("/opt/bitrate/ffmpeg")
    );
    assert!(state.ffmpeg_available());

    // Bad/missing revision responses are rejected without touching state.
    assert!(parse_state_response("{}").is_err());
    assert!(
        parse_state_response(
            &json!({
                "custom_dirs": [],
                "feature_assignments": {},
                "resolved": [],
                "revision": "",
            })
            .to_string()
        )
        .is_err()
    );
    assert!(parse_state_response("{not json").is_err());
}

#[test]
fn scan_result_ignores_stale_generation() {
    // Request builders: POST /ffmpeg/scan with explicit directories + CSRF.
    let request = scan_request(&["/opt/ffmpeg".to_owned()]);
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/api/v1/ffmpeg/scan");
    assert!(request.csrf);
    assert_eq!(request.if_match, None);
    let body: Value =
        serde_json::from_str(request.body.as_deref().expect("scan body")).expect("json");
    assert_eq!(body, json!({ "directories": ["/opt/ffmpeg"] }));
    let defaults: Value = serde_json::from_str(
        scan_request(&[])
            .body
            .as_deref()
            .expect("scan body with no dirs"),
    )
    .expect("json");
    assert_eq!(defaults, json!({ "directories": [] }));

    // Scan DTO maps folders/groups/version/components/flags.
    let scan_body = json!({
        "entries": [
            {
                "folder": "/opt/current",
                "group": "current_dir",
                "version": "8.1.3",
                "components": ["ffmpeg", "ffprobe"],
                "shared": false,
                "available": true,
            },
            {
                "folder": "/opt/env",
                "group": "environment",
                "components": ["ffprobe"],
                "shared": true,
                "available": false,
            },
            {
                "folder": "/opt/ffmpeg",
                "group": "custom",
                "components": ["ffmpeg", "ffplay"],
                "shared": false,
                "available": true,
            },
        ]
    })
    .to_string();
    let entries: Vec<ScanEntry> = parse_scan_response(&scan_body).expect("scan response parses");
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].folder, "/opt/current");
    assert_eq!(entries[0].group, ScanGroup::CurrentDir);
    assert_eq!(entries[0].version.as_deref(), Some("8.1.3"));
    assert_eq!(
        entries[0].components,
        vec![FfmpegComponent::Ffmpeg, FfmpegComponent::Ffprobe]
    );
    assert!(!entries[0].shared && entries[0].available);
    assert_eq!(entries[1].group, ScanGroup::Environment);
    assert_eq!(entries[1].version, None);
    assert!(entries[1].shared && !entries[1].available);
    assert_eq!(entries[2].group, ScanGroup::Custom);
    assert_eq!(
        entries[2].components,
        vec![FfmpegComponent::Ffmpeg, FfmpegComponent::Ffplay]
    );
    assert!(parse_scan_response("{bad").is_err());

    // Backend model: only the latest requested generation is accepted.
    let mut model = FfmpegModel::new();
    model.begin_scan(2);
    assert!(!model.accept_scan(1), "older generation must be ignored");
    assert!(model.accept_scan(2));
    model.begin_scan(3);
    assert!(!model.accept_scan(2));
    assert!(model.accept_scan(3));

    // Page state machine / UI state: stale results never overwrite the page;
    // the current failure is reported in Chinese and stops the spinner.
    let mut state = app_state("/tmp/ffmpeg-model-scan");
    let generation = state.ffmpeg_versions.start_scan();
    let stale_outcome = state.apply_ffmpeg_event(FfmpegEvent::ScanFinished {
        generation: generation - 1,
        result: FfmpegVersionScanResult::Failed("过期原因".to_owned()),
    });
    assert_eq!(stale_outcome, FfmpegEventOutcome::default());
    assert!(state.ffmpeg_versions.error.is_none());
    assert!(state.ffmpeg_versions.scanning);
    assert!(state.notifications.is_empty());

    let outcome = state.apply_ffmpeg_event(FfmpegEvent::ScanFinished {
        generation,
        result: FfmpegVersionScanResult::Failed("错误原因".to_owned()),
    });
    assert_eq!(outcome, FfmpegEventOutcome::default());
    assert!(!state.ffmpeg_versions.scanning);
    assert_eq!(
        state.ffmpeg_versions.error.as_deref(),
        Some("扫描 FFmpeg 版本失败：错误原因")
    );
    assert!(
        state.notifications.back().is_some_and(|notice| {
            notice.level == NotificationLevel::Error
                && notice.text == "扫描 FFmpeg 版本失败：错误原因"
        }),
        "current scan failure must be visible: {:?}",
        state.notifications
    );

    // Server errors may already carry the Chinese scan prefix; strip it so
    // `handle_result` does not produce a doubled prefix.
    assert_eq!(
        strip_scan_error_prefix("扫描 FFmpeg 版本失败：工作线程失败"),
        "工作线程失败"
    );
    assert_eq!(strip_scan_error_prefix("其他错误"), "其他错误");
}

#[test]
fn save_versions_sends_if_match_and_updates_state() {
    let rev_a = revision('a');
    let rev_b = revision('b');
    let mut model = FfmpegModel::new();
    let initial = parse_state_response(&state_body(
        &rev_a,
        &["/opt/old"],
        &[("primary_encode", "/opt/old")],
        &[("primary_encode", "/opt/old/ffmpeg", "/opt/old/ffprobe")],
    ))
    .expect("initial state parses");
    let initial_data: FfmpegStateData = initial.data.clone();
    let _ = model.apply_state(initial);

    let mut next = FfmpegVersionSettings::default();
    next.add_custom_dir("/opt/old");
    next.add_custom_dir("/opt/ffmpeg");
    next.set_feature_dir(FfmpegFeature::PrimaryEncode, Some("/opt/ffmpeg"));
    next.set_feature_dir(FfmpegFeature::Mux, Some("/opt/ffmpeg"));
    // Unknown feature keys must never be submitted (server rejects them 422).
    next.feature_assignments
        .insert("unknown_feature".to_owned(), "/opt/unknown".to_owned());

    let request = match model.save_plan(&next) {
        SavePlan::Request(request) => request,
        other => panic!("expected a save request, got {other:?}"),
    };
    assert_eq!(request.method, "PUT");
    assert_eq!(request.path, "/api/v1/ffmpeg/versions");
    assert!(request.csrf);
    assert_eq!(
        request.if_match.as_deref(),
        Some(rev_a.as_str()),
        "If-Match must be the current server revision"
    );
    let body: Value =
        serde_json::from_str(request.body.as_deref().expect("PUT body")).expect("json body");
    assert_eq!(
        body["custom_dirs"],
        json!(["/opt/old", "/opt/ffmpeg"]),
        "custom dirs are sent in UI order"
    );
    assert_eq!(
        body["feature_assignments"],
        json!({ "primary_encode": "/opt/ffmpeg", "mux": "/opt/ffmpeg" }),
        "only explicit valid assignments are sent"
    );

    // No server baseline yet -> explicit NotLoaded (never guess If-Match).
    assert_eq!(FfmpegModel::new().save_plan(&next), SavePlan::NotLoaded);

    // Success response: new revision + re-resolved paths.
    let saved_body = state_body(
        &rev_b,
        &["/opt/old", "/opt/ffmpeg"],
        &[("primary_encode", "/opt/ffmpeg"), ("mux", "/opt/ffmpeg")],
        &[
            (
                "primary_encode",
                "/opt/ffmpeg/ffmpeg",
                "/opt/ffmpeg/ffprobe",
            ),
            ("mux", "/opt/ffmpeg/ffmpeg", "/opt/ffmpeg/ffprobe"),
        ],
    );
    let saved = parse_state_response(&saved_body).expect("saved state parses");
    let saved_data = saved.data.clone();
    let event = model.apply_saved(saved);
    let FfmpegEvent::VersionsSaved { data } = &event else {
        panic!("expected VersionsSaved, got {event:?}");
    };
    assert_eq!(data, &saved_data);
    assert_eq!(model.revision(), Some(rev_b.as_str()));
    assert_eq!(model.state(), Some(&saved_data));
    assert_eq!(
        model.save_plan(&next),
        SavePlan::NoChanges,
        "the same settings must not be saved twice against the new baseline"
    );
    // A later save uses the new revision.
    let mut later = next.clone();
    later.set_feature_dir(FfmpegFeature::Extract, Some("/opt/ffmpeg"));
    let later_request = match model.save_plan(&later) {
        SavePlan::Request(request) => request,
        other => panic!("expected a later request, got {other:?}"),
    };
    assert_eq!(later_request.if_match.as_deref(), Some(rev_b.as_str()));

    // Applying the save event updates AppState paths/settings and asks the
    // shell to refresh capabilities; old capabilities are cleared when the
    // primary executable changes.
    let mut state = app_state("/tmp/ffmpeg-model-save");
    let _ = state.apply_ffmpeg_event(FfmpegEvent::State {
        data: initial_data.clone(),
    });
    assert_eq!(
        state
            .ffmpeg_paths
            .as_ref()
            .map(|paths| paths.ffmpeg.clone()),
        Some(PathBuf::from("/opt/old/ffmpeg"))
    );
    state.capabilities_error = Some("旧能力错误".to_owned());
    state.capabilities_probing = true;
    let outcome = state.apply_ffmpeg_event(event);
    assert_eq!(
        outcome,
        FfmpegEventOutcome {
            state_applied: true,
            versions_saved: true,
            request_capabilities: true,
        }
    );
    assert_eq!(
        state
            .ffmpeg_paths
            .as_ref()
            .map(|paths| paths.ffmpeg.clone()),
        Some(PathBuf::from("/opt/ffmpeg/ffmpeg"))
    );
    assert_eq!(
        state
            .settings
            .ffmpeg_versions
            .assigned_dir(FfmpegFeature::Mux),
        Some("/opt/ffmpeg")
    );
    assert!(state.capabilities.is_none());
    assert!(state.capabilities_error.is_none());
    assert!(
        state
            .notifications
            .back()
            .is_some_and(|notice| notice.text == "FFmpeg 版本设置已保存")
    );
}

#[test]
fn conflict_409_reported_not_applied() {
    let rev_a = revision('a');
    let rev_conflict = revision('c');
    let mut model = FfmpegModel::new();
    let initial = parse_state_response(&state_body(
        &rev_a,
        &["/opt/old"],
        &[("primary_encode", "/opt/old")],
        &[("primary_encode", "/opt/old/ffmpeg", "/opt/old/ffprobe")],
    ))
    .expect("initial state parses");
    let initial_data = initial.data.clone();
    let _ = model.apply_state(initial);

    let mut next = FfmpegVersionSettings::default();
    next.add_custom_dir("/opt/old");
    next.add_custom_dir("/opt/ffmpeg");
    next.set_feature_dir(FfmpegFeature::PrimaryEncode, Some("/opt/ffmpeg"));

    let conflict_body = json!({
        "error": {
            "code": "settings_revision_conflict",
            "message": "设置已被修改，请刷新后重试",
            "details": { "current_revision": rev_conflict },
        }
    })
    .to_string();
    let failure = map_save_failure(409, &conflict_body);
    assert_eq!(
        failure,
        SaveFailure::Conflict {
            current_revision: rev_conflict.clone(),
        }
    );
    let event = failure.into_event("save_versions");
    let (op, message) = match &event {
        FfmpegEvent::Failed { op, message } => (op.clone(), message.clone()),
        other => panic!("409 must map to Failed, got {other:?}"),
    };
    assert_eq!(op, "save_versions");
    for needle in [
        "保存 FFmpeg 版本设置失败",
        "FFmpeg 版本设置已被其他会话修改",
        "请刷新后重试",
        "cccccccccccc",
    ] {
        assert!(message.contains(needle), "missing {needle:?} in {message}");
    }

    // The failed save never updates the cached server state/revision.
    assert_eq!(model.state(), Some(&initial_data));
    assert_eq!(model.revision(), Some(rev_a.as_str()));
    let retry = match model.save_plan(&next) {
        SavePlan::Request(request) => request,
        other => panic!("expected the still-old baseline, got {other:?}"),
    };
    assert_eq!(retry.if_match.as_deref(), Some(rev_a.as_str()));

    // UI state is not overwritten by a 409; the Chinese error is visible.
    let mut state = app_state("/tmp/ffmpeg-model-conflict");
    let _ = state.apply_ffmpeg_event(FfmpegEvent::State {
        data: initial_data.clone(),
    });
    let before_paths = state.ffmpeg_paths.clone();
    let before_settings = state.settings.ffmpeg_versions.clone();
    let outcome = state.apply_ffmpeg_event(event);
    assert_eq!(outcome, FfmpegEventOutcome::default());
    assert_eq!(state.ffmpeg_paths, before_paths);
    assert_eq!(state.settings.ffmpeg_versions, before_settings);
    assert!(
        state.notifications.back().is_some_and(|notice| {
            notice.level == NotificationLevel::Error && notice.text == message
        }),
        "409 failure must be visible: {:?}",
        state.notifications
    );

    // 422 field errors keep the server field/reason in the Chinese failure.
    let invalid_body = json!({
        "error": {
            "code": "invalid_settings_value",
            "message": "设置值无效（ffmpeg_versions.feature_assignments.unknown_feature）：未知的 FFmpeg 功能",
            "details": {
                "field": "ffmpeg_versions.feature_assignments.unknown_feature",
                "reason": "未知的 FFmpeg 功能",
            },
        }
    })
    .to_string();
    let failure = map_save_failure(422, &invalid_body);
    let (field, field_message) = match &failure {
        SaveFailure::FieldError { field, message } => (field.clone(), message.clone()),
        other => panic!("422 must map to FieldError, got {other:?}"),
    };
    assert_eq!(field, "ffmpeg_versions.feature_assignments.unknown_feature");
    assert!(field_message.contains("设置值无效"));
    let FfmpegEvent::Failed { message, .. } = failure.into_event("save_versions") else {
        panic!("422 must map to Failed");
    };
    assert!(message.contains("保存 FFmpeg 版本设置失败"));
    assert!(message.contains("未知的 FFmpeg 功能"));
    assert!(message.contains(&field));
}

#[test]
fn missing_ffmpeg_state_reports_unavailable() {
    assert_eq!(
        FFMPEG_NO_BINARY_MESSAGE,
        "未配置或未检测到 FFmpeg：请在容器内挂载 FFmpeg 目录（如 /opt/ffmpeg）并在本页添加、扫描并分配"
    );
    let rev = revision('a');
    let body = state_body(&rev, &["/opt/ffmpeg"], &[], &[]);
    let snapshot = parse_state_response(&body).expect("empty resolved state parses");
    let mut state = app_state("/tmp/ffmpeg-model-missing");
    let outcome = state.apply_ffmpeg_event(FfmpegEvent::State {
        data: snapshot.data,
    });
    assert_eq!(
        outcome,
        FfmpegEventOutcome {
            state_applied: true,
            versions_saved: false,
            request_capabilities: false,
        }
    );
    assert_eq!(
        state.settings.ffmpeg_versions.custom_dirs,
        vec!["/opt/ffmpeg".to_owned()]
    );
    assert!(state.ffmpeg_paths.is_none());
    assert!(state.ffmpeg_feature_paths.is_none());
    assert!(!state.ffmpeg_available());
    assert_eq!(
        state.capabilities_disabled_reason().as_deref(),
        Some(FFMPEG_NO_BINARY_MESSAGE)
    );
    assert!(state.capabilities.is_none());

    // All 8 entries present but with empty paths is also "unavailable"
    // (server's resolved list is empty).
    let empty_rows: Vec<(&str, &str, &str)> = ALL_FFMPEG_FEATURES
        .iter()
        .map(|feature| (feature.id(), "", ""))
        .collect();
    let body = state_body(&rev, &[], &[], &empty_rows);
    let snapshot = parse_state_response(&body).expect("empty-path state parses");
    state.apply_ffmpeg_event(FfmpegEvent::State {
        data: snapshot.data,
    });
    assert!(!state.ffmpeg_available());
    assert!(state.ffmpeg_paths.is_none());
    assert_eq!(
        state.capabilities_disabled_reason().as_deref(),
        Some(FFMPEG_NO_BINARY_MESSAGE)
    );

    // The service resolves bare component names (`ffmpeg`/`ffprobe`) when no
    // executable is found; those are not real paths and must also be reported
    // as unavailable (image has no bundled FFmpeg).
    let bare_rows: Vec<(&str, &str, &str)> = ALL_FFMPEG_FEATURES
        .iter()
        .map(|feature| (feature.id(), "ffmpeg", "ffprobe"))
        .collect();
    let body = state_body(&rev, &[], &[], &bare_rows);
    let snapshot = parse_state_response(&body).expect("bare-name state parses");
    state.apply_ffmpeg_event(FfmpegEvent::State {
        data: snapshot.data,
    });
    assert!(!state.ffmpeg_available());
    assert!(state.ffmpeg_paths.is_none());
    assert!(state.ffmpeg_feature_paths.is_none());
    assert_eq!(
        state.capabilities_disabled_reason().as_deref(),
        Some(FFMPEG_NO_BINARY_MESSAGE)
    );
}

#[test]
fn capability_failure_reason_survives_initial_empty_state_arrival() {
    // Startup requests `/ffmpeg` and `/ffmpeg/capabilities` concurrently. The
    // capability failure can arrive before the (empty) state snapshot; applying
    // the snapshot must not wipe the Chinese reason explaining why FFmpeg is
    // unavailable.
    let reason = "探测 FFmpeg 能力失败（ffmpeg）：无法启动 ffmpeg（ffmpeg）：Permission denied";
    // 权限类 FFmpeg 错误追加 chmod +x 可操作提示，同时保留原错误信息。
    let expected = with_ffmpeg_permission_hint(reason);
    let mut state = app_state("/tmp/ffmpeg-model-capability-race");
    state.apply_ffmpeg_event(FfmpegEvent::Capabilities {
        generation: 0,
        result: Err(reason.to_owned()),
    });
    assert_eq!(state.capabilities_error.as_deref(), Some(expected.as_str()));
    assert!(expected.starts_with(reason));
    assert!(expected.contains("chmod +x"));

    let rev = revision('a');
    let snapshot = parse_state_response(&state_body(&rev, &[], &[], &[])).expect("empty state");
    let outcome = state.apply_ffmpeg_event(FfmpegEvent::State {
        data: snapshot.data,
    });
    assert_eq!(
        outcome,
        FfmpegEventOutcome {
            state_applied: true,
            versions_saved: false,
            request_capabilities: false,
        }
    );
    assert!(!state.ffmpeg_available());
    assert_eq!(state.capabilities_error.as_deref(), Some(expected.as_str()));
    assert_eq!(
        state.capabilities_disabled_reason().as_deref(),
        Some(expected.as_str())
    );

    // When paths previously existed and disappear, stale capability state is
    // dropped (the no-FFmpeg hint is shown instead).
    let mut state = app_state("/tmp/ffmpeg-model-capability-stale");
    let snapshot = parse_state_response(&state_body(
        &rev,
        &["/opt/ffmpeg"],
        &[("primary_encode", "/opt/ffmpeg")],
        &[(
            "primary_encode",
            "/opt/ffmpeg/ffmpeg",
            "/opt/ffmpeg/ffprobe",
        )],
    ))
    .expect("resolved state");
    let _ = state.apply_ffmpeg_event(FfmpegEvent::State {
        data: snapshot.data,
    });
    assert!(state.ffmpeg_available());
    state.capabilities_error = Some("旧错误".to_owned());
    state.capabilities_probing = true;
    let snapshot = parse_state_response(&state_body(&rev, &[], &[], &[])).expect("empty state");
    state.apply_ffmpeg_event(FfmpegEvent::State {
        data: snapshot.data,
    });
    assert!(!state.ffmpeg_available());
    assert!(state.capabilities_error.is_none());
    assert!(!state.capabilities_probing);
}

#[test]
fn capabilities_error_disables_tools_with_reason() {
    let rev = revision('a');
    let mut state = app_state("/tmp/ffmpeg-model-capabilities");
    let snapshot = parse_state_response(&state_body(
        &rev,
        &["/opt/ffmpeg"],
        &[("primary_encode", "/opt/ffmpeg")],
        &[(
            "primary_encode",
            "/opt/ffmpeg/ffmpeg",
            "/opt/ffmpeg/ffprobe",
        )],
    ))
    .expect("state parses");
    let _ = state.apply_ffmpeg_event(FfmpegEvent::State {
        data: snapshot.data,
    });
    assert!(state.ffmpeg_available());

    // Capability response DTO parsing (8-feature request selects the feature).
    let capabilities_body = json!({
        "feature": "primary_encode",
        "ffmpeg": "/opt/ffmpeg/ffmpeg",
        "version": "ffmpeg version 8.1.3 Copyright (c) 2000-2025 the FFmpeg developers",
        "encoders": ["libx264", "libx265"],
        "filters": ["libvmaf", "scale"],
        "hwaccels": ["vaapi"],
        "formats": ["matroska", "mp4"],
        "vmaf_models": ["vmaf_v0.6.1"],
        "vmaf_hdr": true,
        "vmaf_cuda": false,
    })
    .to_string();
    let snapshot = parse_capabilities_response(&capabilities_body).expect("capabilities parse");
    assert_eq!(snapshot.feature, "primary_encode");
    assert_eq!(snapshot.ffmpeg, "/opt/ffmpeg/ffmpeg");
    assert!(snapshot.version.starts_with("ffmpeg version 8.1.3"));
    assert_eq!(snapshot.encoders, vec!["libx264", "libx265"]);
    assert_eq!(snapshot.filters, vec!["libvmaf", "scale"]);
    assert_eq!(snapshot.hwaccels, vec!["vaapi"]);
    assert_eq!(snapshot.formats, vec!["matroska", "mp4"]);
    assert_eq!(snapshot.vmaf_models, vec!["vmaf_v0.6.1"]);
    assert!(snapshot.vmaf_hdr);
    assert!(!snapshot.vmaf_cuda);
    let request = capabilities_request(FfmpegFeature::PrimaryEncode);
    assert_eq!(request.method, "GET");
    assert_eq!(
        request.path,
        "/api/v1/ffmpeg/capabilities?feature=primary_encode"
    );
    assert!(!request.csrf);
    assert_eq!(request.if_match, None);
    assert_eq!(
        capabilities_request(FfmpegFeature::MediaInfo).path,
        "/api/v1/ffmpeg/capabilities?feature=media_info"
    );
    assert!(parse_capabilities_response("{bad").is_err());

    // Capability failure disables tools/probe/queue consumers with a reason.
    let reason = "探测 FFmpeg 能力失败（/opt/ffmpeg/ffmpeg）：未找到可执行文件";
    state.capabilities_probing = true;
    let outcome = state.apply_ffmpeg_event(FfmpegEvent::Capabilities {
        generation: 7,
        result: Err(reason.to_owned()),
    });
    assert_eq!(outcome, FfmpegEventOutcome::default());
    assert!(!state.capabilities_probing);
    assert!(state.capabilities.is_none());
    assert_eq!(state.capabilities_error.as_deref(), Some(reason));
    assert_eq!(
        state.capabilities_disabled_reason().as_deref(),
        Some(reason)
    );
    assert!(
        state.notifications.back().is_some_and(|notice| {
            notice.level == NotificationLevel::Error && notice.text == reason
        }),
        "capability failure reason must be visible: {:?}",
        state.notifications
    );

    // Without an error the helper reports the not-yet-probed reason instead of
    // silently enabling tools.
    state.capabilities_error = None;
    assert!(
        state
            .capabilities_disabled_reason()
            .is_some_and(|reason| reason.contains("尚未探测"))
    );
    state.capabilities_probing = true;
    assert!(
        state
            .capabilities_disabled_reason()
            .is_some_and(|reason| reason.contains("正在探测"))
    );
}

#[test]
fn container_path_input_accepts_absolute_dir_and_rejects_empty() {
    assert_eq!(
        validate_container_path_input("/opt/ffmpeg").as_deref(),
        Ok("/opt/ffmpeg")
    );
    assert_eq!(
        validate_container_path_input("  /opt/ffmpeg/  ").as_deref(),
        Ok("/opt/ffmpeg")
    );
    assert_eq!(validate_container_path_input("/").as_deref(), Ok("/"));
    assert_eq!(validate_container_path_input("///").as_deref(), Ok("/"));
    assert_eq!(
        validate_container_path_input("/opt/ffmpeg/bin").as_deref(),
        Ok("/opt/ffmpeg/bin")
    );

    for empty in ["", "   ", "\t\n"] {
        let error = validate_container_path_input(empty).expect_err("empty input must be rejected");
        assert!(
            error.contains("请输入"),
            "empty error should be Chinese: {error}"
        );
        assert!(
            error.contains("/opt/ffmpeg") || error.contains("FFmpeg"),
            "empty error should show an example path: {error}"
        );
    }
    for relative in ["opt/ffmpeg", "./ffmpeg", "ffmpeg"] {
        let error =
            validate_container_path_input(relative).expect_err("relative path must be rejected");
        assert!(
            error.contains("绝对路径"),
            "relative error should explain what is expected: {error}"
        );
    }
    assert!(
        validate_container_path_input("/opt/ffmpeg\0bad").is_err(),
        "control characters must be rejected"
    );
}

#[test]
fn wasm_commands_map_to_ffmpeg_backend_commands() {
    assert_eq!(
        ffmpeg_command(&UiCommand::RecheckFfmpeg),
        Some(FfmpegCommand::Recheck)
    );
    assert_eq!(
        ffmpeg_command(&UiCommand::ScanFfmpegVersions { generation: 3 }),
        Some(FfmpegCommand::Scan { generation: 3 })
    );
    assert_eq!(ffmpeg_command(&UiCommand::SaveSettings), None);
    assert_eq!(
        ffmpeg_command(&UiCommand::Notify {
            level: NotificationLevel::Info,
            text: "x".to_owned(),
            anchor: None,
        }),
        None
    );
}

#[test]
fn settings_and_self_recovery_revision_sync_keeps_ffmpeg_save_if_match() {
    let rev_a = revision('a');
    let rev_b = revision('b');
    let rev_c = revision('c');
    let rev_d = revision('d');
    let server_ffmpeg = {
        let mut settings = FfmpegVersionSettings::default();
        settings.add_custom_dir("/opt/old");
        settings.set_feature_dir(FfmpegFeature::PrimaryEncode, Some("/opt/old"));
        settings
    };
    let mut model = FfmpegModel::new();
    let initial = parse_state_response(&state_body(
        &rev_a,
        &["/opt/old"],
        &[("primary_encode", "/opt/old")],
        &[("primary_encode", "/opt/old/ffmpeg", "/opt/old/ffprobe")],
    ))
    .expect("initial state");
    let _ = model.apply_state(initial);

    let mut next = FfmpegVersionSettings::default();
    next.add_custom_dir("/opt/old");
    next.add_custom_dir("/opt/ffmpeg");
    next.set_feature_dir(FfmpegFeature::PrimaryEncode, Some("/opt/ffmpeg"));

    let request = match model.save_plan(&next) {
        SavePlan::Request(request) => request,
        other => panic!("expected request before settings save, got {other:?}"),
    };
    assert_eq!(request.if_match.as_deref(), Some(rev_a.as_str()));

    // settings PATCH succeeds first: revision moves to `b`, FFmpeg
    // settings/baseline are unchanged; the next FFmpeg save must use `b`.
    let in_flight_get = model.begin_state_request();
    model.sync_settings_baseline(&rev_b, &server_ffmpeg);
    assert!(
        !model.accept_state_request(in_flight_get),
        "settings revision sync must drop a GET issued before it"
    );
    assert_eq!(model.revision(), Some(rev_b.as_str()));
    assert_eq!(
        model.state().map(|state| state.custom_dirs.clone()),
        Some(vec!["/opt/old".to_owned()])
    );
    let request = match model.save_plan(&next) {
        SavePlan::Request(request) => request,
        other => panic!("expected request after settings save, got {other:?}"),
    };
    assert_eq!(
        request.if_match.as_deref(),
        Some(rev_b.as_str()),
        "FFmpeg save must follow the settings revision"
    );

    // Self-recovery PUT succeeds next: revision moves to `c` (no settings
    // snapshot in the event); the FFmpeg save must use `c`.
    let in_flight_get = model.begin_state_request();
    model.sync_settings_revision(&rev_c);
    assert!(
        !model.accept_state_request(in_flight_get),
        "self-recovery revision sync must drop a GET issued before it"
    );
    assert_eq!(model.revision(), Some(rev_c.as_str()));
    let request = match model.save_plan(&next) {
        SavePlan::Request(request) => request,
        other => panic!("expected request after self-recovery, got {other:?}"),
    };
    assert_eq!(
        request.if_match.as_deref(),
        Some(rev_c.as_str()),
        "FFmpeg save must follow self-recovery revision updates"
    );

    // The FFmpeg save itself succeeds with revision `d`.
    let saved = parse_state_response(&state_body(
        &rev_d,
        &["/opt/old", "/opt/ffmpeg"],
        &[("primary_encode", "/opt/ffmpeg")],
        &[(
            "primary_encode",
            "/opt/ffmpeg/ffmpeg",
            "/opt/ffmpeg/ffprobe",
        )],
    ))
    .expect("saved state");
    let _ = model.apply_saved(saved);
    assert_eq!(model.revision(), Some(rev_d.as_str()));
    assert_eq!(model.save_plan(&next), SavePlan::NoChanges);

    // Empty revisions never erase the current baseline.
    model.sync_settings_revision("  ");
    model.sync_settings_baseline("", &server_ffmpeg);
    assert_eq!(model.revision(), Some(rev_d.as_str()));
}

#[test]
fn reprobe_state_preserves_unsaved_ffmpeg_edits() {
    let rev_a = revision('a');
    let mut state = app_state("/tmp/ffmpeg-model-reprobe-edits");
    let initial = parse_state_response(&state_body(
        &rev_a,
        &["/opt/old"],
        &[("primary_encode", "/opt/old")],
        &[("primary_encode", "/opt/old/ffmpeg", "/opt/old/ffprobe")],
    ))
    .expect("initial state");
    let _ = state.apply_ffmpeg_event(FfmpegEvent::State { data: initial.data });
    assert_eq!(
        state.ffmpeg_versions_baseline, state.settings.ffmpeg_versions,
        "after adopting server state the baseline equals local settings"
    );

    // Unsaved local edits: add a dir and assign Primary to it.
    state.settings.ffmpeg_versions.add_custom_dir("/opt/new");
    state
        .settings
        .ffmpeg_versions
        .set_feature_dir(FfmpegFeature::PrimaryEncode, Some("/opt/new"));
    let local_before = state.settings.ffmpeg_versions.clone();
    assert_ne!(local_before, state.ffmpeg_versions_baseline);

    // A re-probe GET /ffmpeg response arrives (new revision; same server
    // baseline). It must refresh resolved paths/capabilities without wiping
    // the unsaved local edits, and the server baseline must follow the GET.
    let reprobe = parse_state_response(&state_body(
        &revision('b'),
        &["/opt/old"],
        &[("primary_encode", "/opt/old")],
        &[("primary_encode", "/opt/old/ffmpeg", "/opt/old/ffprobe")],
    ))
    .expect("reprobe state");
    let outcome = state.apply_ffmpeg_event(FfmpegEvent::State { data: reprobe.data });
    assert!(outcome.state_applied);
    assert_eq!(
        state.settings.ffmpeg_versions, local_before,
        "re-probe must not overwrite unsaved local FFmpeg edits"
    );
    assert_eq!(
        state.ffmpeg_versions_baseline.custom_dirs,
        vec!["/opt/old".to_owned()]
    );
    assert_eq!(
        state
            .ffmpeg_versions_baseline
            .assigned_dir(FfmpegFeature::PrimaryEncode),
        Some("/opt/old")
    );
    assert_eq!(
        state
            .ffmpeg_paths
            .as_ref()
            .map(|paths| paths.ffmpeg.clone()),
        Some(PathBuf::from("/opt/old/ffmpeg")),
        "resolved paths still follow the server snapshot"
    );

    // Without local edits the server snapshot is adopted again.
    state.settings.ffmpeg_versions = state.ffmpeg_versions_baseline.clone();
    let adopted = parse_state_response(&state_body(
        &revision('c'),
        &["/opt/adopted"],
        &[("primary_encode", "/opt/adopted")],
        &[(
            "primary_encode",
            "/opt/adopted/ffmpeg",
            "/opt/adopted/ffprobe",
        )],
    ))
    .expect("adopted state");
    let _ = state.apply_ffmpeg_event(FfmpegEvent::State { data: adopted.data });
    assert_eq!(
        state.settings.ffmpeg_versions.custom_dirs,
        vec!["/opt/adopted".to_owned()]
    );
    assert_eq!(
        state.ffmpeg_versions_baseline.custom_dirs,
        vec!["/opt/adopted".to_owned()]
    );
}

#[test]
fn stale_state_load_after_save_is_ignored() {
    let mut model = FfmpegModel::new();
    let before_save = model.begin_state_request();
    let _ = model.apply_state(
        parse_state_response(&state_body(
            &revision('a'),
            &["/opt/old"],
            &[("primary_encode", "/opt/old")],
            &[("primary_encode", "/opt/old/ffmpeg", "/opt/old/ffprobe")],
        ))
        .expect("initial"),
    );

    // A GET /ffmpeg issued before save starts must be dropped once a save
    // begins, otherwise its late response would overwrite the saved state.
    let stale_before_save = model.begin_state_request();
    model.begin_save();
    assert!(
        !model.accept_state_request(stale_before_save),
        "GET issued before save must be dropped"
    );
    assert!(
        !model.accept_state_request(before_save),
        "older GET must remain dropped"
    );

    // A GET issued while the save is in flight is dropped when the save
    // response applies (the save response is the authoritative new baseline).
    let during_save = model.begin_state_request();
    let saved = parse_state_response(&state_body(
        &revision('b'),
        &["/opt/new"],
        &[("primary_encode", "/opt/new")],
        &[("primary_encode", "/opt/new/ffmpeg", "/opt/new/ffprobe")],
    ))
    .expect("saved");
    let _ = model.apply_saved(saved);
    assert!(
        !model.accept_state_request(during_save),
        "GET issued during save must be dropped after VersionsSaved"
    );
    assert_eq!(model.revision(), Some(revision('b').as_str()));
    assert_eq!(
        model.state().map(|state| state.custom_dirs.clone()),
        Some(vec!["/opt/new".to_owned()])
    );

    // A fresh GET issued after the save is accepted, and a newer GET
    // supersedes an older one.
    let after_save = model.begin_state_request();
    assert!(model.accept_state_request(after_save));
    let newer = model.begin_state_request();
    assert!(!model.accept_state_request(after_save));
    assert!(model.accept_state_request(newer));
}

#[test]
fn resolved_paths_with_capability_failure_do_not_show_mount_hint() {
    let rev = revision('a');
    let mut state = app_state("/tmp/ffmpeg-model-capability-hint");
    let snapshot = parse_state_response(&state_body(
        &rev,
        &["/opt/ffmpeg"],
        &[("primary_encode", "/opt/ffmpeg")],
        &[(
            "primary_encode",
            "/opt/ffmpeg/ffmpeg",
            "/opt/ffmpeg/ffprobe",
        )],
    ))
    .expect("resolved state");
    let _ = state.apply_ffmpeg_event(FfmpegEvent::State {
        data: snapshot.data,
    });
    assert!(state.ffmpeg_available());
    assert_eq!(state.ffmpeg_unconfigured_hint(), None);

    let reason = "探测 FFmpeg 能力失败（/opt/ffmpeg/ffmpeg）：未找到可执行文件";
    state.apply_ffmpeg_event(FfmpegEvent::Capabilities {
        generation: 1,
        result: Err(reason.to_owned()),
    });
    assert!(
        state.ffmpeg_available(),
        "resolved paths still exist after a capability failure"
    );
    assert_eq!(
        state.ffmpeg_unconfigured_hint(),
        None,
        "resolved paths exist: this is a capability failure, not an unconfigured mount"
    );
    assert_eq!(
        state.capabilities_disabled_reason().as_deref(),
        Some(reason)
    );

    // Without resolved paths the mount/configure hint is shown.
    let empty = parse_state_response(&state_body(&rev, &[], &[], &[])).expect("empty state");
    state.apply_ffmpeg_event(FfmpegEvent::State { data: empty.data });
    assert!(!state.ffmpeg_available());
    assert_eq!(
        state.ffmpeg_unconfigured_hint(),
        Some(FFMPEG_NO_BINARY_MESSAGE)
    );
}

#[test]
fn settings_events_sync_ffmpeg_backend_if_match_baseline() {
    #[derive(Debug, Clone, PartialEq)]
    enum SyncCall {
        Baseline {
            revision: String,
            custom_dirs: Vec<String>,
        },
        Revision(String),
    }

    struct RecordingBackend {
        calls: Arc<Mutex<Vec<SyncCall>>>,
    }

    impl FfmpegBackend for RecordingBackend {
        fn request_state(&self) {}

        fn scan(&self, _generation: u64, _dirs: &[String]) {}

        fn save_versions(&self, _settings: &FfmpegVersionSettings) {}

        fn request_capabilities(&self, _feature: FfmpegFeature, _generation: u64) {}

        fn state(&self) -> Option<FfmpegStateData> {
            None
        }

        fn take_events(&self) -> Vec<FfmpegEvent> {
            Vec::new()
        }

        fn sync_settings_revision(&self, revision: &str) {
            self.calls
                .lock()
                .expect("sync calls lock")
                .push(SyncCall::Revision(revision.to_owned()));
        }

        fn sync_settings_baseline(&self, revision: &str, settings: &FfmpegVersionSettings) {
            self.calls
                .lock()
                .expect("sync calls lock")
                .push(SyncCall::Baseline {
                    revision: revision.to_owned(),
                    custom_dirs: settings.custom_dirs.clone(),
                });
        }
    }

    let calls = Arc::new(Mutex::new(Vec::new()));
    let backend: Arc<dyn FfmpegBackend> = Arc::new(RecordingBackend {
        calls: Arc::clone(&calls),
    });
    assert!(
        install_ffmpeg_backend(backend).is_ok(),
        "test FFmpeg backend installs once"
    );

    let mut settings = Settings::default();
    settings.ffmpeg_versions.add_custom_dir("/opt/ffmpeg");

    // Loaded/Saved carry settings + revision -> baseline sync.
    assert!(sync_ffmpeg_settings_event(&SettingsEvent::Saved {
        settings: settings.clone(),
        revision: revision('b'),
    }));
    // SelfRecovery carries only the new revision -> revision sync.
    assert!(sync_ffmpeg_settings_event(&SettingsEvent::SelfRecovery {
        enabled: true,
        revision: revision('c'),
    }));
    assert!(sync_ffmpeg_settings_event(&SettingsEvent::Loaded {
        settings,
        revision: revision('d'),
    }));
    // Events without a new revision do not touch the FFmpeg baseline.
    assert!(!sync_ffmpeg_settings_event(&SettingsEvent::Conflict {
        current_revision: revision('e'),
    }));
    assert!(!sync_ffmpeg_settings_event(&SettingsEvent::FieldError {
        field: "queue.concurrency".to_owned(),
        message: "设置值无效".to_owned(),
    }));
    assert!(!sync_ffmpeg_settings_event(&SettingsEvent::Failed {
        op: "save".to_owned(),
        message: "失败".to_owned(),
    }));

    assert_eq!(
        calls.lock().expect("sync calls lock").as_slice(),
        &[
            SyncCall::Baseline {
                revision: revision('b'),
                custom_dirs: vec!["/opt/ffmpeg".to_owned()],
            },
            SyncCall::Revision(revision('c')),
            SyncCall::Baseline {
                revision: revision('d'),
                custom_dirs: vec!["/opt/ffmpeg".to_owned()],
            },
        ]
    );
}
