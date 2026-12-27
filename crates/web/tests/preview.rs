//! 预设 schema、参数预览与裁剪预览集成测试（`/api/v1/presets/{schema,preview,clip-preview}`）。
//!
//! - `GET /presets/schema`：`PresetSchemaDto`（version=1、13 分组、13 滤镜弹窗、191 字段键恰好一次）；
//! - `POST /presets/preview`：`{preset}` → `{overview, command:{text,spans}, warnings}`；
//!   `command.text` 与 core `render_command_template` 逐字一致、`spans` 拼接逐字等于 `text`；
//!   `overview`/`warnings` 与 core `render_overview_document` 一致；
//! - `POST /presets/clip-preview`：{input_path, timestamp} → `image/png` 字节；假 ffmpeg 脚本
//!   验证截帧参数/路径；输入限媒体根（根外 400 `path_outside_root`、缺失/非文件 400
//!   `invalid_path`），校验失败不启动 ffmpeg；临时文件清理。

mod support;

use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::preset::overview::{render_command_template, render_overview_document};
use ffmpegfreeui_rs_core::preset::{
    AutoNamingOption, PresetV6, QualityControlMode, VideoEncoderType,
};
use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
use ffmpegfreeui_rs_platform::data_dir_lock::DataDirLock;
use ffmpegfreeui_rs_service::presets::preview_from_preset;
use ffmpegfreeui_rs_web::{AppState, build_router};
use serde_json::{Value, json};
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

fn rich_preset() -> PresetV6 {
    PresetV6 {
        preset_note: "预览契约测试".to_owned(),
        output_container: "mp4".to_owned(),
        video_encoder_type: VideoEncoderType::Video,
        video_encoder_codec: "libx264".to_owned(),
        video_encoder_preset: "medium".to_owned(),
        video_quality_control_mode: QualityControlMode::Crf,
        video_quality_param_name: "crf".to_owned(),
        video_quality_value: "23".to_owned(),
        auto_naming_option: AutoNamingOption::Disabled,
        ..PresetV6::default()
    }
}

fn preset_value(preset: &PresetV6) -> Value {
    serde_json::to_value(preset).expect("序列化测试预设失败")
}

async fn take_json(response: Response) -> (StatusCode, Value) {
    let status = response.status();
    let bytes = read_bytes(response).await;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or_else(|error| {
            panic!(
                "响应体不是 JSON（{error}）：{}",
                String::from_utf8_lossy(&bytes)
            )
        })
    };
    (status, value)
}

async fn authed_json(
    router: &Router,
    session: &SessionCookie,
    method: Method,
    uri: &str,
    body: &Value,
) -> Response {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("cookie", session.cookie.clone())
        .header("host", HOST)
        .header("origin", ORIGIN)
        .header("x-csrf-token", session.csrf.clone())
        .header("content-type", "application/json");
    router
        .clone()
        .oneshot(
            builder
                .body(Body::from(body.to_string()))
                .expect("构造测试请求失败"),
        )
        .await
        .expect("路由服务返回错误")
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

fn error_code(body: &Value) -> &str {
    body["error"]["code"].as_str().unwrap_or("")
}

#[tokio::test]
async fn schema_and_preview_endpoints_return_contract_shapes() {
    let fixtures = Fixtures::new("preview-contract", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let (status, schema) =
        take_json(authed_get(&router, &session, "/api/v1/presets/schema").await).await;
    assert_eq!(status, StatusCode::OK, "GET /presets/schema：{schema}");
    assert_eq!(schema["version"], 1);

    let expected_groups = [
        "output",
        "decode",
        "video-encoder",
        "frame",
        "quality",
        "color",
        "audio",
        "clip",
        "filter-order",
        "custom-args",
        "stream-control",
        "extras",
        "frame-server",
    ];
    let groups = schema["groups"].as_array().expect("groups 数组");
    assert_eq!(groups.len(), 13, "应有 13 个参数分组");
    let group_ids: Vec<&str> = groups
        .iter()
        .map(|group| group["id"].as_str().expect("group.id"))
        .collect();
    assert_eq!(group_ids, expected_groups);
    for group in groups {
        assert!(group["title"].is_string());
        assert!(group["fields"].is_array());
        for field in group["fields"].as_array().expect("fields") {
            for key in ["key", "path", "label", "kind"] {
                assert!(
                    field[key].is_string() && !field[key].as_str().unwrap_or("").is_empty(),
                    "FieldMeta.{key} 应为非空字符串：{field}"
                );
            }
        }
    }

    let expected_filters = [
        "burn_subtitles",
        "crop",
        "deband",
        "denoise",
        "flip",
        "frame_extract",
        "fruc",
        "grain",
        "interlace",
        "interp",
        "motion_blur",
        "sharpen",
        "superres",
    ];
    let filters = schema["filters"].as_array().expect("filters 数组");
    assert_eq!(filters.len(), 13, "应有 13 个滤镜弹窗");
    let filter_ids: Vec<&str> = filters
        .iter()
        .map(|filter| filter["id"].as_str().expect("filter.id"))
        .collect();
    assert_eq!(filter_ids, expected_filters);
    for filter in filters {
        assert!(filter["title"].is_string());
        assert!(filter["fields"].is_array());
    }

    // 191 个字段键跨 13 组恰好各一次。
    let mut keys = BTreeSet::new();
    let mut total = 0usize;
    for group in groups {
        for field in group["fields"].as_array().expect("fields") {
            keys.insert(field["key"].as_str().expect("key").to_owned());
            total += 1;
        }
    }
    assert_eq!(total, 191, "字段总数应为 191");
    assert_eq!(keys.len(), 191, "字段键不得重复/遗漏");

    // 预览契约形状。
    let body = json!({ "preset": preset_value(&rich_preset()) });
    let (status, preview) = take_json(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/presets/preview",
            &body,
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "POST /presets/preview：{preview}");

    let overview = preview["overview"].as_array().expect("overview 数组");
    assert!(!overview.is_empty(), "预览总览不应为空：{preview}");
    for line in overview {
        assert!(line["text"].is_string());
        let category = line["category"].as_str().expect("category");
        assert!(
            matches!(category, "video" | "audio" | "other"),
            "总览类别：{category}"
        );
    }
    let command = preview["command"].as_object().expect("command 对象");
    let command_text = command["text"].as_str().expect("command.text");
    assert!(!command_text.is_empty(), "命令行模板不应为空");
    let spans = command["spans"].as_array().expect("command.spans 数组");
    assert!(!spans.is_empty(), "命令行高亮片段不应为空");
    for span in spans {
        assert!(span["text"].is_string());
        assert!(
            span["kind"].as_str().is_some_and(|kind| !kind.is_empty()),
            "span.kind 应为非空字符串：{span}"
        );
    }
    let warnings = preview["warnings"].as_array().expect("warnings 数组");
    for warning in warnings {
        assert!(warning.is_string(), "warnings 元素应为字符串：{warning}");
    }
}

#[tokio::test]
async fn preview_spans_concatenate_to_command_text() {
    let fixtures = Fixtures::new("preview-core", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let preset = rich_preset();
    let preset_value = preset_value(&preset);
    let (status, preview) = take_json(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/presets/preview",
            &json!({ "preset": preset_value }),
        )
        .await,
    )
    .await;
    assert_eq!(status, StatusCode::OK, "POST /presets/preview：{preview}");

    let command = &preview["command"];
    let text = command["text"].as_str().expect("command.text");
    let spans = command["spans"].as_array().expect("command.spans");
    let concatenated: String = spans
        .iter()
        .map(|span| span["text"].as_str().expect("span.text"))
        .collect();
    assert_eq!(
        concatenated, text,
        "spans 拼接必须逐字等于 command.text；spans={spans:?}"
    );

    // 与 core 输出等价：route 反序列化得到的 PresetV6 直接调用 core 渲染函数。
    let route_preset: PresetV6 =
        serde_json::from_value(preset_value).expect("反序列化路由预设失败");
    let expected_command =
        render_command_template(&route_preset, "<输入文件>", "<输出文件>", "<媒体总时长>");
    assert_eq!(
        text, expected_command,
        "command.text 应等于 core render_command_template"
    );

    let document = render_overview_document(&route_preset, true);
    let overview = preview["overview"].as_array().expect("overview");
    assert_eq!(
        overview.len(),
        document.lines().len(),
        "overview 行数应等于 core 总览"
    );
    for (line, expected) in overview.iter().zip(document.lines()) {
        assert_eq!(line["text"], expected.text, "总览文本应等于 core");
        let category = match expected.category {
            ffmpegfreeui_rs_core::preset::overview::OverviewCategory::Video => "video",
            ffmpegfreeui_rs_core::preset::overview::OverviewCategory::Audio => "audio",
            ffmpegfreeui_rs_core::preset::overview::OverviewCategory::Other => "other",
        };
        assert_eq!(line["category"], category);
    }
    let expected_warnings: Vec<Value> = document
        .lines()
        .iter()
        .filter(|line| line.warning)
        .map(|line| json!(line.text))
        .collect();
    assert_eq!(
        preview["warnings"],
        Value::Array(expected_warnings),
        "warnings 应等于 core 总览警告行"
    );

    // 与 service 预览 DTO 全量一致（same JSON 形状）。
    let expected_dto = serde_json::to_value(preview_from_preset(&route_preset)).expect("DTO JSON");
    assert_eq!(preview, expected_dto, "响应应等于 service preview DTO");
}

#[cfg(unix)]
#[tokio::test]
async fn clip_preview_returns_png_and_rejects_outside_input() {
    let fixtures = Fixtures::new("preview-clip", true);
    let tool_dir = fixtures.root().join("clip-tool");
    let args_file = fixtures.root().join("clip-args.txt");
    let script = format!(
        "#!/bin/sh\n\
         case \" $* \" in\n\
           *\" -frames:v \"*) ;;\n\
           *) exit 0 ;;\n\
         esac\n\
         printf '%s\\n' \"$@\" > '{}'\n\
         count=$#\n\
         i=1\n\
         out=\"\"\n\
         for arg in \"$@\"; do\n\
           if [ \"$i\" -eq $((count - 1)) ]; then out=\"$arg\"; fi\n\
           i=$((i + 1))\n\
         done\n\
         if [ -n \"$out\" ]; then printf 'FAKE-WEB-PNG' > \"$out\"; fi\n\
         exit 0\n",
        args_file.display()
    );
    write_executable(&tool_dir.join("ffmpeg"), script.as_bytes());
    write_executable(&tool_dir.join("ffprobe"), b"#!/bin/sh\nexit 0\n");
    let dir_text = tool_dir.to_string_lossy().into_owned();
    let mut settings = Settings::default();
    settings
        .ffmpeg_versions
        .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&dir_text));
    settings.ffmpeg_versions.add_custom_dir(&dir_text);
    write_settings(&fixtures, &settings);

    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;

    let input = fixtures.media.join("clip.mp4");
    fs::create_dir_all(input.parent().expect("输入父目录")).expect("创建媒体输入目录失败");
    fs::write(&input, b"not-a-real-video").expect("写测试媒体文件失败");
    let canonical_input = fs::canonicalize(&input).expect("规范化输入路径");
    let outside = fixtures.root().join("outside.mp4");
    fs::write(&outside, b"outside").expect("写根外文件失败");

    // 成功：返回 image/png 字节，假 ffmpeg 参数与 UI/桌面一致（第一帧 → -ss 0）。
    let (status, bytes, content_type) = {
        let response = authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/presets/clip-preview",
            &json!({
                "input_path": input.to_string_lossy(),
                "timestamp": "第一帧",
            }),
        )
        .await;
        let status = response.status();
        let content_type = header(&response, "content-type").unwrap_or("").to_owned();
        let bytes = read_bytes(response).await;
        (status, bytes, content_type)
    };
    assert_eq!(
        status,
        StatusCode::OK,
        "clip-preview 应成功：{}",
        String::from_utf8_lossy(&bytes)
    );
    assert!(
        content_type.starts_with("image/png"),
        "clip-preview Content-Type 应为 image/png：{content_type}"
    );
    assert_eq!(bytes, b"FAKE-WEB-PNG", "应返回假 ffmpeg 写入的 PNG 字节");

    let args: Vec<String> = fs::read_to_string(&args_file)
        .expect("假 ffmpeg 应记录参数")
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(
        &args[..6],
        ["-nostdin", "-hide_banner", "-loglevel", "error", "-ss", "0"],
        "截帧参数：{args:?}"
    );
    assert_eq!(args[6], "-i");
    assert_eq!(args[7], canonical_input.to_string_lossy());
    assert_eq!(
        &args[8..12],
        ["-frames:v", "1", "-q:v", "1"],
        "截帧参数：{args:?}"
    );
    assert!(
        args[12]
            .rsplit('/')
            .next()
            .is_some_and(|name| name.starts_with("ffmpegfreeui-rs-crop-preview-")),
        "临时预览文件应以预览前缀命名：{}",
        args[12]
    );
    assert_eq!(args[13], "-y");

    // 清理临时文件：data/tmp/clip-preview 不留预览临时 PNG。
    let preview_tmp = fixtures.data.join("tmp").join("crop-preview");
    if let Ok(entries) = fs::read_dir(&preview_tmp) {
        for entry in entries {
            let entry = entry.expect("读取预览临时目录项");
            let name = entry.file_name().to_string_lossy().into_owned();
            assert!(
                !name.starts_with("ffmpegfreeui-rs-crop-preview-"),
                "截帧后不得残留临时文件：{name}"
            );
        }
    }

    // 根外输入 → 400 path_outside_root，且不启动 ffmpeg（参数文件不被重建）。
    fs::remove_file(&args_file).expect("移除参数记录文件");
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/presets/clip-preview",
        &json!({
            "input_path": outside.to_string_lossy(),
            "timestamp": "第一帧",
        }),
    )
    .await;
    let (status, error) = take_json(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "根外输入应 400：{error}");
    assert_eq!(error_code(&error), "path_outside_root", "{error}");
    assert!(
        !args_file.exists(),
        "根外输入必须在启动 ffmpeg 前被拒绝（不得调用假 ffmpeg）"
    );

    // 根内缺失 → 400 invalid_path；根内目录 → 400 invalid_path。
    let missing = fixtures.media.join("missing.mp4");
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/presets/clip-preview",
        &json!({
            "input_path": missing.to_string_lossy(),
            "timestamp": "第一帧",
        }),
    )
    .await;
    let (status, error) = take_json(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "缺失输入应 400：{error}");
    assert_eq!(error_code(&error), "invalid_path", "{error}");

    let dir_input = fixtures.media.join("folder");
    fs::create_dir_all(&dir_input).expect("创建根内目录");
    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/presets/clip-preview",
        &json!({
            "input_path": dir_input.to_string_lossy(),
            "timestamp": "第一帧",
        }),
    )
    .await;
    let (status, error) = take_json(response).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "目录输入应 400：{error}");
    assert_eq!(error_code(&error), "invalid_path", "{error}");
    assert!(!args_file.exists(), "路径校验失败不得启动 ffmpeg");

    // 未认证 → 401；缺少 CSRF → 403。
    let builder = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/presets/clip-preview")
        .header("content-type", "application/json");
    let response = router
        .clone()
        .oneshot(
            builder
                .body(Body::from(
                    json!({"input_path": input.to_string_lossy(), "timestamp": "第一帧"})
                        .to_string(),
                ))
                .expect("构造请求"),
        )
        .await
        .expect("路由服务返回错误");
    let (status, error) = take_json(response).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "未认证：{error}");
    assert_eq!(error_code(&error), "unauthenticated");

    let builder = Request::builder()
        .method(Method::POST)
        .uri("/api/v1/presets/clip-preview")
        .header("cookie", session.cookie.clone())
        .header("host", HOST)
        .header("origin", ORIGIN)
        .header("content-type", "application/json");
    let response = router
        .clone()
        .oneshot(
            builder
                .body(Body::from(
                    json!({"input_path": input.to_string_lossy(), "timestamp": "第一帧"})
                        .to_string(),
                ))
                .expect("构造请求"),
        )
        .await
        .expect("路由服务返回错误");
    let (status, error) = take_json(response).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "缺 CSRF：{error}");
    assert_eq!(error_code(&error), "csrf_failed");
}
