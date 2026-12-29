//! 工具后台运行集成测试（`/api/v1/tools/runs/{run_id}` 与 extract/bitrate/quality
//! 后台运行）：进度/输出/取消/终态冲突/未知运行 404。
//!
//! 后台运行通过假 ffmpeg/ffprobe 脚本配置为 `extract`/`bitrate` 功能路径（不依赖外部程序）；
//! 运行状态仅内存保存（重启丢失）由 service 运行注册表保证。

mod support;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::response::Response;
use ffmpegfreeui_rs_core::ffmpeg::{FfmpegComponent, FfmpegFeature};
use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
use ffmpegfreeui_rs_platform::data_dir_lock::DataDirLock;
use ffmpegfreeui_rs_web::{AppState, build_router};
use serde_json::{Value, json};
use support::*;
use tower::ServiceExt;

const HOST: &str = "example.test";
const ORIGIN: &str = "http://example.test";
const MEDIA_FIXTURE: &str = include_str!("../../core/tests/fixtures/probe_media_info.json");
const BITRATE_MEDIA_FIXTURE: &str =
    include_str!("../../core/tests/fixtures/tools_bitrate_media.json");

const CAPABILITY_FFMPEG: &str = r#"#!/bin/sh
case "$*" in
  *-version*) echo "ffmpeg version 9.0.0 Copyright (c) 2000-2026 the FFmpeg developers" ;;
  *-encoders*) printf 'Encoders:\n V..... zlib zlib wrapper\n V..... libx264 H.264\n' ;;
  *-filters*) printf 'Filters:\n ... libvmaf VV->V VMAF\n ... libvmaf_cuda VV->V CUDA VMAF\n' ;;
  *-hwaccels*) printf 'Hardware acceleration methods:\nvaapi\n' ;;
  *-formats*) printf 'Formats:\n DE matroska\n' ;;
  *) exit 0 ;;
esac
"#;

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

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn write_executable(path: &Path, content: &str) {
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

/// 假 ffprobe：输出固定 MediaInfo JSON（参考/对比/探测均可用）。
fn fixture_ffprobe_script() -> String {
    format!("#!/bin/sh\ncat <<'__FFPROBE_JSON__'\n{MEDIA_FIXTURE}\n__FFPROBE_JSON__\n")
}

fn write_capability_tools(dir: &Path) {
    write_executable(
        &dir.join(FfmpegComponent::Ffmpeg.file_name()),
        CAPABILITY_FFMPEG,
    );
    write_executable(
        &dir.join(FfmpegComponent::Ffprobe.file_name()),
        &fixture_ffprobe_script(),
    );
}

/// 假 ffprobe：媒体探测返回 fixture，`-show_packets` 返回可聚合的真实包数据。
fn bitrate_ffprobe_script() -> String {
    format!(
        r#"#!/bin/sh
mode=media
for arg in "$@"; do
  case "$arg" in
    -show_packets) mode=packets ;;
  esac
done
if [ "$mode" = packets ]; then
  printf 'stream_index=0|pts_time=0.000000|dts_time=0.000000|duration_time=0.040000|size=7332|flags=K__\n'
  printf 'stream_index=1|pts_time=0.000000|dts_time=0.000000|duration_time=0.023000|size=278|flags=K__\n'
else
  cat <<'__FFPROBE_JSON__'
{BITRATE_MEDIA_FIXTURE}
__FFPROBE_JSON__
fi
"#
    )
}

/// 假 ffprobe：媒体探测返回 fixture；`-show_packets` 对普通文件输出 0..=4 秒的视频+音频包
/// （每秒点），对 `empty-packets.mp4` 不输出任何包（成功且 0 点）。
fn bitrate_multi_packet_ffprobe_script() -> String {
    let mut packets = String::new();
    for second in 0..5 {
        packets.push_str(&format!(
            "  printf 'stream_index=0|pts_time={second}.000000|dts_time={second}.000000|duration_time=0.040000|size=7332|flags=K__\\n'\n"
        ));
        packets.push_str(&format!(
            "  printf 'stream_index=1|pts_time={second}.000000|dts_time={second}.000000|duration_time=0.023000|size=278|flags=K__\\n'\n"
        ));
    }
    format!(
        r#"#!/bin/sh
mode=media
for arg in "$@"; do
  case "$arg" in
    -show_packets) mode=packets ;;
  esac
done
if [ "$mode" = packets ]; then
  case "$*" in
    *empty-packets.mp4*) exit 0 ;;
  esac
{packets}  exit 0
else
  cat <<'__FFPROBE_JSON__'
{BITRATE_MEDIA_FIXTURE}
__FFPROBE_JSON__
fi
"#
    )
}

/// 假 ffprobe：媒体探测返回 fixture；`-show_packets` 对 `slow-packets.mp4` 挂起 5 秒、
/// 对 `bad-packets.mp4` 非 0 退出、其余输出 0 秒的单组包。
fn bitrate_conflict_ffprobe_script() -> String {
    format!(
        r#"#!/bin/sh
mode=media
for arg in "$@"; do
  case "$arg" in
    -show_packets) mode=packets ;;
  esac
done
if [ "$mode" = packets ]; then
  case "$*" in
    *bad-packets.mp4*) exit 1 ;;
    *slow-packets.mp4*) sleep 5 ;;
  esac
  printf 'stream_index=0|pts_time=0.000000|dts_time=0.000000|duration_time=0.040000|size=7332|flags=K__\n'
  printf 'stream_index=1|pts_time=0.000000|dts_time=0.000000|duration_time=0.023000|size=278|flags=K__\n'
else
  cat <<'__FFPROBE_JSON__'
{BITRATE_MEDIA_FIXTURE}
__FFPROBE_JSON__
fi
"#
    )
}

/// 写入比特率假工具目录（假 ffmpeg 能力 + 指定假 ffprobe），返回目录文本。
fn write_bitrate_tools(fixtures: &Fixtures, ffprobe_script: &str) -> String {
    let bitrate_dir = fixtures.root().join("bitrate-tools");
    write_executable(
        &bitrate_dir.join(FfmpegComponent::Ffmpeg.file_name()),
        CAPABILITY_FFMPEG,
    );
    write_executable(
        &bitrate_dir.join(FfmpegComponent::Ffprobe.file_name()),
        ffprobe_script,
    );
    path_text(&bitrate_dir)
}

/// 假抽流 ffmpeg：解析 `-y` 前的输出路径，输出一行进度时间，休眠后创建输出文件并成功退出。
fn extract_ffmpeg_script(sleep_seconds: &str) -> String {
    format!(
        r#"#!/bin/sh
out=""
prev=""
for arg in "$@"; do
  if [ "$arg" = "-y" ]; then out="$prev"; fi
  prev="$arg"
done
echo "frame=   10 fps=0.0 q=-1.0 size=0kB time=00:00:01.00 bitrate=0.0kbits/s speed=1x" >&2
sleep {sleep_seconds}
if [ -n "$out" ]; then : > "$out"; fi
exit 0
"#
    )
}

/// 写入设置：主功能指向假工具目录（避免真实 ffmpeg 探测）；`extract` 可覆盖为抽流假脚本。
fn write_test_settings_with(
    fixtures: &Fixtures,
    extract_script: Option<&str>,
    configure: impl FnOnce(&mut Settings),
) {
    let tool_dir = fixtures.root().join("fake-tools");
    write_capability_tools(&tool_dir);
    let mut settings = Settings::default();
    settings.queue.auto_start = false;
    let tool_text = path_text(&tool_dir);
    settings
        .ffmpeg_versions
        .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&tool_text));
    if let Some(script) = extract_script {
        let extract_dir = fixtures.root().join("extract-tools");
        write_executable(
            &extract_dir.join(FfmpegComponent::Ffmpeg.file_name()),
            script,
        );
        write_executable(
            &extract_dir.join(FfmpegComponent::Ffprobe.file_name()),
            &fixture_ffprobe_script(),
        );
        let extract_text = path_text(&extract_dir);
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::Extract, Some(&extract_text));
    }
    configure(&mut settings);
    let paths = DataPaths::from_root(&fixtures.data);
    paths.ensure_dirs().expect("创建测试数据目录失败");
    fs::write(
        &paths.settings_file,
        settings.to_json_pretty().expect("序列化设置失败"),
    )
    .expect("写设置文件失败");
}

fn state_router_with_extract(fixtures: &Fixtures, extract_script: &str) -> (Router, StateApp) {
    state_router_with_config(fixtures, Some(extract_script), |_| {})
}

fn state_router(fixtures: &Fixtures) -> (Router, StateApp) {
    state_router_with_config(fixtures, None, |_| {})
}

fn state_router_with_config(
    fixtures: &Fixtures,
    extract_script: Option<&str>,
    configure: impl FnOnce(&mut Settings),
) -> (Router, StateApp) {
    write_test_settings_with(fixtures, extract_script, configure);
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

/// 只配置 `bitrate` 功能目录为指定假工具脚本的测试路由器。
fn state_router_with_bitrate_script(
    fixtures: &Fixtures,
    ffprobe_script: &str,
) -> (Router, StateApp) {
    let bitrate_tools = write_bitrate_tools(fixtures, ffprobe_script);
    state_router_with_config(fixtures, None, move |settings| {
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::Bitrate, Some(&bitrate_tools));
    })
}

/// 同时配置 `bitrate`（指定假 ffprobe）与 `extract`（指定假 ffmpeg）的测试路由器。
fn state_router_with_bitrate_and_extract(
    fixtures: &Fixtures,
    ffprobe_script: &str,
    extract_script: &str,
) -> (Router, StateApp) {
    let bitrate_tools = write_bitrate_tools(fixtures, ffprobe_script);
    state_router_with_config(fixtures, Some(extract_script), move |settings| {
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::Bitrate, Some(&bitrate_tools));
    })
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

async fn authed_delete(router: &Router, session: &SessionCookie, uri: &str) -> Response {
    let builder = Request::builder()
        .method(Method::DELETE)
        .uri(uri)
        .header("cookie", session.cookie.clone())
        .header("host", HOST)
        .header("origin", ORIGIN)
        .header("x-csrf-token", session.csrf.clone());
    router
        .clone()
        .oneshot(builder.body(Body::empty()).expect("构造测试请求失败"))
        .await
        .expect("路由服务返回错误")
}

async fn ok_json(response: Response) -> Value {
    let status = response.status();
    let body = read_json(response).await;
    assert_eq!(status, StatusCode::OK, "响应应成功：{body}");
    body
}

async fn expect_error(
    response: Response,
    expected_status: StatusCode,
    expected_code: &str,
) -> Value {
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

fn extract_request(source: &Path) -> Value {
    json!({
        "source": path_text(source),
        "output_dir": "",
        "targets": [{
            "stream": {"index": 1, "codec_type": "audio", "codec_name": "aac"},
            "type_index": 0
        }]
    })
}

async fn get_run(router: &Router, session: &SessionCookie, run_id: &str) -> Value {
    ok_json(authed_get(router, session, &format!("/api/v1/tools/runs/{run_id}")).await).await
}

/// 轮询运行状态直到离开 `running`；返回最后一次状态。
async fn wait_terminal(
    router: &Router,
    session: &SessionCookie,
    run_id: &str,
    timeout: Duration,
) -> Value {
    let deadline = Instant::now() + timeout;
    loop {
        let status = get_run(router, session, run_id).await;
        if status["state"] != "running" {
            return status;
        }
        assert!(
            Instant::now() < deadline,
            "等待运行 {run_id} 终态超时：{status}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// 启动一次比特率运行（请求文件按顺序），返回 run_id。
async fn start_bitrate_run(router: &Router, session: &SessionCookie, inputs: &[&Path]) -> String {
    let files: Vec<Value> = inputs
        .iter()
        .map(|input| json!({"path": path_text(input), "selection": ""}))
        .collect();
    let response = authed_json(
        router,
        session,
        Method::POST,
        "/api/v1/tools/bitrate/run",
        &json!({"files": files}),
    )
    .await;
    let body = ok_json(response).await;
    assert_eq!(body["kind"], "run", "bitrate 归属固定 run：{body}");
    let run_id = body["run_id"].as_str().expect("run_id").to_owned();
    assert!(
        run_id.starts_with("bitrate-"),
        "run_id 应带工具前缀：{run_id}"
    );
    run_id
}

/// 比特率采样点分页端点 URI。
fn bitrate_points_uri(run_id: &str, index: usize) -> String {
    format!("/api/v1/tools/runs/{run_id}/bitrate/files/{index}/points")
}

/// 从分页响应提取采样点时间序列（用于核对分页顺序/内容）。
fn point_times(page: &Value) -> Vec<f64> {
    page["points"]
        .as_array()
        .unwrap_or_else(|| panic!("分页响应应含 points 数组：{page}"))
        .iter()
        .map(|point| {
            point["time"]
                .as_f64()
                .unwrap_or_else(|| panic!("采样点应含 time：{point}"))
        })
        .collect()
}

#[tokio::test]
async fn run_extract_starts_run_and_status_reports_progress() {
    let fixtures = Fixtures::new("tools-run-extract-progress", true);
    let (router, _app) = state_router_with_extract(&fixtures, &extract_ffmpeg_script("0.6"));
    let session = login_anonymous(&router).await;
    let source = fixtures.media.join("sample.mp4");
    fs::write(&source, b"source").expect("写源文件失败");
    let expected_output = fixtures.media.join("sample_a0_aac.aac");

    let response = authed_json(
        &router,
        &session,
        Method::POST,
        "/api/v1/tools/extract/run",
        &extract_request(&source),
    )
    .await;
    let body = ok_json(response).await;
    assert_eq!(body["kind"], "run", "extract 归属固定 run：{body}");
    let run_id = body["run_id"].as_str().expect("run_id").to_owned();
    assert!(
        run_id.starts_with("extract-"),
        "run_id 应带工具前缀：{run_id}"
    );

    let mut saw_running = false;
    let mut saw_progress = false;
    let status = loop {
        let status = get_run(&router, &session, &run_id).await;
        assert_eq!(status["id"], run_id);
        assert_eq!(status["tool"], "extract");
        assert!(
            status["progress"].is_object(),
            "progress 恒为对象：{status}"
        );
        if status["state"] == "running" {
            saw_running = true;
            if let Some(percent) = status["progress"]["percent"].as_f64() {
                assert!((0.0..=100.0).contains(&percent), "进度百分比越界：{status}");
                saw_progress = true;
            }
        } else {
            break status;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    assert_eq!(status["state"], "completed", "抽流应完成：{status}");
    assert_eq!(
        status["outputs"],
        json!([path_text(&expected_output)]),
        "完成状态应报告输出路径"
    );
    assert!(
        expected_output.is_file(),
        "假 ffmpeg 应已创建输出文件 {}",
        expected_output.display()
    );
    assert!(
        status.get("error").is_none(),
        "成功运行不应带 error：{status}"
    );
    assert!(saw_running, "应观察到 running 状态：{status}");
    assert!(saw_progress, "running 状态应报告进度百分比：{status}");
}

#[tokio::test]
async fn run_bitrate_starts_run_and_status_is_queryable() {
    let fixtures = Fixtures::new("tools-run-bitrate", true);
    let (router, _app) = state_router_with_bitrate_script(&fixtures, &bitrate_ffprobe_script());
    let session = login_anonymous(&router).await;
    let input = fixtures.media.join("sample.mp4");
    fs::write(&input, b"source").expect("写源文件失败");
    let run_id = start_bitrate_run(&router, &session, &[&input]).await;
    let status = wait_terminal(&router, &session, &run_id, Duration::from_secs(10)).await;
    assert_eq!(status["id"], run_id);
    assert_eq!(status["tool"], "bitrate");
    assert!(
        ["completed", "failed", "cancelled"].contains(&status["state"].as_str().unwrap_or("")),
        "终态应为 completed/failed/cancelled：{status}"
    );
    assert_eq!(
        status["state"], "completed",
        "假 ffprobe 提供真实包数据时比特率运行应完成：{status}"
    );
    let files = status["bitrate"]["files"]
        .as_array()
        .unwrap_or_else(|| panic!("终态应返回逐文件结果：{status}"));
    assert_eq!(files.len(), 1, "{status}");
    let file = &files[0];
    assert_eq!(file["index"], 0);
    assert_eq!(file["selected"], "v:0, a:0");
    assert!(!file["available"].as_str().unwrap_or("").is_empty());
    assert!(file["duration"].as_f64().unwrap_or(0.0) > 0.0);
    assert!(
        file["analysis"].get("points").is_none(),
        "终态摘要不得包含 points（应走分页端点）：{status}"
    );
    let point_count = file["analysis"]["point_count"]
        .as_u64()
        .unwrap_or_else(|| panic!("终态摘要应含 point_count：{status}"));
    assert!(point_count > 0, "终态摘要应报告采样点数：{status}");
    assert!(
        file["analysis"]["min_kbps"].as_f64().is_some(),
        "终态摘要应含 min_kbps：{status}"
    );
    assert!(
        file["analysis"]["max_kbps"].as_f64().is_some(),
        "终态摘要应含 max_kbps：{status}"
    );
    assert!(
        file["analysis"]["avg_kbps"].as_f64().unwrap_or(0.0) > 0.0,
        "Web 终态应包含平均码率：{status}"
    );
    assert!(
        file["analysis"]["duration"].as_f64().unwrap_or(0.0) > 0.0,
        "终态摘要应含 duration：{status}"
    );
    assert!(
        file["analysis"]["has_video"].as_bool().unwrap_or(false),
        "终态摘要应含 has_video：{status}"
    );
    assert!(
        file["analysis"]["has_audio"].as_bool().unwrap_or(false),
        "终态摘要应含 has_audio：{status}"
    );
    assert!(file.get("error").is_none(), "{status}");
    assert!(file.get("error_kind").is_none(), "{status}");

    // 默认参数分页：offset=0、limit=8192、total 与摘要 point_count 一致。
    let page = ok_json(authed_get(&router, &session, &bitrate_points_uri(&run_id, 0)).await).await;
    assert_eq!(page["offset"], 0, "{page}");
    assert_eq!(page["limit"], 8192, "{page}");
    assert_eq!(page["total"], point_count, "{page}");
    let points = page["points"]
        .as_array()
        .unwrap_or_else(|| panic!("分页响应应含 points 数组：{page}"));
    assert_eq!(points.len() as u64, point_count, "{page}");
    assert!(!points.is_empty(), "分页响应应返回采样点：{page}");
    assert!(
        points[0]["kbps"].as_f64().unwrap_or(0.0) > 0.0,
        "采样点应含正码率：{page}"
    );
}

#[tokio::test]
async fn bitrate_points_page_paginates_and_validates_bounds() {
    let fixtures = Fixtures::new("tools-bitrate-points-pages", true);
    let (router, _app) =
        state_router_with_bitrate_script(&fixtures, &bitrate_multi_packet_ffprobe_script());
    let session = login_anonymous(&router).await;
    let multi = fixtures.media.join("multi-packets.mp4");
    let empty = fixtures.media.join("empty-packets.mp4");
    fs::write(&multi, b"source").expect("写源文件失败");
    fs::write(&empty, b"source").expect("写源文件失败");
    let run_id = start_bitrate_run(&router, &session, &[&multi, &empty]).await;
    let status = wait_terminal(&router, &session, &run_id, Duration::from_secs(10)).await;
    assert_eq!(
        status["state"], "completed",
        "假 ffprobe 正常应完成：{status}"
    );

    // 终态摘要：无 points；多秒文件 5 点，空包文件成功且 0 点。
    let files = status["bitrate"]["files"]
        .as_array()
        .unwrap_or_else(|| panic!("终态应返回逐文件摘要：{status}"));
    assert_eq!(files.len(), 2, "{status}");
    assert!(
        files[0]["analysis"].get("points").is_none(),
        "终态摘要不得含 points：{}",
        files[0]
    );
    assert_eq!(files[0]["analysis"]["point_count"], 5, "{}", files[0]);
    assert_eq!(
        files[1]["analysis"]["point_count"], 0,
        "空包文件应成功且 0 点：{}",
        files[1]
    );
    assert!(
        files[1]["analysis"].get("points").is_none(),
        "0 点文件摘要也不得含 points：{}",
        files[1]
    );
    assert!(
        files[1]["analysis"]["duration"].as_f64().unwrap_or(0.0) > 0.0,
        "空包文件摘要仍应含时长：{}",
        files[1]
    );
    assert!(files[1].get("error").is_none(), "{}", files[1]);

    // 默认分页：limit 8192、offset 0、total=5；内容逐点核对。
    let default_page =
        ok_json(authed_get(&router, &session, &bitrate_points_uri(&run_id, 0)).await).await;
    assert_eq!(default_page["offset"], 0, "{default_page}");
    assert_eq!(default_page["limit"], 8192, "{default_page}");
    assert_eq!(default_page["total"], 5, "{default_page}");
    let points = default_page["points"]
        .as_array()
        .unwrap_or_else(|| panic!("分页响应应含 points 数组：{default_page}"));
    assert_eq!(
        point_times(&default_page),
        vec![0.0, 1.0, 2.0, 3.0, 4.0],
        "{default_page}"
    );
    for point in points {
        assert!(
            point["kbps"].as_f64().unwrap_or(0.0) > 0.0,
            "码率应为正：{point}"
        );
        assert!(
            point["kilobits"].as_f64().unwrap_or(0.0) > 0.0,
            "码量应为正：{point}"
        );
        assert_eq!(point["video_frames"], 1, "{point}");
        assert_eq!(point["audio_packets"], 1, "{point}");
        assert_eq!(point["keyframes"], 1, "{point}");
    }
    assert!(
        (points[0]["duration"].as_f64().unwrap_or(0.0) - 1.0).abs() < 1e-6,
        "首个满秒桶时长应为 1：{default_page}"
    );
    assert!(
        (points[4]["duration"].as_f64().unwrap_or(0.0) - 0.04).abs() < 1e-6,
        "末秒桶时长应按最后包结束时间截断：{default_page}"
    );

    // 逐页：limit=2 时 0/2/4，最后一页不足 limit，offset==total 空页。
    let first = ok_json(
        authed_get(
            &router,
            &session,
            &format!("{}?offset=0&limit=2", bitrate_points_uri(&run_id, 0)),
        )
        .await,
    )
    .await;
    assert_eq!(first["offset"], 0, "{first}");
    assert_eq!(first["limit"], 2, "{first}");
    assert_eq!(first["total"], 5, "{first}");
    assert_eq!(point_times(&first), vec![0.0, 1.0], "{first}");

    let middle = ok_json(
        authed_get(
            &router,
            &session,
            &format!("{}?offset=2&limit=2", bitrate_points_uri(&run_id, 0)),
        )
        .await,
    )
    .await;
    assert_eq!(middle["offset"], 2, "{middle}");
    assert_eq!(middle["limit"], 2, "{middle}");
    assert_eq!(middle["total"], 5, "{middle}");
    assert_eq!(point_times(&middle), vec![2.0, 3.0], "{middle}");

    let last = ok_json(
        authed_get(
            &router,
            &session,
            &format!("{}?offset=4&limit=2", bitrate_points_uri(&run_id, 0)),
        )
        .await,
    )
    .await;
    assert_eq!(last["offset"], 4, "{last}");
    assert_eq!(last["limit"], 2, "{last}");
    assert_eq!(last["total"], 5, "{last}");
    assert_eq!(point_times(&last), vec![4.0], "{last}");

    let empty_tail = ok_json(
        authed_get(
            &router,
            &session,
            &format!("{}?offset=5&limit=2", bitrate_points_uri(&run_id, 0)),
        )
        .await,
    )
    .await;
    assert_eq!(empty_tail["offset"], 5, "{empty_tail}");
    assert_eq!(empty_tail["limit"], 2, "{empty_tail}");
    assert_eq!(empty_tail["total"], 5, "{empty_tail}");
    assert!(
        empty_tail["points"].as_array().is_some_and(Vec::is_empty),
        "offset==total 应返回 200 空页：{empty_tail}"
    );

    let default_tail = ok_json(
        authed_get(
            &router,
            &session,
            &format!("{}?offset=5", bitrate_points_uri(&run_id, 0)),
        )
        .await,
    )
    .await;
    assert_eq!(default_tail["offset"], 5, "{default_tail}");
    assert_eq!(default_tail["limit"], 8192, "{default_tail}");
    assert_eq!(default_tail["total"], 5, "{default_tail}");
    assert!(
        default_tail["points"].as_array().is_some_and(Vec::is_empty),
        "{default_tail}"
    );

    // 显式 limit 上限 8192 合法。
    let max_limit = ok_json(
        authed_get(
            &router,
            &session,
            &format!("{}?limit=8192", bitrate_points_uri(&run_id, 0)),
        )
        .await,
    )
    .await;
    assert_eq!(max_limit["limit"], 8192, "{max_limit}");
    assert_eq!(point_times(&max_limit), vec![0.0, 1.0, 2.0, 3.0, 4.0]);

    // point_count==0：默认请求 200 空页；offset==0 是唯一合法 offset。
    let zero_uri = bitrate_points_uri(&run_id, 1);
    let zero_page = ok_json(authed_get(&router, &session, &zero_uri).await).await;
    assert_eq!(zero_page["offset"], 0, "{zero_page}");
    assert_eq!(zero_page["limit"], 8192, "{zero_page}");
    assert_eq!(zero_page["total"], 0, "{zero_page}");
    assert!(
        zero_page["points"].as_array().is_some_and(Vec::is_empty),
        "point_count==0 应返回 200 空页：{zero_page}"
    );
    let error = expect_error(
        authed_get(&router, &session, &format!("{zero_uri}?offset=1")).await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_request",
    )
    .await;
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("offset")),
        "0 点文件 offset>total 应 422 并说明 offset：{error}"
    );

    // service 校验：limit 范围与 offset>total → 422 invalid_request。
    for (query, needle) in [
        ("limit=0", "limit"),
        ("limit=8193", "limit"),
        ("offset=6", "offset"),
    ] {
        let error = expect_error(
            authed_get(
                &router,
                &session,
                &format!("{}?{query}", bitrate_points_uri(&run_id, 0)),
            )
            .await,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
        )
        .await;
        assert!(
            error["error"]["message"]
                .as_str()
                .is_some_and(|message| message.contains(needle)),
            "查询 {query} 的错误应说明 {needle}：{error}"
        );
        assert!(
            error["error"].as_object().is_some_and(|object| {
                object.contains_key("code") && object.contains_key("message")
            }),
            "错误 JSON 应与既有 WebError 信封一致：{error}"
        );
    }

    // 查询解析失败（非法值/重复参数）→ 422 invalid_request。
    for query in [
        "offset=abc",
        "limit=abc",
        "offset=-1",
        "limit=1.5",
        "offset=0&offset=1",
        "limit=8192&limit=8192",
    ] {
        let error = expect_error(
            authed_get(
                &router,
                &session,
                &format!("{}?{query}", bitrate_points_uri(&run_id, 0)),
            )
            .await,
            StatusCode::UNPROCESSABLE_ENTITY,
            "invalid_request",
        )
        .await;
        assert!(
            error["error"].as_object().is_some() && error.get("error").is_some(),
            "错误 JSON 应与既有 WebError 信封一致：{error}"
        );
    }

    // 路径 index 非整数 → 422 invalid_request（而不是 axum 纯文本 400）。
    let error = expect_error(
        authed_get(
            &router,
            &session,
            &format!("/api/v1/tools/runs/{run_id}/bitrate/files/abc/points"),
        )
        .await,
        StatusCode::UNPROCESSABLE_ENTITY,
        "invalid_request",
    )
    .await;
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("abc")),
        "非法 index 错误应说明取值：{error}"
    );
}

#[tokio::test]
async fn bitrate_points_unknown_run_and_out_of_range_index_404() {
    let fixtures = Fixtures::new("tools-bitrate-points-404", true);
    let (router, _app) = state_router_with_bitrate_script(&fixtures, &bitrate_ffprobe_script());
    let session = login_anonymous(&router).await;
    let input = fixtures.media.join("sample.mp4");
    fs::write(&input, b"source").expect("写源文件失败");
    let run_id = start_bitrate_run(&router, &session, &[&input]).await;
    let status = wait_terminal(&router, &session, &run_id, Duration::from_secs(10)).await;
    assert_eq!(status["state"], "completed", "{status}");

    let error = expect_error(
        authed_get(&router, &session, &bitrate_points_uri("missing-run", 0)).await,
        StatusCode::NOT_FOUND,
        "run_not_found",
    )
    .await;
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("missing-run")),
        "未知运行错误应含 run_id：{error}"
    );

    let error = expect_error(
        authed_get(&router, &session, &bitrate_points_uri(&run_id, 1)).await,
        StatusCode::NOT_FOUND,
        "not_found",
    )
    .await;
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("比特率文件不存在：1")),
        "越界 index 错误应说明序号：{error}"
    );
}

#[tokio::test]
async fn bitrate_points_conflict_for_running_non_bitrate_and_missing_analysis() {
    let fixtures = Fixtures::new("tools-bitrate-points-409", true);
    let (router, _app) = state_router_with_bitrate_and_extract(
        &fixtures,
        &bitrate_conflict_ffprobe_script(),
        &extract_ffmpeg_script("0.05"),
    );
    let session = login_anonymous(&router).await;

    // 非比特率运行（已完成 extract）→ 409。
    let source = fixtures.media.join("sample.mp4");
    fs::write(&source, b"source").expect("写源文件失败");
    let body = ok_json(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/extract/run",
            &extract_request(&source),
        )
        .await,
    )
    .await;
    assert_eq!(body["kind"], "run");
    let extract_id = body["run_id"].as_str().expect("run_id").to_owned();
    let status = wait_terminal(&router, &session, &extract_id, Duration::from_secs(10)).await;
    assert_eq!(status["state"], "completed", "{status}");
    let error = expect_error(
        authed_get(&router, &session, &bitrate_points_uri(&extract_id, 0)).await,
        StatusCode::CONFLICT,
        "conflict",
    )
    .await;
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("不是比特率运行")),
        "非比特率运行应 409：{error}"
    );

    // 运行中 → 409；取消后文件无分析结果 → 409。
    let slow = fixtures.media.join("slow-packets.mp4");
    fs::write(&slow, b"source").expect("写源文件失败");
    let slow_id = start_bitrate_run(&router, &session, &[&slow]).await;
    let running = get_run(&router, &session, &slow_id).await;
    assert_eq!(running["state"], "running", "慢包运行应在运行中：{running}");
    let error = expect_error(
        authed_get(&router, &session, &bitrate_points_uri(&slow_id, 0)).await,
        StatusCode::CONFLICT,
        "conflict",
    )
    .await;
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("运行尚未结束")),
        "运行中应 409：{error}"
    );
    let response = authed_delete(&router, &session, &format!("/api/v1/tools/runs/{slow_id}")).await;
    assert_eq!(
        response.status(),
        StatusCode::NO_CONTENT,
        "运行中取消应返回 204"
    );
    let _ = read_bytes(response).await;
    let status = wait_terminal(&router, &session, &slow_id, Duration::from_secs(10)).await;
    assert_eq!(
        status["state"], "cancelled",
        "取消后应为 cancelled：{status}"
    );
    let files = status["bitrate"]["files"]
        .as_array()
        .unwrap_or_else(|| panic!("取消终态应含逐文件槽位：{status}"));
    assert_eq!(files.len(), 1, "{status}");
    assert!(
        files[0].get("analysis").is_none(),
        "未完成文件不得有分析结果：{status}"
    );
    let error = expect_error(
        authed_get(&router, &session, &bitrate_points_uri(&slow_id, 0)).await,
        StatusCode::CONFLICT,
        "conflict",
    )
    .await;
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("该文件没有可用的比特率结果")),
        "取消后无分析结果应 409：{error}"
    );

    // 失败文件（无分析结果）→ 409，整轮仍 completed。
    let bad = fixtures.media.join("bad-packets.mp4");
    fs::write(&bad, b"source").expect("写源文件失败");
    let bad_id = start_bitrate_run(&router, &session, &[&bad]).await;
    let status = wait_terminal(&router, &session, &bad_id, Duration::from_secs(10)).await;
    assert_eq!(
        status["state"], "completed",
        "单文件失败不改变整轮完成：{status}"
    );
    let files = status["bitrate"]["files"]
        .as_array()
        .unwrap_or_else(|| panic!("逐文件结果：{status}"));
    assert!(
        files[0].get("analysis").is_none(),
        "失败文件不得伪造分析：{status}"
    );
    assert!(files[0].get("error").is_some(), "{status}");
    let error = expect_error(
        authed_get(&router, &session, &bitrate_points_uri(&bad_id, 0)).await,
        StatusCode::CONFLICT,
        "conflict",
    )
    .await;
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("该文件没有可用的比特率结果")),
        "失败文件无分析结果应 409：{error}"
    );
}

#[tokio::test]
async fn bitrate_points_cleared_by_newer_terminal_run_409() {
    let fixtures = Fixtures::new("tools-bitrate-points-cleared", true);
    let (router, _app) =
        state_router_with_bitrate_script(&fixtures, &bitrate_multi_packet_ffprobe_script());
    let session = login_anonymous(&router).await;
    let input = fixtures.media.join("multi-packets.mp4");
    fs::write(&input, b"source").expect("写源文件失败");

    let first_id = start_bitrate_run(&router, &session, &[&input]).await;
    let status = wait_terminal(&router, &session, &first_id, Duration::from_secs(10)).await;
    assert_eq!(status["state"], "completed", "{status}");
    let page =
        ok_json(authed_get(&router, &session, &bitrate_points_uri(&first_id, 0)).await).await;
    assert_eq!(page["total"], 5, "新终态前 points 可读：{page}");
    assert_eq!(page["points"].as_array().map(Vec::len), Some(5));

    let second_id = start_bitrate_run(&router, &session, &[&input]).await;
    let status = wait_terminal(&router, &session, &second_id, Duration::from_secs(10)).await;
    assert_eq!(status["state"], "completed", "{status}");

    // 新比特率终态清理旧终态的 points（摘要保留）→ 旧 points 409。
    let error = expect_error(
        authed_get(&router, &session, &bitrate_points_uri(&first_id, 0)).await,
        StatusCode::CONFLICT,
        "conflict",
    )
    .await;
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("比特率结果已清理")),
        "已清理 points 应 409：{error}"
    );
    let old = get_run(&router, &session, &first_id).await;
    assert_eq!(old["state"], "completed", "读取被清理页不得改变状态：{old}");
    let old_analysis = &old["bitrate"]["files"][0]["analysis"];
    assert!(
        old_analysis.get("points").is_none(),
        "旧摘要不得含 points：{old}"
    );
    assert_eq!(old_analysis["point_count"], 5, "{old}");

    // 新终态的 points 仍可读。
    let page =
        ok_json(authed_get(&router, &session, &bitrate_points_uri(&second_id, 0)).await).await;
    assert_eq!(page["total"], 5, "{page}");
    assert_eq!(page["points"].as_array().map(Vec::len), Some(5));
}

#[tokio::test]
async fn bitrate_points_requires_auth_401() {
    let fixtures = Fixtures::new("tools-bitrate-points-auth", true);
    let (router, _app) = state_router_with_bitrate_script(&fixtures, &bitrate_ffprobe_script());
    let session = login_anonymous(&router).await;
    let input = fixtures.media.join("sample.mp4");
    fs::write(&input, b"source").expect("写源文件失败");
    let run_id = start_bitrate_run(&router, &session, &[&input]).await;
    let status = wait_terminal(&router, &session, &run_id, Duration::from_secs(10)).await;
    assert_eq!(status["state"], "completed", "{status}");

    let uri = bitrate_points_uri(&run_id, 0);
    let response = send(&router, Method::GET, &uri, &[], Body::empty()).await;
    expect_error(response, StatusCode::UNAUTHORIZED, "unauthenticated").await;
    // 同一 URI 带会话可用，证明 401 来自认证层而非路由缺失。
    let page = ok_json(authed_get(&router, &session, &uri).await).await;
    assert_eq!(page["total"], 1, "{page}");
    assert_eq!(page["points"].as_array().map(Vec::len), Some(1));
}

#[tokio::test]
async fn bitrate_points_concurrent_reads_keep_state() {
    let fixtures = Fixtures::new("tools-bitrate-points-concurrent", true);
    let (router, _app) =
        state_router_with_bitrate_script(&fixtures, &bitrate_multi_packet_ffprobe_script());
    let session = login_anonymous(&router).await;
    let input = fixtures.media.join("multi-packets.mp4");
    fs::write(&input, b"source").expect("写源文件失败");
    let run_id = start_bitrate_run(&router, &session, &[&input]).await;
    let status = wait_terminal(&router, &session, &run_id, Duration::from_secs(10)).await;
    assert_eq!(status["state"], "completed", "{status}");

    let mut tasks = Vec::new();
    for offset in [0usize, 2, 4, 5] {
        let router = router.clone();
        let session = session.clone();
        let uri = format!("{}?offset={offset}&limit=2", bitrate_points_uri(&run_id, 0));
        tasks.push(tokio::spawn(async move {
            let page = ok_json(authed_get(&router, &session, &uri).await).await;
            (offset, page)
        }));
    }
    for _ in 0..4 {
        let router = router.clone();
        let session = session.clone();
        let run_id = run_id.clone();
        tasks.push(tokio::spawn(async move {
            let status = get_run(&router, &session, &run_id).await;
            (usize::MAX, status)
        }));
    }

    for task in tasks {
        let (offset, value) = task.await.expect("并发读取任务失败");
        if offset == usize::MAX {
            assert_eq!(value["state"], "completed", "{value}");
            assert_eq!(
                value["bitrate"]["files"][0]["analysis"]["point_count"], 5,
                "{value}"
            );
            assert!(
                value["bitrate"]["files"][0]["analysis"]
                    .get("points")
                    .is_none(),
                "并发读取期间终态摘要不得变化：{value}"
            );
        } else {
            assert_eq!(value["offset"], offset, "{value}");
            assert_eq!(value["limit"], 2, "{value}");
            assert_eq!(value["total"], 5, "{value}");
            let expected: Vec<f64> = (offset..(offset + 2).min(5))
                .map(|second| second as f64)
                .collect();
            assert_eq!(point_times(&value), expected, "{value}");
        }
    }

    // 并发读取后运行状态、摘要与 points 均保持可读且不变。
    let status = get_run(&router, &session, &run_id).await;
    assert_eq!(status["state"], "completed", "{status}");
    assert_eq!(status["bitrate"]["files"][0]["analysis"]["point_count"], 5);
    let page = ok_json(authed_get(&router, &session, &bitrate_points_uri(&run_id, 0)).await).await;
    assert_eq!(page["total"], 5, "{page}");
    assert_eq!(page["points"].as_array().map(Vec::len), Some(5));
}

#[tokio::test]
async fn bitrate_points_expired_after_terminal_eviction_404() {
    let fixtures = Fixtures::new("tools-bitrate-points-evicted", true);
    let (router, _app) = state_router_with_bitrate_script(&fixtures, &bitrate_ffprobe_script());
    let session = login_anonymous(&router).await;
    let input = fixtures.media.join("sample.mp4");
    fs::write(&input, b"source").expect("写源文件失败");
    let mut run_ids = Vec::new();
    for _ in 0..9 {
        let run_id = start_bitrate_run(&router, &session, &[&input]).await;
        let status = wait_terminal(&router, &session, &run_id, Duration::from_secs(10)).await;
        assert_eq!(status["state"], "completed", "{status}");
        run_ids.push(run_id);
    }
    let oldest = &run_ids[0];
    let newest = run_ids.last().expect("最新运行");

    // 超过每工具终态记录上限 → 最旧记录（含 summary/points）404。
    expect_error(
        authed_get(&router, &session, &bitrate_points_uri(oldest, 0)).await,
        StatusCode::NOT_FOUND,
        "run_not_found",
    )
    .await;
    expect_error(
        authed_get(&router, &session, &format!("/api/v1/tools/runs/{oldest}")).await,
        StatusCode::NOT_FOUND,
        "run_not_found",
    )
    .await;
    let page = ok_json(authed_get(&router, &session, &bitrate_points_uri(newest, 0)).await).await;
    assert_eq!(page["total"], 1, "最新终态 points 仍可读：{page}");
    assert_eq!(page["points"].as_array().map(Vec::len), Some(1));
}

#[tokio::test]
async fn cancel_run_returns_204_then_status_cancelled() {
    let fixtures = Fixtures::new("tools-cancel-running", true);
    // `exec sleep` 让假 ffmpeg 直接成为等待进程（无 shell 孙进程），取消时立即结束。
    let (router, _app) = state_router_with_extract(&fixtures, "#!/bin/sh\nexec sleep 2\n");
    let session = login_anonymous(&router).await;
    let source = fixtures.media.join("sample.mp4");
    fs::write(&source, b"source").expect("写源文件失败");
    let body = ok_json(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/extract/run",
            &extract_request(&source),
        )
        .await,
    )
    .await;
    assert_eq!(body["kind"], "run");
    let run_id = body["run_id"].as_str().expect("run_id").to_owned();
    let running = get_run(&router, &session, &run_id).await;
    assert_eq!(running["state"], "running", "取消前应运行中：{running}");

    let response = authed_delete(&router, &session, &format!("/api/v1/tools/runs/{run_id}")).await;
    assert_eq!(
        response.status(),
        StatusCode::NO_CONTENT,
        "取消运行中应返回 204"
    );
    let _ = read_bytes(response).await;

    let status = wait_terminal(&router, &session, &run_id, Duration::from_secs(5)).await;
    assert_eq!(
        status["state"], "cancelled",
        "取消后状态应为 cancelled：{status}"
    );
    assert_eq!(status["tool"], "extract");
    // 已取消为终态：再次取消 → 409 `conflict`，状态保持 cancelled。
    let response = authed_delete(&router, &session, &format!("/api/v1/tools/runs/{run_id}")).await;
    expect_error(response, StatusCode::CONFLICT, "conflict").await;
    let again = get_run(&router, &session, &run_id).await;
    assert_eq!(again["state"], "cancelled");
}

#[tokio::test]
async fn cancel_completed_run_409() {
    let fixtures = Fixtures::new("tools-cancel-completed", true);
    let (router, _app) = state_router_with_extract(&fixtures, &extract_ffmpeg_script("0.05"));
    let session = login_anonymous(&router).await;
    let source = fixtures.media.join("sample.mp4");
    fs::write(&source, b"source").expect("写源文件失败");
    let expected_output = fixtures.media.join("sample_a0_aac.aac");
    let body = ok_json(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/extract/run",
            &extract_request(&source),
        )
        .await,
    )
    .await;
    let run_id = body["run_id"].as_str().expect("run_id").to_owned();
    let status = wait_terminal(&router, &session, &run_id, Duration::from_secs(10)).await;
    assert_eq!(status["state"], "completed", "应已完成：{status}");
    assert_eq!(status["outputs"], json!([path_text(&expected_output)]));
    assert!(expected_output.is_file());

    let response = authed_delete(&router, &session, &format!("/api/v1/tools/runs/{run_id}")).await;
    expect_error(response, StatusCode::CONFLICT, "conflict").await;
    let again = get_run(&router, &session, &run_id).await;
    assert_eq!(again["state"], "completed", "取消冲突不得改变终态：{again}");
}

#[tokio::test]
async fn unknown_run_404() {
    let fixtures = Fixtures::new("tools-run-unknown", true);
    let (router, _app) = state_router(&fixtures);
    let session = login_anonymous(&router).await;
    let error = expect_error(
        authed_get(&router, &session, "/api/v1/tools/runs/missing-run").await,
        StatusCode::NOT_FOUND,
        "run_not_found",
    )
    .await;
    assert!(
        error["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("missing-run")),
        "未知运行错误应含 run_id：{error}"
    );
    expect_error(
        authed_delete(&router, &session, "/api/v1/tools/runs/missing-run").await,
        StatusCode::NOT_FOUND,
        "run_not_found",
    )
    .await;
}

#[tokio::test]
async fn run_state_is_lost_after_restart() {
    let fixtures = Fixtures::new("tools-run-restart", true);
    let run_id = {
        let (router, _app) = state_router_with_extract(&fixtures, &extract_ffmpeg_script("0.05"));
        let session = login_anonymous(&router).await;
        let source = fixtures.media.join("sample.mp4");
        fs::write(&source, b"source").expect("写源文件失败");
        let body = ok_json(
            authed_json(
                &router,
                &session,
                Method::POST,
                "/api/v1/tools/extract/run",
                &extract_request(&source),
            )
            .await,
        )
        .await;
        let run_id = body["run_id"].as_str().expect("run_id").to_owned();
        let status = wait_terminal(&router, &session, &run_id, Duration::from_secs(10)).await;
        assert_eq!(status["state"], "completed", "重启前应已完成：{status}");
        run_id
    };
    // 重新启动（同一数据目录）：运行注册表仅内存，旧 run_id 不再存在。
    let (router, _app) = state_router_with_extract(&fixtures, &extract_ffmpeg_script("0.05"));
    let session = login_anonymous(&router).await;
    expect_error(
        authed_get(&router, &session, &format!("/api/v1/tools/runs/{run_id}")).await,
        StatusCode::NOT_FOUND,
        "run_not_found",
    )
    .await;
}

// ---------------------------------------------------------------------------
// 真实 ffmpeg 工具门控（默认忽略；FFMPEGFREEUI_RS_TEST_FFMPEG=1 后 --ignored --nocapture）
// ---------------------------------------------------------------------------

fn resolve_real_bin(key: &str, default: &str) -> PathBuf {
    let raw = std::env::var(key).unwrap_or_else(|_| default.to_owned());
    let path = Path::new(&raw);
    if path.is_absolute() {
        assert!(path.is_file(), "{key}={raw} 不是可执行文件");
        return path.to_path_buf();
    }
    let found = std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(path))
            .find(|candidate| candidate.is_file())
    });
    found.unwrap_or_else(|| panic!("找不到真实可执行文件 {raw}（{key}）"))
}

fn run_real_ffmpeg(ffmpeg: &Path, args: &[&str]) {
    let output = Command::new(ffmpeg)
        .args(args)
        .output()
        .expect("启动真实 ffmpeg 失败");
    assert!(
        output.status.success(),
        "真实 ffmpeg 执行失败（{}）：{}",
        args.join(" "),
        String::from_utf8_lossy(&output.stderr)
    );
}

fn real_tool_dir(fixtures: &Fixtures) -> PathBuf {
    let ffmpeg = resolve_real_bin("FFMPEGFREEUI_RS_TEST_FFMPEG_BIN", "ffmpeg");
    let ffprobe = resolve_real_bin("FFMPEGFREEUI_RS_TEST_FFPROBE_BIN", "ffprobe");
    let tools = fixtures.root().join("real-tools");
    fs::create_dir_all(&tools).expect("创建真实工具目录失败");
    for (name, target) in [
        (FfmpegComponent::Ffmpeg.file_name(), &ffmpeg),
        (FfmpegComponent::Ffprobe.file_name(), &ffprobe),
    ] {
        let link = tools.join(name);
        let _ = fs::remove_file(&link);
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, &link).expect("创建真实工具软链接失败");
        #[cfg(not(unix))]
        {
            fs::copy(target, &link).expect("复制真实工具失败");
        }
    }
    tools
}

#[tokio::test]
#[ignore = "真实 ffmpeg 工具门控：设置 FFMPEGFREEUI_RS_TEST_FFMPEG=1 后 --ignored --nocapture"]
async fn real_ffmpeg_probe_extract_and_quality_gated() {
    if std::env::var("FFMPEGFREEUI_RS_TEST_FFMPEG").ok().as_deref() != Some("1") {
        eprintln!(
            "跳过真实 ffmpeg 工具测试：设置 FFMPEGFREEUI_RS_TEST_FFMPEG=1 后 --ignored --nocapture"
        );
        return;
    }
    let ffmpeg = resolve_real_bin("FFMPEGFREEUI_RS_TEST_FFMPEG_BIN", "ffmpeg");
    let fixtures = Fixtures::new("tools-real-ffmpeg", true);
    let tools = real_tool_dir(&fixtures);
    let tools_text = path_text(&tools);
    let (router, _app) = state_router_with_config(&fixtures, None, move |settings| {
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::PrimaryEncode, Some(&tools_text));
    });
    let session = login_anonymous(&router).await;

    // 1) 真实生成参考/对比媒体（小尺寸 1 秒，视频+音频）。
    let sample1 = fixtures.media.join("real1.mp4");
    let sample2 = fixtures.media.join("real2.mp4");
    let sample1_text = path_text(&sample1);
    run_real_ffmpeg(
        &ffmpeg,
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=160x120:rate=10:duration=1",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=440:duration=1",
            "-c:v",
            "mpeg4",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-shortest",
            &sample1_text,
        ],
    );
    let sample2_text = path_text(&sample2);
    run_real_ffmpeg(
        &ffmpeg,
        &[
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc2=size=160x120:rate=10:duration=1",
            "-c:v",
            "mpeg4",
            "-pix_fmt",
            "yuv420p",
            "-an",
            &sample2_text,
        ],
    );

    // 2) 真实能力 + 探测。
    let capabilities =
        ok_json(authed_get(&router, &session, "/api/v1/tools/capabilities").await).await;
    assert!(
        capabilities["encoders"]
            .as_array()
            .expect("encoders")
            .iter()
            .any(|encoder| encoder == "mpeg4"),
        "真实 ffmpeg 应具备 mpeg4 编码器：{capabilities}"
    );
    let probe = ok_json(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/probe",
            &json!({"path": sample1_text}),
        )
        .await,
    )
    .await;
    let audio = probe["streams"]
        .as_array()
        .expect("streams 数组")
        .iter()
        .find(|stream| stream["codec_type"] == "audio")
        .unwrap_or_else(|| panic!("探测应包含音频流：{probe}"))
        .clone();
    assert_eq!(audio["codec_name"], "aac");
    eprintln!(
        "真实能力：ffmpeg={} filters={} libvmaf={} cuda={}",
        capabilities["ffmpeg"],
        capabilities["filters"]
            .as_array()
            .map(Vec::len)
            .unwrap_or(0),
        capabilities["filters"]
            .as_array()
            .is_some_and(|filters| filters.iter().any(|filter| filter == "libvmaf")),
        capabilities["vmaf_cuda"]
    );

    // 3) 真实抽流：音频流 → 自动命名输出，运行完成且文件非空。
    let extract_body = json!({
        "source": sample1_text,
        "output_dir": "",
        "targets": [{"stream": audio, "type_index": 0}]
    });
    let extract = ok_json(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/extract/run",
            &extract_body,
        )
        .await,
    )
    .await;
    assert_eq!(extract["kind"], "run");
    let run_id = extract["run_id"].as_str().expect("run_id").to_owned();
    let status = wait_terminal(&router, &session, &run_id, Duration::from_secs(30)).await;
    assert_eq!(status["state"], "completed", "真实抽流应完成：{status}");
    let extract_output = fixtures.media.join("real1_a0_aac.aac");
    assert_eq!(status["outputs"], json!([path_text(&extract_output)]));
    let extracted = fs::metadata(&extract_output).expect("抽流输出应存在");
    assert!(extracted.len() > 0, "抽流输出不应为空");
    eprintln!(
        "真实抽流：state={} output={} bytes={}",
        status["state"],
        extract_output.display(),
        extracted.len()
    );

    // 4) 真实质量：PSNR + SSIM 规划/运行完成。
    let quality_plan = ok_json(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/quality/plan",
            &json!({
                "reference": sample1_text,
                "candidates": [{"path": sample2_text}],
                "metrics": ["psnr", "ssim"]
            }),
        )
        .await,
    )
    .await;
    assert_eq!(
        quality_plan["errors"],
        json!([]),
        "质量规划不应报错：{quality_plan}"
    );
    let quality_commands = quality_plan["commands"].as_array().expect("commands");
    assert_eq!(quality_commands.len(), 2, "PSNR+SSIM 应各一条命令");
    assert!(
        quality_commands.iter().any(|command| {
            command["argv"].as_array().is_some_and(|argv| {
                argv.iter()
                    .any(|arg| arg.as_str().is_some_and(|arg| arg.contains("psnr=")))
            })
        }),
        "应含 PSNR 滤镜：{quality_plan}"
    );
    assert!(
        quality_commands.iter().any(|command| {
            command["argv"].as_array().is_some_and(|argv| {
                argv.iter()
                    .any(|arg| arg.as_str().is_some_and(|arg| arg.contains("ssim=")))
            })
        }),
        "应含 SSIM 滤镜：{quality_plan}"
    );
    let quality_run = ok_json(
        authed_json(
            &router,
            &session,
            Method::POST,
            "/api/v1/tools/quality/run",
            &json!({
                "reference": sample1_text,
                "candidates": [{"path": sample2_text}],
                "metrics": ["psnr", "ssim"]
            }),
        )
        .await,
    )
    .await;
    assert_eq!(quality_run["kind"], "run");
    let run_id = quality_run["run_id"].as_str().expect("run_id").to_owned();
    let status = wait_terminal(&router, &session, &run_id, Duration::from_secs(60)).await;
    assert_eq!(status["state"], "completed", "真实质量评测应完成：{status}");
    eprintln!(
        "真实质量：plan_commands={} run_state={} outputs={}",
        quality_commands.len(),
        status["state"],
        status["outputs"]
    );

    // 5) VMAF：按能力决定（缺 libvmaf 记录跳过；具备则规划并尝试运行，失败仅记录）。
    let has_vmaf = capabilities["filters"]
        .as_array()
        .is_some_and(|filters| filters.iter().any(|filter| filter == "libvmaf"));
    if !has_vmaf {
        eprintln!("VMAF 跳过：当前真实 ffmpeg 不含 libvmaf 滤镜");
    } else {
        let vmaf_plan = ok_json(
            authed_json(
                &router,
                &session,
                Method::POST,
                "/api/v1/tools/quality/plan",
                &json!({
                    "reference": sample1_text,
                    "candidates": [{"path": sample2_text}],
                    "metrics": ["vmaf"]
                }),
            )
            .await,
        )
        .await;
        eprintln!(
            "VMAF 规划：errors={:?} commands={} models={} hdr={}",
            vmaf_plan["errors"],
            vmaf_plan["commands"].as_array().map(Vec::len).unwrap_or(0),
            capabilities["vmaf_models"],
            capabilities["vmaf_hdr"]
        );
        if vmaf_plan["errors"].as_array().is_some_and(Vec::is_empty) {
            let vmaf_run = ok_json(
                authed_json(
                    &router,
                    &session,
                    Method::POST,
                    "/api/v1/tools/quality/run",
                    &json!({
                        "reference": sample1_text,
                        "candidates": [{"path": sample2_text}],
                        "metrics": ["vmaf"]
                    }),
                )
                .await,
            )
            .await;
            assert_eq!(vmaf_run["kind"], "run");
            let run_id = vmaf_run["run_id"].as_str().expect("run_id").to_owned();
            let status = wait_terminal(&router, &session, &run_id, Duration::from_secs(60)).await;
            eprintln!(
                "VMAF 运行：state={} error={}",
                status["state"], status["error"]
            );
        }
    }
}
