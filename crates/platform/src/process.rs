//! Unix 子进程运行器（Task 19）。
//!
//! 设计要点（Spec §7.4 / research `queue-engine.md` §2/§3/§9）：
//! - 启动时 `CommandExt::process_group(0)` 让子进程成为新进程组组长，之后
//!   暂停/恢复/终止都作用于整个进程组（`kill(-pgid, ...)`），连带 ffmpeg 的
//!   帧服务器等子进程一起控制；
//! - stdout / stderr 各一个读取线程，**同时按 `\r` 和 `\n` 切行**（ffmpeg 进度
//!   行用 `\r`），`String::from_utf8_lossy` 解码；超长行有界截断并标记；
//! - 暂停 `SIGSTOP`、恢复 `SIGCONT`；终止先 `SIGTERM`，宽限期内未退出再 `SIGKILL`；
//! - 进程退出后通过 `wait`/`try_wait` 收尸，`ChildHandle` 的 `Drop` 保证不留下僵尸；
//!   例外：[`ChildHandle::detach`] 后**放弃收尸与终止**（队列引擎 `ShutdownMode::Detach`
//!   语义），子进程若在宿主存活期间自行退出，可能短暂成为僵尸，直到宿主退出由 init 回收。

use std::io::BufRead;
use std::path::PathBuf;
use std::process::{Child, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// 单行最大字节数（超出部分丢弃并在事件里标记）；64 KiB 足够放 ffmpeg 元数据行。
pub const DEFAULT_MAX_LINE_LEN: usize = 64 * 1024;

/// 终止进程时的默认宽限期（SIGTERM → 等待 → SIGKILL）。
pub const DEFAULT_TERMINATE_GRACE: Duration = Duration::from_secs(2);

/// 读取线程等待管道可读的最长时间：超时后回到循环检查 [`ChildHandle::detach`] 停止标志。
const READER_POLL_TIMEOUT: Duration = Duration::from_millis(50);

/// `detach` 时 join 读取线程的最长时间；超时后放弃 join（线程会在下次检查时自行退出）。
const READER_JOIN_TIMEOUT: Duration = Duration::from_millis(500);

// ---------------------------------------------------------------------------
// 行读取器
// ---------------------------------------------------------------------------

/// 子进程输出的一行（或读取错误）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineEvent {
    /// 正常的一行（不含行分隔符）。
    Line(String),
    /// 超长行被截断：`text` 是保留的前缀，`dropped_bytes` 是被丢弃的字节数。
    Truncated {
        /// 截断后保留的文本（UTF-8 lossy）。
        text: String,
        /// 被丢弃的字节数。
        dropped_bytes: usize,
    },
    /// 读取错误（管道异常等）；收到后该流不会再有一行。
    Error(String),
}

impl LineEvent {
    /// 事件文本（错误事件返回错误消息）。
    pub fn text(&self) -> &str {
        match self {
            Self::Line(text) | Self::Truncated { text, .. } => text,
            Self::Error(message) => message,
        }
    }

    /// 是否为普通完整行。
    pub fn is_line(&self) -> bool {
        matches!(self, Self::Line(_))
    }
}

impl std::fmt::Display for LineEvent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.text())
    }
}

/// 按 `\r` / `\n`（CRLF 视为一个分隔符）切行的流式读取器。
///
/// 供读取线程使用，也可直接对 `Cursor` 等 `BufRead` 做单元测试。
#[derive(Debug)]
pub struct LineReader<R> {
    reader: R,
    buffer: Vec<u8>,
    dropped_bytes: usize,
    max_line_len: usize,
    /// 上一个分隔符是 `\r`，下一轮需要把紧跟的 `\n` 吞掉（CRLF）。
    pending_cr: bool,
    finished: bool,
}

impl<R: BufRead> LineReader<R> {
    /// 使用默认行上限（[`DEFAULT_MAX_LINE_LEN`]）。
    pub fn new(reader: R) -> Self {
        Self::with_max_line_len(reader, DEFAULT_MAX_LINE_LEN)
    }

    /// 指定单行字节上限。
    pub fn with_max_line_len(reader: R, max_line_len: usize) -> Self {
        Self {
            reader,
            buffer: Vec::with_capacity(256),
            dropped_bytes: 0,
            max_line_len,
            pending_cr: false,
            finished: false,
        }
    }

    /// 读取下一行；流结束时返回 `Ok(None)`。
    pub fn next_line(&mut self) -> std::io::Result<Option<LineEvent>> {
        loop {
            let mut consumed = 0usize;
            let mut hit_delimiter = false;
            let mut hit_eof = false;
            {
                let Self {
                    reader,
                    buffer,
                    dropped_bytes,
                    max_line_len,
                    pending_cr,
                    finished,
                } = self;
                if *finished {
                    break;
                }
                let data = reader.fill_buf()?;
                if data.is_empty() {
                    hit_eof = true;
                    *finished = true;
                } else {
                    let mut index = 0usize;
                    while index < data.len() {
                        let byte = data[index];
                        // CRLF：'\r' 之后紧跟的 '\n' 不额外产生空行。
                        if *pending_cr {
                            *pending_cr = false;
                            if byte == b'\n' {
                                index += 1;
                                continue;
                            }
                        }
                        if byte == b'\n' || byte == b'\r' {
                            *pending_cr = byte == b'\r';
                            hit_delimiter = true;
                            index += 1;
                            break;
                        }
                        if buffer.len() < *max_line_len {
                            buffer.push(byte);
                        } else {
                            *dropped_bytes += 1;
                        }
                        index += 1;
                    }
                    consumed = index;
                }
            }
            if hit_eof {
                break;
            }
            self.reader.consume(consumed);
            if hit_delimiter {
                return Ok(Some(self.take_event()));
            }
        }
        // EOF：没有行分隔符结尾的残留内容也要作为最后一行交出。
        if self.buffer.is_empty() && self.dropped_bytes == 0 {
            return Ok(None);
        }
        Ok(Some(self.take_event()))
    }

    fn take_event(&mut self) -> LineEvent {
        let bytes = std::mem::take(&mut self.buffer);
        let dropped_bytes = std::mem::take(&mut self.dropped_bytes);
        let text = String::from_utf8_lossy(&bytes).into_owned();
        if dropped_bytes > 0 {
            LineEvent::Truncated {
                text,
                dropped_bytes,
            }
        } else {
            LineEvent::Line(text)
        }
    }
}

// ---------------------------------------------------------------------------
// 启动规格 / 错误
// ---------------------------------------------------------------------------

/// 子进程启动规格。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnSpec {
    /// 可执行文件路径。
    pub program: PathBuf,
    /// 参数列表（已按目标平台规则切分好；执行时不再拼接字符串）。
    pub argv: Vec<String>,
    /// 工作目录（`None` 表示继承当前目录）。
    pub cwd: Option<PathBuf>,
    /// stdout 是否也承载进度行（队列使用 `-progress pipe:1` 时为 true）；
    /// 运行器本身不解析进度，只把该标记透传给调用方。
    pub extra_redirect_progress: bool,
}

impl SpawnSpec {
    /// 新建规格（stdin 固定为 null，避免 ffmpeg 等待交互输入）。
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            argv: Vec::new(),
            cwd: None,
            extra_redirect_progress: false,
        }
    }

    /// 追加一个参数。
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.argv.push(arg.into());
        self
    }

    /// 追加多个参数。
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.argv.extend(args.into_iter().map(Into::into));
        self
    }

    /// 设置工作目录。
    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// 标记 stdout 是否承载进度行。
    pub fn extra_redirect_progress(mut self, enabled: bool) -> Self {
        self.extra_redirect_progress = enabled;
        self
    }
}

/// 进程操作错误（消息为简体中文）。
#[derive(Debug, thiserror::Error)]
pub enum ProcessError {
    /// 启动失败（程序不存在/无执行权限等）。
    #[error("启动进程失败（程序：{program}）：{source}")]
    Spawn {
        /// 程序路径文本。
        program: String,
        /// 底层 IO 错误。
        #[source]
        source: std::io::Error,
    },
    /// 等待进程失败。
    #[error("等待进程 {pid} 失败：{source}")]
    Wait {
        /// 进程 pid。
        pid: u32,
        /// 底层 IO 错误。
        #[source]
        source: std::io::Error,
    },
    /// 进程已结束，无法执行该操作。
    #[error("进程 {pid} 已结束，无法{action}")]
    NotRunning {
        /// 进程 pid。
        pid: u32,
        /// 操作名（暂停/恢复/发送信号）。
        action: &'static str,
    },
    /// 信号发送失败。
    #[error("向进程组 {pgid} 发送 {signal} 失败：{source}")]
    Signal {
        /// 进程组 id。
        pgid: i32,
        /// 信号名。
        signal: &'static str,
        /// 底层 IO 错误。
        #[source]
        source: std::io::Error,
    },
    /// SIGTERM 宽限期后仍未退出且 SIGKILL 后等待超时。
    #[error("进程 {pid} 在宽限期内未退出，且 SIGKILL 后仍无法回收（可能存在无法杀死的子进程）")]
    KillTimeout {
        /// 进程 pid。
        pid: u32,
    },
}

// ---------------------------------------------------------------------------
// 运行器 / 子进程句柄
// ---------------------------------------------------------------------------

/// 子进程启动抽象（队列引擎可用 mock 实现做单测）。
pub trait ProcessRunner: Send + Sync {
    /// 启动子进程并接管其 stdout/stderr 读取。
    fn spawn(&self, spec: SpawnSpec) -> Result<ChildHandle, ProcessError>;
}

/// 真实系统进程运行器。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemProcessRunner;

impl ProcessRunner for SystemProcessRunner {
    fn spawn(&self, spec: SpawnSpec) -> Result<ChildHandle, ProcessError> {
        spawn_child(spec)
    }
}

impl SystemProcessRunner {
    /// 便捷构造。
    pub fn new() -> Self {
        Self
    }
}

/// 运行中的子进程句柄：进程组控制 + 双路输出接收 + 收尸。
///
/// 事件通道是无界的（读取线程始终排空管道，避免子进程因管道写满而阻塞）；
/// 「有界」约束落在单行长度上（超长截断并标记）。
#[derive(Debug)]
pub struct ChildHandle {
    child: Child,
    pid: u32,
    /// 进程组 id：`process_group(0)` 后等于子进程 pid。
    pgid: i32,
    start: Instant,
    stdout_rx: Option<Receiver<LineEvent>>,
    stderr_rx: Option<Receiver<LineEvent>>,
    extra_redirect_progress: bool,
    exited: Option<ExitStatus>,
    suspended: bool,
    /// 已 detach：`Drop` 不再终止进程组，读取线程已请求停止。
    detached: bool,
    /// 读取线程停止标志（stdout/stderr 共用；`detach` 置位）。
    reader_stop: Arc<AtomicBool>,
    /// stdout 读取线程（detach 时 join 有界）。
    stdout_thread: Option<JoinHandle<()>>,
    /// stderr 读取线程（detach 时 join 有界）。
    stderr_thread: Option<JoinHandle<()>>,
    /// Windows：Job Object 句柄（`KILL_ON_JOB_CLOSE`；用于终止整棵进程树）。
    ///
    /// 以 `usize` 保存（HANDLE 是裸指针，不满足 `Send`；内部仅作不透明句柄传递）。
    #[cfg(windows)]
    job: Option<usize>,
}

impl ChildHandle {
    /// 子进程 pid（也是进程组 id）。
    pub fn pid(&self) -> u32 {
        self.pid
    }

    /// 从启动到现在的时长（含暂停时间；调用方计时需自行扣除暂停时长）。
    pub fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }

    /// stdout 行事件通道。
    ///
    /// 若句柄被 [`ChildHandle::take_stdout_events`] 取走过所有权，此方法会 panic；
    /// 适配层应在取走后不再调用。
    pub fn stdout_lines(&self) -> &Receiver<LineEvent> {
        self.stdout_rx
            .as_ref()
            .expect("stdout 事件通道已被 take_stdout_events 取走")
    }

    /// stderr 行事件通道（ffmpeg 的进度/错误都在这里）。
    pub fn stderr_events(&self) -> &Receiver<LineEvent> {
        self.stderr_rx
            .as_ref()
            .expect("stderr 事件通道已被 take_stderr_events 取走")
    }

    /// 取走 stdout 事件通道的所有权（适配层用于类型转换/转发；只能取一次）。
    pub fn take_stdout_events(&mut self) -> Option<Receiver<LineEvent>> {
        self.stdout_rx.take()
    }

    /// 取走 stderr 事件通道的所有权（只能取一次）。
    pub fn take_stderr_events(&mut self) -> Option<Receiver<LineEvent>> {
        self.stderr_rx.take()
    }

    /// stdout 是否承载进度行（来自 [`SpawnSpec::extra_redirect_progress`]）。
    pub fn extra_redirect_progress(&self) -> bool {
        self.extra_redirect_progress
    }

    /// 非阻塞等待：进程已结束返回 `Some(状态)`，仍在运行返回 `None`。
    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>, ProcessError> {
        if let Some(status) = self.exited {
            return Ok(Some(status));
        }
        let status = self.child.try_wait().map_err(|source| ProcessError::Wait {
            pid: self.pid,
            source,
        })?;
        if status.is_some() {
            self.exited = status;
            self.suspended = false;
        }
        Ok(status)
    }

    /// 阻塞等待进程结束（会回收僵尸进程）。
    pub fn wait(&mut self) -> Result<ExitStatus, ProcessError> {
        if let Some(status) = self.exited {
            return Ok(status);
        }
        let status = self.child.wait().map_err(|source| ProcessError::Wait {
            pid: self.pid,
            source,
        })?;
        self.exited = Some(status);
        self.suspended = false;
        Ok(status)
    }

    /// 限时等待：超时返回 `None`，进程结束返回 `Some(状态)`。
    pub fn wait_timeout(&mut self, timeout: Duration) -> Result<Option<ExitStatus>, ProcessError> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(status) = self.try_wait()? {
                return Ok(Some(status));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    /// 进程是否仍在运行。
    pub fn is_running(&mut self) -> bool {
        matches!(self.try_wait(), Ok(None))
    }

    /// 是否处于暂停状态（本句柄发出过 SIGSTOP 且未恢复/未退出）。
    pub fn is_suspended(&self) -> bool {
        self.suspended
    }

    /// 是否已 detach（放弃控制；`Drop` 不会终止进程）。
    pub fn is_detached(&self) -> bool {
        self.detached
    }

    /// 放弃对子进程的控制（队列引擎 `ShutdownMode::Detach` 用）：
    ///
    /// - 请求 stdout/stderr 读取线程停止并**有界 join**（读端随线程结束关闭）；
    /// - 不发送任何信号（不 `killpg`）、不 `wait`/收尸，进程组保持、子进程继续运行；
    /// - 标记 `detached`，使后续 `Drop` 不再调用 [`ChildHandle::terminate_tree`]。
    ///
    /// 事件通道保持有效但不再产生新事件（读取线程退出后发送端断开）。
    ///
    /// 最坏耗时：两个读取线程各最多 join [`READER_JOIN_TIMEOUT`]（500ms），即 ≤1s；
    /// adapter 层再 join 两个转发线程（各 500ms），Detach 单任务最坏约 2s（正常 <60ms）。
    /// 若 `set_nonblocking` 失败导致线程阻塞在 `read`，join 会按超时放弃、不保证 2s 内返回。
    pub fn detach(&mut self) {
        if self.detached {
            return;
        }
        self.detached = true;
        // Windows：Job 带 KILL_ON_JOB_CLOSE；detach 时故意泄漏句柄，子进程继续运行。
        #[cfg(windows)]
        if let Some(job) = self.job.take() {
            std::mem::forget(job);
        }
        self.reader_stop.store(true, Ordering::SeqCst);
        for thread in [self.stdout_thread.take(), self.stderr_thread.take()]
            .into_iter()
            .flatten()
        {
            join_thread_quietly(thread, READER_JOIN_TIMEOUT);
        }
    }

    /// 暂停整个进程组（Unix `SIGSTOP`；Windows 用 `NtSuspendProcess`）。
    pub fn suspend(&mut self) -> Result<(), ProcessError> {
        if self.try_wait()?.is_some() {
            return Err(ProcessError::NotRunning {
                pid: self.pid,
                action: "暂停",
            });
        }
        #[cfg(unix)]
        send_group_signal(self.pgid, GroupSignal::Stop)?;
        #[cfg(windows)]
        win::suspend(self.pid)?;
        self.suspended = true;
        Ok(())
    }

    /// 恢复整个进程组（Unix `SIGCONT`；Windows 用 `NtResumeProcess`）。
    pub fn resume(&mut self) -> Result<(), ProcessError> {
        if self.try_wait()?.is_some() {
            return Err(ProcessError::NotRunning {
                pid: self.pid,
                action: "恢复",
            });
        }
        #[cfg(unix)]
        send_group_signal(self.pgid, GroupSignal::Continue)?;
        #[cfg(windows)]
        win::resume(self.pid)?;
        self.suspended = false;
        Ok(())
    }

    /// 终止整个进程树（Unix：进程组 `SIGTERM`→`SIGKILL`；Windows：Job Object 终止）。
    pub fn terminate_tree(&mut self, grace: Duration) -> Result<(), ProcessError> {
        if self.try_wait()?.is_some() {
            return Ok(());
        }
        #[cfg(unix)]
        {
            // 若被暂停，先 SIGCONT 让 SIGTERM 能被处理（部分实现会先处理挂起的信号）。
            if self.suspended {
                let _ = send_group_signal(self.pgid, GroupSignal::Continue);
                self.suspended = false;
            }
            // SIGTERM 失败通常是进程恰好已退出；继续轮询即可。
            let _ = send_group_signal(self.pgid, GroupSignal::Terminate);
            if self.wait_until(grace)? {
                return Ok(());
            }
            let _ = send_group_signal(self.pgid, GroupSignal::Kill);
            if self.wait_until(Duration::from_secs(2))? {
                return Ok(());
            }
            Err(ProcessError::KillTimeout { pid: self.pid })
        }
        #[cfg(windows)]
        {
            let _ = grace;
            self.suspended = false;
            match self.job {
                Some(job) => win::terminate_job(job),
                // Job 创建失败时退化为只终止单一进程。
                None => {
                    let _ = self.child.kill();
                }
            }
            if self.wait_until(Duration::from_secs(2))? {
                return Ok(());
            }
            Err(ProcessError::KillTimeout { pid: self.pid })
        }
    }

    /// 轮询等待进程退出；返回是否在超时前退出。
    fn wait_until(&mut self, timeout: Duration) -> Result<bool, ProcessError> {
        let deadline = Instant::now() + timeout;
        loop {
            if self.try_wait()?.is_some() {
                return Ok(true);
            }
            if Instant::now() >= deadline {
                return Ok(false);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl Drop for ChildHandle {
    fn drop(&mut self) {
        // 防止僵尸：句柄释放时仍未退出 → 强杀进程组并收尸。
        // detach 后：不再终止/收尸（进程组与子进程由调用方/系统接管）。
        if self.exited.is_none() && !self.detached {
            let _ = self.terminate_tree(Duration::from_millis(300));
        }
        #[cfg(windows)]
        if let Some(job) = self.job.take() {
            // detach 时 Job 句柄已在 `detach()` 中泄漏，保证子进程继续运行。
            win::close_job(job);
        }
    }
}

/// 有界 join 线程：超时后放弃 join（线程会在下次 stop 检查/管道 EOF 时自行退出）。
fn join_thread_quietly(thread: JoinHandle<()>, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while !thread.is_finished() {
        if Instant::now() >= deadline {
            return;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    let _ = thread.join();
}

// ---------------------------------------------------------------------------
// 平台实现
// ---------------------------------------------------------------------------

/// SIGSTOP/SIGCONT/SIGTERM/SIGKILL 的抽象（便于阅读日志）。
#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GroupSignal {
    Stop,
    Continue,
    Terminate,
    Kill,
}

#[cfg(unix)]
impl GroupSignal {
    fn number(self) -> libc::c_int {
        match self {
            Self::Stop => libc::SIGSTOP,
            Self::Continue => libc::SIGCONT,
            Self::Terminate => libc::SIGTERM,
            Self::Kill => libc::SIGKILL,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Self::Stop => "SIGSTOP",
            Self::Continue => "SIGCONT",
            Self::Terminate => "SIGTERM",
            Self::Kill => "SIGKILL",
        }
    }
}

/// 向整个进程组发送信号（`kill(-pgid, sig)`）。
#[cfg(unix)]
fn send_group_signal(pgid: i32, signal: GroupSignal) -> Result<(), ProcessError> {
    // SAFETY: kill(2) 是异步信号安全系统调用；pid 取负表示向进程组发送，参数均为普通整数。
    let result = unsafe { libc::kill(-pgid, signal.number()) };
    if result == 0 {
        return Ok(());
    }
    let source = std::io::Error::last_os_error();
    if source.raw_os_error() == Some(libc::ESRCH) {
        Err(ProcessError::NotRunning {
            pid: pgid.unsigned_abs(),
            action: match signal {
                GroupSignal::Stop => "暂停",
                GroupSignal::Continue => "恢复",
                GroupSignal::Terminate | GroupSignal::Kill => "终止",
            },
        })
    } else {
        Err(ProcessError::Signal {
            pgid,
            signal: signal.name(),
            source,
        })
    }
}

/// 启动真实子进程（Unix：独立进程组）。
#[cfg(unix)]
fn spawn_child(spec: SpawnSpec) -> Result<ChildHandle, ProcessError> {
    use std::os::unix::process::CommandExt;

    let program_display = spec.program.to_string_lossy().into_owned();
    let mut command = crate::command::new(&spec.program);
    command
        .args(&spec.argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }
    // 新进程组：pid == pgid，之后对 -pgid 发送信号即可控制整棵进程树。
    command.process_group(0);
    let mut child = command.spawn().map_err(|source| ProcessError::Spawn {
        program: program_display,
        source,
    })?;
    let pid = child.id();
    let reader_stop = Arc::new(AtomicBool::new(false));
    let (stdout_rx, stdout_thread) =
        spawn_reader(child.stdout.take(), "stdout", Arc::clone(&reader_stop));
    let (stderr_rx, stderr_thread) =
        spawn_reader(child.stderr.take(), "stderr", Arc::clone(&reader_stop));
    Ok(ChildHandle {
        child,
        pid,
        pgid: pid as i32,
        start: Instant::now(),
        stdout_rx: Some(stdout_rx),
        stderr_rx: Some(stderr_rx),
        extra_redirect_progress: spec.extra_redirect_progress,
        exited: None,
        suspended: false,
        detached: false,
        reader_stop,
        stdout_thread,
        stderr_thread,
    })
}

/// 启动一个读取线程，把管道内容切行后写入 channel。
///
/// Unix 下把读端设为 `O_NONBLOCK` 并用 `poll` 等待可读（带超时），
/// 这样 [`ChildHandle::detach`] 可以置停止标志让线程**在无输出时也能退出**，
/// 而不是阻塞在 `read` 上（进程可能一直安静运行，如 `sleep`）。
#[cfg(unix)]
fn spawn_reader<R>(
    pipe: Option<R>,
    stream: &'static str,
    stop: Arc<AtomicBool>,
) -> (Receiver<LineEvent>, Option<JoinHandle<()>>)
where
    R: std::io::Read + std::os::fd::AsRawFd + Send + 'static,
{
    let (sender, receiver) = std::sync::mpsc::channel();
    let Some(pipe) = pipe else {
        return (receiver, None);
    };
    let fd = std::os::fd::AsRawFd::as_raw_fd(&pipe);
    if let Err(error) = set_nonblocking(fd) {
        // 降级：管道仍可读，但读取线程可能阻塞在 read 上（安静子进程不会自行退出）；
        // [`ChildHandle::detach`] 因此可能 join 超时（放弃 join，线程随子进程输出/EOF 退出）。
        eprintln!(
            "[ffmpegfreeui-rs] 警告：无法设置 {stream} 管道非阻塞：{error}；detach 可能等待读取线程超时"
        );
    }
    let thread_name = format!("ffmpegfreeui-rs-{stream}-reader");
    let spawned = std::thread::Builder::new()
        .name(thread_name)
        .spawn(move || {
            let mut reader = LineReader::new(std::io::BufReader::new(pipe));
            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                match reader.next_line() {
                    Ok(Some(event)) => {
                        if sender.send(event).is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    // 非阻塞管道暂无数据：poll 等待可读（超时后回到循环检查 stop）。
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        let _ = wait_readable(fd, READER_POLL_TIMEOUT);
                    }
                    Err(error) => {
                        let _ = sender.send(LineEvent::Error(error.to_string()));
                        break;
                    }
                }
            }
        });
    match spawned {
        Ok(thread) => (receiver, Some(thread)),
        Err(error) => {
            // 线程创建失败：通道直接断开，调用方会看到 Disconnected。
            eprintln!("[ffmpegfreeui-rs] 警告：无法创建 {stream} 读取线程：{error}");
            (receiver, None)
        }
    }
}

/// 把管道读端设为非阻塞（读取循环用 poll 控制等待）。
#[cfg(unix)]
fn set_nonblocking(fd: std::os::fd::RawFd) -> std::io::Result<()> {
    // SAFETY: fcntl 对普通 fd 的操作是线程安全的；失败时用 errno 构造错误。
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: 同上；O_NONBLOCK 是合法文件状态标志。
    if unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

/// 等待管道可读（`poll`，带超时）；返回是否可读。
#[cfg(unix)]
fn wait_readable(fd: std::os::fd::RawFd, timeout: Duration) -> bool {
    let mut poll_fd = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    let timeout_ms = timeout.as_millis().min(i32::MAX as u128) as libc::c_int;
    loop {
        // SAFETY: pollfd 为单元素有效数组，超时为毫秒整数。
        let result = unsafe { libc::poll(&mut poll_fd, 1, timeout_ms) };
        if result < 0 {
            if std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR) {
                continue;
            }
            return false;
        }
        return result > 0;
    }
}

/// 启动真实子进程（Windows：Job Object 进程树 + 隐藏控制台窗口）。
#[cfg(windows)]
fn spawn_child(spec: SpawnSpec) -> Result<ChildHandle, ProcessError> {
    use std::os::windows::io::AsRawHandle;

    let program_display = spec.program.to_string_lossy().into_owned();
    let mut command = crate::command::new(&spec.program);
    command
        .args(&spec.argv)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(cwd) = &spec.cwd {
        command.current_dir(cwd);
    }
    let mut child = command.spawn().map_err(|source| ProcessError::Spawn {
        program: program_display,
        source,
    })?;
    let pid = child.id();
    // Job Object：KILL_ON_JOB_CLOSE，终止时连带整棵进程树（帧服务器子进程等）。
    let job = win::create_job();
    if let Some(job) = job {
        let _ = win::assign_process(child.as_raw_handle() as _, job);
    }
    let job = job.map(|handle| handle as usize);
    let reader_stop = Arc::new(AtomicBool::new(false));
    let (stdout_rx, stdout_thread) =
        spawn_reader(child.stdout.take(), "stdout", Arc::clone(&reader_stop));
    let (stderr_rx, stderr_thread) =
        spawn_reader(child.stderr.take(), "stderr", Arc::clone(&reader_stop));
    Ok(ChildHandle {
        child,
        pid,
        pgid: pid as i32,
        start: Instant::now(),
        stdout_rx: Some(stdout_rx),
        stderr_rx: Some(stderr_rx),
        extra_redirect_progress: spec.extra_redirect_progress,
        exited: None,
        suspended: false,
        detached: false,
        reader_stop,
        stdout_thread,
        stderr_thread,
        job,
    })
}

/// Windows 读取线程：阻塞读（无非阻塞 poll）；detach 时线程可能等待 EOF 后退出。
#[cfg(windows)]
fn spawn_reader<R>(
    pipe: Option<R>,
    stream: &'static str,
    stop: Arc<AtomicBool>,
) -> (Receiver<LineEvent>, Option<JoinHandle<()>>)
where
    R: std::io::Read + Send + 'static,
{
    let (sender, receiver) = std::sync::mpsc::channel();
    let Some(pipe) = pipe else {
        return (receiver, None);
    };
    let thread_name = format!("ffmpegfreeui-rs-{stream}-reader");
    let spawned = std::thread::Builder::new()
        .name(thread_name)
        .spawn(move || {
            let mut reader = LineReader::new(std::io::BufReader::new(pipe));
            loop {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                match reader.next_line() {
                    Ok(Some(event)) => {
                        if sender.send(event).is_err() {
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(error) => {
                        let _ = sender.send(LineEvent::Error(error.to_string()));
                        break;
                    }
                }
            }
        });
    match spawned {
        Ok(thread) => (receiver, Some(thread)),
        Err(error) => {
            eprintln!("[ffmpegfreeui-rs] 警告：无法创建 {stream} 读取线程：{error}");
            (receiver, None)
        }
    }
}

/// Windows 进程控制（Job Object + ntdll 挂起/恢复）的最小封装。
#[cfg(windows)]
mod win {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
        SetInformationJobObject, TerminateJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
    };
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SUSPEND_RESUME};

    #[link(name = "ntdll")]
    extern "system" {
        fn NtSuspendProcess(process: HANDLE) -> i32;
        fn NtResumeProcess(process: HANDLE) -> i32;
    }

    /// 创建 `KILL_ON_JOB_CLOSE` 的 Job（失败时返回 `None`，退化为单进程控制）。
    pub(super) fn create_job() -> Option<HANDLE> {
        // SAFETY: 标准 Win32 调用；传入空属性/空名称。
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                let _ = CloseHandle(job);
                return None;
            }
            Some(job)
        }
    }

    pub(super) fn assign_process(process: HANDLE, job: HANDLE) -> bool {
        // SAFETY: 两个句柄由调用方保证有效。
        unsafe { AssignProcessToJobObject(job, process) != 0 }
    }

    pub(super) fn terminate_job(job: usize) {
        // SAFETY: job 句柄由 ChildHandle 持有（`usize` 为不透明句柄值）。
        unsafe {
            let _ = TerminateJobObject(job as HANDLE, 1);
        }
    }

    pub(super) fn close_job(job: usize) {
        // SAFETY: 关闭本进程持有的句柄。
        unsafe {
            let _ = CloseHandle(job as HANDLE);
        }
    }

    fn open_for_suspend(pid: u32, action: &'static str) -> Result<HANDLE, super::ProcessError> {
        // SAFETY: 标准 Win32 调用。
        let handle = unsafe { OpenProcess(PROCESS_SUSPEND_RESUME, 0, pid) };
        if handle.is_null() {
            return Err(super::ProcessError::Signal {
                pgid: pid as i32,
                signal: action,
                source: std::io::Error::last_os_error(),
            });
        }
        Ok(handle)
    }

    pub(super) fn suspend(pid: u32) -> Result<(), super::ProcessError> {
        let handle = open_for_suspend(pid, "NtSuspendProcess")?;
        // SAFETY: handle 有效；NtSuspendProcess 返回 NTSTATUS。
        let status = unsafe { NtSuspendProcess(handle) };
        // SAFETY: 关闭临时句柄。
        unsafe {
            let _ = CloseHandle(handle);
        }
        if status < 0 {
            return Err(super::ProcessError::Signal {
                pgid: pid as i32,
                signal: "NtSuspendProcess",
                source: std::io::Error::other(format!("NTSTATUS={status:#x}")),
            });
        }
        Ok(())
    }

    pub(super) fn resume(pid: u32) -> Result<(), super::ProcessError> {
        let handle = open_for_suspend(pid, "NtResumeProcess")?;
        // SAFETY: handle 有效；NtResumeProcess 返回 NTSTATUS。
        let status = unsafe { NtResumeProcess(handle) };
        // SAFETY: 关闭临时句柄。
        unsafe {
            let _ = CloseHandle(handle);
        }
        if status < 0 {
            return Err(super::ProcessError::Signal {
                pgid: pid as i32,
                signal: "NtResumeProcess",
                source: std::io::Error::other(format!("NTSTATUS={status:#x}")),
            });
        }
        Ok(())
    }
}

/// Windows：原生终止进程及其后代（替代 `taskkill /T /F`，不启动控制台窗口）。
///
/// 先对进程快照做父子索引，收集全部后代后从叶子向根 `TerminateProcess`；
/// 只用于本进程自己启动的短生命周期工具进程（ffprobe/ffmpeg 工具宿主）。
#[cfg(windows)]
pub fn terminate_process_tree(pid: u32) {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, TerminateProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    };

    // SAFETY: 标准 Toolhelp 快照调用；失败时返回 INVALID_HANDLE_VALUE。
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return;
    }
    let mut entry = PROCESSENTRY32W {
        dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    let mut parents = Vec::new();
    // SAFETY: snapshot 有效、entry 可写且 dwSize 已设置。
    if unsafe { Process32FirstW(snapshot, &mut entry) } != 0 {
        loop {
            parents.push((entry.th32ProcessID, entry.th32ParentProcessID));
            // SAFETY: 同上；枚举结束时返回 0。
            if unsafe { Process32NextW(snapshot, &mut entry) } == 0 {
                break;
            }
        }
    }
    // SAFETY: 关闭本函数持有的快照句柄。
    unsafe {
        let _ = CloseHandle(snapshot);
    }

    // 收集 pid 的全部后代（快照里的父子关系）。
    let mut targets = vec![pid];
    let mut index = 0;
    while index < targets.len() {
        let parent = targets[index];
        index += 1;
        for (child, child_parent) in &parents {
            if *child_parent == parent && !targets.contains(child) {
                targets.push(*child);
            }
        }
    }

    // 从叶子向根终止，避免父进程先退出导致子进程成为孤儿。
    for target in targets.iter().rev() {
        // SAFETY: 标准 Win32 调用；失败（进程已退出/无权限）时忽略。
        let handle = unsafe {
            OpenProcess(
                PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                *target,
            )
        };
        if handle.is_null() {
            continue;
        }
        // SAFETY: handle 有效且本函数独占；终止后关闭。
        unsafe {
            let _ = TerminateProcess(handle, 1);
            let _ = CloseHandle(handle);
        }
    }
}

// ---------------------------------------------------------------------------
// 单元测试
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn lines_of(input: &[u8]) -> Vec<String> {
        let mut reader = LineReader::new(Cursor::new(input.to_vec()));
        let mut lines = Vec::new();
        while let Some(event) = reader.next_line().unwrap() {
            lines.push(event.text().to_string());
        }
        lines
    }

    #[test]
    fn splits_cr_lf_crlf() {
        assert_eq!(lines_of(b"a\rb\nc\r\n"), vec!["a", "b", "c"]);
        assert_eq!(lines_of(b"x\r\ny\n\nz"), vec!["x", "y", "", "z"]);
        assert_eq!(lines_of(b""), Vec::<String>::new());
        assert_eq!(lines_of(b"\n"), vec![""]);
    }

    #[test]
    fn truncation_marks_dropped_bytes() {
        let mut reader = LineReader::with_max_line_len(Cursor::new(b"123456789\n".to_vec()), 3);
        assert_eq!(
            reader.next_line().unwrap().unwrap(),
            LineEvent::Truncated {
                text: "123".to_string(),
                dropped_bytes: 6
            }
        );
    }

    #[test]
    fn spec_builder_works() {
        let spec = SpawnSpec::new("/usr/bin/ffmpeg")
            .args(["-hide_banner", "-y"])
            .arg("-i")
            .arg("in.mkv")
            .cwd("/tmp")
            .extra_redirect_progress(true);
        assert_eq!(
            spec.argv,
            vec!["-hide_banner", "-y", "-i", "in.mkv"]
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>()
        );
        assert_eq!(spec.cwd.as_deref(), Some(std::path::Path::new("/tmp")));
        assert!(spec.extra_redirect_progress);
    }

    #[test]
    fn demo_runner_is_send_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<SystemProcessRunner>();
        assert_send_sync::<SpawnSpec>();
    }
}
