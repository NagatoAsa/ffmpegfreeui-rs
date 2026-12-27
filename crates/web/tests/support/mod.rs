//! Web 集成测试支撑：临时目录、完整 `AppState` 启动、路由请求、会话/认证辅助、
//! 原始 TCP HTTP 请求与子进程服务器。
//!
//! - 所有测试数据都在系统临时目录下的独立目录（每个测试一个），不读写真实数据目录；
//! - 路由测试直接启动完整生产装配（`AppState::bootstrap_with_media_roots`：数据锁、设置、
//!   服务运行时、工具宿主、媒体根），再用 `tower::ServiceExt::oneshot` 调路由；
//! - 进程级测试以 `env!("CARGO_BIN_EXE_ffmpegfreeui-rs-web")` 启动真实二进制，
//!   使用 `--web-no-auth` + 回环地址（认证生效后仍可启动）与固定独立数据/媒体目录；
//! - 子进程环境显式清理 `FFMPEGFREEUI_RS_*`，避免宿主环境影响测试。

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::Body;
use axum::extract::ConnectInfo;
use axum::http::{Method, Request};
use axum::response::Response;
use ffmpegfreeui_rs_core::settings::DataPaths;
use ffmpegfreeui_rs_platform::data_dir_lock::DataDirLock;
use ffmpegfreeui_rs_web::auth::{AuthService, SESSION_COOKIE_NAME, parse_cookie};
use ffmpegfreeui_rs_web::{AppState, WebConfig, build_router};
use tower::ServiceExt;

/// 测试二进制路径（由 Cargo 注入；集成测试可执行真实入口）。
pub const WEB_BIN: &str = env!("CARGO_BIN_EXE_ffmpegfreeui-rs-web");

/// 测试静态站点：`index.html` 与 `assets/*`。
pub const INDEX_HTML: &str = "<!doctype html><html><head><meta charset=\"utf-8\"><title>WebUI</title></head><body><div id=\"root\">TEST-INDEX-BODY</div><script type=\"module\" src=\"/assets/app.js\"></script></body></html>\n";
pub const APP_JS: &str = "console.log('TASK11-ASSET-BODY');\n";
pub const APP_CSS: &str = "body { color: #1f2328; }\n";
pub const FAVICON: &[u8] = b"\x00\x00\x01\x00TASK11-ICON";
/// wasm-bindgen generated glue (served under `/assets/pkg/`).
pub const WASM_MODULE_JS: &str = "export default async function init() { return fetch(new URL('ffmpegfreeui_rs_ui_web_bg.wasm', import.meta.url)); }\n";
/// Minimal wasm module bytes fixture (magic + version + marker).
pub const WASM_MODULE_BYTES: &[u8] = b"\0asm\x01\x00\x00\x00TASK11-WASM";
/// `APP_JS` 的确定性 gzip 预压缩兄弟文件字节（系统 `gzip -n -9` 生成）。
pub const APP_JS_GZ: &[u8] = &[
    0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x03, 0x4b, 0xce, 0xcf, 0x2b, 0xce, 0xcf,
    0x49, 0xd5, 0xcb, 0xc9, 0x4f, 0xd7, 0x50, 0x0f, 0x71, 0x0c, 0xf6, 0x36, 0x34, 0xd4, 0x75, 0x0c,
    0x0e, 0x76, 0x0d, 0xd1, 0x75, 0xf2, 0x77, 0x89, 0x54, 0xd7, 0xb4, 0xe6, 0x02, 0x00, 0x44, 0x75,
    0x68, 0xe7, 0x22, 0x00, 0x00, 0x00,
];
/// `WASM_MODULE_BYTES` 的确定性 gzip 预压缩兄弟文件字节（系统 `gzip -n -9` 生成）。
pub const WASM_MODULE_BYTES_GZ: &[u8] = &[
    0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x03, 0x63, 0x48, 0x2c, 0xce, 0x65, 0x64,
    0x60, 0x60, 0x08, 0x71, 0x0c, 0xf6, 0x36, 0x34, 0xd4, 0x0d, 0x77, 0x0c, 0xf6, 0x05, 0x00, 0x22,
    0x25, 0x62, 0xac, 0x13, 0x00, 0x00, 0x00,
];
/// `INDEX_HTML` 的确定性 gzip 预压缩兄弟文件字节（系统 `gzip -n -9` 生成）。
pub const INDEX_HTML_GZ: &[u8] = &[
    0x1f, 0x8b, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x03, 0x2d, 0x8e, 0xb1, 0x0a, 0xc2, 0x30,
    0x18, 0x84, 0x77, 0x9f, 0x22, 0x66, 0xaf, 0x21, 0x9b, 0xc3, 0x9f, 0x80, 0x52, 0x87, 0x22, 0xe8,
    0x60, 0x45, 0x1d, 0xd3, 0x24, 0xa5, 0xd1, 0x96, 0x84, 0xe4, 0xaf, 0xd0, 0xb7, 0x37, 0x1a, 0x97,
    0xe3, 0x38, 0xee, 0xf8, 0x0e, 0xd6, 0xc6, 0x6b, 0x5c, 0x82, 0x25, 0x03, 0x4e, 0xa3, 0x84, 0xbf,
    0x5a, 0x65, 0x24, 0x4c, 0x16, 0x15, 0xd1, 0x83, 0x8a, 0xc9, 0xa2, 0xa0, 0x33, 0xf6, 0xd5, 0x96,
    0x4a, 0x40, 0x87, 0xa3, 0x95, 0xad, 0x4a, 0x2f, 0xc2, 0x39, 0xb9, 0xd9, 0xee, 0xda, 0x00, 0x2b,
    0x21, 0xb0, 0x32, 0xec, 0xbc, 0x59, 0x24, 0x18, 0xf7, 0x26, 0xce, 0x08, 0x1a, 0xbd, 0x47, 0x2a,
    0xdb, 0xdd, 0xe5, 0xc8, 0x79, 0xd5, 0x9c, 0xea, 0xc3, 0xbd, 0xda, 0x9f, 0xeb, 0x07, 0xb0, 0x5c,
    0x90, 0x90, 0x74, 0x74, 0x01, 0xc9, 0xf7, 0x82, 0xa0, 0x93, 0x37, 0xf3, 0x68, 0x29, 0x49, 0x51,
    0x0b, 0xca, 0x54, 0xca, 0xe0, 0xc4, 0x54, 0x08, 0x9b, 0x67, 0xca, 0x64, 0x56, 0xba, 0xd9, 0x14,
    0x00, 0xfb, 0x9d, 0x5d, 0x7d, 0x00, 0xd4, 0xd2, 0xd8, 0x08, 0xc3, 0x00, 0x00, 0x00,
];

/// 由测试持有的临时目录；Drop 时递归删除。
pub struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub fn new(tag: &str) -> Self {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-web-test-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).expect("创建测试临时目录失败");
        Self { path }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn join(&self, relative: impl AsRef<Path>) -> PathBuf {
        self.path.join(relative)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// 一个测试的目录布局与默认 `WebConfig`（数据目录、媒体根、静态目录互不重叠）。
pub struct Fixtures {
    root: TempDir,
    pub data: PathBuf,
    pub media: PathBuf,
    pub static_dir: PathBuf,
    pub config: WebConfig,
}

impl Fixtures {
    /// `with_static=false` 时不创建静态目录（用于 503 测试）。
    pub fn new(tag: &str, with_static: bool) -> Self {
        let root = TempDir::new(tag);
        let data = root.join("data");
        let media = root.join("media");
        let static_dir = root.join("static");
        std::fs::create_dir_all(&media).expect("创建测试媒体根失败");
        if with_static {
            let assets = static_dir.join("assets");
            std::fs::create_dir_all(&assets).expect("创建测试静态目录失败");
            std::fs::write(static_dir.join("index.html"), INDEX_HTML)
                .expect("写测试 index.html 失败");
            std::fs::write(assets.join("app.js"), APP_JS).expect("写测试 app.js 失败");
            std::fs::write(assets.join("style.css"), APP_CSS).expect("写测试 style.css 失败");
            let pkg = assets.join("pkg");
            std::fs::create_dir_all(&pkg).expect("创建测试 wasm pkg 目录失败");
            std::fs::write(pkg.join("ffmpegfreeui_rs_ui_web.js"), WASM_MODULE_JS)
                .expect("写测试 wasm js 失败");
            std::fs::write(
                pkg.join("ffmpegfreeui_rs_ui_web_bg.wasm"),
                WASM_MODULE_BYTES,
            )
            .expect("写测试 wasm 失败");
            // 生产 dist 的每个文件都有 `.gz` 兄弟文件；测试夹具镜像该布局，
            // 唯独 style.css 故意不写 `.gz` 以覆盖“缺失 .gz 回退明文”路径。
            std::fs::write(static_dir.join("index.html.gz"), INDEX_HTML_GZ)
                .expect("写测试 index.html.gz 失败");
            std::fs::write(assets.join("app.js.gz"), APP_JS_GZ).expect("写测试 app.js.gz 失败");
            std::fs::write(
                pkg.join("ffmpegfreeui_rs_ui_web_bg.wasm.gz"),
                WASM_MODULE_BYTES_GZ,
            )
            .expect("写测试 wasm .gz 失败");
            std::fs::write(static_dir.join("favicon.ico"), FAVICON).expect("写测试 favicon 失败");
        }
        let config = WebConfig {
            data_root: data.clone(),
            bind: "127.0.0.1:0".parse().expect("解析回环测试地址失败"),
            static_dir: static_dir.clone(),
            no_auth: true,
            cookie_secure: false,
            allowed_origins: Vec::new(),
            health_check: None,
        };
        Self {
            root,
            data,
            media,
            static_dir,
            config,
        }
    }

    pub fn root(&self) -> &Path {
        self.root.path()
    }

    pub fn config(&self) -> WebConfig {
        self.config.clone()
    }
}

/// 持有完整测试状态与数据目录锁；Drop 时先关工具/引擎，再释放锁（随后 Fixtures 清理目录）。
pub struct AppGuard {
    state: Arc<AppState>,
    _lock: DataDirLock,
}

impl Drop for AppGuard {
    fn drop(&mut self) {
        self.state.cancel_background_services();
        let _ = self.state.shutdown_runtime();
    }
}

/// 启动完整生产状态并构建路由器（不绑定端口）。
pub fn router_app(fixtures: &Fixtures) -> (Router, AppGuard) {
    let bootstrap =
        AppState::bootstrap_with_media_roots(fixtures.config(), Some(vec![fixtures.media.clone()]))
            .expect("启动测试 AppState 失败");
    let state = bootstrap.state;
    let guard = AppGuard {
        state: Arc::clone(&state),
        _lock: bootstrap.lock,
    };
    (build_router(state), guard)
}

// ---- 认证/会话辅助 ----

/// 测试固定密码（密码认证模式夹具使用显式密码，不读环境变量）。
pub const TEST_PASSWORD: &str = "correct-horse-battery-staple";

/// 测试用低成本 Argon2 参数（生产使用 Argon2 默认参数）。
pub fn fast_argon2_params() -> argon2::Params {
    argon2::Params::new(1024, 1, 1, None).expect("测试 Argon2 参数必须有效")
}

/// 测试用较慢 Argon2 参数（16 MiB × 8 轮）：用于并发限速与“不阻塞 async runtime”测试，
/// 放大密码校验窗口以稳定复现竞态/阻塞；仍低于认证文件可接受成本上限。
pub fn heavy_argon2_params() -> argon2::Params {
    argon2::Params::new(16 * 1024, 8, 1, None).expect("测试 Argon2 参数必须有效")
}

/// 密码认证模式完整装配（显式密码 + 低成本 Argon2；不读环境变量）。
pub fn password_router_app(fixtures: &Fixtures) -> (Router, AppGuard) {
    password_router_app_with(fixtures, TEST_PASSWORD)
}

/// 密码认证模式完整装配（指定显式密码用于改密等场景）。
pub fn password_router_app_with(fixtures: &Fixtures, password: &str) -> (Router, AppGuard) {
    password_router_app_with_params(fixtures, password, fast_argon2_params())
}

/// 密码认证模式完整装配（显式密码 + 指定 Argon2 参数）。
pub fn password_router_app_with_params(
    fixtures: &Fixtures,
    password: &str,
    params: argon2::Params,
) -> (Router, AppGuard) {
    let mut config = fixtures.config();
    config.no_auth = false;
    let password = password.to_owned();
    let bootstrap = AppState::bootstrap_with_media_roots_and_auth(
        config,
        Some(vec![fixtures.media.clone()]),
        move |config, data| AuthService::with_password(config, data, &password, params),
    )
    .expect("启动密码认证模式测试 AppState 失败");
    let state = bootstrap.state;
    let guard = AppGuard {
        state: Arc::clone(&state),
        _lock: bootstrap.lock,
    };
    (build_router(state), guard)
}

/// 直接构造密码认证 `AuthService`（显式密码 + 低成本参数；数据目录自动建好）。
pub fn auth_service(fixtures: &Fixtures, password: &str) -> AuthService {
    auth_service_with_params(fixtures, password, fast_argon2_params())
}

/// 直接构造密码认证 `AuthService`（显式密码 + 指定 Argon2 参数；数据目录自动建好）。
pub fn auth_service_with_params(
    fixtures: &Fixtures,
    password: &str,
    params: argon2::Params,
) -> AuthService {
    let mut config = fixtures.config();
    config.no_auth = false;
    let data = DataPaths::from_root(&fixtures.data);
    data.ensure_dirs().expect("创建测试数据目录失败");
    AuthService::with_password(&config, &data, password, params).expect("构造测试 AuthService 失败")
}

/// 登录成功后从响应中解析出的会话信息（Cookie/CSRF/到期）。
#[derive(Debug, Clone)]
pub struct SessionCookie {
    pub sid: String,
    /// 可直接作为 `Cookie` 请求头发送的 `ffmpegfreeui_session=<sid>`。
    pub cookie: String,
    pub csrf: String,
    pub expires_at_unix: u64,
    pub set_cookie: String,
}

async fn session_from_login(response: Response) -> SessionCookie {
    let status = response.status();
    let set_cookie = header(&response, "set-cookie")
        .unwrap_or_else(|| panic!("登录响应缺少 Set-Cookie（状态 {status}）"))
        .to_owned();
    let sid = parse_cookie(&set_cookie, SESSION_COOKIE_NAME)
        .unwrap_or_else(|| panic!("Set-Cookie 无法解析：{set_cookie}"))
        .to_owned();
    let body = read_json(response).await;
    let csrf = body["csrf_token"]
        .as_str()
        .unwrap_or_else(|| panic!("登录响应缺少 csrf_token：{body}"))
        .to_owned();
    let expires_at_unix = body["expires_at_unix"]
        .as_u64()
        .unwrap_or_else(|| panic!("登录响应缺少 expires_at_unix：{body}"));
    SessionCookie {
        cookie: format!("{SESSION_COOKIE_NAME}={sid}"),
        sid,
        csrf,
        expires_at_unix,
        set_cookie,
    }
}

/// `--web-no-auth` 下的匿名登录（空对象 body）。
pub async fn login_anonymous(router: &Router) -> SessionCookie {
    let response = post(router, "/api/v1/auth/login", "application/json", "{}").await;
    session_from_login(response).await
}

/// 密码登录（来自指定对端 IP；用于限速/认证测试，返回原始响应）。
pub async fn login_password(router: &Router, password: &str, peer: IpAddr) -> Response {
    let body = serde_json::json!({"password": password}).to_string();
    send_from(
        router,
        peer,
        Method::POST,
        "/api/v1/auth/login",
        &[("content-type", "application/json")],
        Body::from(body),
    )
    .await
}

/// 密码登录并断言成功（返回会话信息）。
pub async fn login_password_ok(router: &Router, password: &str, peer: IpAddr) -> SessionCookie {
    let response = login_password(router, password, peer).await;
    session_from_login(response).await
}

/// 带对端地址扩展（`ConnectInfo`）的路由请求：限速按对端 IP 的测试注入点。
pub async fn send_from(
    router: &Router,
    peer: IpAddr,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: Body,
) -> Response {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let mut request = builder.body(body).expect("构造测试请求失败");
    request
        .extensions_mut()
        .insert(ConnectInfo(SocketAddr::new(peer, 0)));
    router
        .clone()
        .oneshot(request)
        .await
        .expect("路由服务返回错误")
}

/// 带会话 Cookie 与可选 Origin/CSRF 头的受保护写请求（Origin 缺省不发送）。
#[allow(clippy::too_many_arguments)]
pub async fn send_authed(
    router: &Router,
    session: &SessionCookie,
    method: Method,
    uri: &str,
    host: &str,
    origin: Option<&str>,
    csrf: Option<&str>,
    body: Body,
) -> Response {
    let mut builder = Request::builder()
        .method(method)
        .uri(uri)
        .header("cookie", session.cookie.clone())
        .header("host", host);
    if let Some(origin) = origin {
        builder = builder.header("origin", origin);
    }
    if let Some(csrf) = csrf {
        builder = builder.header("x-csrf-token", csrf);
    }
    router
        .clone()
        .oneshot(builder.body(body).expect("构造测试请求失败"))
        .await
        .expect("路由服务返回错误")
}

/// 读取 `web-auth.json` 的解析结果。
pub fn auth_file_json(fixtures: &Fixtures) -> serde_json::Value {
    let text = std::fs::read_to_string(fixtures.data.join("web-auth.json"))
        .expect("读取 web-auth.json 失败");
    serde_json::from_str(&text).expect("web-auth.json 不是合法 JSON")
}

/// 读取审计日志（JSONL）的全部条目。
pub fn audit_entries(fixtures: &Fixtures) -> Vec<serde_json::Value> {
    let path = fixtures.data.join("Logs").join("web-audit.log");
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    text.lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            serde_json::from_str(line)
                .unwrap_or_else(|error| panic!("审计日志不是合法 JSONL：{line}（{error}）"))
        })
        .collect()
}

/// 不带 `--web-no-auth` 的真实二进制命令（密码由调用方通过 env 注入；绑定回环随机端口）。
pub fn password_command(fixtures: &Fixtures) -> Command {
    let mut command = clean_web_command();
    command
        .arg("--data-dir")
        .arg(&fixtures.data)
        .arg("--bind")
        .arg("127.0.0.1:0")
        .arg("--static-dir")
        .arg(&fixtures.static_dir)
        .env("FFMPEGFREEUI_RS_WEB_MEDIA_ROOTS", &fixtures.media);
    command
}

// ---- 原始 TCP HTTP 客户端（真实二进制集成测试用；仅 std::net，无 reqwest） ----

/// 原始 HTTP 响应（状态码、小写头名、原始 body）。
#[derive(Debug, Clone)]
pub struct RawHttpResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl RawHttpResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header_name, _)| header_name.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body)
            .unwrap_or_else(|error| panic!("响应体不是 JSON（{error}）：{}", self.text()))
    }
}

/// 向真实监听地址发送一次 HTTP/1.1 请求（`Connection: close`；读取到 EOF）。
pub fn raw_http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &[u8],
) -> RawHttpResponse {
    let mut stream = std::net::TcpStream::connect(addr).expect("连接测试服务器失败");
    stream
        .set_read_timeout(Some(Duration::from_secs(15)))
        .expect("设置读超时失败");
    stream
        .set_write_timeout(Some(Duration::from_secs(15)))
        .expect("设置写超时失败");

    let mut request = format!("{method} {path} HTTP/1.1\r\n");
    let has_host = headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("host"));
    if !has_host {
        request.push_str(&format!("Host: {addr}\r\n"));
    }
    request.push_str("Connection: close\r\n");
    if !body.is_empty() || !matches!(method, "GET" | "HEAD") {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    stream
        .write_all(request.as_bytes())
        .expect("写测试请求失败");
    stream.write_all(body).expect("写测试请求体失败");
    stream.flush().expect("刷新测试请求失败");

    let mut raw = Vec::new();
    let mut buffer = [0u8; 4096];
    loop {
        match stream.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => raw.extend_from_slice(&buffer[..read]),
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => panic!("读取测试响应失败：{error}"),
        }
        assert!(raw.len() <= 4 * 1024 * 1024, "测试响应超过 4 MiB 上限");
    }
    let split = raw
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .unwrap_or_else(|| panic!("响应缺少头部终止符：{}", String::from_utf8_lossy(&raw)));
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let body = raw[split + 4..].to_vec();
    let mut lines = head.split("\r\n");
    let status_line = lines.next().unwrap_or("");
    let status = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|token| token.parse::<u16>().ok())
        .unwrap_or_else(|| panic!("无法解析状态行：{status_line}"));
    let mut parsed_headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            parsed_headers.push((name.trim().to_ascii_lowercase(), value.trim().to_owned()));
        }
    }
    RawHttpResponse {
        status,
        headers: parsed_headers,
        body,
    }
}

/// 真实二进制的密码登录请求（JSON `{"password": ...}`）。
pub fn raw_login(addr: SocketAddr, password: &str) -> RawHttpResponse {
    let body = serde_json::json!({"password": password}).to_string();
    raw_http_request(
        addr,
        "POST",
        "/api/v1/auth/login",
        &[("content-type", "application/json")],
        body.as_bytes(),
    )
}

/// 真实二进制的匿名登录请求（`--web-no-auth`，空对象 body）。
pub fn raw_login_anonymous(addr: SocketAddr) -> RawHttpResponse {
    raw_http_request(
        addr,
        "POST",
        "/api/v1/auth/login",
        &[("content-type", "application/json")],
        b"{}",
    )
}

// ---- 路由请求辅助（tower::ServiceExt::oneshot，不经过真实 TCP） ----

pub async fn send(
    router: &Router,
    method: Method,
    uri: &str,
    headers: &[(&str, &str)],
    body: Body,
) -> Response {
    let mut builder = Request::builder().method(method).uri(uri);
    for (name, value) in headers {
        builder = builder.header(*name, *value);
    }
    let request = builder.body(body).expect("构造测试请求失败");
    router
        .clone()
        .oneshot(request)
        .await
        .expect("路由服务返回错误")
}

pub async fn get(router: &Router, uri: &str) -> Response {
    send(router, Method::GET, uri, &[], Body::empty()).await
}

pub async fn head(router: &Router, uri: &str) -> Response {
    send(router, Method::HEAD, uri, &[], Body::empty()).await
}

pub async fn post(
    router: &Router,
    uri: &str,
    content_type: &str,
    body: impl Into<Body>,
) -> Response {
    send(
        router,
        Method::POST,
        uri,
        &[("content-type", content_type)],
        body.into(),
    )
    .await
}

pub async fn read_bytes(response: Response) -> Vec<u8> {
    axum::body::to_bytes(response.into_body(), usize::MAX)
        .await
        .expect("读取响应体失败")
        .to_vec()
}

pub async fn read_text(response: Response) -> String {
    String::from_utf8(read_bytes(response).await).expect("响应体不是 UTF-8")
}

pub async fn read_json(response: Response) -> serde_json::Value {
    serde_json::from_slice(&read_bytes(response).await).expect("响应体不是 JSON")
}

pub fn header<'a>(response: &'a Response, name: &str) -> Option<&'a str> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
}

// ---- 子进程辅助 ----

fn spawn_pipe_reader<R: Read + Send + 'static>(
    reader: R,
    sink: Arc<Mutex<String>>,
    lines: Option<mpsc::Sender<String>>,
) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(reader);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    if let Some(tx) = &lines {
                        let _ = tx.send(line.clone());
                    }
                    let mut guard = sink.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.push_str(&line);
                }
                Err(_) => break,
            }
        }
    })
}

fn sink_text(sink: &Arc<Mutex<String>>) -> String {
    sink.lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// 清理 Web 相关环境变量，避免宿主/CI 环境干扰子进程。
pub fn clean_web_command() -> Command {
    let mut command = Command::new(WEB_BIN);
    for key in [
        "FFMPEGFREEUI_RS_WEB_PASSWORD_FILE",
        "FFMPEGFREEUI_RS_WEB_PASSWORD",
        "FFMPEGFREEUI_RS_WEB_MEDIA_ROOTS",
        "FFMPEGFREEUI_RS_WEB_BIND",
        "FFMPEGFREEUI_RS_WEB_STATIC_DIR",
        "FFMPEGFREEUI_RS_WEB_COOKIE_SECURE",
        "FFMPEGFREEUI_RS_WEB_ALLOWED_ORIGINS",
        "FFMPEGFREEUI_RS_DATA_DIR",
        "FFMPEG_GUI_DATA_DIR",
    ] {
        command.env_remove(key);
    }
    command
}

/// 构造以临时数据/媒体/静态目录启动 Web 服务器的命令。
///
/// 固定使用 `--web-no-auth` + 回环绑定（认证生效后仍可启动）。
pub fn web_command_for(fixtures: &Fixtures, bind: &str, extra_args: &[&str]) -> Command {
    let mut command = clean_web_command();
    command
        .arg("--data-dir")
        .arg(&fixtures.data)
        .arg("--bind")
        .arg(bind)
        .arg("--static-dir")
        .arg(&fixtures.static_dir)
        .arg("--web-no-auth")
        .env("FFMPEGFREEUI_RS_WEB_MEDIA_ROOTS", &fixtures.media);
    for arg in extra_args {
        command.arg(arg);
    }
    command
}

pub fn web_command(fixtures: &Fixtures) -> Command {
    web_command_for(fixtures, "127.0.0.1:0", &[])
}

/// 运行命令并等待退出（带超时）；超时会 kill 并标记 `timed_out`。
pub struct CommandOutput {
    pub status: Option<ExitStatus>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

impl CommandOutput {
    pub fn code(&self) -> Option<i32> {
        self.status.and_then(|status| status.code())
    }

    pub fn success(&self) -> bool {
        self.status.is_some_and(|status| status.success()) && !self.timed_out
    }
}

pub fn run_command(mut command: Command, timeout: Duration) -> CommandOutput {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = command.spawn().expect("启动子进程失败");
    let stdout = Arc::new(Mutex::new(String::new()));
    let stderr = Arc::new(Mutex::new(String::new()));
    let stdout_reader = spawn_pipe_reader(
        child.stdout.take().expect("stdout 管道"),
        Arc::clone(&stdout),
        None,
    );
    let stderr_reader = spawn_pipe_reader(
        child.stderr.take().expect("stderr 管道"),
        Arc::clone(&stderr),
        None,
    );
    let deadline = Instant::now() + timeout;
    let mut timed_out = false;
    let status = loop {
        match child.try_wait().expect("等待子进程失败") {
            Some(status) => break Some(status),
            None if Instant::now() >= deadline => {
                timed_out = true;
                let _ = child.kill();
                break child.wait().ok();
            }
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    };
    let _ = stdout_reader.join();
    let _ = stderr_reader.join();
    CommandOutput {
        status,
        stdout: sink_text(&stdout),
        stderr: sink_text(&stderr),
        timed_out,
    }
}

fn parse_listen_line(line: &str) -> Option<SocketAddr> {
    let rest = line.split("http://").nth(1)?;
    let token = rest.split_whitespace().next()?;
    token
        .trim_end_matches(['。', '，', ',', ';', '.'])
        .parse()
        .ok()
}

/// 已启动并就绪（日志打印了监听地址）的真实 Web 服务器子进程。
pub struct ChildServer {
    child: Child,
    addr: SocketAddr,
    stderr: Arc<Mutex<String>>,
    stdout: Arc<Mutex<String>>,
    stderr_reader: Option<JoinHandle<()>>,
    stdout_reader: Option<JoinHandle<()>>,
    finished: bool,
}

impl ChildServer {
    pub fn spawn(fixtures: &Fixtures) -> Self {
        Self::spawn_command(web_command(fixtures))
    }

    /// 启动并等待 stderr 出现可解析的 `监听地址：http://<addr>`。
    pub fn spawn_command(mut command: Command) -> Self {
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().expect("启动 Web 子进程失败");
        let stderr = Arc::new(Mutex::new(String::new()));
        let stdout = Arc::new(Mutex::new(String::new()));
        let (tx, rx) = mpsc::channel::<String>();
        let stderr_reader = spawn_pipe_reader(
            child.stderr.take().expect("stderr 管道"),
            Arc::clone(&stderr),
            Some(tx),
        );
        let stdout_reader = spawn_pipe_reader(
            child.stdout.take().expect("stdout 管道"),
            Arc::clone(&stdout),
            None,
        );
        let deadline = Instant::now() + Duration::from_secs(30);
        let addr = loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let _ = child.kill();
                let _ = child.wait();
                panic!("等待 Web 服务就绪超时；stderr：\n{}", sink_text(&stderr));
            }
            match rx.recv_timeout(remaining) {
                Ok(line) => {
                    if let Some(addr) = parse_listen_line(&line) {
                        break addr;
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!("等待 Web 服务就绪超时；stderr：\n{}", sink_text(&stderr));
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    let status = child.wait().ok();
                    panic!(
                        "Web 服务在就绪前退出（{status:?}）；stderr：\n{}",
                        sink_text(&stderr)
                    );
                }
            }
        };
        Self {
            child,
            addr,
            stderr,
            stdout,
            stderr_reader: Some(stderr_reader),
            stdout_reader: Some(stdout_reader),
            finished: false,
        }
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// 实际监听端口的回环端口（`127.0.0.1:0` 启动后解析出的端口）。
    pub fn port(&self) -> u16 {
        self.addr.port()
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn stderr_text(&self) -> String {
        sink_text(&self.stderr)
    }

    pub fn stdout_text(&self) -> String {
        sink_text(&self.stdout)
    }

    /// 发送 SIGTERM（Unix；经系统 `kill` 命令，无需新增依赖）。
    #[cfg(unix)]
    pub fn send_sigterm(&self) {
        let status = Command::new("kill")
            .args(["-TERM", &self.child.id().to_string()])
            .status()
            .expect("执行 kill -TERM 失败");
        assert!(status.success(), "kill -TERM 失败：{status}");
    }

    pub fn wait_for_exit(&mut self, timeout: Duration) -> Option<ExitStatus> {
        if self.finished {
            return None;
        }
        let deadline = Instant::now() + timeout;
        loop {
            match self.child.try_wait().expect("等待子进程失败") {
                Some(status) => {
                    self.finish();
                    return Some(status);
                }
                None if Instant::now() >= deadline => return None,
                None => std::thread::sleep(Duration::from_millis(10)),
            }
        }
    }

    /// Unix：发 SIGTERM 并等待退出；非 Unix：直接 kill 并等待退出。
    pub fn stop(&mut self, timeout: Duration) -> Option<ExitStatus> {
        #[cfg(unix)]
        self.send_sigterm();
        #[cfg(not(unix))]
        {
            let _ = self.child.kill();
        }
        self.wait_for_exit(timeout)
    }

    fn finish(&mut self) {
        self.finished = true;
        if let Some(reader) = self.stderr_reader.take() {
            let _ = reader.join();
        }
        if let Some(reader) = self.stdout_reader.take() {
            let _ = reader.join();
        }
    }
}

impl Drop for ChildServer {
    fn drop(&mut self) {
        if !self.finished {
            let _ = self.child.kill();
            let _ = self.child.wait();
            self.finish();
        }
    }
}
