//! 单实例：第二次启动把参数转发给已运行实例并退出。
//!
//! 平台机制（语义一致：第二实例转发参数后退出，失败则允许多开、不阻塞启动）：
//! - **Unix**：Unix domain socket，路径 `/tmp/ffmpegfreeui-rs-<uid>.sock`；
//!   转发失败视为陈旧 socket：清理后重建一次，仍失败则允许多开并记录警告。
//! - **Windows**：TCP 回环 `127.0.0.1:<按用户派生端口>`；绑定/连接/协议任何失败都降级为
//!   **允许多开**，不阻塞启动。Windows 没有陈旧 socket 文件可清理，因此不做重建重试。
//!   默认端口按 Windows 用户身份(`USERDOMAIN\USERNAME`)稳定派生：同一用户每次启动一致，
//!   不同用户互不相同，避免同机多用户同时运行时后启动实例把参数转发给先启动实例；
//!   `FFMPEGFREEUI_RS_SINGLE_INSTANCE_PORT` 可覆盖端口（优先于派生值）；
//!   用户身份环境变量缺失时回退到整机共享的稳定回退键（仅极端环境）。
//!   派生端口若恰好与同机其它程序冲突，按上述失败路径降级为允许多开，需要固定端口时
//!   用环境变量覆盖。Windows 运行时**未实机验证**（仅交叉编译检查）。
//!
//! 协议（小端二进制，避免为几个参数引入序列化依赖）：
//! ```text
//! 请求：u32 参数个数 n，随后 n 个 （u32 字节长度, UTF-8 字节）
//! 应答：1 字节，b'1' = 已交给主实例，b'0' = 协议错误
//! ```
//! 单实例仅在 Unix（含 macOS）与 Windows 目标提供；其它目标不在本项目目标矩阵内。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

/// socket 文件名前缀（完整名 `ffmpegfreeui-rs-<uid>.sock`）。
#[cfg(unix)]
pub const SOCKET_PREFIX: &str = "ffmpegfreeui-rs-";

/// Windows 单实例端口覆盖环境变量（合法范围 1..=65535；非法值回退按用户派生端口）。
#[cfg(any(windows, test))]
pub const WINDOWS_PORT_ENV: &str = "FFMPEGFREEUI_RS_SINGLE_INSTANCE_PORT";

/// 用户域环境变量（Windows 系统设置，形如 `DESKTOP-ABC` 或 `WORKGROUP`）。
#[cfg(any(windows, test))]
pub const WINDOWS_USER_DOMAIN_ENV: &str = "USERDOMAIN";

/// 用户名环境变量（Windows 系统设置）。
#[cfg(any(windows, test))]
pub const WINDOWS_USER_NAME_ENV: &str = "USERNAME";

/// 派生端口下界：IANA 动态/私有端口段(49152..=65535)起点。
///
/// 从 49152 起可避开 0..=1023 知名端口与 1024..=49151 注册端口上常见服务
/// （HTTP/数据库/RDP 等）与单实例旧默认端口，降低与常用软件冲突的概率。
#[cfg(any(windows, test))]
pub const WINDOWS_PORT_RANGE_START: u16 = 49152;

/// 派生端口上界（含）：IANA 动态/私有端口段终点。
#[cfg(any(windows, test))]
pub const WINDOWS_PORT_RANGE_END: u16 = 65535;

/// 用户身份环境变量全部缺失时使用的稳定回退键。
///
/// 回退键与具体用户无关，因此该环境下同机多用户仍共享一个端口（退化为旧行为）；
/// 需要按用户区分时请显式设置 [`WINDOWS_PORT_ENV`]。
#[cfg(any(windows, test))]
pub const WINDOWS_FALLBACK_USER_IDENTITY: &str = "ffmpegfreeui-rs-unknown-user";

/// 单次转发最多参数个数（防御异常输入）。
const MAX_FORWARD_ARGS: u32 = 4096;

/// 单个参数最大字节数（1 MiB，够放整条 ffmpeg 命令行）。
const MAX_ARG_BYTES: u32 = 1024 * 1024;

/// 连接/读取应答超时。
const FORWARD_TIMEOUT: Duration = Duration::from_secs(2);

/// 默认 socket 路径：`$FFMPEGFREEUI_RS_SOCKET_PATH` 覆盖，否则 `/tmp/ffmpegfreeui-rs-<uid>.sock`。
#[cfg(unix)]
pub fn default_socket_path() -> PathBuf {
    if let Some(path) = std::env::var_os("FFMPEGFREEUI_RS_SOCKET_PATH") {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    socket_path_for_uid(current_uid())
}

/// Windows：单实例不使用文件路径，返回回环端点文本（仅供日志展示；端口见 [`single_instance_port`]）。
#[cfg(windows)]
pub fn default_socket_path() -> PathBuf {
    tcp_path_for_port(single_instance_port())
}

/// 按 uid 计算默认 socket 路径（便于单测）。
#[cfg(unix)]
pub fn socket_path_for_uid(uid: u32) -> PathBuf {
    PathBuf::from("/tmp").join(format!("{SOCKET_PREFIX}{uid}.sock"))
}

/// 当前用户 uid（Linux 读 `/proc/self/status`；失败回退环境变量 `UID`/0）。
#[cfg(unix)]
pub fn current_uid() -> u32 {
    if let Ok(text) = std::fs::read_to_string("/proc/self/status") {
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix("Uid:") {
                if let Some(uid) = rest.split_whitespace().next() {
                    if let Ok(uid) = uid.parse::<u32>() {
                        return uid;
                    }
                }
            }
        }
    }
    std::env::var("UID")
        .ok()
        .and_then(|uid| uid.parse::<u32>().ok())
        .unwrap_or(0)
}

/// Windows 单实例端口：合法环境变量覆盖优先，否则按当前 Windows 用户身份派生。
///
/// 首实例监听([`SingleInstanceListener::bind`])与第二实例转发([`forward_args`])都调用
/// 本函数，因此两者始终使用同一派生端口（同一进程内环境变量不变，重复调用结果一致）；
/// 日志展示端点([`default_socket_path`])也由同一函数生成。
#[cfg(any(windows, test))]
pub fn single_instance_port() -> u16 {
    resolve_port(
        std::env::var(WINDOWS_PORT_ENV).ok().as_deref(),
        std::env::var(WINDOWS_USER_DOMAIN_ENV).ok().as_deref(),
        std::env::var(WINDOWS_USER_NAME_ENV).ok().as_deref(),
    )
}

/// 解析最终端口（纯函数，便于单测，不读环境变量）：
/// 合法覆盖优先；覆盖缺失或非法时按用户身份派生。
#[cfg(any(windows, test))]
pub fn resolve_port(
    override_value: Option<&str>,
    user_domain: Option<&str>,
    user_name: Option<&str>,
) -> u16 {
    parse_port_override(override_value)
        .unwrap_or_else(|| derive_default_port(user_domain, user_name))
}

/// 从 Windows 用户身份派生默认端口（纯函数）：
///
/// - 身份键为 `DOMAIN\USERNAME`；Windows 账户名不区分大小写，统一转小写并去掉首尾空白，
///   避免同一账户因大小写/空白差异得到不同端口；域与用户名都缺失或空白时使用
///   [`WINDOWS_FALLBACK_USER_IDENTITY`]（稳定回退键）。
/// - 身份键经 FNV-1a 64 位哈希后，对端口段长度（[`WINDOWS_PORT_RANGE_END`] -
///   [`WINDOWS_PORT_RANGE_START`] + 1 = 16384）取模，映射到
///   [`WINDOWS_PORT_RANGE_START`]..=[`WINDOWS_PORT_RANGE_END`]（IANA 动态/私有端口段）。
/// - 同一身份跨进程/重启稳定；不同身份极大概率不同（同段碰撞概率约 1/16384，
///   碰撞时退化为旧的整机共享行为，此时可用 [`WINDOWS_PORT_ENV`] 显式区分）。
#[cfg(any(windows, test))]
pub fn derive_default_port(user_domain: Option<&str>, user_name: Option<&str>) -> u16 {
    let identity = user_identity_key(user_domain, user_name);
    let hash = fnv1a64(identity.as_bytes());
    let span = u64::from(WINDOWS_PORT_RANGE_END) - u64::from(WINDOWS_PORT_RANGE_START) + 1;
    // offset < 16384，转换必然成功；用 unwrap_or 保持函数无 panic 路径。
    let offset = u16::try_from(hash % span).unwrap_or(0);
    // 49152 + offset ≤ 65535，不会溢出。
    WINDOWS_PORT_RANGE_START + offset
}

/// 把用户身份归一化为哈希键：`domain\user`（小写、去首尾空白），全空时用稳定回退键。
#[cfg(any(windows, test))]
fn user_identity_key(user_domain: Option<&str>, user_name: Option<&str>) -> String {
    let domain = user_domain.unwrap_or_default().trim();
    let name = user_name.unwrap_or_default().trim();
    if domain.is_empty() && name.is_empty() {
        return WINDOWS_FALLBACK_USER_IDENTITY.to_string();
    }
    format!("{}\\{}", domain.to_lowercase(), name.to_lowercase())
}

/// FNV-1a 64 位哈希（常量固定、无额外依赖；仅用于把用户身份映射到端口段）。
#[cfg(any(windows, test))]
fn fnv1a64(bytes: &[u8]) -> u64 {
    const FNV_OFFSET_BASIS: u64 = 0xcbf2_9ce4_8422_2325;
    const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;
    let mut hash = FNV_OFFSET_BASIS;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// 解析端口覆盖文本：仅接受 1..=65535（纯函数，便于单测，不读环境变量）。
#[cfg(any(windows, test))]
pub fn parse_port_override(value: Option<&str>) -> Option<u16> {
    value?.trim().parse::<u16>().ok().filter(|port| *port != 0)
}

/// Windows 单实例端点文本（也作为 [`SingleInstanceListener::path`] 的展示值）。
#[cfg(any(windows, test))]
pub fn tcp_path_for_port(port: u16) -> PathBuf {
    PathBuf::from(format!("tcp://127.0.0.1:{port}"))
}

/// 首实例的监听器：后台线程 accept 连接、读取参数列表并放入 channel。
#[derive(Debug)]
pub struct SingleInstanceListener {
    path: PathBuf,
    receiver: crossbeam_channel::Receiver<Vec<String>>,
    stop: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
}

impl SingleInstanceListener {
    /// 绑定并启动监听线程；已存在首实例时应使用 [`acquire`]。
    ///
    /// Windows 下 `path` 仅用于日志展示（形如 `tcp://127.0.0.1:60001`），
    /// 实际端口由（平台条件编译的）`single_instance_port` 决定：环境变量覆盖优先，
    /// 否则按用户派生；与第二实例转发 [`forward_args`] 使用同一函数，保证监听/转发端口一致。
    pub fn bind(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        let (sender, receiver) = crossbeam_channel::unbounded();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        #[cfg(unix)]
        let thread = {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
            let listener = bind_unix_listener(&path)?;
            spawn_accept_thread(move || accept_loop(listener, sender, thread_stop))?
        };
        #[cfg(windows)]
        let thread = {
            let listener = bind_tcp_listener(single_instance_port())?;
            spawn_accept_thread(move || accept_loop_tcp(listener, sender, thread_stop))?
        };
        Ok(Self {
            path,
            receiver,
            stop,
            thread: Some(thread),
        })
    }

    /// 监听路径（Windows 为回环端点文本）。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 收到的参数列表（每收到一次转发 = 一条消息）。
    pub fn receiver(&self) -> &crossbeam_channel::Receiver<Vec<String>> {
        &self.receiver
    }

    /// 非阻塞取一条转发的参数列表。
    #[allow(dead_code)] // 接口预留：调用方也可直接用 `receiver`
    pub fn try_recv(&self) -> Option<Vec<String>> {
        self.receiver.try_recv().ok()
    }

    /// 停止监听并删除 socket 文件（`Drop` 也会调用，幂等）。
    ///
    /// Windows 为 TCP 监听，没有文件资源，仅停止监听线程。
    pub fn shutdown(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        #[cfg(unix)]
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Drop for SingleInstanceListener {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 启动命名监听线程（Unix socket / Windows TCP 共用）。
fn spawn_accept_thread(run: impl FnOnce() + Send + 'static) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("ffmpegfreeui-rs-single-instance".to_string())
        .spawn(run)
}

/// 单实例获取结果。
#[derive(Debug)]
pub enum AcquireOutcome {
    /// 本进程是首实例，监听器已启动。
    Primary(SingleInstanceListener),
    /// 已有实例在运行，参数已成功转发（调用方应退出）。
    Forwarded,
    /// 单实例不可用（socket/端口创建失败、协议不匹配等），允许多开。
    Unavailable {
        /// 中文原因说明（记录日志用）。
        reason: String,
    },
}

#[allow(dead_code)] // 接口预留：调用方可用 `into_listener`/`is_primary` 代替 match
impl AcquireOutcome {
    /// 是否为首实例。
    pub fn is_primary(&self) -> bool {
        matches!(self, Self::Primary(_))
    }

    /// 取出监听器（非首实例返回 None）。
    pub fn into_listener(self) -> Option<SingleInstanceListener> {
        match self {
            Self::Primary(listener) => Some(listener),
            Self::Forwarded | Self::Unavailable { .. } => None,
        }
    }
}

/// 获取单实例：能绑定 → 首实例；已被占用 → 尝试转发参数。
///
/// Unix 转发失败时视为陈旧 socket：删除文件后重试绑定一次；Windows TCP 没有陈旧文件，
/// 转发失败直接允许**多开**。两种平台的最终失败都返回 [`AcquireOutcome::Unavailable`]，
/// 由调用方决定是否提示，绝不阻塞启动。
pub fn acquire(path: &Path, args: &[String]) -> AcquireOutcome {
    match SingleInstanceListener::bind(path) {
        Ok(listener) => AcquireOutcome::Primary(listener),
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
            match forward_args(path, args) {
                Ok(()) => AcquireOutcome::Forwarded,
                Err(forward_error) => {
                    #[cfg(unix)]
                    {
                        // 陈旧 socket（上次崩溃残留）：删除后重试一次。
                        let _ = std::fs::remove_file(path);
                        match SingleInstanceListener::bind(path) {
                            Ok(listener) => AcquireOutcome::Primary(listener),
                            Err(retry_error) => AcquireOutcome::Unavailable {
                                reason: format!(
                                    "转发失败（{forward_error}），重建 socket 失败（{retry_error}）"
                                ),
                            },
                        }
                    }
                    #[cfg(not(unix))]
                    {
                        // Windows TCP：无陈旧文件可清理；端口被其它程序占用或协议不匹配时
                        // 允许多开（不得阻塞启动）。
                        AcquireOutcome::Unavailable {
                            reason: format!(
                                "转发失败（{forward_error}），TCP 端口被其它程序占用或协议不匹配，允许多开"
                            ),
                        }
                    }
                }
            }
        }
        Err(error) => AcquireOutcome::Unavailable {
            reason: error.to_string(),
        },
    }
}

/// 把参数转发给已运行实例；等待主实例应答。
#[cfg(unix)]
pub fn forward_args(path: &Path, args: &[String]) -> std::io::Result<()> {
    let mut stream = std::os::unix::net::UnixStream::connect(path)?;
    stream.set_read_timeout(Some(FORWARD_TIMEOUT))?;
    stream.set_write_timeout(Some(FORWARD_TIMEOUT))?;
    write_forward_request(&mut stream, args)?;
    read_ack(&mut stream)
}

/// Windows：把参数转发给回环端口上的首实例。
#[cfg(windows)]
pub fn forward_args(_path: &Path, args: &[String]) -> std::io::Result<()> {
    forward_args_tcp(
        std::net::SocketAddr::from((std::net::Ipv4Addr::LOCALHOST, single_instance_port())),
        args,
    )
}

/// 向回环地址转发参数（Windows 单实例；测试在任意平台直接调用）。
#[cfg(any(windows, test))]
fn forward_args_tcp(address: std::net::SocketAddr, args: &[String]) -> std::io::Result<()> {
    let mut stream = std::net::TcpStream::connect_timeout(&address, FORWARD_TIMEOUT)?;
    stream.set_read_timeout(Some(FORWARD_TIMEOUT))?;
    stream.set_write_timeout(Some(FORWARD_TIMEOUT))?;
    write_forward_request(&mut stream, args)?;
    read_ack(&mut stream)
}

/// 读取主实例应答：`b'1'` = 已接收，其它值视为协议错误。
fn read_ack<R: std::io::Read>(reader: &mut R) -> std::io::Result<()> {
    let mut ack = [0u8; 1];
    reader.read_exact(&mut ack)?;
    if ack[0] != b'1' {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "主实例未能接收转发参数",
        ));
    }
    Ok(())
}

/// 绑定 Unix socket 监听器。
#[cfg(unix)]
fn bind_unix_listener(path: &Path) -> std::io::Result<std::os::unix::net::UnixListener> {
    let listener = std::os::unix::net::UnixListener::bind(path)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// 绑定 TCP 回环监听器（Windows 单实例；测试在任意平台直接调用）。
#[cfg(any(windows, test))]
fn bind_tcp_listener(port: u16) -> std::io::Result<std::net::TcpListener> {
    let listener = std::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port))?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// Unix accept 循环（非阻塞 + 停止标志，保证 `shutdown` 能及时返回）。
#[cfg(unix)]
fn accept_loop(
    listener: std::os::unix::net::UnixListener,
    sender: crossbeam_channel::Sender<Vec<String>>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _address)) => {
                let args = handle_unix_connection(stream);
                let Ok(args) = args else {
                    continue;
                };
                if sender.send(args).is_err() {
                    break;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => {
                eprintln!("[ffmpegfreeui-rs][警告] 单实例 socket 接受连接失败：{error}");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

/// Windows TCP accept 循环（非阻塞 + 停止标志；只接受回环来源）。
#[cfg(any(windows, test))]
fn accept_loop_tcp(
    listener: std::net::TcpListener,
    sender: crossbeam_channel::Sender<Vec<String>>,
    stop: Arc<AtomicBool>,
) {
    while !stop.load(Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, address)) => {
                // 监听器已绑定 127.0.0.1；这里再做一次防御性检查（拒绝非回环来源）。
                if !address.ip().is_loopback() {
                    continue;
                }
                let Ok(args) = handle_tcp_connection(stream) else {
                    continue;
                };
                if sender.send(args).is_err() {
                    break;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(error) => {
                eprintln!("[ffmpegfreeui-rs][警告] 单实例 TCP 接受连接失败：{error}");
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }
}

/// 读取一条 Unix socket 转发请求并写回应答。
#[cfg(unix)]
fn handle_unix_connection(
    mut stream: std::os::unix::net::UnixStream,
) -> std::io::Result<Vec<String>> {
    stream.set_read_timeout(Some(FORWARD_TIMEOUT))?;
    stream.set_write_timeout(Some(FORWARD_TIMEOUT))?;
    handle_stream(&mut stream)
}

/// 读取一条 TCP 转发请求并写回应答。
#[cfg(any(windows, test))]
fn handle_tcp_connection(mut stream: std::net::TcpStream) -> std::io::Result<Vec<String>> {
    // 监听器是非阻塞的；accept 得到的连接在部分平台会继承该模式，这里显式改回阻塞，
    // 再设置读写超时，保证 read_exact 能按超时返回而不是立刻 WouldBlock。
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(FORWARD_TIMEOUT))?;
    stream.set_write_timeout(Some(FORWARD_TIMEOUT))?;
    handle_stream(&mut stream)
}

/// 读取一条转发请求并写回应答（协议与传输层无关）。
fn handle_stream<S: std::io::Read + std::io::Write>(
    stream: &mut S,
) -> std::io::Result<Vec<String>> {
    let result = read_forward_request(stream);
    let ack: u8 = if result.is_ok() { b'1' } else { b'0' };
    // 应答失败（对端已退出）不影响本进程。
    let _ = stream.write_all(&[ack]);
    result
}

/// 写入参数列表（请求协议）。
fn write_forward_request<W: std::io::Write>(
    writer: &mut W,
    args: &[String],
) -> std::io::Result<()> {
    if args.len() > MAX_FORWARD_ARGS as usize {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "参数数量超过单实例转发上限",
        ));
    }
    writer.write_all(&(args.len() as u32).to_le_bytes())?;
    for argument in args {
        let bytes = argument.as_bytes();
        let length = u32::try_from(bytes.len())
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "单个参数过长"))?;
        if length > MAX_ARG_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "单个参数超过 1 MiB 上限",
            ));
        }
        writer.write_all(&length.to_le_bytes())?;
        writer.write_all(bytes)?;
    }
    writer.flush()
}

/// 按协议读取参数列表（请求协议）。
fn read_forward_request<R: std::io::Read>(reader: &mut R) -> std::io::Result<Vec<String>> {
    let mut buffer = [0u8; 4];
    reader.read_exact(&mut buffer)?;
    let count = u32::from_le_bytes(buffer);
    if count > MAX_FORWARD_ARGS {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "转发参数数量异常",
        ));
    }
    let mut args = Vec::with_capacity(count as usize);
    for _ in 0..count {
        reader.read_exact(&mut buffer)?;
        let length = u32::from_le_bytes(buffer);
        if length > MAX_ARG_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "转发参数长度异常",
            ));
        }
        let mut bytes = vec![0u8; length as usize];
        reader.read_exact(&mut bytes)?;
        args.push(String::from_utf8_lossy(&bytes).into_owned());
    }
    Ok(args)
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let mut path = std::env::temp_dir();
            path.push(format!(
                "ffmpegfreeui-rs-single-test-{tag}-{}-{unique}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("创建临时目录失败");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn sample_args() -> Vec<String> {
        vec![
            "-i".to_string(),
            "输入 文件.mkv".to_string(),
            "--preset-file".to_string(),
            "预设A".to_string(),
        ]
    }

    #[test]
    fn socket_path_contains_uid_and_prefix() {
        let path = socket_path_for_uid(1234);
        assert!(
            path.ends_with("ffmpegfreeui-rs-1234.sock"),
            "路径: {}",
            path.display()
        );
        assert_eq!(path.parent(), Some(Path::new("/tmp")));
        assert!(SOCKET_PREFIX.starts_with("ffmpegfreeui-rs"));
    }

    #[cfg(unix)]
    #[test]
    fn primary_receives_forwarded_args() {
        let dir = TempDir::new("forward");
        let socket = dir.path().join("ffmpegfreeui-rs.sock");

        let outcome = acquire(&socket, &[]);
        let mut listener = match outcome {
            AcquireOutcome::Primary(listener) => listener,
            other => panic!("应成为首实例，实际 {other:?}"),
        };
        assert!(socket.exists(), "首实例应创建 socket 文件");

        // 第二个实例转发参数 → 首实例收到。
        let args = sample_args();
        let second = acquire(&socket, &args);
        assert!(matches!(&second, AcquireOutcome::Forwarded), "{second:?}");
        let received = listener
            .receiver()
            .recv_timeout(Duration::from_secs(2))
            .expect("首实例应收到转发的参数");
        assert_eq!(received, args);
        // 直接调用 forward_args 同样可用。
        forward_args(&socket, &["-test".to_string()]).expect("直接转发应成功");
        assert_eq!(
            listener
                .receiver()
                .recv_timeout(Duration::from_secs(2))
                .expect("应收到第二次转发的参数"),
            vec!["-test".to_string()]
        );

        listener.shutdown();
        assert!(!socket.exists(), "shutdown 后应删除 socket 文件");
    }

    #[cfg(unix)]
    #[test]
    fn stale_socket_is_reclaimed() {
        let dir = TempDir::new("stale");
        let socket = dir.path().join("ffmpegfreeui-rs.sock");
        // 模拟上次崩溃残留的 socket 文件：绑定后直接关闭而不删除文件。
        {
            let stale = std::os::unix::net::UnixListener::bind(&socket).expect("创建陈旧 socket");
            drop(stale);
        }
        assert!(socket.exists());

        let outcome = acquire(&socket, &[]);
        let listener = match outcome {
            AcquireOutcome::Primary(listener) => listener,
            other => panic!("陈旧 socket 应被回收，实际 {other:?}"),
        };
        assert!(listener.path().exists());
    }

    #[cfg(unix)]
    #[test]
    fn forward_without_listener_fails() {
        let dir = TempDir::new("no-listener");
        let socket = dir.path().join("missing.sock");
        assert!(forward_args(&socket, &[]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn unavailable_when_parent_is_not_writable() {
        // 用只读目录模拟 bind 失败 → 返回 Unavailable 而不是 panic。
        let dir = TempDir::new("readonly");
        let readonly_dir = dir.path().join("ro");
        std::fs::create_dir_all(&readonly_dir).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&readonly_dir).unwrap().permissions();
            permissions.set_mode(0o555);
            std::fs::set_permissions(&readonly_dir, permissions).unwrap();
        }
        let socket = readonly_dir.join("ffmpegfreeui-rs.sock");
        let outcome = acquire(&socket, &[]);
        // root 用户可能仍可写；两种结果都接受，只要不 panic。
        match outcome {
            AcquireOutcome::Unavailable { reason } => assert!(!reason.is_empty()),
            AcquireOutcome::Primary(mut listener) => {
                listener.shutdown();
                assert!(!socket.exists());
            }
            AcquireOutcome::Forwarded => panic!("只读目录不应转发"),
        }
        // 恢复权限以便 TempDir 清理。
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(&readonly_dir).unwrap().permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&readonly_dir, permissions).unwrap();
    }
}

/// Windows 单实例的协议/TCP 转发单测（任意平台可跑；Windows 实机运行待验证）。
///
/// 之所以在非 Windows 平台也编译：TCP 监听/转发与协议编解码是 Windows 单实例的
/// 核心路径，在 Linux 上跑通这些单测可提前暴露协议与超时问题。
#[cfg(test)]
mod tcp_tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::Ipv4Addr;

    fn sample_args() -> Vec<String> {
        vec![
            "-i".to_string(),
            "输入 文件.mkv".to_string(),
            "--preset-file".to_string(),
            "预设A".to_string(),
        ]
    }

    #[test]
    fn forward_request_roundtrip_preserves_unicode_args() {
        let args = sample_args();
        let mut buffer = Vec::new();
        write_forward_request(&mut buffer, &args).expect("写入转发请求");
        let decoded = read_forward_request(&mut buffer.as_slice()).expect("读取转发请求");
        assert_eq!(decoded, args);
    }

    #[test]
    fn forward_request_rejects_oversized_count() {
        let too_many = vec!["x".to_string(); MAX_FORWARD_ARGS as usize + 1];
        let mut buffer = Vec::new();
        assert!(
            write_forward_request(&mut buffer, &too_many).is_err(),
            "超过参数个数上限应拒绝写入"
        );

        let bogus = (MAX_FORWARD_ARGS + 1).to_le_bytes().to_vec();
        assert!(
            read_forward_request(&mut bogus.as_slice()).is_err(),
            "超过参数个数上限应拒绝读取"
        );
    }

    #[test]
    fn forward_request_rejects_oversized_argument() {
        let mut bogus = 1u32.to_le_bytes().to_vec();
        bogus.extend((MAX_ARG_BYTES + 1).to_le_bytes());
        assert!(
            read_forward_request(&mut bogus.as_slice()).is_err(),
            "超过单个参数上限应拒绝读取"
        );
    }

    #[test]
    fn tcp_endpoint_text_contains_loopback_and_port() {
        assert_eq!(
            tcp_path_for_port(50001),
            PathBuf::from("tcp://127.0.0.1:50001")
        );
    }

    #[test]
    fn parse_port_override_accepts_valid_and_rejects_invalid() {
        assert_eq!(parse_port_override(Some("50001")), Some(50001));
        assert_eq!(parse_port_override(Some(" 41000 ")), Some(41000));
        assert_eq!(parse_port_override(Some("1")), Some(1));
        assert_eq!(parse_port_override(Some("65535")), Some(65535));
        assert_eq!(parse_port_override(Some("0")), None, "0 不是合法端口");
        assert_eq!(parse_port_override(Some("65536")), None);
        assert_eq!(parse_port_override(Some("abc")), None);
        assert_eq!(parse_port_override(Some("")), None);
        assert_eq!(parse_port_override(None), None);
    }

    /// 同一 Windows 用户每次启动派生同一端口（大小写/首尾空白属于同一账户）。
    #[test]
    fn derived_port_is_stable_for_same_user() {
        let first = derive_default_port(Some("DESKTOP-ABC"), Some("alice"));
        assert_eq!(
            first,
            derive_default_port(Some("DESKTOP-ABC"), Some("alice"))
        );
        assert_eq!(
            first,
            derive_default_port(Some("desktop-abc"), Some("ALICE"))
        );
        assert_eq!(
            first,
            derive_default_port(Some(" DESKTOP-ABC "), Some(" alice ")),
            "首尾空白不应改变派生端口"
        );
        // 回退键同样稳定（环境变量缺失的极端环境也不能端口漂移）。
        assert_eq!(
            derive_default_port(None, None),
            derive_default_port(Some(""), Some(""))
        );
    }

    /// 不同用户派生不同端口：避免同机多用户互相转交启动参数。
    #[test]
    fn derived_port_differs_between_users() {
        let samples = [
            (Some("DESKTOP-ABC"), Some("alice")),
            (Some("DESKTOP-ABC"), Some("bob")),
            (Some("DESKTOP-ABC"), Some("carol")),
            (Some("WORKGROUP"), Some("alice")),
            (None, Some("alice")),
            (Some("DESKTOP-ABC"), None),
        ];
        let mut ports = Vec::new();
        for (domain, name) in samples {
            let port = derive_default_port(domain, name);
            assert!(
                !ports.contains(&port),
                "固定样例用户不应碰撞：{domain:?}\\{name:?} -> {port}"
            );
            ports.push(port);
        }
    }

    /// 派生端口始终落在 IANA 动态/私有端口段(49152..=65535)，避开常用端口。
    #[test]
    fn derived_port_stays_in_dynamic_private_range() {
        // 端口段上界固定 65535；下界从 49152 起（见常量注释），因此派生端口不落在
        // 知名端口(0..=1023)与注册端口(1024..=49151)上。
        assert_eq!(WINDOWS_PORT_RANGE_END, 65535);
        let common_ports = [80u16, 443, 3306, 5432, 47823];
        for index in 0..1024u32 {
            let domain = format!("DOMAIN-{}", index % 5);
            let name = format!("user{index}");
            let port = derive_default_port(Some(&domain), Some(&name));
            assert!(
                (WINDOWS_PORT_RANGE_START..=WINDOWS_PORT_RANGE_END).contains(&port),
                "派生端口越界：{port}（{domain}\\{name}）"
            );
            assert!(
                !common_ports.contains(&port),
                "派生端口 {port} 不应与常用端口冲突（{domain}\\{name}）"
            );
        }
        let fallback = derive_default_port(None, None);
        assert!(
            (WINDOWS_PORT_RANGE_START..=WINDOWS_PORT_RANGE_END).contains(&fallback),
            "回退端口越界：{fallback}"
        );
    }

    /// 合法覆盖优先；覆盖缺失或非法（含 0/越界/非数字/空白）回退到派生端口。
    #[test]
    fn port_override_takes_precedence_and_invalid_values_fall_back() {
        let derived = derive_default_port(Some("DESKTOP-ABC"), Some("alice"));
        assert_eq!(
            resolve_port(Some("50001"), Some("DESKTOP-ABC"), Some("alice")),
            50001
        );
        assert_eq!(
            resolve_port(Some(" 41000 "), Some("DESKTOP-ABC"), Some("alice")),
            41000
        );
        assert_eq!(
            resolve_port(None, Some("DESKTOP-ABC"), Some("alice")),
            derived,
            "未设置覆盖时应使用派生端口"
        );
        for invalid in ["0", "65536", "abc", "", "  ", "-1"] {
            assert_eq!(
                resolve_port(Some(invalid), Some("DESKTOP-ABC"), Some("alice")),
                derived,
                "非法覆盖 {invalid:?} 应回退到派生端口"
            );
        }
    }

    /// 监听与转发共用 [`single_instance_port`]：重复调用稳定，展示端点与端口一致。
    #[test]
    fn single_instance_port_is_stable_and_matches_endpoint_text() {
        let port = single_instance_port();
        assert_eq!(port, single_instance_port(), "重复调用应得到同一端口");
        assert_eq!(
            tcp_path_for_port(port),
            PathBuf::from(format!("tcp://127.0.0.1:{port}"))
        );
        // 环境变量读取接线：与纯函数解析结果一致（测试进程不修改环境变量）。
        let override_value = std::env::var(WINDOWS_PORT_ENV).ok();
        let domain = std::env::var(WINDOWS_USER_DOMAIN_ENV).ok();
        let name = std::env::var(WINDOWS_USER_NAME_ENV).ok();
        assert_eq!(
            port,
            resolve_port(
                override_value.as_deref(),
                domain.as_deref(),
                name.as_deref()
            )
        );
    }

    #[test]
    fn tcp_listener_receives_forwarded_args() {
        let listener = bind_tcp_listener(0).expect("绑定回环端口");
        let address = listener.local_addr().expect("读取本地地址");
        assert!(address.ip().is_loopback(), "必须绑定回环地址");
        let (sender, receiver) = crossbeam_channel::unbounded();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::spawn(move || accept_loop_tcp(listener, sender, thread_stop));

        let args = sample_args();
        forward_args_tcp(address, &args).expect("转发到回环监听器");
        assert_eq!(
            receiver
                .recv_timeout(Duration::from_secs(2))
                .expect("首实例应收到转发的参数"),
            args
        );

        stop.store(true, Ordering::SeqCst);
        thread.join().expect("监听线程应退出");
    }

    #[test]
    fn tcp_listener_rejects_bad_protocol_request() {
        let listener = bind_tcp_listener(0).expect("绑定回环端口");
        let address = listener.local_addr().expect("读取本地地址");
        let (sender, receiver) = crossbeam_channel::unbounded();
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = Arc::clone(&stop);
        let thread = std::thread::spawn(move || accept_loop_tcp(listener, sender, thread_stop));

        // 参数个数超过上限：主实例读到协议错误后写 b'0' 应答，不投递参数。
        let mut stream = std::net::TcpStream::connect(address).expect("连接监听器");
        stream
            .write_all(&(MAX_FORWARD_ARGS + 1).to_le_bytes())
            .expect("写入异常请求");
        let mut ack = [0u8; 1];
        stream.read_exact(&mut ack).expect("读取应答");
        assert_eq!(ack[0], b'0', "协议错误应回答 b'0'");
        assert!(
            receiver.recv_timeout(Duration::from_millis(200)).is_err(),
            "协议错误不得投递参数"
        );

        stop.store(true, Ordering::SeqCst);
        thread.join().expect("监听线程应退出");
    }

    #[test]
    fn tcp_forward_fails_on_bad_ack() {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("绑定回环端口");
        let address = listener.local_addr().expect("读取本地地址");
        let thread = std::thread::spawn(move || {
            let (mut stream, _address) = listener.accept().expect("接受连接");
            let request = read_forward_request(&mut stream);
            assert!(request.is_ok(), "应先读到合法协议请求");
            stream.write_all(b"0").expect("写协议错误应答");
        });

        let error = forward_args_tcp(address, &["-x".to_string()]).expect_err("坏应答应失败");
        assert_eq!(error.kind(), std::io::ErrorKind::InvalidData);
        thread.join().expect("应答线程应退出");
    }

    #[test]
    fn tcp_forward_without_listener_fails() {
        // 先绑定再释放，得到一个当前无人监听的端口；转发失败 → 调用方允许多开。
        let probe = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).expect("探测空闲端口");
        let address = probe.local_addr().expect("读取本地地址");
        drop(probe);
        assert!(
            forward_args_tcp(address, &[]).is_err(),
            "没有监听器时转发必须失败而不是阻塞"
        );
    }
}
