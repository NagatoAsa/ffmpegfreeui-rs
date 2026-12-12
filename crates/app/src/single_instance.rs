//! 单实例（Unix domain socket）：第二次启动把参数转发给已运行实例并退出。
//!
//! 依据 Spec §7.7：socket 路径 `/tmp/ffmpegfreeui-rs-<uid>.sock`；转发失败（陈旧 socket、
//! 权限等）时清理后重试一次，仍失败则**允许多开**并记录警告，不阻塞启动。
//!
//! 协议（小端二进制，避免为几个参数引入序列化依赖）：
//! ```text
//! 请求：u32 参数个数 n，随后 n 个 (u32 字节长度, UTF-8 字节)
//! 应答：1 字节，b'1' = 已交给主实例，b'0' = 协议错误
//! ```
//! Unix 专有；非 Unix 平台返回 [`AcquireOutcome::Unavailable`]（允许多开）。

use std::path::{Path, PathBuf};

/// socket 文件名前缀（完整名 `ffmpegfreeui-rs-<uid>.sock`）。
pub const SOCKET_PREFIX: &str = "ffmpegfreeui-rs-";

/// 单次转发最多参数个数（防御异常输入）。
const MAX_FORWARD_ARGS: u32 = 4096;

/// 单个参数最大字节数（1 MiB，够放整条 ffmpeg 命令行）。
const MAX_ARG_BYTES: u32 = 1024 * 1024;

/// 连接/读取应答超时。
const FORWARD_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// 默认 socket 路径：`$FFMPEGFREEUI_RS_SOCKET_PATH` 覆盖，否则 `/tmp/ffmpegfreeui-rs-<uid>.sock`。
pub fn default_socket_path() -> PathBuf {
    if let Some(path) = std::env::var_os("FFMPEGFREEUI_RS_SOCKET_PATH") {
        if !path.is_empty() {
            return PathBuf::from(path);
        }
    }
    socket_path_for_uid(current_uid())
}

/// 按 uid 计算默认 socket 路径（便于单测）。
pub fn socket_path_for_uid(uid: u32) -> PathBuf {
    PathBuf::from("/tmp").join(format!("{SOCKET_PREFIX}{uid}.sock"))
}

/// 当前用户 uid（Linux 读 `/proc/self/status`；失败回退环境变量 `UID`/0）。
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

/// 首实例的监听器：后台线程 accept 连接、读取参数列表并放入 channel。
#[derive(Debug)]
pub struct SingleInstanceListener {
    path: PathBuf,
    receiver: crossbeam_channel::Receiver<Vec<String>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl SingleInstanceListener {
    /// 在指定路径绑定并启动监听线程；路径已存在且可连接时应使用 [`acquire`]。
    pub fn bind(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let listener = bind_listener(&path)?;
        let (sender, receiver) = crossbeam_channel::unbounded();
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let thread_stop = std::sync::Arc::clone(&stop);
        let thread = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-single-instance".to_string())
            .spawn(move || accept_loop(listener, sender, thread_stop))?;
        Ok(Self {
            path,
            receiver,
            stop,
            thread: Some(thread),
        })
    }

    /// 监听路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 收到的参数列表（每收到一次转发 = 一条消息）。
    pub fn receiver(&self) -> &crossbeam_channel::Receiver<Vec<String>> {
        &self.receiver
    }

    /// 非阻塞取一条转发的参数列表。
    #[allow(dead_code)] // 接口预留：调用方也可直接用 `receiver()`
    pub fn try_recv(&self) -> Option<Vec<String>> {
        self.receiver.try_recv().ok()
    }

    /// 停止监听并删除 socket 文件（`Drop` 也会调用，幂等）。
    pub fn shutdown(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

impl Drop for SingleInstanceListener {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// 单实例获取结果。
#[derive(Debug)]
pub enum AcquireOutcome {
    /// 本进程是首实例，监听器已启动。
    Primary(SingleInstanceListener),
    /// 已有实例在运行，参数已成功转发（调用方应退出）。
    Forwarded,
    /// 单实例不可用（socket 创建失败/权限问题等），允许多开。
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
/// 转发失败时视为陈旧 socket：删除文件后重试绑定一次；仍失败则返回
/// [`AcquireOutcome::Unavailable`]（允许多开，由调用方决定是否提示）。
pub fn acquire(path: &Path, args: &[String]) -> AcquireOutcome {
    match SingleInstanceListener::bind(path) {
        Ok(listener) => AcquireOutcome::Primary(listener),
        Err(error) if error.kind() == std::io::ErrorKind::AddrInUse => {
            match forward_args(path, args) {
                Ok(()) => AcquireOutcome::Forwarded,
                Err(forward_error) => {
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
    use std::io::{Read, Write};

    if args.len() > MAX_FORWARD_ARGS as usize {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "参数数量超过单实例转发上限",
        ));
    }
    let mut stream = std::os::unix::net::UnixStream::connect(path)?;
    stream.set_read_timeout(Some(FORWARD_TIMEOUT))?;
    stream.set_write_timeout(Some(FORWARD_TIMEOUT))?;
    stream.write_all(&(args.len() as u32).to_le_bytes())?;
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
        stream.write_all(&length.to_le_bytes())?;
        stream.write_all(bytes)?;
    }
    stream.flush()?;
    let mut ack = [0u8; 1];
    stream.read_exact(&mut ack)?;
    if ack[0] != b'1' {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "主实例未能接收转发参数",
        ));
    }
    Ok(())
}

/// 非 Unix 平台不提供单实例（返回错误由 [`acquire`] 转为允许多开）。
#[cfg(not(unix))]
pub fn forward_args(_path: &Path, _args: &[String]) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "当前平台未实现单实例转发",
    ))
}

/// 绑定 Unix socket 监听器。
#[cfg(unix)]
fn bind_listener(path: &Path) -> std::io::Result<std::os::unix::net::UnixListener> {
    let listener = std::os::unix::net::UnixListener::bind(path)?;
    listener.set_nonblocking(true)?;
    Ok(listener)
}

/// 非 Unix 平台：单实例不可用。
#[cfg(not(unix))]
fn bind_listener(_path: &Path) -> std::io::Result<()> {
    Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "当前平台未实现单实例监听",
    ))
}

/// accept 循环（非阻塞 + 停止标志，保证 `shutdown` 能及时返回）。
#[cfg(unix)]
fn accept_loop(
    listener: std::os::unix::net::UnixListener,
    sender: crossbeam_channel::Sender<Vec<String>>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    while !stop.load(std::sync::atomic::Ordering::SeqCst) {
        match listener.accept() {
            Ok((stream, _address)) => {
                let args = handle_connection(stream);
                let Ok(args) = args else {
                    continue;
                };
                if sender.send(args).is_err() {
                    break;
                }
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(error) => {
                eprintln!("[ffmpegfreeui-rs][警告] 单实例 socket 接受连接失败：{error}");
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }
}

/// 读取一条转发请求并写回应答。
#[cfg(unix)]
fn handle_connection(mut stream: std::os::unix::net::UnixStream) -> std::io::Result<Vec<String>> {
    use std::io::Write;

    stream.set_read_timeout(Some(FORWARD_TIMEOUT))?;
    stream.set_write_timeout(Some(FORWARD_TIMEOUT))?;
    let result = read_forward_request(&mut stream);
    let ack: u8 = if result.is_ok() { b'1' } else { b'0' };
    // 应答失败（对端已退出）不影响本进程。
    let _ = stream.write_all(&[ack]);
    result
}

/// 按协议读取参数列表。
#[cfg(unix)]
fn read_forward_request(
    stream: &mut std::os::unix::net::UnixStream,
) -> std::io::Result<Vec<String>> {
    use std::io::Read;

    let mut buffer = [0u8; 4];
    stream.read_exact(&mut buffer)?;
    let count = u32::from_le_bytes(buffer);
    if count > MAX_FORWARD_ARGS {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "转发参数数量异常",
        ));
    }
    let mut args = Vec::with_capacity(count as usize);
    for _ in 0..count {
        stream.read_exact(&mut buffer)?;
        let length = u32::from_le_bytes(buffer);
        if length > MAX_ARG_BYTES {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "转发参数长度异常",
            ));
        }
        let mut bytes = vec![0u8; length as usize];
        stream.read_exact(&mut bytes)?;
        args.push(String::from_utf8_lossy(&bytes).into_owned());
    }
    Ok(args)
}

/// 非 Unix 平台的占位 accept 循环（不会被调用，因为 bind 总是失败）。
#[cfg(not(unix))]
fn accept_loop(
    _listener: (),
    _sender: crossbeam_channel::Sender<Vec<String>>,
    _stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::path::PathBuf;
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
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("首实例应收到转发的参数");
        assert_eq!(received, args);
        // 直接调用 forward_args 同样可用。
        forward_args(&socket, &["-test".to_string()]).expect("直接转发应成功");
        assert_eq!(
            listener
                .receiver()
                .recv_timeout(std::time::Duration::from_secs(2))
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
