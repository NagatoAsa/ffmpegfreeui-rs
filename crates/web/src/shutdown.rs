//! 启动/关闭编排、退出码、信号与 `--health-check`。
//!
//! 启动（[`run`]）：[`AppState::bootstrap`]（目录→锁→可写→设置→认证校验→媒体根→服务运行时）
//! → 绑定监听（失败 [`StartupError::Bind`]，exit 3）→ 开始服务。
//!
//! 服务以 `into_make_service_with_connect_info::<SocketAddr>()` 启动：登录限速按真实 TCP
//! 对端 IP 计数（不信任 `X-Forwarded-*`）；同时 `PeerAddr` 提取器依赖该连接信息。
//!
//! 关闭（SIGTERM/SIGINT；`run` 收到信号后）：
//! 1. 停止接收新连接（axum `with_graceful_shutdown`）；
//! 2. 关闭 SSE（`AppState::begin_shutdown` 置 watch=true；SSE 流据此结束）；
//!    在途请求最多等待 [`GRACEFUL_SHUTDOWN_TIMEOUT`]（5s）；超时后停止等待并丢弃剩余连接
//!    （长流/慢客户端不得阻塞后续保存、停引擎与释放锁）；
//! 3. `runtime.save_now()`（有界等待；失败记录但不阻塞退出）；
//! 4. 取消工具后台运行 + `runtime.shutdown()`（`Detach`，不杀运行中任务）；
//! 5. 释放数据目录锁 → exit 0。
//!
//! `--health-check URL`（[`run_health_check`]）：仅用 `std::net::TcpStream` 发
//! `GET <path> HTTP/1.1`（URL 无路径/根路径时固定 `/healthz`），首行状态码 200 → 成功，
//! 否则失败（入口映射 exit 1）；不取数据锁、不启动服务。
//!
//! 信号处理器在启动装配与对外宣告就绪（监听地址日志）**之前**注册（[`ShutdownSignal`]），
//! 因此“就绪后立即收到 SIGTERM/SIGINT”不会落入默认处置（直接终止），而是排队进入优雅关闭。

use std::io::{Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use ffmpegfreeui_rs_core::VERSION;
use tokio::net::TcpListener;

use crate::LOG_PREFIX;
use crate::config::WebConfig;
use crate::router::build_router;
use crate::state::{AppState, Bootstrap};

/// `--health-check` 连接/读写的超时（秒级足够本地/容器健康检查）。
pub const HEALTH_CHECK_TIMEOUT: Duration = Duration::from_secs(5);

/// 优雅关闭等待在途请求的上限（5 秒）。
///
/// 收到停止信号后最多等待在途请求/长流/慢客户端完成这么久；超时即停止等待并丢弃剩余连接，
/// 继续执行 `save_now` → 引擎 `Detach` → 释放数据锁（不被在途请求阻塞）。
/// 总关闭预算：5s（本值）+ 2s（`save_now` 兜底等待）+ 2s（VMAF 模型检查线程/校验子进程
/// 有界等待）+ 5s（引擎 `Detach` 兜底等待）= 14s，小于容器 `stop_grace_period: 20s`。
pub const GRACEFUL_SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// 启动/运行错误（退出码：`DataDirLocked`=1；`Config`/`Auth`/`MediaRoots`/`DataDirNotWritable`=2；
/// `Bind`=3）。
#[derive(Debug, thiserror::Error)]
pub enum StartupError {
    /// 配置/设置/服务线程启动错误（exit 2）。
    #[error("配置错误：{0}")]
    Config(String),
    /// 数据目录锁被占用或无法加锁（exit 1；`path` 为锁文件路径，stderr 由入口打印）。
    #[error(
        "无法获取数据目录锁（锁文件：{path}）：请确认没有其它桌面/Web 实例正在使用该数据目录，并检查目录读写权限",
        path = .path.display()
    )]
    DataDirLocked {
        /// 锁文件路径（`<data>/.ffmpegfreeui-rs.lock`）。
        path: PathBuf,
    },
    /// 数据目录不可写（exit 2；创建目录或探测文件失败）。
    #[error("数据目录不可写：{path}（无法创建目录或探测文件）", path = .path.display())]
    DataDirNotWritable {
        /// 数据目录根。
        path: PathBuf,
    },
    /// 认证初始化失败（exit 2）。
    #[error("认证初始化失败：{0}")]
    Auth(String),
    /// 媒体根配置无效（exit 2）。
    #[error("媒体根配置错误：{0}")]
    MediaRoots(String),
    /// 绑定监听地址失败（exit 3）。
    #[error("无法绑定监听地址 {addr}：{source}")]
    Bind {
        /// 配置的监听地址。
        addr: SocketAddr,
        /// 底层 IO 错误。
        #[source]
        source: std::io::Error,
    },
}

impl StartupError {
    /// 进程退出码：数据锁 1；配置/认证/媒体根/数据目录不可写 2；绑定 3。
    #[must_use]
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::DataDirLocked { .. } => 1,
            Self::Config(_)
            | Self::DataDirNotWritable { .. }
            | Self::Auth(_)
            | Self::MediaRoots(_) => 2,
            Self::Bind { .. } => 3,
        }
    }
}

/// 运行 Web 服务直到收到停止信号并完成优雅关闭。
///
/// - 成功完成优雅关闭返回 `Ok(())`（入口 exit 0）；
/// - 启动失败返回 [`StartupError`]（入口打印错误并按 [`StartupError::exit_code`] 退出）；
/// - `config.health_check` 有值时只执行健康检查（不取锁/不启动；入口在调用本函数前已单独处理
///   并映射为 exit 1）。
pub async fn run(config: WebConfig) -> Result<(), StartupError> {
    if let Some(url) = config.health_check.as_deref() {
        return run_health_check(url)
            .map_err(|error| StartupError::Config(format!("健康检查失败：{error}")));
    }

    // 停止信号必须在启动装配/绑定/输出“监听地址”（对外宣告就绪）之前注册：若先宣告就绪、
    // 之后才在 graceful future 里首次注册，测试/客户端在日志出现后立即发 SIGTERM 会落入
    // 默认处置（进程被信号终止、退出码 None），而不是进入优雅关闭（已复现 ~4/29 次）。
    let shutdown_signals = ShutdownSignal::register();

    // 启动装配：目录/锁/可写/设置/认证校验/媒体根/服务运行时（锁随 Bootstrap 持有）。
    let Bootstrap { state, lock } = AppState::bootstrap(config)?;

    // 绑定监听（失败 exit 3）：先清理已启动的运行时（不杀任务/不阻塞）再返回。
    let bind_addr = state.config.bind;
    let listener = match TcpListener::bind(bind_addr).await {
        Ok(listener) => listener,
        Err(source) => {
            state.cancel_background_services();
            let _ = state.shutdown_runtime();
            drop(lock);
            return Err(StartupError::Bind {
                addr: bind_addr,
                source,
            });
        }
    };
    let local_addr = listener.local_addr().unwrap_or(bind_addr);
    eprintln!("{LOG_PREFIX} 监听地址：http://{local_addr}");

    let router = build_router(Arc::clone(&state));
    // 信号 → 停止接收新连接 + 通知关闭 SSE（SSE 订阅 shutdown watch 后结束流）。
    // 收到信号后另发 oneshot：超时计时只在信号处理后开始（信号前 serve 结束时不计时）。
    let (shutdown_started_tx, mut shutdown_started_rx) = tokio::sync::oneshot::channel::<()>();
    let signal_state = Arc::clone(&state);
    let shutdown_future = async move {
        let signal = shutdown_signals.wait().await;
        eprintln!("{LOG_PREFIX} 收到 {signal}，开始优雅关闭");
        eprintln!("{LOG_PREFIX} 关闭阶段 1/5：停止接收新连接");
        signal_state.begin_shutdown();
        eprintln!("{LOG_PREFIX} 关闭阶段 2/5：关闭 SSE 连接");
        let _ = shutdown_started_tx.send(());
    };
    // 有界优雅关闭：正常等待在途请求结束；超过 GRACEFUL_SHUTDOWN_TIMEOUT 后不再等待
    // （丢弃剩余连接，继续保存/停止/释放锁）。serve 在信号前结束时只走 Completed 分支。
    let serve_outcome = {
        // 注入对端地址（`ConnectInfo<SocketAddr>`）：登录限速按 TCP 对端 IP 计数。
        let make_service = router.into_make_service_with_connect_info::<SocketAddr>();
        let serve = std::future::IntoFuture::into_future(
            axum::serve(listener, make_service).with_graceful_shutdown(shutdown_future),
        );
        tokio::pin!(serve);
        tokio::select! {
            result = &mut serve => ServeOutcome::Completed(result),
            _ = async {
                // 信号处理完成（阶段 1/2 已记录）后才开始计超时。
                let _ = (&mut shutdown_started_rx).await;
                tokio::time::sleep(GRACEFUL_SHUTDOWN_TIMEOUT).await;
            } => ServeOutcome::GraceTimeout,
        }
    };
    match &serve_outcome {
        ServeOutcome::GraceTimeout => eprintln!(
            "{LOG_PREFIX} 等待在途请求超时（{}s）：丢弃剩余连接并继续关闭",
            GRACEFUL_SHUTDOWN_TIMEOUT.as_secs()
        ),
        ServeOutcome::Completed(Ok(())) => {}
        ServeOutcome::Completed(Err(source)) => {
            eprintln!("{LOG_PREFIX} [错误] 服务异常退出：{source}");
        }
    }

    // 关闭阶段 3：保存队列（有界等待；失败记录但不阻塞退出）。
    eprintln!("{LOG_PREFIX} 关闭阶段 3/5：保存队列");
    match state.save_now() {
        Ok(()) => eprintln!("{LOG_PREFIX} 队列已保存"),
        Err(error) => eprintln!("{LOG_PREFIX} [警告] 保存队列失败（继续退出）：{error}"),
    }
    // 关闭阶段 4：取消工具后台运行 + 停止引擎（Detach，不杀运行中任务）。
    eprintln!("{LOG_PREFIX} 关闭阶段 4/5：停止引擎（Detach）");
    state.cancel_background_services();
    if let Some(summary) = state.shutdown_runtime() {
        eprintln!(
            "{LOG_PREFIX} 引擎已停止（Detach；errors={} completed={} timed_out={}）",
            summary.errors, summary.completed, summary.timed_out
        );
    }
    // 关闭阶段 5：释放数据目录锁。
    eprintln!("{LOG_PREFIX} 关闭阶段 5/5：释放数据目录锁");
    drop(lock);

    match serve_outcome {
        ServeOutcome::Completed(Ok(())) | ServeOutcome::GraceTimeout => {
            eprintln!("{LOG_PREFIX} 关闭完成，退出码 0");
            Ok(())
        }
        ServeOutcome::Completed(Err(source)) => Err(StartupError::Bind {
            addr: local_addr,
            source,
        }),
    }
}

/// 服务结束方式：`Completed`（含 serve 错误）或等待在途请求超时后主动停止等待。
enum ServeOutcome {
    Completed(std::io::Result<()>),
    GraceTimeout,
}

/// 已注册的停止信号监听器：**调用 [`Self::register`] 即注册处理器**（早于就绪日志），
/// [`Self::wait`] 只负责等待/读取已排队的信号。
///
/// - Unix：`tokio::signal::unix::signal()` 调用即安装 OS 处理器并开始排队（不依赖首次 poll）；
/// - Windows：`tokio::signal::windows::ctrl_c()` 调用即注册 `SetConsoleCtrlHandler`；
/// - 其它平台：回退 `tokio::signal::ctrl_c()` future（仅作可编译兜底）。
struct ShutdownSignal {
    #[cfg(unix)]
    terminate: Option<tokio::signal::unix::Signal>,
    #[cfg(unix)]
    interrupt: Option<tokio::signal::unix::Signal>,
    #[cfg(windows)]
    ctrl_c: Option<tokio::signal::windows::CtrlC>,
}

impl ShutdownSignal {
    /// 立即注册 SIGTERM/SIGINT（Unix）或 Ctrl-C（Windows）。在对外宣告就绪前调用。
    fn register() -> Self {
        #[cfg(unix)]
        {
            use tokio::signal::unix::{SignalKind, signal};

            let terminate = match signal(SignalKind::terminate()) {
                Ok(stream) => Some(stream),
                Err(error) => {
                    eprintln!("{LOG_PREFIX} [警告] 注册 SIGTERM 处理器失败：{error}");
                    None
                }
            };
            let interrupt = match signal(SignalKind::interrupt()) {
                Ok(stream) => Some(stream),
                Err(error) => {
                    eprintln!("{LOG_PREFIX} [警告] 注册 SIGINT 处理器失败：{error}");
                    None
                }
            };
            Self {
                terminate,
                interrupt,
            }
        }
        #[cfg(windows)]
        {
            let ctrl_c = match tokio::signal::windows::ctrl_c() {
                Ok(listener) => Some(listener),
                Err(error) => {
                    eprintln!("{LOG_PREFIX} [警告] 注册 Ctrl-C 处理器失败：{error}");
                    None
                }
            };
            Self { ctrl_c }
        }
        #[cfg(not(any(unix, windows)))]
        {
            Self {}
        }
    }

    /// 等待停止信号；返回信号名（仅日志用）。信号已在 [`Self::register`] 时开始排队。
    async fn wait(self) -> &'static str {
        #[cfg(unix)]
        {
            let Self {
                mut terminate,
                mut interrupt,
            } = self;
            if terminate.is_none() && interrupt.is_none() {
                let _ = tokio::signal::ctrl_c().await;
                return "CTRL_C";
            }
            tokio::select! {
                _ = async {
                    match terminate.as_mut() {
                        Some(stream) => {
                            stream.recv().await;
                        }
                        None => std::future::pending::<()>().await,
                    }
                } => "SIGTERM",
                _ = async {
                    match interrupt.as_mut() {
                        Some(stream) => {
                            stream.recv().await;
                        }
                        None => std::future::pending::<()>().await,
                    }
                } => "SIGINT",
            }
        }
        #[cfg(windows)]
        {
            match self.ctrl_c {
                Some(mut listener) => {
                    let _ = listener.recv().await;
                    "CTRL_C"
                }
                None => {
                    let _ = tokio::signal::ctrl_c().await;
                    "CTRL_C"
                }
            }
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = tokio::signal::ctrl_c().await;
            "CTRL_C"
        }
    }
}

/// 健康检查目标（URL 解析结果；`host` 不含 IPv6 方括号）。
#[derive(Debug, Clone, PartialEq, Eq)]
struct HttpTarget {
    host: String,
    port: u16,
    path: String,
    host_header: String,
}

/// `--health-check`：对目标发 HTTP GET；状态码 200 → `Ok(())`，否则 `Err(说明)`。
///
/// 不读取配置数据/媒体根、不取数据锁、不启动服务；仅 `std::net::TcpStream`（无 HTTP 客户端依赖）。
pub fn run_health_check(url: &str) -> Result<(), String> {
    let target = parse_http_target(url)?;

    let addresses: Vec<SocketAddr> = if let Ok(ip) = target.host.parse::<IpAddr>() {
        vec![SocketAddr::new(ip, target.port)]
    } else {
        (target.host.as_str(), target.port)
            .to_socket_addrs()
            .map_err(|error| format!("无法解析主机 {}：{error}", target.host))?
            .collect()
    };
    if addresses.is_empty() {
        return Err(format!("无法解析主机 {}：没有可用地址", target.host));
    }
    let mut last_error = None;
    let mut stream = None;
    for address in addresses {
        match TcpStream::connect_timeout(&address, HEALTH_CHECK_TIMEOUT) {
            Ok(connected) => {
                stream = Some(connected);
                break;
            }
            Err(error) => last_error = Some(error),
        }
    }
    let mut stream = stream.ok_or_else(|| {
        format!(
            "无法连接 {}：{}",
            target.host_header,
            last_error
                .map(|error| error.to_string())
                .unwrap_or_else(|| "未知错误".to_owned())
        )
    })?;
    stream
        .set_read_timeout(Some(HEALTH_CHECK_TIMEOUT))
        .map_err(|error| format!("设置健康检查读超时失败：{error}"))?;
    stream
        .set_write_timeout(Some(HEALTH_CHECK_TIMEOUT))
        .map_err(|error| format!("设置健康检查写超时失败：{error}"))?;

    let request = format!(
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: ffmpegfreeui-rs-web/{VERSION}\r\nAccept: application/json\r\nConnection: close\r\n\r\n",
        target.path, target.host_header
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|error| format!("发送健康检查请求失败：{error}"))?;
    stream
        .flush()
        .map_err(|error| format!("发送健康检查请求失败：{error}"))?;

    // 只需状态行：读到第一个 CRLF 或 EOF（上限 16 KiB，避免异常端点拖垮检查）。
    let mut response = Vec::new();
    let mut chunk = [0u8; 1024];
    loop {
        match stream.read(&mut chunk) {
            Ok(0) => break,
            Ok(read) => {
                response.extend_from_slice(&chunk[..read]);
                if response.windows(2).any(|window| window == b"\r\n")
                    || response.len() >= 16 * 1024
                {
                    break;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(format!("读取健康检查响应失败：{error}")),
        }
    }
    let status_line = response.split(|byte| *byte == b'\n').next().unwrap_or(&[]);
    let status_line = String::from_utf8_lossy(status_line);
    let status_line = status_line.trim();
    let mut parts = status_line.split_whitespace();
    let version = parts.next().unwrap_or("");
    let status = parts
        .next()
        .and_then(|token| token.parse::<u16>().ok())
        .filter(|_| version.starts_with("HTTP/"))
        .ok_or_else(|| format!("健康检查响应无效：{status_line}"))?;
    if status == 200 {
        Ok(())
    } else {
        Err(format!("健康检查返回 HTTP {status}（期望 200）"))
    }
}

/// 解析 `--health-check` URL：仅 `http://`；`host[:port]`（支持 `[IPv6]`）；无路径/根路径 → `/healthz`。
fn parse_http_target(url: &str) -> Result<HttpTarget, String> {
    let Some(rest) = url.strip_prefix("http://") else {
        return Err(format!("仅支持 http:// URL（TLS 由反向代理终止）：{url}"));
    };
    if rest.is_empty() {
        return Err("URL 缺少主机".to_owned());
    }
    let (authority, raw_path) = match rest.find('/') {
        Some(index) => (&rest[..index], &rest[index..]),
        None => (rest, ""),
    };
    if authority.is_empty() {
        return Err("URL 缺少主机".to_owned());
    }
    if authority.chars().any(|character| {
        character.is_whitespace()
            || character.is_control()
            || matches!(character, '@' | '?' | '#' | '\\')
    }) {
        return Err(format!("URL 主机部分无效：{authority}"));
    }
    let (host, port) = if let Some(after_bracket) = authority.strip_prefix('[') {
        let Some((host, suffix)) = after_bracket.split_once(']') else {
            return Err(format!("IPv6 地址缺少 ]：{authority}"));
        };
        if host.is_empty() {
            return Err("URL 缺少主机".to_owned());
        }
        let port = if suffix.is_empty() {
            80
        } else {
            let Some(port_text) = suffix.strip_prefix(':') else {
                return Err(format!("URL 端口格式无效：{authority}"));
            };
            parse_port(port_text)?
        };
        (host.to_owned(), port)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port_text)) => {
                if host.contains(':') {
                    return Err(format!("IPv6 地址需用方括号包裹：{authority}"));
                }
                if host.is_empty() {
                    return Err("URL 缺少主机".to_owned());
                }
                (host.to_owned(), parse_port(port_text)?)
            }
            None => (authority.to_owned(), 80),
        }
    };
    if raw_path
        .chars()
        .any(|character| character.is_whitespace() || character.is_control())
    {
        return Err(format!("URL 路径无效：{raw_path}"));
    }
    let path = if raw_path.is_empty() || raw_path == "/" {
        "/healthz".to_owned()
    } else {
        raw_path.to_owned()
    };
    let host_header = if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    };
    Ok(HttpTarget {
        host,
        port,
        path,
        host_header,
    })
}

fn parse_port(text: &str) -> Result<u16, String> {
    let port = text
        .parse::<u16>()
        .map_err(|_| format!("URL 端口无效：{text}"))?;
    if port == 0 {
        return Err("URL 端口必须为 1..=65535".to_owned());
    }
    Ok(port)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(url: &str) -> HttpTarget {
        parse_http_target(url).unwrap_or_else(|error| panic!("URL 应合法：{url}（{error}）"))
    }

    #[test]
    fn health_check_url_parses_host_port_and_default_path() {
        let parsed = target("http://127.0.0.1:8080/healthz");
        assert_eq!(parsed.host, "127.0.0.1");
        assert_eq!(parsed.port, 8080);
        assert_eq!(parsed.path, "/healthz");
        assert_eq!(parsed.host_header, "127.0.0.1:8080");

        // 无路径 / 根路径 → 固定 GET /healthz。
        let parsed = target("http://127.0.0.1:8080");
        assert_eq!(parsed.path, "/healthz");
        let parsed = target("http://localhost:9000/");
        assert_eq!(parsed.host, "localhost");
        assert_eq!(parsed.port, 9000);
        assert_eq!(parsed.path, "/healthz");
        assert_eq!(parsed.host_header, "localhost:9000");

        // 缺省端口 80。
        let parsed = target("http://127.0.0.1");
        assert_eq!(parsed.port, 80);
        assert_eq!(parsed.host_header, "127.0.0.1:80");

        // 指定路径按 URL 使用。
        let parsed = target("http://127.0.0.1:8080/custom?probe=1");
        assert_eq!(parsed.path, "/custom?probe=1");
    }

    #[test]
    fn health_check_url_supports_bracketed_ipv6() {
        let parsed = target("http://[::1]:8080/healthz");
        assert_eq!(parsed.host, "::1");
        assert_eq!(parsed.port, 8080);
        assert_eq!(parsed.path, "/healthz");
        assert_eq!(parsed.host_header, "[::1]:8080");

        let parsed = target("http://[::1]");
        assert_eq!(parsed.host, "::1");
        assert_eq!(parsed.port, 80);
        assert_eq!(parsed.host_header, "[::1]:80");
    }

    #[test]
    fn health_check_url_rejects_non_http_and_malformed_targets() {
        for bad in [
            "https://127.0.0.1:8080/healthz",
            "127.0.0.1:8080/healthz",
            "unix:///tmp/web.sock",
            "http://",
            "http:///healthz",
            "http://host:abc/healthz",
            "http://host:0/healthz",
            "http://user@host/healthz",
            "http://host:8080/a b",
            "http://[::1/healthz",
            "http://host:8080?x=1",
            "::1",
        ] {
            assert!(parse_http_target(bad).is_err(), "无效 URL 应拒绝：{bad}");
        }
    }

    #[test]
    fn startup_error_exit_codes_match_contract() {
        assert_eq!(
            StartupError::DataDirLocked {
                path: PathBuf::from("/tmp/data/.ffmpegfreeui-rs.lock")
            }
            .exit_code(),
            1
        );
        assert_eq!(StartupError::Config("x".to_owned()).exit_code(), 2);
        assert_eq!(
            StartupError::DataDirNotWritable {
                path: PathBuf::from("/tmp/data")
            }
            .exit_code(),
            2
        );
        assert_eq!(StartupError::Auth("x".to_owned()).exit_code(), 2);
        assert_eq!(StartupError::MediaRoots("x".to_owned()).exit_code(), 2);
        assert_eq!(
            StartupError::Bind {
                addr: "127.0.0.1:8080".parse().expect("addr"),
                source: std::io::Error::new(std::io::ErrorKind::AddrInUse, "in use"),
            }
            .exit_code(),
            3
        );
    }

    #[test]
    fn messages_include_paths_and_bind_address() {
        let lock_path = PathBuf::from("/tmp/data/.ffmpegfreeui-rs.lock");
        let message = StartupError::DataDirLocked {
            path: lock_path.clone(),
        }
        .to_string();
        assert!(message.contains(&lock_path.display().to_string()));
        let message = StartupError::DataDirNotWritable {
            path: PathBuf::from("/tmp/data"),
        }
        .to_string();
        assert!(message.contains("/tmp/data"));
        let message = StartupError::Bind {
            addr: "127.0.0.1:8080".parse().expect("addr"),
            source: std::io::Error::new(std::io::ErrorKind::AddrInUse, "in use"),
        }
        .to_string();
        assert!(message.contains("127.0.0.1:8080"));
        assert!(message.contains("in use"));
    }
}
