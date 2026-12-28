//! 监控后端纯模型测试（原生可单测）。
//!
//! 覆盖 `GET /api/v1/monitor` DTO 映射（CPU 每核/总量、内存、GPU、磁盘；无 GPU/空字段
//! 降级不伪造）、仅在激活且可见时轮询（1s 节流）、迟到响应丢弃与错误保留最近一次好
//! 样本并带状态。

use ffmpegfreeui_rs_core::time::Instant;
use ffmpegfreeui_rs_ui_web::core::monitor::{
    MonitorFetchOutcome, MonitorGpu, MonitorModel, MonitorPhysicalCore, MonitorSample,
    MonitorStatus, classify_monitor_response, map_monitor_sample, parse_monitor_dto,
    polling_enabled,
};
use serde_json::{Value, json};

fn sample_from(value: &Value) -> MonitorSample {
    let dto = parse_monitor_dto(&value.to_string()).expect("解析监控 DTO");
    map_monitor_sample(&dto, Instant::now())
}

fn minimal_payload() -> Value {
    json!({
        "timestamp_unix_ms": 1_700_000_000_000u64,
        "cpu": {"usage_percent": 12.5, "cores": [10.0, 20.0]},
        "memory": {"used_bytes": 1_000u64, "total_bytes": 4_000u64},
        "gpus": [],
        "disk": {"path": "/data", "total_bytes": 100u64, "used_bytes": 25u64}
    })
}

#[test]
fn monitor_dto_maps_cpu_mem_gpu_and_handles_missing_gpu() {
    let payload = json!({
        "timestamp_unix_ms": 1_700_000_000_123u64,
        "cpu": {"usage_percent": 42.5, "cores": [10.0, 20.0, 30.0, 40.0]},
        "memory": {"used_bytes": 4_000_000_000u64, "total_bytes": 16_000_000_000u64},
        "gpus": [
            {"name": "NVIDIA GeForce RTX 3060", "backend": "nvidia", "usage_percent": 33.0,
             "memory_used_bytes": 1024u64, "memory_total_bytes": 2048u64},
            {"name": "AMD Radeon RX 7900 XTX", "backend": "amd", "usage_percent": 12.0},
            {"name": "Intel Arc", "backend": "intel", "usage_percent": 5.0,
             "memory_used_bytes": 512u64},
            {"name": "Unknown Vendor", "backend": "native", "usage_percent": 1.0}
        ],
        "disk": {"path": "/data", "total_bytes": 100_000u64, "used_bytes": 25_000u64}
    });
    let sample = sample_from(&payload);
    assert_eq!(sample.timestamp_unix_ms, 1_700_000_000_123);
    assert_eq!(sample.cpu_total, 42.5);
    assert_eq!(sample.cores, vec![10.0, 20.0, 30.0, 40.0]);
    assert_eq!(sample.mem_total_bytes, 16_000_000_000);
    assert_eq!(sample.mem_used_bytes, 4_000_000_000);
    assert_eq!(
        sample.gpus.len(),
        3,
        "未知后端不得伪造 GPU 条目：{:?}",
        sample.gpus
    );
    match &sample.gpus[0] {
        MonitorGpu::Nvidia {
            name,
            utilization_percent,
            memory_used_bytes,
            memory_total_bytes,
        } => {
            assert_eq!(name, "NVIDIA GeForce RTX 3060");
            assert_eq!(*utilization_percent, 33.0);
            assert_eq!(*memory_used_bytes, 1024);
            assert_eq!(*memory_total_bytes, 2048);
        }
        other => panic!("第 1 块 GPU 应为 Nvidia：{other:?}"),
    }
    match &sample.gpus[1] {
        MonitorGpu::Amd {
            name,
            busy_percent,
            vram_used_bytes,
            vram_total_bytes,
        } => {
            assert_eq!(name, "AMD Radeon RX 7900 XTX");
            assert_eq!(*busy_percent, 12.0);
            assert_eq!(*vram_used_bytes, None, "缺失显存字段不得伪造 0 值");
            assert_eq!(*vram_total_bytes, None);
        }
        other => panic!("第 2 块 GPU 应为 Amd：{other:?}"),
    }
    match &sample.gpus[2] {
        MonitorGpu::Intel {
            name,
            utilization_percent,
            memory_used_bytes,
        } => {
            assert_eq!(name, "Intel Arc");
            assert_eq!(*utilization_percent, 5.0);
            assert_eq!(*memory_used_bytes, 512);
        }
        other => panic!("第 3 块 GPU 应为 Intel：{other:?}"),
    }
    let disk = sample.disk.as_ref().expect("磁盘字段应映射");
    assert_eq!(disk.path, "/data");
    assert_eq!(disk.total_bytes, 100_000);
    assert_eq!(disk.used_bytes, 25_000);

    // 200 响应经 classify 走同一映射。
    let outcome = classify_monitor_response(200, &payload.to_string(), Instant::now());
    assert!(
        matches!(outcome, MonitorFetchOutcome::Sample(sample) if sample.gpus.len() == 3),
        "200 应映射为样本"
    );

    // 缺省 gpus/空字段/默认磁盘：降级为无 GPU、无磁盘，不伪造本地数据。
    let missing = json!({
        "timestamp_unix_ms": 1u64,
        "cpu": {"usage_percent": 1.0, "cores": []},
        "memory": {"used_bytes": 0, "total_bytes": 0},
        "disk": {"path": "", "total_bytes": 0, "used_bytes": 0}
    });
    let empty = sample_from(&missing);
    assert!(empty.gpus.is_empty(), "缺失 gpus 必须降级为空列表");
    assert!(empty.disk.is_none(), "空磁盘字段必须降级为不可用");
    assert_eq!(empty.cpu_total, 1.0);

    // 401 → 会话失效；其它错误保留服务端中文消息。
    let outcome = classify_monitor_response(
        401,
        r#"{"error":{"code":"unauthenticated","message":"请先登录"}}"#,
        Instant::now(),
    );
    assert_eq!(outcome, MonitorFetchOutcome::SessionExpired);
    let outcome = classify_monitor_response(
        500,
        r#"{"error":{"code":"internal","message":"监控采样失败"}}"#,
        Instant::now(),
    );
    assert_eq!(
        outcome,
        MonitorFetchOutcome::Error("监控采样失败".to_owned())
    );
}

#[test]
fn monitor_dto_maps_physical_topology_and_affinity_with_logical_fallback() {
    let payload = json!({
        "timestamp_unix_ms": 9u64,
        "cpu": {
            "usage_percent": 20.0,
            "cores": [10.0, 20.0, 30.0, 40.0],
            "topology": {
                "detected": true,
                "physical_cores": [
                    {"order": 1, "logical_cores": [3, 1, 3]},
                    {"order": 0, "logical_cores": [2, 0]},
                    {"order": 2, "logical_cores": []}
                ]
            },
            "processor_affinity": "0,2"
        },
        "memory": {"used_bytes": 1u64, "total_bytes": 4u64},
        "gpus": [],
        "disk": {"path": "/data", "total_bytes": 1u64, "used_bytes": 0u64}
    });
    let sample = sample_from(&payload);
    assert!(sample.cpu_topology.detected);
    assert_eq!(
        sample.cpu_topology.physical_cores,
        vec![
            MonitorPhysicalCore {
                order: 0,
                logical_cores: vec![0, 2],
            },
            MonitorPhysicalCore {
                order: 1,
                logical_cores: vec![1, 3],
            },
        ],
        "拓扑按 order 排序、组内排序去重并丢弃空组"
    );
    assert_eq!(sample.processor_affinity, "0,2");

    // 旧服务端缺省 topology/processor_affinity：降级为空，不伪造兄弟组/选择。
    let minimal = sample_from(&minimal_payload());
    assert!(!minimal.cpu_topology.detected);
    assert!(minimal.cpu_topology.physical_cores.is_empty());
    assert_eq!(minimal.processor_affinity, "");
}

#[test]
fn polling_only_when_active_and_visible() {
    // 只有已登录、监控页激活、标签页可见且未暂停时才轮询。
    assert!(polling_enabled(true, true, true, false));
    assert!(!polling_enabled(true, true, false, false));
    assert!(!polling_enabled(true, false, true, false));
    assert!(!polling_enabled(false, true, true, false));
    assert!(!polling_enabled(true, true, true, true));

    let sample = sample_from(&minimal_payload());
    let mut model = MonitorModel::new();
    assert!(!model.active());
    assert!(model.begin_request(1_000.0).is_none(), "未激活时不得发请求");
    model.set_active(true);
    assert!(model.active());
    let first = model.begin_request(1_000.0).expect("激活后首次请求");
    assert_eq!(model.request_count(), 1);
    assert!(
        model.begin_request(1_050.0).is_none(),
        "在途请求不得重复发起"
    );
    assert!(model.complete_ok(first, sample.clone()));
    assert!(
        model.begin_request(1_500.0).is_none(),
        "1s 节流：距上次请求不足 1s 不得再发"
    );
    let second = model
        .begin_request(2_000.0)
        .expect("满 1s 后允许下一次请求");
    assert!(model.complete_ok(second, sample.clone()));
    model.set_active(false);
    assert!(
        model.begin_request(5_000.0).is_none(),
        "离开页面/不可见后不得再轮询"
    );
    assert!(
        model.latest().is_some(),
        "停止轮询保留最近一次好样本供恢复显示"
    );
}

#[test]
fn stale_response_ignored() {
    let sample = sample_from(&minimal_payload());
    let mut model = MonitorModel::new();
    model.set_active(true);
    let seq = model.begin_request(0.0).expect("请求");
    model.set_active(false);
    assert!(
        !model.complete_ok(seq, sample.clone()),
        "离开页面后的迟到响应必须丢弃"
    );
    assert!(model.latest().is_none());
    model.set_active(true);
    let seq2 = model.begin_request(10.0).expect("重新激活后立即请求");
    assert!(
        !model.complete_ok(seq, sample.clone()),
        "旧请求号即使重新激活也必须丢弃"
    );
    assert!(model.latest().is_none());
    assert!(model.complete_ok(seq2, sample.clone()));
    assert_eq!(model.latest(), Some(&sample));
    assert_eq!(model.sample_count(), 1);

    // 新请求在途时，上一请求的迟到响应不得覆盖最新样本。
    let mut newer_payload = minimal_payload();
    newer_payload["cpu"]["usage_percent"] = json!(77.0);
    let newer = sample_from(&newer_payload);
    let seq3 = model.begin_request(2_000.0).expect("下一次请求");
    assert!(
        !model.complete_ok(seq2, newer.clone()),
        "已消费的请求号不得重复生效"
    );
    assert!(model.complete_ok(seq3, newer.clone()));
    assert_eq!(model.latest(), Some(&newer));
}

#[test]
fn error_keeps_last_good_sample_with_status() {
    let good = sample_from(&minimal_payload());
    let mut model = MonitorModel::new();
    assert_eq!(model.status(), MonitorStatus::Idle);
    model.set_active(true);
    let seq = model.begin_request(0.0).expect("请求");
    assert!(model.complete_ok(seq, good.clone()));
    assert_eq!(model.status(), MonitorStatus::Ok);
    assert_eq!(model.error(), None);

    let seq = model.begin_request(2_000.0).expect("失败重试请求");
    assert!(model.complete_err(seq, "连接失败：网络错误"));
    assert_eq!(model.latest(), Some(&good), "错误必须保留最近一次好样本");
    assert_eq!(
        model.status(),
        MonitorStatus::Error("连接失败：网络错误".to_owned())
    );
    assert_eq!(model.error(), Some("连接失败：网络错误"));

    // 过期请求号或重复完成不得覆盖错误状态。
    assert!(!model.complete_err(seq, "stale"));
    assert_eq!(model.error(), Some("连接失败：网络错误"));

    // 恢复成功后清除错误状态。
    let seq = model.begin_request(3_000.0).expect("恢复请求");
    assert!(model.complete_ok(seq, good.clone()));
    assert_eq!(model.status(), MonitorStatus::Ok);
    assert_eq!(model.error(), None);

    // 200 但响应解析失败：保留好样本并进入错误状态。
    let seq = model.begin_request(4_000.0).expect("坏响应请求");
    let MonitorFetchOutcome::Error(message) =
        classify_monitor_response(200, "not json", Instant::now())
    else {
        panic!("坏 JSON 应映射为错误");
    };
    assert!(model.complete_err(seq, message));
    assert_eq!(model.latest(), Some(&good));
    assert!(matches!(model.status(), MonitorStatus::Error(_)));
}

#[test]
fn wasm_monitor_page_is_enabled_with_backend_pause_anchors() {
    let page = include_str!("../../ui/src/pages/monitor.rs");
    assert!(
        page.contains("monitor.pause") && page.contains("monitor.resume"),
        "监控页需要暂停/恢复锚点"
    );
    assert!(
        page.contains("monitor_backend()"),
        "监控页 wasm 分支必须经 MonitorBackend 取数"
    );
    let routes = include_str!("../../ui/src/pages/mod.rs");
    assert!(
        routes.contains("Page::Monitor => monitor::render"),
        "wasm 监控页必须接入路由"
    );
    assert!(
        !routes.contains("Page::Probe | Page::Player | Page::Monitor"),
        "监控页不得再走 wasm 占位"
    );
}
