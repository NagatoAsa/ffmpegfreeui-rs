//! FFmpeg 版本/扫描/能力集成测试（`/api/v1/ffmpeg*`）。
//!
//! - `GET /ffmpeg`：从当前设置读取 `custom_dirs`/`feature_assignments`，返回 8 功能解析结果
//!   （顺序与 `ALL_FFMPEG_FEATURES` 一致）与当前 revision；
//! - `PUT /ffmpeg/versions`：If-Match 同设置规则（缺 428/格式错 400/陈旧 409/合法接受带引号
//!   或不带引号），校验→保存→共享 `FfmpegService` 重解析→`runtime.reload_settings`→返回
//!   同 GET + 新 revision/ETag；未知功能 422 `invalid_settings_value` 零改动；
//! - `POST /ffmpeg/scan`：`spawn_blocking` 扫描假目录，不写设置；
//! - `GET /ffmpeg/capabilities`：默认 Primary，支持可选 `?feature=<稳定 id>`（扩展），
//!   `spawn_blocking` + 缓存；缺失 ffmpeg → 503 `service_unavailable` 明确错误；
//! - 写路由 CSRF+Origin 由 settings.rs 的跨路由测试覆盖；本文件写请求均携带合法 CSRF+Origin。

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use ffmpegfreeui_rs_core::ffmpeg::{ALL_FFMPEG_FEATURES, FfmpegComponent, FfmpegFeature};
use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
use ffmpegfreeui_rs_platform::data_dir_lock::DataDirLock;
use ffmpegfreeui_rs_web::{AppState, build_router};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use support::*;
use tower::ServiceExt;

const HOST: &str = "example.test";
const ORIGIN: &str = "http://example.test";

/// 持有可观察的 `AppState` 与数据目录锁（Drop 时停后台服务/运行时再释放锁）。
struct StateApp {
    state: Arc<AppState>,
    _lock: DataDirLock,
}

impl Drop for StateApp {
    fn drop(&mut self) {
        self.state.cancel_background_services();
        let _ = self.state.shutdown_runtime();
    }
}

fn state_router(fixtures: &Fixtures) -> (Router, StateApp) {
    let bootstrap =
        AppState::bootstrap_with_media_roots(fixtures.config(), Some(vec![fixtures.media.clone()]))
            .expect("启动测试 AppState 失败");
    let state = bootstrap.state;
    let app = StateApp {
        state: Arc::clone(&state),
        _lock: bootstrap.lock,
    };
    (build_router(state), app)
}

fn sha256_hex(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn settings_path(fixtures: &Fixtures) -> PathBuf {
    fixtures.data.join("Settings.json")
}

fn file_sha256(path: &Path) -> String {
    sha256_hex(&fs::read(path).expect("读取设置文件失败"))
}

fn write_settings(fixtures: &Fixtures, settings: &Settings) {
    let paths = DataPaths::from_root(&fixtures.data);
    paths.ensure_dirs().expect("创建测试数据目录失败");
    let text = settings.to_json_pretty().expect("序列化设置失败");
    fs::write(&paths.settings_file, text).expect("写设置文件失败");
}

/// 写可执行测试文件（Unix 设 0755；Windows 仅需要文件存在）。
fn write_executable(path: &Path, content: &[u8]) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).expect("创建测试目录失败");
    }
    fs::write(path, content).expect("写测试文件失败");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = fs::metadata(path).expect("读取元数据失败").permissions();
        permissions.set_mode(0o755);
        fs::set_permissions(path, permissions).expect("设置可执行权限失败");
    }
}

/// 创建含 ffmpeg/ffprobe（平台文件名）的临时工具目录，返回两者路径。
fn write_tool_dir(dir: &Path) -> (PathBuf, PathBuf) {
    let ffmpeg = dir.join(FfmpegComponent::Ffmpeg.file_name());
    let ffprobe = dir.join(FfmpegComponent::Ffprobe.file_name());
    write_executable(&ffmpeg, b"#!/bin/sh\nexit 0\n");
    write_executable(&ffprobe, b"#!/bin/sh\nexit 0\n");
    (ffmpeg, ffprobe)
}

async fn authed_get(router: &Router, session: &SessionCookie, uri: &str) -> Response {
    send_authed(
        router,
        session,
        Method::GET,
        uri,
        HOST,
        None,
        None,
        Body::empty(),
    )
    .await
}

async fn authed_json(
    router: &Router,
    session: &SessionCookie,
    method: Method,
    uri: &str,
    if_match: Option<&str>,
    body: &str,
) -> Response {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("cookie", session.cookie.clone())
        .header("host", HOST)
        .header("origin", ORIGIN)
        .header("x-csrf-token", session.csrf.clone())
        .header("content-type", "application/json");
    if let Some(if_match) = if_match {
        builder = builder.header("if-match", if_match);
    }
    router
        .clone()
        .oneshot(
            builder
                .body(Body::from(body.to_owned()))
                .expect("构造测试请求失败"),
        )
        .await
        .expect("路由服务返回错误")
}

async fn take_json(response: Response) -> (StatusCode, Option<String>, Value) {
    let status = response.status();
    let etag = header(&response, "etag").map(str::to_owned);
    let body = read_json(response).await;
    (status, etag, body)
}

async fn error_body(response: Response, expected_status: StatusCode, expected_code: &str) -> Value {
    assert_eq!(
        response.status(),
        expected_status,
        "HTTP 状态码不符（期望 {expected_status}）"
    );
    let body = read_json(response).await;
    assert_eq!(body["error"]["code"], expected_code, "错误响应体：{body}");
    let message = body["error"]["message"]
        .as_str()
        .expect("错误消息应为字符串");
    assert!(!message.is_empty(), "错误消息不得为空：{body}");
    body
}

/// 当前 `GET /settings` 的 `(body, revision, ETag)`（断言 200）。
async fn current_settings(router: &Router, session: &SessionCookie) -> (Value, String, String) {
    let (status, etag, body) =
        take_json(authed_get(router, session, "/api/v1/settings").await).await;
    assert_eq!(status, StatusCode::OK, "GET /settings 应成功：{body}");
    let revision = body["revision"]
        .as_str()
        .unwrap_or_else(|| panic!("GET /settings 缺少 revision：{body}"))
        .to_owned();
    let etag = etag.unwrap_or_else(|| panic!("GET /settings 缺少 ETag：{body}"));
    (body, revision, etag)
}

#[tokio::test]
async fn ffmpeg_get_returns_resolved_and_revision() {
    let fixtures = Fixtures::new("ffmpeg-get", true);
    let tool_dir = fixtures.root().join("tool");
    let (ffmpeg_bin, ffprobe_bin) = write_tool_dir(&tool_dir);
    let dir_text = tool_dir.to_string_lossy().into_owned();
    let mut settings = Settings::default();
    settings
        .ffmpeg_versions
        .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&dir_text));
    settings.ffmpeg_versions.add_custom_dir(&dir_text);
    write_settings(&fixtures, &settings);

    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let (status, _etag, body) =
        take_json(authed_get(&router, &session, "/api/v1/ffmpeg").await).await;
    assert_eq!(status, StatusCode::OK, "GET /ffmpeg 应成功：{body}");
    let revision = body["revision"].as_str().expect("revision 字符串");
    assert_eq!(revision, file_sha256(&settings_path(&fixtures)));
    assert_eq!(body["custom_dirs"], json!([dir_text]));
    assert_eq!(body["feature_assignments"]["primary_encode"], dir_text);

    let resolved = body["resolved"].as_array().expect("resolved 数组");
    assert_eq!(resolved.len(), 8, "应解析全部 8 个功能");
    let expected_ffmpeg = ffmpeg_bin.to_string_lossy().into_owned();
    let expected_ffprobe = ffprobe_bin.to_string_lossy().into_owned();
    for (entry, feature) in resolved.iter().zip(ALL_FFMPEG_FEATURES.iter()) {
        assert_eq!(entry["feature"], feature.id(), "resolved 顺序/功能 id");
        assert_eq!(
            entry["ffmpeg"],
            expected_ffmpeg,
            "{} 的 ffmpeg 路径",
            feature.id()
        );
        assert_eq!(
            entry["ffprobe"],
            expected_ffprobe,
            "{} 的 ffprobe 路径",
            feature.id()
        );
    }
}

#[tokio::test]
async fn ffmpeg_versions_update_requires_if_match_and_returns_new_revision() {
    let fixtures = Fixtures::new("ffmpeg-versions", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let (_, r0, _) = current_settings(&router, &session).await;
    let tool_dir = fixtures.root().join("tool");
    let (ffmpeg_bin, ffprobe_bin) = write_tool_dir(&tool_dir);
    let dir_text = tool_dir.to_string_lossy().into_owned();
    let body = json!({
        "custom_dirs": [format!("{dir_text}/")],
        "feature_assignments": {"primary_encode": dir_text},
    });
    let before = fs::read(settings_path(&fixtures)).expect("读取设置文件");

    // 缺 If-Match → 428。
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/ffmpeg/versions",
        None,
        &body.to_string(),
    )
    .await;
    let _ = error_body(
        response,
        StatusCode::PRECONDITION_REQUIRED,
        "precondition_required",
    )
    .await;
    assert_eq!(
        fs::read(settings_path(&fixtures)).expect("读取设置文件"),
        before
    );

    // 格式错 → 400 bad_request。
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/ffmpeg/versions",
        Some("not-a-hex-revision"),
        &body.to_string(),
    )
    .await;
    let _ = error_body(response, StatusCode::BAD_REQUEST, "bad_request").await;
    assert_eq!(
        fs::read(settings_path(&fixtures)).expect("读取设置文件"),
        before
    );

    // 陈旧 revision → 409 + details.current_revision。
    let stale = "0".repeat(64);
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/ffmpeg/versions",
        Some(&stale),
        &body.to_string(),
    )
    .await;
    let error = error_body(response, StatusCode::CONFLICT, "settings_revision_conflict").await;
    assert_eq!(error["error"]["details"]["current_revision"], r0);
    assert_eq!(
        fs::read(settings_path(&fixtures)).expect("读取设置文件"),
        before
    );

    // 合法更新（不带引号 If-Match）→ 200 + 新 revision/ETag + 同 GET 形状。
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/ffmpeg/versions",
        Some(&r0),
        &body.to_string(),
    )
    .await;
    let (status, etag, body) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "合法更新应成功：{body}");
    let r1 = body["revision"]
        .as_str()
        .expect("响应应包含新 revision")
        .to_owned();
    assert_ne!(r1, r0);
    let expected_etag = format!("\"{r1}\"");
    assert_eq!(etag.as_deref(), Some(expected_etag.as_str()));
    let bytes = fs::read(settings_path(&fixtures)).expect("读取设置文件");
    assert_eq!(r1, sha256_hex(&bytes));
    assert_eq!(body["custom_dirs"], json!([dir_text]));
    assert_eq!(body["feature_assignments"]["primary_encode"], dir_text);
    let resolved = body["resolved"].as_array().expect("resolved 数组");
    assert_eq!(resolved.len(), 8);
    let expected_ffmpeg = ffmpeg_bin.to_string_lossy().into_owned();
    let expected_ffprobe = ffprobe_bin.to_string_lossy().into_owned();
    for (entry, feature) in resolved.iter().zip(ALL_FFMPEG_FEATURES.iter()) {
        assert_eq!(entry["feature"], feature.id());
        assert_eq!(entry["ffmpeg"], expected_ffmpeg);
        assert_eq!(entry["ffprobe"], expected_ffprobe);
    }
    let persisted = Settings::from_json(&String::from_utf8_lossy(&bytes)).expect("设置可解析");
    assert_eq!(
        persisted
            .ffmpeg_versions
            .feature_assignments
            .get("primary_encode"),
        Some(&dir_text)
    );

    // 第二次更新（带引号 If-Match）：null 删除分配、保留其它显式分配。
    let second_body = json!({
        "custom_dirs": [dir_text],
        "feature_assignments": {"primary_encode": null, "quality": dir_text},
    });
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/ffmpeg/versions",
        Some(&expected_etag),
        &second_body.to_string(),
    )
    .await;
    let (status, etag2, body2) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "第二次更新应成功：{body2}");
    let r2 = body2["revision"]
        .as_str()
        .expect("响应应包含新 revision")
        .to_owned();
    assert_ne!(r2, r1);
    let expected_etag2 = format!("\"{r2}\"");
    assert_eq!(etag2.as_deref(), Some(expected_etag2.as_str()));
    assert!(
        body2["feature_assignments"].get("primary_encode").is_none(),
        "null 应删除 primary_encode 分配：{body2}"
    );
    assert_eq!(body2["feature_assignments"]["quality"], dir_text);
    let bytes2 = fs::read(settings_path(&fixtures)).expect("读取设置文件");
    assert_eq!(r2, sha256_hex(&bytes2));
}

#[tokio::test]
async fn ffmpeg_versions_update_reloads_feature_programs() {
    let fixtures = Fixtures::new("ffmpeg-versions-reload", true);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let (_, r0, _) = current_settings(&router, &session).await;
    let tool_a = fixtures.root().join("tool-a");
    let tool_b = fixtures.root().join("tool-b");
    let (a_ffmpeg, a_ffprobe) = write_tool_dir(&tool_a);
    let (b_ffmpeg, _b_ffprobe) = write_tool_dir(&tool_b);
    let a_text = tool_a.to_string_lossy().into_owned();
    let b_text = tool_b.to_string_lossy().into_owned();
    let body = json!({
        "custom_dirs": [a_text, b_text],
        "feature_assignments": {"primary_encode": a_text, "quality": b_text},
    });
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/ffmpeg/versions",
        Some(&r0),
        &body.to_string(),
    )
    .await;
    let (status, _, response_body) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "更新应成功：{response_body}");

    // 1) 共享 FfmpegService（ToolService 同一实例）重解析出新路径。
    {
        let ffmpeg = app.state.ffmpeg.lock().expect("ffmpeg 锁");
        assert_eq!(
            ffmpeg.resolve(FfmpegFeature::PrimaryEncode).ffmpeg,
            a_ffmpeg,
            "PrimaryEncode 应解析到 tool-a"
        );
        assert_eq!(
            ffmpeg.resolve(FfmpegFeature::Quality).ffmpeg,
            b_ffmpeg,
            "Quality 应解析到 tool-b"
        );
        assert_eq!(
            ffmpeg.resolve(FfmpegFeature::Mux).ffmpeg,
            a_ffmpeg,
            "未显式分配的 Mux 应回退主要编码目录"
        );
        assert_eq!(
            ffmpeg.resolve(FfmpegFeature::Mux).ffprobe,
            a_ffprobe,
            "回退应使用主要编码目录的 ffprobe"
        );
    }

    // 2) runtime 重载后的命令行/展示功能路径表（引擎可见配置）已更新。
    {
        let runtime = app.state.runtime.lock().expect("运行时锁");
        let table = runtime
            .as_ref()
            .expect("服务运行时应在运行")
            .queue()
            .command_settings()
            .feature_programs;
        assert_eq!(
            table.get(FfmpegFeature::PrimaryEncode).ffmpeg,
            a_ffmpeg,
            "runtime 功能路径表 PrimaryEncode"
        );
        assert_eq!(
            table.get(FfmpegFeature::Quality).ffmpeg,
            b_ffmpeg,
            "runtime 功能路径表 Quality"
        );
        assert_eq!(
            table.get(FfmpegFeature::Quality).ffprobe,
            tool_b.join(FfmpegComponent::Ffprobe.file_name()),
            "runtime 功能路径表 Quality.ffprobe"
        );
    }

    // 3) 响应本身与 GET 同形状（8 功能 resolved）。
    let resolved = response_body["resolved"].as_array().expect("resolved 数组");
    assert_eq!(resolved.len(), 8);
    for entry in resolved {
        let feature = entry["feature"].as_str().expect("feature 字符串");
        let expected_ffmpeg = if feature == "quality" {
            b_ffmpeg.to_string_lossy().into_owned()
        } else {
            a_ffmpeg.to_string_lossy().into_owned()
        };
        assert_eq!(
            entry["ffmpeg"], expected_ffmpeg,
            "resolved[{feature}].ffmpeg"
        );
    }
}

#[tokio::test]
async fn ffmpeg_versions_update_rejects_unknown_feature_422() {
    let fixtures = Fixtures::new("ffmpeg-versions-unknown", true);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let (_, r0, _) = current_settings(&router, &session).await;
    let tool_dir = fixtures.root().join("tool");
    write_tool_dir(&tool_dir);
    let dir_text = tool_dir.to_string_lossy().into_owned();
    let before = fs::read(settings_path(&fixtures)).expect("读取设置文件");
    let before_primary = {
        let ffmpeg = app.state.ffmpeg.lock().expect("ffmpeg 锁");
        ffmpeg.resolve(FfmpegFeature::PrimaryEncode)
    };
    let body = json!({
        "custom_dirs": [dir_text],
        "feature_assignments": {
            "primary_encode": dir_text,
            "zzz_unknown": dir_text,
        },
    });
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/ffmpeg/versions",
        Some(&r0),
        &body.to_string(),
    )
    .await;
    let error = error_body(
        response,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_settings_value",
    )
    .await;
    assert_eq!(
        error["error"]["details"]["field"],
        "ffmpeg_versions.feature_assignments.zzz_unknown"
    );
    let reason = error["error"]["details"]["reason"]
        .as_str()
        .expect("details.reason 应为字符串");
    assert!(!reason.is_empty(), "details.reason 不得为空");
    assert_eq!(
        fs::read(settings_path(&fixtures)).expect("读取设置文件"),
        before,
        "未知功能必须零写入（含同请求中的合法 primary_encode）"
    );
    let (_, after_revision, _) = current_settings(&router, &session).await;
    assert_eq!(after_revision, r0);
    let after_primary = {
        let ffmpeg = app.state.ffmpeg.lock().expect("ffmpeg 锁");
        ffmpeg.resolve(FfmpegFeature::PrimaryEncode)
    };
    assert_eq!(
        after_primary, before_primary,
        "未知功能被拒时共享 FfmpegService 不得重解析"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn ffmpeg_scan_does_not_mutate_settings_and_returns_entries() {
    let fixtures = Fixtures::new("ffmpeg-scan", true);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let tool_dir = fixtures.root().join("scan-tool");
    let script = "#!/bin/sh\nif [ \"$1\" = \"-version\" ]; then echo \"ffmpeg version 9.1.2 Copyright (c) 2000-2026 the FFmpeg developers\"; exit 0; fi\nexit 1\n";
    write_executable(&tool_dir.join("ffmpeg"), script.as_bytes());

    let before_bytes = fs::read(settings_path(&fixtures)).expect("读取设置文件");
    let (_, before_revision, _) = current_settings(&router, &session).await;
    let before_primary = {
        let ffmpeg = app.state.ffmpeg.lock().expect("ffmpeg 锁");
        ffmpeg.resolve(FfmpegFeature::PrimaryEncode)
    };

    let body = json!({"directories": [format!("{}/", tool_dir.display())]});
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/ffmpeg/scan",
        None,
        &body.to_string(),
    )
    .await;
    let (status, _, response_body) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "扫描应成功：{response_body}");
    let entries = response_body["entries"].as_array().expect("entries 数组");
    let expected_folder = ffmpegfreeui_rs_platform::ffmpeg_versions::normalize_folder_path(
        &tool_dir.to_string_lossy(),
    );
    let entry = entries
        .iter()
        .find(|entry| entry["folder"] == expected_folder)
        .unwrap_or_else(|| panic!("应返回扫描目录条目（期望 {expected_folder}）：{entries:?}"));
    assert_eq!(entry["group"], "custom");
    assert_eq!(entry["version"], "9.1.2");
    assert_eq!(entry["components"], json!(["ffmpeg"]));
    assert_eq!(entry["available"], true);
    assert_eq!(entry["shared"], false);

    // 不写设置：文件字节、revision、共享 FfmpegService 均不变。
    assert_eq!(
        fs::read(settings_path(&fixtures)).expect("读取设置文件"),
        before_bytes,
        "扫描不得改写 Settings.json"
    );
    let (_, after_revision, _) = current_settings(&router, &session).await;
    assert_eq!(after_revision, before_revision, "扫描不得改变 revision");
    let after_primary = {
        let ffmpeg = app.state.ffmpeg.lock().expect("ffmpeg 锁");
        ffmpeg.resolve(FfmpegFeature::PrimaryEncode)
    };
    assert_eq!(after_primary, before_primary, "扫描不得改共享解析结果");
}

/// 写一个响应 `-version/-encoders/-filters/-hwaccels/-formats` 的假 ffmpeg 脚本。
#[cfg(unix)]
fn write_capabilities_script(
    dir: &Path,
    version: &str,
    encoders: &str,
    filters: &str,
    hwaccels: &str,
    formats: &str,
    counter: Option<&Path>,
) {
    let counter_line = counter
        .map(|path| format!("echo run >> '{}'\n", path.display()))
        .unwrap_or_default();
    let script = format!(
        "#!/bin/sh\n{counter_line}case \"$*\" in\n  *-version*) echo \"ffmpeg version {version} Copyright (c) 2000-2026 the FFmpeg developers\" ;;\n  *-encoders*) printf 'Encoders:\\n{encoders}\\n' ;;\n  *-filters*) printf 'Filters:\\n{filters}\\n' ;;\n  *-hwaccels*) printf 'Hardware acceleration methods:\\n{hwaccels}\\n' ;;\n  *-formats*) printf 'Formats:\\n{formats}\\n' ;;\n  *) exit 1 ;;\nesac\n"
    );
    write_executable(&dir.join("ffmpeg"), script.as_bytes());
}

#[cfg(unix)]
fn count_lines(path: &Path) -> usize {
    fs::read_to_string(path)
        .map(|text| text.lines().count())
        .unwrap_or(0)
}

#[cfg(unix)]
#[tokio::test]
async fn ffmpeg_capabilities_uses_resolved_feature_and_handles_missing_ffmpeg() {
    let fixtures = Fixtures::new("ffmpeg-capabilities", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let (_, r0, _) = current_settings(&router, &session).await;

    // 两个功能各自解析到不同假 ffmpeg：Primary=tool-a、Quality=tool-b。
    let tool_a = fixtures.root().join("tool-a");
    let tool_b = fixtures.root().join("tool-b");
    let counter_a = fixtures.root().join("probe-counter-a.txt");
    write_capabilities_script(
        &tool_a,
        "9.0.0",
        " V..... zlib zlib wrapper\\n V..... libx264 H.264",
        " ... libvmaf VV->V VMAF\\n ... libvmaf_cuda VV->V CUDA VMAF",
        "vaapi",
        " DE matroska",
        Some(&counter_a),
    );
    fs::write(
        tool_a.join("libavfilter.so.1"),
        b"vmaf_v1.0.16_3d0h hdr_vmaf_v1.0.16_3d0h",
    )
    .expect("写 libavfilter 假库失败");
    write_capabilities_script(
        &tool_b,
        "8.2.1",
        " V..... libx265 H.265",
        " ... somefilter VV->V x",
        "",
        " DE mp4",
        None,
    );
    let a_text = tool_a.to_string_lossy().into_owned();
    let b_text = tool_b.to_string_lossy().into_owned();
    let a_ffmpeg = tool_a.join("ffmpeg").to_string_lossy().into_owned();
    let b_ffmpeg = tool_b.join("ffmpeg").to_string_lossy().into_owned();

    let versions = json!({
        "custom_dirs": [a_text, b_text],
        "feature_assignments": {"primary_encode": a_text, "quality": b_text},
    });
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/ffmpeg/versions",
        Some(&r0),
        &versions.to_string(),
    )
    .await;
    let (status, etag, body) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "FFmpeg 更新应成功：{body}");
    let r1 = body["revision"]
        .as_str()
        .expect("响应应包含新 revision")
        .to_owned();
    let etag1 = etag.expect("更新应返回 ETag");
    assert_eq!(etag1, format!("\"{r1}\""));

    // 默认（Primary）：使用解析出的 Primary ffmpeg 并缓存。
    let response = authed_get(&router, &session, "/api/v1/ffmpeg/capabilities").await;
    let (status, _, capabilities) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "能力探测应成功：{capabilities}");
    assert_eq!(capabilities["feature"], "primary_encode");
    assert_eq!(capabilities["ffmpeg"], a_ffmpeg);
    assert!(
        capabilities["version"]
            .as_str()
            .is_some_and(|version| version.contains("9.0.0")),
        "version 应为探测到的版本行：{capabilities}"
    );
    assert_eq!(capabilities["encoders"], json!(["libx264", "zlib"]));
    assert_eq!(capabilities["filters"], json!(["libvmaf", "libvmaf_cuda"]));
    assert_eq!(capabilities["hwaccels"], json!(["vaapi"]));
    assert_eq!(capabilities["formats"], json!(["matroska"]));
    assert_eq!(capabilities["vmaf_cuda"], true);
    assert_eq!(capabilities["vmaf_hdr"], true);
    assert_eq!(
        capabilities["vmaf_models"],
        json!(["hdr_vmaf_v1.0.16_3d0h", "vmaf_v1.0.16_3d0h"])
    );
    let runs_after_first = count_lines(&counter_a);
    assert!(runs_after_first > 0, "首次探测应实际运行假 ffmpeg");

    // 二次访问命中缓存：结果相同且不重新运行 ffmpeg。
    let response = authed_get(&router, &session, "/api/v1/ffmpeg/capabilities").await;
    let (status, _, cached) = take_json(response).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(cached, capabilities, "缓存结果应一致");
    assert_eq!(
        count_lines(&counter_a),
        runs_after_first,
        "命中缓存时不得重新探测 ffmpeg"
    );

    // `?feature=quality` 使用该功能解析出的 ffmpeg（可选扩展，默认 Primary）。
    let response = authed_get(
        &router,
        &session,
        "/api/v1/ffmpeg/capabilities?feature=quality",
    )
    .await;
    let (status, _, quality) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "quality 能力探测应成功：{quality}");
    assert_eq!(quality["feature"], "quality");
    assert_eq!(quality["ffmpeg"], b_ffmpeg);
    assert!(
        quality["version"]
            .as_str()
            .is_some_and(|version| version.contains("8.2.1")),
        "quality 应使用 tool-b 的 ffmpeg：{quality}"
    );
    assert_eq!(quality["encoders"], json!(["libx265"]));

    // 未知 feature → 422 invalid_request（明确错误）。
    let response = authed_get(
        &router,
        &session,
        "/api/v1/ffmpeg/capabilities?feature=not_a_feature",
    )
    .await;
    let error = error_body(
        response,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_request",
    )
    .await;
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("not_a_feature")),
        "未知功能错误应指明功能 id：{error}"
    );

    // 缺失 ffmpeg：把 Primary 指向不存在的目录 → 503 service_unavailable 明确错误。
    let missing_dir = fixtures.root().join("missing-tool");
    let missing_text = missing_dir.to_string_lossy().into_owned();
    let missing_versions = json!({
        "custom_dirs": [missing_text],
        "feature_assignments": {"primary_encode": missing_text},
    });
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/ffmpeg/versions",
        Some(&etag1),
        &missing_versions.to_string(),
    )
    .await;
    let (status, _, body) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "更新到缺失目录应成功：{body}");
    let missing_ffmpeg = missing_dir
        .join(FfmpegComponent::Ffmpeg.file_name())
        .to_string_lossy()
        .into_owned();
    for _ in 0..2 {
        let response = authed_get(&router, &session, "/api/v1/ffmpeg/capabilities").await;
        let error = error_body(
            response,
            StatusCode::SERVICE_UNAVAILABLE,
            "service_unavailable",
        )
        .await;
        let message = error["error"]["message"].as_str().expect("错误消息");
        assert!(
            message.contains("探测 FFmpeg 能力失败"),
            "错误应明确说明能力探测失败：{message}"
        );
        assert!(
            message.contains(&missing_ffmpeg),
            "错误应包含解析出的 ffmpeg 路径（{missing_ffmpeg}）：{message}"
        );
    }
}

#[tokio::test]
async fn ffmpeg_capabilities_missing_ffmpeg_returns_service_unavailable() {
    let fixtures = Fixtures::new("ffmpeg-capabilities-missing", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let (_, r0, _) = current_settings(&router, &session).await;
    let missing_dir = fixtures.root().join("missing-tool");
    let missing_text = missing_dir.to_string_lossy().into_owned();
    let body = json!({
        "custom_dirs": [missing_text],
        "feature_assignments": {"primary_encode": missing_text},
    });
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/ffmpeg/versions",
        Some(&r0),
        &body.to_string(),
    )
    .await;
    let (status, _, updated) = take_json(response).await;
    assert_eq!(status, StatusCode::OK, "更新到缺失目录应成功：{updated}");

    let response = authed_get(&router, &session, "/api/v1/ffmpeg/capabilities").await;
    let error = error_body(
        response,
        StatusCode::SERVICE_UNAVAILABLE,
        "service_unavailable",
    )
    .await;
    let message = error["error"]["message"].as_str().expect("错误消息");
    assert!(!message.is_empty());
    assert!(
        message.contains("探测 FFmpeg 能力失败"),
        "错误应明确说明能力探测失败：{message}"
    );
    let missing_ffmpeg = missing_dir
        .join(FfmpegComponent::Ffmpeg.file_name())
        .to_string_lossy()
        .into_owned();
    assert!(
        message.contains(&missing_ffmpeg),
        "错误应包含解析出的 ffmpeg 路径（{missing_ffmpeg}）：{message}"
    );
}

#[tokio::test]
async fn ffmpeg_versions_update_runtime_failure_returns_500_but_settings_written() {
    let fixtures = Fixtures::new("ffmpeg-reload-failure", true);
    let (router, app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let (_, r0, _) = current_settings(&router, &session).await;
    let tool_dir = fixtures.root().join("tool");
    let (ffmpeg_bin, _ffprobe_bin) = write_tool_dir(&tool_dir);
    let dir_text = tool_dir.to_string_lossy().into_owned();
    let body = json!({
        "custom_dirs": [dir_text],
        "feature_assignments": {"primary_encode": dir_text},
    });
    assert!(
        app.state.shutdown_runtime().is_some(),
        "应先停止服务运行时以触发 reload 失败"
    );
    let response = authed_json(
        &router,
        &session,
        Method::PUT,
        "/api/v1/ffmpeg/versions",
        Some(&r0),
        &body.to_string(),
    )
    .await;
    let error = error_body(response, StatusCode::INTERNAL_SERVER_ERROR, "internal").await;
    let details = &error["error"]["details"];
    assert_eq!(details["settings_written"], true);
    assert_eq!(details["operation"], "reload_settings");
    let revision = details["revision"].as_str().expect("details.revision");
    assert_ne!(revision, r0);
    assert!(
        details["error"]
            .as_str()
            .is_some_and(|message| !message.is_empty())
    );

    // 设置已写盘且共享 FfmpegService 已重解析（顺序：保存→重解析→runtime 重载失败）。
    let bytes = fs::read(settings_path(&fixtures)).expect("读取设置文件");
    assert_eq!(revision, sha256_hex(&bytes));
    let persisted = Settings::from_json(&String::from_utf8_lossy(&bytes)).expect("设置可解析");
    assert_eq!(
        persisted
            .ffmpeg_versions
            .feature_assignments
            .get("primary_encode"),
        Some(&dir_text)
    );
    {
        let ffmpeg = app.state.ffmpeg.lock().expect("ffmpeg 锁");
        assert_eq!(
            ffmpeg.resolve(FfmpegFeature::PrimaryEncode).ffmpeg,
            ffmpeg_bin
        );
    }
    let (status, _, get_body) =
        take_json(authed_get(&router, &session, "/api/v1/ffmpeg").await).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(get_body["revision"], revision);
    let primary = get_body["resolved"]
        .as_array()
        .expect("resolved 数组")
        .iter()
        .find(|entry| entry["feature"] == "primary_encode")
        .expect("应包含 primary_encode");
    assert_eq!(
        primary["ffmpeg"],
        ffmpeg_bin.to_string_lossy().as_ref(),
        "GET /ffmpeg 应反映重解析后的路径"
    );
}
