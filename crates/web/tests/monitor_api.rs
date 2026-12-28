//! 监控 API 集成测试（`GET /api/v1/monitor`；假 `MonitorSource` 注入）。
//!
//! - 路由在 `spawn_blocking` 中调用注入的 `MonitorSource`，并以 Web 数据根调用
//!   `MonitorService::snapshot_at`；
//! - 200 返回冻结的 `MonitorDto` 字段（cpu/memory/gpus/disk；无 GPU 时 `gpus: []`）；
//! - 全部需会话（未认证 401；登录后 200）。

mod support;

use std::net::{IpAddr, Ipv4Addr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::http::{Method, StatusCode};
use axum::response::Response;
use ffmpegfreeui_rs_platform::data_dir_lock::DataDirLock;
use ffmpegfreeui_rs_service::api::monitor::{
    MonitorCpuDto, MonitorCpuTopologyDto, MonitorDiskDto, MonitorDto, MonitorGpuDto,
    MonitorMemoryDto, MonitorPhysicalCoreDto,
};
use ffmpegfreeui_rs_service::monitor::MonitorSource;
use ffmpegfreeui_rs_web::{AppState, AuthService, build_router};
use serde_json::{Value, json};
use support::*;

const HOST: &str = "example.test";

/// 持有可观察 `AppState` 与数据目录锁；Drop 时先取消后台服务再停止运行时/释放锁。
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

/// 假监控源：记录采样时收到的数据目录，并把 `disk.path` 设为该目录（验证 `snapshot_at`）。
struct FakeMonitorSource {
    payload: MonitorDto,
    sampled_dirs: Mutex<Vec<PathBuf>>,
}

impl FakeMonitorSource {
    fn new(payload: MonitorDto) -> Arc<Self> {
        Arc::new(Self {
            payload,
            sampled_dirs: Mutex::new(Vec::new()),
        })
    }

    fn sampled_dirs(&self) -> Vec<PathBuf> {
        self.sampled_dirs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl MonitorSource for FakeMonitorSource {
    fn sample(&self, data_dir: &Path) -> MonitorDto {
        self.sampled_dirs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(data_dir.to_path_buf());
        let mut dto = self.payload.clone();
        dto.disk.path = data_dir.to_string_lossy().into_owned();
        dto
    }
}

/// 采样时 panic 的假监控源：验证路由在 `spawn_blocking` 中隔离 panic（不拖垮 async worker），
/// 并映射 500 `internal`。
struct PanickingMonitorSource;

impl MonitorSource for PanickingMonitorSource {
    fn sample(&self, _data_dir: &Path) -> MonitorDto {
        panic!("fake monitor sample panic");
    }
}

/// 完整装配（`--web-no-auth` 配置 + 注入假监控源）；返回路由与可观察状态。
fn state_router(fixtures: &Fixtures, source: Arc<dyn MonitorSource>) -> (Router, StateApp) {
    let bootstrap = AppState::bootstrap_with_monitor_source(
        fixtures.config(),
        Some(vec![fixtures.media.clone()]),
        AuthService::new,
        source,
    )
    .expect("启动测试 AppState 失败");
    let state = bootstrap.state;
    let app = StateApp {
        state: Arc::clone(&state),
        _lock: bootstrap.lock,
    };
    (build_router(state), app)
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

fn contract_payload() -> MonitorDto {
    MonitorDto {
        timestamp_unix_ms: 1_700_000_000_123,
        cpu: MonitorCpuDto {
            usage_percent: 37.5,
            cores: vec![12.5, 62.5],
            topology: MonitorCpuTopologyDto {
                detected: true,
                physical_cores: vec![MonitorPhysicalCoreDto {
                    order: 0,
                    logical_cores: vec![0, 1],
                }],
            },
            processor_affinity: String::new(),
        },
        memory: MonitorMemoryDto {
            used_bytes: 4096,
            total_bytes: 16384,
        },
        gpus: vec![MonitorGpuDto {
            name: "测试 GPU".to_owned(),
            backend: "fake".to_owned(),
            usage_percent: Some(50.0),
            memory_used_bytes: Some(1024),
            memory_total_bytes: Some(4096),
        }],
        disk: MonitorDiskDto::default(),
    }
}

#[tokio::test]
async fn monitor_returns_contract_payload() {
    let fixtures = Fixtures::new("monitor-contract", true);
    let source = FakeMonitorSource::new(contract_payload());
    let (router, _app) = state_router(&fixtures, source.clone());

    let session = login_anonymous(&router).await;
    let response = authed_get(&router, &session, "/api/v1/monitor").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    let disk_path = fixtures.data.to_string_lossy().into_owned();
    assert_eq!(
        body,
        json!({
            "timestamp_unix_ms": 1_700_000_000_123u64,
            "cpu": {
                "usage_percent": 37.5,
                "cores": [12.5, 62.5],
                "topology": {
                    "physical_cores": [{"order": 0, "logical_cores": [0, 1]}],
                    "detected": true
                },
                "processor_affinity": ""
            },
            "memory": {"used_bytes": 4096, "total_bytes": 16384},
            "gpus": [{
                "name": "测试 GPU",
                "backend": "fake",
                "usage_percent": 50.0,
                "memory_used_bytes": 1024,
                "memory_total_bytes": 4096
            }],
            "disk": {"path": disk_path, "total_bytes": 0, "used_bytes": 0}
        }),
        "MonitorDto 字段/形状必须与契约一致"
    );
    assert_eq!(
        source.sampled_dirs(),
        vec![fixtures.data.clone()],
        "GET /monitor 必须以 Web 数据根调用 MonitorService::snapshot_at"
    );
}

#[tokio::test]
async fn monitor_without_gpu_device_returns_empty_gpus() {
    let fixtures = Fixtures::new("monitor-no-gpu", true);
    let payload = MonitorDto {
        timestamp_unix_ms: 42,
        cpu: MonitorCpuDto {
            usage_percent: 0.0,
            cores: Vec::new(),
            ..MonitorCpuDto::default()
        },
        memory: MonitorMemoryDto {
            used_bytes: 0,
            total_bytes: 0,
        },
        gpus: Vec::new(),
        disk: MonitorDiskDto::default(),
    };
    let source = FakeMonitorSource::new(payload);
    let (router, _app) = state_router(&fixtures, source);

    let session = login_anonymous(&router).await;
    let response = authed_get(&router, &session, "/api/v1/monitor").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(body["gpus"], json!([]), "无 GPU 时 gpus 应为空数组：{body}");
    assert_eq!(body["timestamp_unix_ms"], 42);
    assert_eq!(body["cpu"]["cores"], json!([]));
    assert_eq!(
        body["disk"]["path"],
        fixtures.data.to_string_lossy().as_ref()
    );
}

#[tokio::test]
async fn monitor_cpu_reports_current_processor_affinity_from_settings() {
    let fixtures = Fixtures::new("monitor-affinity", true);
    let source = FakeMonitorSource::new(contract_payload());
    let (router, app) = state_router(&fixtures, source);
    let session = login_anonymous(&router).await;

    // 唯一真实来源是设置服务中的 queue.processor_affinity；直接经 SettingsService 写入。
    {
        let mut service = app
            .state
            .settings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let revision = service.revision().to_owned();
        service
            .apply_patch(&json!({"queue": {"processor_affinity": "0,2"}}), &revision)
            .expect("写入 processor_affinity 应成功");
    }

    let response = authed_get(&router, &session, "/api/v1/monitor").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(body["cpu"]["processor_affinity"], "0,2");
    // DTO 的亲和性只是当前设置快照，不改变设置本身。
    assert_eq!(
        app.state
            .settings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .settings()
            .queue
            .processor_affinity,
        "0,2"
    );
    // 监控 DTO 中拓扑由采样源提供（camel/snake 无重命名，字段名固定）。
    assert_eq!(body["cpu"]["topology"]["detected"], true);
    assert_eq!(
        body["cpu"]["topology"]["physical_cores"][0]["logical_cores"],
        json!([0, 1])
    );
}

#[tokio::test]
async fn monitor_requires_auth() {
    let fixtures = Fixtures::new("monitor-auth", true);
    let (router, _app) = password_router_app(&fixtures);

    // 未带会话 Cookie → 401 unauthenticated。
    let response = get(&router, "/api/v1/monitor").await;
    expect_error(response, StatusCode::UNAUTHORIZED, "unauthenticated").await;

    // 登录后可访问（避免“路由缺失同样 401”的假阳性）。
    let session = login_password_ok(&router, TEST_PASSWORD, IpAddr::V4(Ipv4Addr::LOCALHOST)).await;
    let response = authed_get(&router, &session, "/api/v1/monitor").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    for key in ["timestamp_unix_ms", "cpu", "memory", "gpus", "disk"] {
        assert!(body.get(key).is_some(), "响应缺少 {key}：{body}");
    }
    assert!(body["cpu"]["usage_percent"].is_number());
    assert!(body["cpu"]["cores"].is_array());
    assert!(body["memory"]["used_bytes"].is_u64());
    assert!(body["memory"]["total_bytes"].is_u64());
    assert!(body["gpus"].is_array());
    assert!(body["disk"]["path"].is_string());
    assert!(body["disk"]["total_bytes"].is_u64());
    assert!(body["disk"]["used_bytes"].is_u64());
}

#[tokio::test]
async fn monitor_sampling_panic_returns_internal_and_server_stays_up() {
    let fixtures = Fixtures::new("monitor-panic", true);
    let (router, _app) = state_router(&fixtures, Arc::new(PanickingMonitorSource));
    let session = login_anonymous(&router).await;

    let response = authed_get(&router, &session, "/api/v1/monitor").await;
    expect_error(response, StatusCode::INTERNAL_SERVER_ERROR, "internal").await;

    // 采样 panic 仅在阻塞线程池中被隔离：服务仍能正常响应其它请求。
    let response = get(&router, "/healthz").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = read_json(response).await;
    assert_eq!(body["status"], "ok");
}
