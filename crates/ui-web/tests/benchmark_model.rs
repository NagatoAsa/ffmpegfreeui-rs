//! 基准测试后端纯模型测试（原生可单测）。
//!
//! 覆盖 `POST/GET/DELETE /api/v1/benchmark/runs` 的请求构造、202/run_id 与运行状态映射
//! （进度/完成/失败/取消）、轮询状态机（节流/终态停止/超时）、取消 DELETE 与错误中文透传、
//! 非法分辨率本地拒绝，以及 UI wasm 分支复用后端/锚点的源审计。

use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_ui::benchmark::RESOLUTIONS;
use ffmpegfreeui_rs_ui::remote::benchmark::{
    BenchmarkEvent, BenchmarkProgress, BenchmarkRunData, BenchmarkRunState,
};
use ffmpegfreeui_rs_ui_web::core::benchmark::{
    BENCHMARK_CANCEL_NETWORK_ERROR, BENCHMARK_POLL_NETWORK_ERROR, BENCHMARK_RUNS_PATH,
    BENCHMARK_START_NETWORK_ERROR, BenchmarkBackendModel, BenchmarkCancelOutcome,
    BenchmarkPollOutcome, BenchmarkStartOutcome, cancel_request, classify_cancel_response,
    classify_poll_response, classify_start_response, poll_request, start_request,
    validate_start_resolution,
};
use serde_json::{Value, json};

fn run_id() -> &'static str {
    "benchmark-7"
}

fn running_body(seconds: f64, first_frame_seen: bool) -> String {
    json!({
        "id": run_id(),
        "state": "running",
        "progress": {"seconds": seconds, "first_frame_seen": first_frame_seen}
    })
    .to_string()
}

fn completed_body() -> String {
    json!({
        "id": run_id(),
        "state": "completed",
        "result": {
            "total_frames": 1234u64,
            "average_fps": 123.4,
            "min_fps": 100.0,
            "max_fps": 140.0,
            "duration_secs": 10.0,
            "cpu": {"samples": 20, "average": 250.0, "min": 200.0, "max": 300.0},
            "ram": {"samples": 20, "average": 104857600.0, "min": 90000000.0, "max": 110000000.0},
            "gpu": {"samples": 0, "average": 0.0, "min": 0.0, "max": 0.0}
        }
    })
    .to_string()
}

#[test]
fn benchmark_start_polls_and_maps_result() {
    let preset = PresetV6::default();
    let request = start_request(&preset, 2);
    assert_eq!(request.method, "POST");
    assert_eq!(request.path, BENCHMARK_RUNS_PATH);
    assert_eq!(request.path, "/api/v1/benchmark/runs");
    assert!(request.csrf, "POST 启动基准必须携带 CSRF");
    let body: Value =
        serde_json::from_str(request.body.as_deref().expect("启动请求体")).expect("请求体 JSON");
    assert_eq!(body["resolution_index"], json!(2));
    assert_eq!(
        body["preset"],
        serde_json::to_value(&preset).expect("预设 JSON"),
        "preset 必须按 PresetV6 序列化发送"
    );

    assert_eq!(
        classify_start_response(202, r#"{"run_id":"benchmark-7"}"#),
        BenchmarkStartOutcome::Started(run_id().to_owned())
    );
    assert_eq!(
        classify_start_response(
            401,
            r#"{"error":{"code":"unauthenticated","message":"请先登录"}}"#
        ),
        BenchmarkStartOutcome::SessionExpired
    );

    assert_eq!(poll_request(run_id()).method, "GET");
    assert_eq!(
        poll_request(run_id()).path,
        "/api/v1/benchmark/runs/benchmark-7"
    );
    assert!(!poll_request(run_id()).csrf, "GET 轮询不携带 CSRF");

    let mut model = BenchmarkBackendModel::new();
    let start_seq = model.begin_start(0.0);
    assert!(model.start_succeeded(start_seq, run_id(), 10.0));
    assert_eq!(
        model.take_events(),
        vec![BenchmarkEvent::Started {
            run_id: run_id().to_owned()
        }],
        "启动成功经 Started 事件交付服务端 run_id"
    );
    assert_eq!(model.run_id(), Some(run_id()));

    // 第一次轮询：立即发出；在途时不得重复。
    let poll_seq = model.begin_poll(run_id(), 10.0).expect("首次轮询应发出");
    assert!(
        model.begin_poll(run_id(), 10.0).is_none(),
        "在途轮询不得重复发出"
    );
    let BenchmarkPollOutcome::Data(running) = classify_poll_response(200, &running_body(3.5, true))
    else {
        panic!("running 状态应映射为运行数据");
    };
    assert_eq!(running.id, run_id());
    assert_eq!(running.state, BenchmarkRunState::Running);
    assert_eq!(
        running.progress,
        Some(BenchmarkProgress {
            seconds: 3.5,
            first_frame_seen: true
        })
    );
    assert!(running.result.is_none());
    assert!(running.error.is_none());
    assert!(model.poll_completed(poll_seq, Ok(running.clone())));
    assert_eq!(
        model.take_ready().expect("运行中数据就绪").expect("无错误"),
        running
    );
    assert!(
        model.begin_poll(run_id(), 100.0).is_none(),
        "轮询间隔未到不得再次请求"
    );
    let poll_seq = model
        .begin_poll(run_id(), 510.0)
        .expect("间隔到达后继续轮询");

    // 完成：结果映射到 UI BenchmarkResult（纯解析/评级/格式化由 ui 复用）。
    let BenchmarkPollOutcome::Data(completed) = classify_poll_response(200, &completed_body())
    else {
        panic!("completed 状态应映射为运行数据");
    };
    assert_eq!(completed.state, BenchmarkRunState::Completed);
    assert!(completed.progress.is_none());
    let result = completed.result.clone().expect("完成必须带结果");
    assert_eq!(result.total_frames, 1234);
    assert_eq!(result.average_fps, 123.4);
    assert_eq!(result.min_fps, 100.0);
    assert_eq!(result.max_fps, 140.0);
    assert_eq!(result.duration_secs, 10.0);
    assert_eq!(result.cpu.samples, 20);
    assert_eq!(result.cpu.average, 250.0);
    assert_eq!(result.cpu.min, 200.0);
    assert_eq!(result.cpu.max, 300.0);
    assert_eq!(result.ram.samples, 20);
    assert_eq!(result.ram.average, 104_857_600.0);
    assert!(result.gpu.is_empty(), "gpu samples=0 → N/A");
    assert_eq!(result.rating().label(), "很快（>60 FPS）");
    assert!(model.poll_completed(poll_seq, Ok(completed)));
    let ready = model.take_ready().expect("完成数据就绪").expect("无错误");
    assert_eq!(ready.state, BenchmarkRunState::Completed);
    assert!(ready.result.is_some());
    assert!(
        model.begin_poll(run_id(), 5_000.0).is_none(),
        "终态后必须停止轮询"
    );
    assert!(model.is_terminal());
}

#[test]
fn benchmark_cancel_calls_delete() {
    let request = cancel_request(run_id());
    assert_eq!(request.method, "DELETE");
    assert_eq!(request.path, "/api/v1/benchmark/runs/benchmark-7");
    assert!(request.csrf, "DELETE 取消必须携带 CSRF");
    assert!(request.body.is_none());

    assert_eq!(
        classify_cancel_response(204, ""),
        BenchmarkCancelOutcome::Done
    );
    assert_eq!(
        classify_cancel_response(
            409,
            r#"{"error":{"code":"conflict","message":"运行已结束，无法取消：benchmark-7"}}"#
        ),
        BenchmarkCancelOutcome::AlreadyTerminal,
        "已终态取消按冲突处理但不当作错误"
    );
    assert_eq!(
        classify_cancel_response(
            404,
            r#"{"error":{"code":"run_not_found","message":"运行记录不存在：benchmark-7"}}"#
        ),
        BenchmarkCancelOutcome::Error("运行记录不存在：benchmark-7".to_owned())
    );

    // 取消后轮询得到 cancelled：无结果/无错误、终态停止轮询。
    let mut model = BenchmarkBackendModel::new();
    let seq = model.begin_start(0.0);
    assert!(model.start_succeeded(seq, run_id(), 0.0));
    let poll_seq = model.begin_poll(run_id(), 0.0).expect("轮询");
    let BenchmarkPollOutcome::Data(cancelled) = classify_poll_response(
        200,
        &json!({"id": run_id(), "state": "cancelled"}).to_string(),
    ) else {
        panic!("cancelled 状态应映射为运行数据");
    };
    assert_eq!(cancelled.state, BenchmarkRunState::Cancelled);
    assert!(cancelled.result.is_none());
    assert!(cancelled.error.is_none());
    assert!(model.poll_completed(poll_seq, Ok(cancelled)));
    let ready = model.take_ready().expect("取消数据就绪").expect("无错误");
    assert_eq!(ready.state, BenchmarkRunState::Cancelled);
    assert!(model.begin_poll(run_id(), 5_000.0).is_none());
}

#[test]
fn benchmark_failure_surfaces_error() {
    // 启动 422（预设不可用）与 503（服务端启动失败）：保留服务端中文错误。
    let BenchmarkStartOutcome::Error(message) = classify_start_response(
        422,
        r#"{"error":{"code":"invalid_request","message":"无法生成基准测试命令：请先选择要测试的视频或图片编码器。"}}"#,
    ) else {
        panic!("422 应映射为错误");
    };
    assert_eq!(
        message,
        "无法生成基准测试命令：请先选择要测试的视频或图片编码器。"
    );
    let BenchmarkStartOutcome::Error(message) = classify_start_response(
        503,
        r#"{"error":{"code":"service_unavailable","message":"基准测试启动失败：未找到可执行文件"}}"#,
    ) else {
        panic!("503 应映射为错误");
    };
    assert_eq!(message, "基准测试启动失败：未找到可执行文件");
    assert!(!message.contains("Web") && !message.contains("浏览器"));

    // 运行失败状态：error 映射为运行数据（不伪造结果）。
    let failed_body = json!({
        "id": run_id(),
        "state": "failed",
        "error": "FFmpeg 未返回可用的编码进度（退出码 1）。"
    })
    .to_string();
    let BenchmarkPollOutcome::Data(failed) = classify_poll_response(200, &failed_body) else {
        panic!("failed 状态应映射为运行数据");
    };
    assert_eq!(failed.state, BenchmarkRunState::Failed);
    assert!(failed.result.is_none());
    assert_eq!(
        failed.error.as_deref(),
        Some("FFmpeg 未返回可用的编码进度（退出码 1）。")
    );

    // 404（服务重启/未知 id）与 500：请求级失败带中文原因。
    let BenchmarkPollOutcome::Error(message) = classify_poll_response(
        404,
        r#"{"error":{"code":"run_not_found","message":"运行记录不存在：benchmark-7"}}"#,
    ) else {
        panic!("404 应映射为错误");
    };
    assert_eq!(message, "运行记录不存在：benchmark-7");
    let BenchmarkPollOutcome::SessionExpired = classify_poll_response(
        401,
        r#"{"error":{"code":"unauthenticated","message":"请先登录"}}"#,
    ) else {
        panic!("401 应映射为会话失效");
    };

    // 启动请求级失败：经 Failed{op:"start"} 事件暴露（中文原样）。
    let mut model = BenchmarkBackendModel::new();
    let seq = model.begin_start(0.0);
    assert!(model.start_failed(seq, "基准测试启动失败：无法连接服务"));
    let events = model.take_events();
    assert_eq!(
        events,
        vec![BenchmarkEvent::Failed {
            op: "start".to_owned(),
            message: "基准测试启动失败：无法连接服务".to_owned(),
        }],
        "启动失败必须产生 Failed 事件，不得静默"
    );
    assert!(model.run_id().is_none());
    // 迟到/已被取代的启动响应不得生效。
    assert!(!model.start_succeeded(seq, run_id(), 20.0));
    assert!(model.take_events().is_empty());

    // 轮询失败（网络/404）经 poll 返回值暴露，并停止继续轮询。
    let seq = model.begin_start(0.0);
    assert!(model.start_succeeded(seq, run_id(), 0.0));
    model.take_events();
    let poll_seq = model.begin_poll(run_id(), 0.0).expect("轮询");
    assert!(model.poll_completed(poll_seq, Err("连接失败：网络错误".to_owned())));
    let ready = model.take_ready().expect("错误就绪");
    assert_eq!(ready.expect_err("应为错误"), "连接失败：网络错误");
    assert!(model.begin_poll(run_id(), 5_000.0).is_none());
}

#[test]
fn benchmark_invalid_resolution_rejected() {
    assert!(validate_start_resolution(0).is_ok());
    assert!(validate_start_resolution(RESOLUTIONS.len() - 1).is_ok());
    let error = validate_start_resolution(RESOLUTIONS.len()).expect_err("越界分辨率必须拒绝");
    assert_eq!(
        error,
        format!(
            "基准测试分辨率下标非法：{}（有效范围 0..{}）。",
            RESOLUTIONS.len(),
            RESOLUTIONS.len()
        )
    );
    assert!(error.contains("分辨率"));
    assert!(validate_start_resolution(99).is_err());
}

#[test]
fn benchmark_poll_and_start_timeouts_surface_errors() {
    // 启动超时：经 Failed{op:"start"} 事件暴露，不遗留悬挂的启动请求。
    let mut model = BenchmarkBackendModel::new();
    model.set_active(true, 0.0);
    let seq = model.begin_start(0.0);
    assert!(model.is_pending_start());
    model.tick(15_001.0);
    let events = model.take_events();
    assert!(
        matches!(events.as_slice(), [BenchmarkEvent::Failed { op, message }]
            if op == "start" && message.contains("超时")),
        "启动超时应产生中文错误事件：{events:?}"
    );
    assert!(!model.is_pending_start());
    assert!(!model.start_succeeded(seq, run_id(), 15_001.0));

    // 轮询超时：返回中文错误并停止继续轮询。
    let seq = model.begin_start(0.0);
    assert!(model.start_succeeded(seq, run_id(), 0.0));
    model.take_events();
    let poll_seq = model.begin_poll(run_id(), 0.0).expect("轮询");
    model.tick(10_001.0);
    let ready = model
        .take_ready()
        .expect("轮询超时应就绪")
        .expect_err("应为错误");
    assert!(ready.contains("超时"), "轮询超时错误：{ready}");
    assert!(
        !model.poll_completed(
            poll_seq,
            Ok(BenchmarkRunData {
                id: run_id().to_owned(),
                state: BenchmarkRunState::Running,
                progress: None,
                result: None,
                error: None,
            })
        ),
        "超时后迟到的轮询响应必须丢弃"
    );
    assert!(model.begin_poll(run_id(), 20_000.0).is_none());

    // 运行总时长超时：无结果时返回中文错误并停止轮询。
    let seq = model.begin_start(0.0);
    assert!(model.start_succeeded(seq, run_id(), 0.0));
    model.take_events();
    model.tick(60_001.0);
    let ready = model
        .take_ready()
        .expect("运行超时应就绪")
        .expect_err("应为错误");
    assert!(ready.contains("超时"), "运行超时错误：{ready}");
    assert!(model.is_terminal());
}

#[test]
fn benchmark_timeouts_pause_while_page_inactive_or_hidden() {
    // 启动请求在途时离页/后台：计时暂停，远超过 15s 也不得误报超时。
    let mut model = BenchmarkBackendModel::new();
    model.set_active(true, 0.0);
    let seq = model.begin_start(0.0);
    model.tick(10_000.0); // active 10s
    model.set_active(false, 10_000.0); // leave page / background tab
    model.tick(130_000.0); // away for 120s — must not count
    assert!(model.is_pending_start(), "离页/后台期间启动超时不得触发");
    assert!(model.take_events().is_empty());
    model.set_active(true, 130_000.0); // return: clock resumes from 10s active
    model.tick(134_000.0);
    assert!(model.is_pending_start(), "active 14s < 15s");
    model.tick(135_500.0); // active 15.5s -> start timeout
    let events = model.take_events();
    assert!(
        matches!(events.as_slice(), [BenchmarkEvent::Failed { op, message }]
            if op == "start" && message.contains("超时")),
        "恢复 active 计时后达到 15s 应超时：{events:?}"
    );
    assert!(!model.start_succeeded(seq, run_id(), 135_500.0));

    // 运行总时长看门狗：离页 200s 不累计，返回后仅累计 active 时间。
    let seq = model.begin_start(136_000.0);
    assert!(model.start_succeeded(seq, run_id(), 136_000.0));
    model.take_events();
    model.tick(180_000.0); // active 44s
    model.set_active(false, 180_000.0);
    model.tick(400_000.0); // away 220s — must not count
    assert!(model.take_ready().is_none(), "离页期间不得触发运行超时");
    assert!(!model.is_terminal());
    model.set_active(true, 400_000.0);
    model.tick(416_000.0); // active 44 + 16 = 60.0s exactly (not > 60s)
    assert!(model.take_ready().is_none(), "active 60.0s 未超过阈值");
    model.tick(416_500.0); // active 60.5s -> run timeout
    let ready = model
        .take_ready()
        .expect("运行超时应就绪")
        .expect_err("应为错误");
    assert!(ready.contains("超时"), "运行超时错误：{ready}");
    assert!(model.is_terminal());

    // 单次轮询超时：离页/后台期间同样暂停，返回后继续累计。
    let mut model = BenchmarkBackendModel::new();
    model.set_active(true, 500_000.0);
    let seq = model.begin_start(500_000.0);
    assert!(model.start_succeeded(seq, run_id(), 500_000.0));
    model.take_events();
    let poll_seq = model.begin_poll(run_id(), 500_000.0).expect("轮询");
    model.tick(505_000.0); // active 5s
    model.set_active(false, 505_000.0);
    model.tick(800_000.0); // away 295s — must not count
    assert!(model.take_ready().is_none(), "离页期间不得触发轮询超时");
    assert!(!model.is_terminal());
    model.set_active(true, 800_000.0);
    model.tick(804_000.0); // active 5 + 4 = 9s
    assert!(model.take_ready().is_none());
    model.tick(805_500.0); // active 10.5s -> poll timeout
    let ready = model
        .take_ready()
        .expect("轮询超时应就绪")
        .expect_err("应为错误");
    assert!(ready.contains("超时"), "轮询超时错误：{ready}");
    assert!(!model.poll_completed(
        poll_seq,
        Ok(BenchmarkRunData {
            id: run_id().to_owned(),
            state: BenchmarkRunState::Running,
            progress: None,
            result: None,
            error: None,
        })
    ));
}

#[test]
fn benchmark_transport_errors_are_neutral_chinese() {
    let messages = [
        (BENCHMARK_START_NETWORK_ERROR, "启动"),
        (BENCHMARK_POLL_NETWORK_ERROR, "状态"),
        (BENCHMARK_CANCEL_NETWORK_ERROR, "取消"),
    ];
    for (message, hint) in messages {
        assert!(message.starts_with("网络错误："), "{message}");
        assert!(message.contains(hint), "{message}");
        for forbidden in [
            "JsValue",
            "TypeError",
            "Failed to fetch",
            "http://",
            "https://",
            "wasm",
            "Web 端",
        ] {
            assert!(
                !message.contains(forbidden),
                "{message} 含浏览器原文：{forbidden}"
            );
        }
    }
    // 适配层必须把传输层 Err 收敛为上述中性常量（不得把 Err(error) 原样送进
    // Failed 事件/错误弹窗）；原始浏览器异常只允许进日志。
    let adapter = include_str!("../src/benchmark.rs");
    for constant in [
        "BENCHMARK_START_NETWORK_ERROR",
        "BENCHMARK_POLL_NETWORK_ERROR",
        "BENCHMARK_CANCEL_NETWORK_ERROR",
    ] {
        assert!(
            adapter.contains(constant),
            "适配层未使用中性错误常量 {constant}"
        );
    }
    for raw in [
        "BenchmarkStartOutcome::Error(error)",
        "BenchmarkPollOutcome::Error(error)",
        "BenchmarkCancelOutcome::Error(error)",
    ] {
        assert!(!adapter.contains(raw), "适配层仍原样透传传输错误：{raw}");
    }
    for log in [
        "基准测试启动请求传输失败：{error}",
        "基准测试状态查询传输失败：{error}",
        "基准测试取消请求传输失败：{error}",
    ] {
        assert!(adapter.contains(log), "传输错误原文应保留在日志：{log}");
    }
}

#[test]
fn wasm_benchmark_path_uses_backend_and_user_anchors() {
    let benchmark = include_str!("../../ui/src/benchmark.rs");
    assert!(
        benchmark.contains("benchmark_backend()"),
        "wasm BenchmarkState 必须经 BenchmarkBackend"
    );
    assert!(benchmark.contains("start_remote"));
    assert!(benchmark.contains("backend.cancel"));
    let video_encoder = include_str!("../../ui/src/pages/preset_panel/video_encoder.rs");
    assert!(
        video_encoder.contains("benchmark.start") && video_encoder.contains("benchmark.cancel"),
        "基准触发/取消按钮需要 e2e 锚点"
    );
}
