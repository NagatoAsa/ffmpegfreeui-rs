//! 探针 raw 后端纯模型测试（原生可单测）。
//!
//! 覆盖 `POST /api/v1/tools/probe/raw` 的请求体、`ProbeRawData` 映射、最新请求去重、
//! 401 会话失效与中性错误文案；以及探针页源码无 Web 专属文案/额外控件、使用原生按钮/
//! 提示/通知/raw 行映射。

use ffmpegfreeui_rs_core::probe::MediaInfo;
use ffmpegfreeui_rs_ui::remote::probe::{ProbeBackend, ProbeRawData};
use ffmpegfreeui_rs_ui_web::core::probe::{
    ProbeRawCalls, ProbeRawOutcome, classify_probe_raw_response, parse_probe_raw_response,
    probe_raw_request,
};
use serde_json::{Value, json};

#[test]
fn probe_backend_raw_parses_and_dedupes_latest() {
    let request = probe_raw_request("/media/in/sample.mp4");
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, "/api/v1/tools/probe/raw");
    assert!(request.csrf, "POST 探测必须携带 CSRF");
    let body: Value =
        serde_json::from_str(request.body.as_deref().expect("请求体")).expect("请求体 JSON");
    assert_eq!(
        body,
        json!({"path": "/media/in/sample.mp4"}),
        "缺省 feature = media_info：仅发送 path"
    );

    let raw = "{\n  \"streams\": [],\n  \"format\": {}\n}\n";
    let text = json!({"raw": raw, "ffprobe": "/opt/ffprobe", "elapsed_ms": 12}).to_string();
    let data = parse_probe_raw_response(&text).expect("解析 raw 响应");
    assert_eq!(
        data,
        ProbeRawData {
            raw: raw.to_owned(),
            ffprobe: "/opt/ffprobe".to_owned(),
            elapsed_ms: 12,
        }
    );
    assert_eq!(
        data.raw.lines().collect::<Vec<_>>(),
        vec!["{", "  \"streams\": [],", "  \"format\": {}", "}"],
        "raw 按行原样映射（不重排/不格式化）"
    );
    assert!(
        parse_probe_raw_response("not json")
            .expect_err("坏响应应报错")
            .contains("探测媒体信息响应解析失败")
    );

    let mut calls = ProbeRawCalls::default();
    let first = calls.begin();
    let second = calls.begin();
    assert_ne!(first, second, "新请求应获得新请求号");
    calls.complete(
        first,
        Ok(ProbeRawData {
            raw: "old".to_owned(),
            ..data.clone()
        }),
    );
    assert!(calls.poll(first).is_none(), "被取代请求的迟到结果必须丢弃");
    calls.complete(second, Ok(data.clone()));
    assert_eq!(calls.poll(second), Some(Ok(data)), "最新请求结果只交付一次");
    assert!(calls.poll(second).is_none(), "结果取走后不重复交付");
}

#[test]
fn probe_raw_401_clears_session() {
    let outcome = classify_probe_raw_response(
        401,
        r#"{"error":{"code":"unauthenticated","message":"请先登录"}}"#,
    );
    assert!(
        matches!(outcome, ProbeRawOutcome::SessionExpired),
        "401 应映射为会话失效：{outcome:?}"
    );

    let outcome = classify_probe_raw_response(
        422,
        r#"{"error":{"code":"invalid_request","message":"ffprobe 读取媒体信息失败：raw boom"}}"#,
    );
    match outcome {
        ProbeRawOutcome::Error(message) => {
            assert_eq!(
                message, "ffprobe 读取媒体信息失败：raw boom",
                "服务端中文错误应原样映射，不加 Web 前缀"
            );
            assert!(!message.contains("Web") && !message.contains("浏览器"));
        }
        other => panic!("422 应映射为错误：{other:?}"),
    }

    let ok = classify_probe_raw_response(
        200,
        &json!({"raw": "{}", "ffprobe": "/opt/ffprobe", "elapsed_ms": 1}).to_string(),
    );
    match &ok {
        ProbeRawOutcome::Ready(data) => {
            assert_eq!(data.raw, "{}");
            assert_eq!(data.elapsed_ms, 1);
        }
        other => panic!("200 应解析出 raw 数据：{other:?}"),
    }

    // 会话结束：清空在途/已就绪 raw 请求，迟到完成不再交付。
    let mut calls = ProbeRawCalls::default();
    let id = calls.begin();
    calls.clear();
    calls.complete(
        id,
        Ok(ProbeRawData {
            raw: "late".to_owned(),
            ffprobe: "/opt/ffprobe".to_owned(),
            elapsed_ms: 1,
        }),
    );
    assert!(calls.poll(id).is_none(), "会话结束清空后不得再交付旧请求");

    let source = include_str!("../src/probe.rs");
    assert!(
        source.contains("mark_session_expired"),
        "401 分支必须结束会话"
    );
    assert!(
        source.contains("raw_probes")
            && source.contains("probe_raw")
            && source.contains("poll_probe_raw"),
        "HttpProbeBackend 必须实现 raw 请求与轮询"
    );
}

#[test]
fn probe_page_raw_maps_raw_lines_and_dto() {
    let raw = "{\n    \"format\": {\"format_name\": \"matroska,webm\"},\n    \"streams\": []\n}\n";
    let text = json!({"raw": raw, "ffprobe": "/opt/ffprobe", "elapsed_ms": 7}).to_string();
    let data = parse_probe_raw_response(&text).expect("解析 raw 响应");
    assert_eq!(data.raw, raw, "raw 原文必须原样保留");
    assert_eq!(
        data.raw.lines().collect::<Vec<_>>(),
        vec![
            "{",
            "    \"format\": {\"format_name\": \"matroska,webm\"},",
            "    \"streams\": []",
            "}",
        ],
        "raw 行映射不得重排/重新缩进"
    );
    assert_eq!(data.ffprobe, "/opt/ffprobe");
    assert_eq!(data.elapsed_ms, 7);

    let page = include_str!("../../ui/src/pages/probe_page.rs");
    for required in [
        "poll_probe_raw",
        "raw.lines()",
        "ffprobe 解析完成",
        "耗时",
        "ffprobe：",
        "[错误]",
        "OPEN_FILE_BUTTON_TEXT",
    ] {
        assert!(
            page.contains(required),
            "探针页应映射 raw 行与 DTO 字段并复用原生文案/按钮：缺少 `{required}`"
        );
    }
}

#[test]
fn probe_page_has_no_web_specific_labels() {
    let page = include_str!("../../ui/src/pages/probe_page.rs");
    for banned in [
        "WEB_NOTICE",
        "WEB_OPEN_BUTTON_TEXT",
        "Web 端",
        "当前文件：",
        "probe.retry",
        "probe.cancel",
        "正在探测媒体信息",
    ] {
        assert!(
            !page.contains(banned),
            "探针页不得保留 Web 专属徽章/说明/额外控件：`{banned}`"
        );
    }
    const MARKER: &str = "// ===== 原生（非 wasm32）本机 ffprobe 实现 =====";
    let remote = page
        .split(MARKER)
        .next()
        .expect("探针页应保留原生/远端分段标记");
    for banned in ["重试", "取消"] {
        assert!(
            !remote.contains(banned),
            "远端探针页不得保留非原生额外控件文案：`{banned}`"
        );
    }
    for required in [
        "OPEN_FILE_BUTTON_TEXT",
        "OUTPUT_EMPTY_HINT",
        "OUTPUT_RUNNING_HINT",
        "OUTPUT_ERROR_HINT",
        "OUTPUT_HOVER_HINT",
        "ffprobe 解析完成",
        "ffprobe 解析失败",
        "[错误]",
        "probe.open",
        "probe_raw",
        "poll_probe_raw",
    ] {
        assert!(
            page.contains(required),
            "探针页应复用原生/raw 实现：缺少 `{required}`"
        );
    }
    let remote_trait = include_str!("../../ui/src/remote/probe.rs");
    assert!(
        remote_trait.contains("原始输出不可用"),
        "ProbeBackend raw 默认实现应返回中性错误"
    );
    assert!(!remote_trait.contains("Web 端"));
    let wasm_probe = include_str!("../src/probe.rs");
    assert!(
        wasm_probe.contains("probe_raw") && wasm_probe.contains("poll_probe_raw"),
        "HttpProbeBackend 必须实现 raw 方法"
    );
    assert!(!wasm_probe.contains("Web 端"));
}

#[test]
fn probe_backend_raw_default_reports_neutral_error() {
    struct LegacyProbe;

    impl ProbeBackend for LegacyProbe {
        fn probe(&self, _path: String) -> u64 {
            0
        }

        fn poll(&self, _request_id: u64) -> Option<Result<MediaInfo, String>> {
            None
        }

        fn clip_preview(&self, _input: String, _timestamp: String) -> u64 {
            0
        }

        fn poll_clip_preview(&self, _request_id: u64) -> Option<Result<Vec<u8>, String>> {
            None
        }
    }

    let backend = LegacyProbe;
    let request_id = backend.probe_raw("/media/in/sample.mp4".to_owned());
    assert_eq!(
        backend.poll_probe_raw(request_id),
        Some(Err("原始输出不可用".to_owned())),
        "未实现 raw 的旧后端应返回中性错误（无 Web 字样）"
    );
}
