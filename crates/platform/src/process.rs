//! Unix 子进程运行器。
//!
//! 设计要点（§2/§3/§9）：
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
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Receiver;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use ffmpegfreeui_rs_core::queue::{ProcessControl, ProcessSignal};

/// 单行最大字节数（超出部分丢弃并在事件里标记）；64 KiB 足够放 ffmpeg 元数据行。
pub const DEFAULT_MAX_LINE_LEN: usize = 64 * 1024;

/// 终止进程时的默认宽限期（SIGTERM → 等待 → SIGKILL）。
pub const DEFAULT_TERMINATE_GRACE: Duration = Duration::from_secs(2);

/// 读取线程等待管道可读的最长时间：超时后回到循环检查 [`ChildHandle::detach`] 停止标志。
///
/// 仅 Unix 读取循环使用：Windows 读取线程是阻塞读，没有 poll 超时概念。
#[cfg(unix)]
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
    ///
    /// 仅 Unix 的进程组信号（`kill(-pgid, ...)`）使用；Windows 用 Job Object +
    /// 进程树枚举，不存在进程组语义。
    #[cfg(unix)]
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
        // Windows：Job 带 KILL_ON_JOB_CLOSE。仅泄漏句柄不够——宿主进程退出时 OS 关闭全部
        // 句柄，Job 随之销毁并**连带终止整个子树**，与 Unix Detach（进程组保持）语义不符。
        // 因此先清除该限制再关闭句柄，让子进程树在宿主退出后继续运行（断开态恢复的前提）；
        // 取消失败时保留泄漏句柄（退化为原行为：退出时子树被终止）。
        #[cfg(windows)]
        if let Some(job) = self.job.take()
            && !win::detach_job(job)
        {
            eprintln!(
                "[ffmpegfreeui-rs][警告] 解除 Job 的 KILL_ON_JOB_CLOSE 失败，宿主退出时子进程可能被终止"
            );
        }
        self.reader_stop.store(true, Ordering::SeqCst);
        for thread in [self.stdout_thread.take(), self.stderr_thread.take()]
            .into_iter()
            .flatten()
        {
            join_thread_quietly(thread, READER_JOIN_TIMEOUT);
        }
    }

    /// 把子进程**及其后代**绑定到指定逻辑核（3FUI `Process.ProcessorAffinity`）。
    ///
    /// Windows 实现：Job 级亲和（`JOB_OBJECT_LIMIT_AFFINITY`，覆盖包装器派生出的真实
    /// 编码器）、逐进程 `SetProcessAffinityMask` 兜底、`GetProcessAffinityMask` 回读校验。
    /// 只有「至少一个存活进程回读成功且所有可读存活进程的掩码与期望一致」才返回成功；
    /// 全不可读、超集或子集都返回带原因的错误（由引擎写任务日志 + stderr，不允许静默）。
    /// 回读不一致时重试约 1.5s（包装器派生有时序）。
    ///
    /// Linux：`sched_setaffinity`（子进程 fork 时继承）+ `sched_getaffinity` 回读。
    ///
    /// 返回实际生效的处理器掩码（bit n = 逻辑核 n）。
    pub fn set_affinity(
        &mut self,
        cores: &[u32],
    ) -> Result<u64, ffmpegfreeui_rs_core::queue::ProcessAffinityError> {
        #[cfg(windows)]
        {
            win::set_tree_affinity(self.pid, self.job, cores)
        }
        #[cfg(unix)]
        {
            set_process_affinity(self.pid, cores)
        }
        #[cfg(all(not(windows), not(unix)))]
        {
            let _ = cores;
            Err(ffmpegfreeui_rs_core::queue::ProcessAffinityError::Other(
                "当前平台不支持设置处理器核心".to_owned(),
            ))
        }
    }

    /// 暂停整个进程组（Unix `SIGSTOP`；Windows 挂起整棵进程树的所有线程）。
    ///
    /// Windows 上子进程常是**包装器**（例如 scoop shim → 真正的 ffmpeg），只挂起根进程
    /// 不会冻结真正的编码进程；因此这里与断开任务路径一致，按进程树整体挂起。
    pub fn suspend(&mut self) -> Result<(), ProcessError> {
        if self.try_wait()?.is_some() {
            return Err(ProcessError::NotRunning {
                pid: self.pid,
                action: "暂停",
            });
        }
        // 幂等：已暂停时直接成功，避免对已挂起线程再次 SuspendThread（挂起计数叠加后
        // 一次恢复无法解冻）。Windows 的整树回滚保证失败时 suspended 仍为 false。
        if self.suspended {
            return Ok(());
        }
        #[cfg(unix)]
        send_group_signal(self.pgid, GroupSignal::Stop)?;
        #[cfg(windows)]
        win::suspend_tree(self.pid)?;
        self.suspended = true;
        Ok(())
    }

    /// 恢复整个进程组（Unix `SIGCONT`；Windows 恢复整棵进程树的所有线程）。
    pub fn resume(&mut self) -> Result<(), ProcessError> {
        if self.try_wait()?.is_some() {
            return Err(ProcessError::NotRunning {
                pid: self.pid,
                action: "恢复",
            });
        }
        // 幂等：未暂停时没有可恢复的挂起计数。
        if !self.suspended {
            return Ok(());
        }
        #[cfg(unix)]
        send_group_signal(self.pgid, GroupSignal::Continue)?;
        #[cfg(windows)]
        win::resume_tree(self.pid)?;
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
            // Job 路径负责连带终止；Job 缺失/分配失败时 TerminateJobObject 是空操作，
            // 因此两种路径都补一次按进程树的原生终止（叶子→根），避免「停不掉」。
            // 顺序：先按树终止（父进程还活着时子进程仍能被枚举到），再补杀根进程。
            if let Some(job) = self.job {
                win::terminate_job(job);
            }
            terminate_process_tree(self.pid);
            let _ = self.child.kill();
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
            // Windows 兜底：`terminate_tree` 返回错误（Job 为空操作 + 轮询超时）时，
            // 再按进程树补杀一次，避免句柄释放后进程继续写输出。
            #[cfg(windows)]
            terminate_process_tree(self.pid);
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

/// 把进程绑定到指定逻辑核（Linux `sched_setaffinity`），并回读校验。
///
/// 子进程 fork 时继承亲和性，因此只需要绑定根进程；回读用 `sched_getaffinity`
/// 确认掩码确实生效（不生效则返回错误，由引擎写任务日志 + stderr）。
#[cfg(target_os = "linux")]
fn set_process_affinity(
    pid: u32,
    cores: &[u32],
) -> Result<u64, ffmpegfreeui_rs_core::queue::ProcessAffinityError> {
    use ffmpegfreeui_rs_core::queue::ProcessAffinityError;

    if pid == 0 {
        return Err(ProcessAffinityError::Other("进程 id 为 0".to_owned()));
    }
    if cores.is_empty() {
        return Err(ProcessAffinityError::Other("处理器核心列表为空".to_owned()));
    }
    // SAFETY: cpu_set_t 是 POD 结构；CPU_ZERO/CPU_SET 只在栈上写 CPU 位图。
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_ZERO(&mut set);
        let mut mask: u64 = 0;
        for core in cores {
            if *core as usize >= libc::CPU_SETSIZE as usize {
                return Err(ProcessAffinityError::Other(format!(
                    "处理器核心序号越界：{core}（上限 {}）",
                    libc::CPU_SETSIZE - 1
                )));
            }
            libc::CPU_SET(*core as usize, &mut set);
            if *core < 64 {
                mask |= 1u64 << core;
            }
        }
        let size = std::mem::size_of::<libc::cpu_set_t>();
        if libc::sched_setaffinity(pid as libc::pid_t, size, &set) != 0 {
            let error = std::io::Error::last_os_error();
            return Err(if error.raw_os_error() == Some(libc::ESRCH) {
                ProcessAffinityError::ProcessGone
            } else {
                ProcessAffinityError::Other(format!("sched_setaffinity 失败：{error}"))
            });
        }
        // 回读校验：实际掩码不得超出目标集合。
        let mut actual: libc::cpu_set_t = std::mem::zeroed();
        if libc::sched_getaffinity(pid as libc::pid_t, size, &mut actual) == 0 {
            for core in 0..libc::CPU_SETSIZE {
                if libc::CPU_ISSET(core as usize, &actual)
                    && (core as u32) < 64
                    && mask & (1u64 << core) == 0
                {
                    return Err(ProcessAffinityError::Other(format!(
                        "亲和性未完全生效：逻辑核 {core} 仍在允许集合内（期望掩码 {mask:#x}）"
                    )));
                }
            }
        }
        Ok(mask)
    }
}

/// 非 Linux 的 Unix（macOS/BSD）：无 `sched_setaffinity`，按平台不支持处理。
#[cfg(all(unix, not(target_os = "linux")))]
fn set_process_affinity(
    _pid: u32,
    _cores: &[u32],
) -> Result<u64, ffmpegfreeui_rs_core::queue::ProcessAffinityError> {
    Err(ffmpegfreeui_rs_core::queue::ProcessAffinityError::Other(
        "当前平台不支持设置处理器核心".to_owned(),
    ))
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
        #[cfg(unix)]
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
    //
    // 分配失败时必须丢弃 Job（置 `None`）而不是保留空 Job：
    // 子进程不在 Job 内时 `TerminateJobObject` 是空操作，保留句柄会让
    // [`ChildHandle::terminate_tree`] 误以为「已终止整棵树」→ 轮询超时 → 进程泄漏。
    let job = match win::create_job() {
        Some(job) => {
            if win::assign_process(child.as_raw_handle() as _, job) {
                Some(job as usize)
            } else {
                let error = std::io::Error::last_os_error();
                eprintln!(
                    "[ffmpegfreeui-rs][警告] 无法把子进程（pid={pid}）加入 Job Object：{error}；\
                     退化为单进程控制（停止/退出会额外按进程树补杀）"
                );
                win::close_job(job as usize);
                None
            }
        }
        None => None,
    };
    let reader_stop = Arc::new(AtomicBool::new(false));
    let (stdout_rx, stdout_thread) =
        spawn_reader(child.stdout.take(), "stdout", Arc::clone(&reader_stop));
    let (stderr_rx, stderr_thread) =
        spawn_reader(child.stderr.take(), "stderr", Arc::clone(&reader_stop));
    Ok(ChildHandle {
        child,
        pid,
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

/// Windows 进程控制（Job Object + 按线程挂起/恢复）的最小封装。
#[cfg(windows)]
mod win {
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::System::JobObjects::{
        AssignProcessToJobObject, CreateJobObjectW, JOB_OBJECT_LIMIT_AFFINITY,
        JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
    };
    use windows_sys::Win32::System::Threading::{
        OpenThread, ResumeThread, SuspendThread, THREAD_SUSPEND_RESUME,
    };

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

    /// 挂起单个进程的全部线程，返回该进程在整树操作中的结果。
    ///
    /// 线程可能在上一次快照后退出：个别线程失败忽略，只要有一个线程挂起成功即算生效；
    /// 一个都挂不上时区分「进程已退出」（`Gone`，不算失败）与「存在但无权限」（`Failed`）。
    pub(super) fn suspend_process_threads(pid: u32) -> super::TreeStepOutcome {
        let Some(thread_ids) = super::process_thread_ids(&[pid]) else {
            return super::TreeStepOutcome::Failed(format!("进程 {pid} 的线程快照枚举失败"));
        };
        if thread_ids.is_empty() {
            return if super::process_exists(pid) {
                super::TreeStepOutcome::Failed(format!("进程 {pid} 存在但枚举不到线程（无权限）"))
            } else {
                super::TreeStepOutcome::Gone
            };
        }
        let attempted = thread_ids.len();
        let mut applied = 0usize;
        for thread_id in thread_ids {
            // SAFETY: 标准 Win32 调用；线程可能已退出，失败时忽略。
            let handle = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, thread_id) };
            if handle.is_null() {
                continue;
            }
            // SAFETY: handle 有效；SuspendThread 递增线程挂起计数。
            let previous = unsafe { SuspendThread(handle) };
            // SAFETY: 关闭本函数持有的线程句柄（挂起计数保留在目标线程上）。
            unsafe {
                let _ = CloseHandle(handle);
            }
            if previous != u32::MAX {
                applied += 1;
            }
        }
        if applied > 0 {
            super::TreeStepOutcome::Applied
        } else if super::process_exists(pid) {
            super::TreeStepOutcome::Failed(format!(
                "进程 {pid} 的 {attempted} 个线程挂起全部失败（无权限）"
            ))
        } else {
            super::TreeStepOutcome::Gone
        }
    }

    /// 恢复单个进程的全部线程（每次 `ResumeThread` 抵扣一次挂起计数）。
    pub(super) fn resume_process_threads(pid: u32) -> super::TreeStepOutcome {
        let Some(thread_ids) = super::process_thread_ids(&[pid]) else {
            return super::TreeStepOutcome::Failed(format!("进程 {pid} 的线程快照枚举失败"));
        };
        if thread_ids.is_empty() {
            return if super::process_exists(pid) {
                super::TreeStepOutcome::Failed(format!("进程 {pid} 存在但枚举不到线程（无权限）"))
            } else {
                super::TreeStepOutcome::Gone
            };
        }
        let attempted = thread_ids.len();
        let mut applied = 0usize;
        for thread_id in thread_ids {
            // SAFETY: 标准 Win32 调用；线程可能已退出，失败时忽略。
            let handle = unsafe { OpenThread(THREAD_SUSPEND_RESUME, 0, thread_id) };
            if handle.is_null() {
                continue;
            }
            // SAFETY: handle 有效；ResumeThread 递减线程挂起计数。
            let previous = unsafe { ResumeThread(handle) };
            // SAFETY: 关闭本函数持有的线程句柄。
            unsafe {
                let _ = CloseHandle(handle);
            }
            if previous != u32::MAX {
                applied += 1;
            }
        }
        if applied > 0 {
            super::TreeStepOutcome::Applied
        } else if super::process_exists(pid) {
            super::TreeStepOutcome::Failed(format!(
                "进程 {pid} 的 {attempted} 个线程恢复全部失败（无权限）"
            ))
        } else {
            super::TreeStepOutcome::Gone
        }
    }

    /// 挂起整棵进程树（含包装器与真正的编码进程）。
    ///
    /// Windows 没有 Job 级挂起 API；这里按线程 `SuspendThread` 挂起
    /// （只需要 `THREAD_SUSPEND_RESUME`）。真实部署里 ffmpeg 常由包装器启动，
    /// 只挂起根进程不会冻结真正的编码：先挂起根进程（阻止继续派生子进程），
    /// 再反复枚举并挂起新出现的后代，直到进程树稳定；存活后代挂起失败会聚合为错误
    /// （由引擎写任务日志 + stderr，不允许静默）。
    ///
    /// Windows 运行时行为仍需 Windows 实机复核（本仓库开发环境为 Linux，
    /// 只有交叉编译与平台无关单测覆盖）。
    pub(super) fn suspend_tree(pid: u32) -> Result<(), super::ProcessError> {
        super::stabilize_suspend_tree(
            pid,
            || super::process_tree_pids(pid),
            suspend_process_threads,
            resume_process_threads,
        )
        .map_err(|error| super::ProcessError::Signal {
            pgid: pid as i32,
            signal: "SuspendThread",
            source: std::io::Error::other(error.to_string()),
        })
    }

    /// 恢复整棵进程树：先恢复后代（反复枚举至稳定），最后恢复根进程。
    ///
    /// 根进程始终尝试恢复（避免任务被永久冻结）；根或后代恢复失败都会聚合为错误。
    /// Windows 运行时行为仍需 Windows 实机复核（本仓库开发环境为 Linux，
    /// 只有交叉编译与平台无关单测覆盖）。
    pub(super) fn resume_tree(pid: u32) -> Result<(), super::ProcessError> {
        super::stabilize_resume_tree(
            pid,
            || super::process_tree_pids(pid),
            resume_process_threads,
            suspend_process_threads,
        )
        .map_err(|error| super::ProcessError::Signal {
            pgid: pid as i32,
            signal: "ResumeThread",
            source: std::io::Error::other(error.to_string()),
        })
    }

    /// 把进程绑定到指定处理器核心（`SetProcessAffinityMask`）。
    ///
    /// 需要 `PROCESS_SET_INFORMATION`；受限令牌/沙箱可能直接拒绝（返回明确错误）。
    /// 只支持单一处理器组（≤64 逻辑核）。
    /// 逻辑核列表 → 处理器掩码（单处理器组，≤64 核）。
    pub(super) fn affinity_mask(
        cores: &[u32],
    ) -> Result<usize, ffmpegfreeui_rs_core::queue::ProcessAffinityError> {
        use ffmpegfreeui_rs_core::queue::ProcessAffinityError;
        if cores.is_empty() {
            return Err(ProcessAffinityError::Other("处理器核心列表为空".to_owned()));
        }
        let mut mask: usize = 0;
        for core in cores {
            if *core >= usize::BITS {
                return Err(ProcessAffinityError::Other(format!(
                    "处理器核心序号越界：{core}（单处理器组上限 {}）",
                    usize::BITS - 1
                )));
            }
            mask |= 1usize << core;
        }
        Ok(mask)
    }

    /// 把**一个**进程绑定到 `mask`（3FUI `Process.ProcessorAffinity` 的 Windows 等价）。
    pub(super) fn set_process_affinity_mask(
        pid: u32,
        mask: usize,
    ) -> Result<(), ffmpegfreeui_rs_core::queue::ProcessAffinityError> {
        use ffmpegfreeui_rs_core::queue::ProcessAffinityError;
        use windows_sys::Win32::System::Threading::{
            OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION,
            SetProcessAffinityMask,
        };

        // SAFETY: 标准 Win32 调用；句柄在函数内关闭，失败时用 errno 构造错误。
        unsafe {
            let handle = OpenProcess(
                PROCESS_SET_INFORMATION | PROCESS_QUERY_LIMITED_INFORMATION,
                0,
                pid,
            );
            if handle.is_null() {
                let error = std::io::Error::last_os_error();
                return Err(match error.raw_os_error() {
                    // ERROR_INVALID_PARAMETER：进程已退出（Windows 对不存在的 PID 返回 87）。
                    Some(87) => ProcessAffinityError::ProcessGone,
                    _ => ProcessAffinityError::Other(format!("打开进程 {pid} 失败：{error}")),
                });
            }
            let ok = SetProcessAffinityMask(handle, mask);
            let error = std::io::Error::last_os_error();
            let _ = CloseHandle(handle);
            if ok == 0 {
                return Err(match error.raw_os_error() {
                    Some(87) => ProcessAffinityError::ProcessGone,
                    _ => ProcessAffinityError::Other(format!(
                        "SetProcessAffinityMask 失败（进程 {pid}，掩码 {mask:#x}）：{error}"
                    )),
                });
            }
        }
        Ok(())
    }

    /// 回读进程当前处理器掩码（`GetProcessAffinityMask`）。
    pub(super) fn process_affinity_mask(pid: u32) -> Option<usize> {
        use windows_sys::Win32::System::Threading::{
            GetProcessAffinityMask, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
        };

        // SAFETY: 标准 Win32 调用；句柄在函数内关闭。
        unsafe {
            let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if handle.is_null() {
                return None;
            }
            let mut process_mask: usize = 0;
            let mut system_mask: usize = 0;
            let ok = GetProcessAffinityMask(handle, &mut process_mask, &mut system_mask);
            let _ = CloseHandle(handle);
            (ok != 0).then_some(process_mask)
        }
    }

    /// 给 Job 设置亲和限制（`JOB_OBJECT_LIMIT_AFFINITY`），保留 `KILL_ON_JOB_CLOSE`。
    ///
    /// Job 亲和由系统强制应用于 Job 内**全部进程及其后代**，因此能覆盖
    /// 「包装器 shim 派生真正编码器」的场景（只对根进程 `SetProcessAffinityMask`
    /// 覆盖不到）。
    pub(super) fn set_job_affinity(job: usize, mask: usize) -> Result<(), String> {
        // SAFETY: job 为本进程持有的有效 Job 句柄；结构体仅用于写 LimitFlags/Affinity。
        unsafe {
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags =
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_AFFINITY;
            info.BasicLimitInformation.Affinity = mask;
            let ok = SetInformationJobObject(
                job as HANDLE,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                return Err(format!(
                    "SetInformationJobObject(LIMIT_AFFINITY) 失败：{}",
                    std::io::Error::last_os_error()
                ));
            }
            Ok(())
        }
    }

    /// 整棵进程树绑定到 `cores`：Job 亲和 → 逐进程兜底 → 回读校验（含派生竞态重试）。
    pub(super) fn set_tree_affinity(
        root: u32,
        job: Option<usize>,
        cores: &[u32],
    ) -> Result<u64, ffmpegfreeui_rs_core::queue::ProcessAffinityError> {
        use ffmpegfreeui_rs_core::queue::ProcessAffinityError;

        let mask = affinity_mask(cores)?;
        let job_error = match job {
            Some(job) => set_job_affinity(job, mask).err(),
            None => Some("Job 不可用（创建/分配失败）".to_owned()),
        };
        // 逐进程兜底：Job 不可用（创建/分配失败）时仍尝试直接设置。
        let mut last_error: Option<String> = None;
        for pid in super::process_tree_pids(root) {
            if let Err(ProcessAffinityError::Other(message)) = set_process_affinity_mask(pid, mask)
            {
                last_error = Some(message);
            }
        }

        // 回读校验：包装器可能在上面的快照之后才派生真正的编码进程，最多重试 1.5s。
        // 成功条件（见 [`super::affinity_readback_verdict`]）：至少一个存活进程回读成功，
        // 且全部存活进程的掩码都与期望一致；全不可读/超集/子集都返回带原因的错误，
        // 不再把「读不到掩码」当成生效。
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
        loop {
            let observed: Vec<(u32, Option<usize>)> = super::process_tree_pids(root)
                .into_iter()
                .map(|pid| (pid, process_affinity_mask(pid)))
                .collect();
            match super::affinity_readback_verdict(
                mask,
                &observed,
                job_error.as_deref(),
                last_error.as_deref(),
            ) {
                Ok(readback) => return Ok(readback),
                Err(failure) => {
                    // 只有「读到掩码但不一致」才值得重试；全不可读重试没有意义。
                    if failure.had_live_readback && std::time::Instant::now() < deadline {
                        for pid in &failure.retry {
                            if let Err(ProcessAffinityError::Other(message)) =
                                set_process_affinity_mask(*pid, mask)
                            {
                                last_error = Some(message);
                            }
                        }
                        std::thread::sleep(std::time::Duration::from_millis(50));
                        continue;
                    }
                    return Err(ProcessAffinityError::Other(failure.message));
                }
            }
        }
    }

    /// Detach 时解除 `KILL_ON_JOB_CLOSE` 并关闭句柄：子进程树在宿主退出后继续运行。
    ///
    /// 返回 `false` 表示取消失败；调用方应保留（泄漏）句柄，避免立即关闭导致子树被终止。
    /// 只用于队列引擎 `ShutdownMode::Detach`（退出不杀运行中任务）。
    pub(super) fn detach_job(job: usize) -> bool {
        // SAFETY: job 为本进程持有的有效 Job 句柄；结构体仅用于清零 LimitFlags。
        unsafe {
            let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
            info.BasicLimitInformation.LimitFlags = 0;
            let ok = SetInformationJobObject(
                job as HANDLE,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const core::ffi::c_void,
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                return false;
            }
            let _ = CloseHandle(job as HANDLE);
            true
        }
    }
}

/// Windows：枚举 `root` 及其全部后代 PID（Toolhelp 快照父子索引；父在子前）。
///
/// 断开任务挂起/恢复/终止共用；快照与操作之间存在极小竞态（子进程可能刚创建），
/// 因此挂起/恢复在根进程之后反复枚举直到进程树稳定，并把存活后代的失败聚合上报；
/// 终止按叶子→根遍历，单个进程失败忽略（进程可能已退出/无权限）。
#[cfg(windows)]
pub fn process_tree_pids(root: u32) -> Vec<u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
        TH32CS_SNAPPROCESS,
    };

    // SAFETY: 标准 Toolhelp 快照调用；失败时返回 INVALID_HANDLE_VALUE。
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        // 快照失败时至少控制根进程。
        return vec![root];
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

    // 收集 root 的全部后代（快照里的父子关系，父在子前）。
    let mut targets = vec![root];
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
    targets
}

/// Windows：枚举给定进程集合的全部线程 id（一次 Toolhelp 线程快照）。
///
/// 按线程挂起/恢复用：`SuspendThread` 只需要 `THREAD_SUSPEND_RESUME`，
/// 不依赖受限令牌下会被拒绝的 `PROCESS_SUSPEND_RESUME`。
///
/// 返回 `None` 表示线程快照本身建立失败（无法判断进程是否有线程），
/// 调用方应作为失败上报而不是静默跳过。
#[cfg(windows)]
fn process_thread_ids(pids: &[u32]) -> Option<Vec<u32>> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };

    // SAFETY: 标准 Toolhelp 快照调用；失败时没有可操作的线程。
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0) };
    if snapshot == INVALID_HANDLE_VALUE {
        return None;
    }
    let mut entry = THREADENTRY32 {
        dwSize: std::mem::size_of::<THREADENTRY32>() as u32,
        ..Default::default()
    };
    let mut thread_ids = Vec::new();
    // SAFETY: snapshot 有效、entry 可写且 dwSize 已设置。
    if unsafe { Thread32First(snapshot, &mut entry) } != 0 {
        loop {
            if pids.contains(&entry.th32OwnerProcessID) {
                thread_ids.push(entry.th32ThreadID);
            }
            // SAFETY: 同上；枚举结束时返回 0。
            if unsafe { Thread32Next(snapshot, &mut entry) } == 0 {
                break;
            }
        }
    }
    // SAFETY: 关闭本函数持有的快照句柄。
    unsafe {
        let _ = CloseHandle(snapshot);
    }
    Some(thread_ids)
}

/// Windows：进程是否仍存在（能打开查询句柄即视为存在；读不到查询句柄按已退出处理）。
#[cfg(windows)]
fn process_exists(pid: u32) -> bool {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION};

    // SAFETY: 标准 Win32 调用；句柄在本函数内关闭。
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if handle.is_null() {
            return false;
        }
        let _ = CloseHandle(handle);
        true
    }
}

/// Windows：终止单个进程（失败忽略：进程可能已退出/无权限）。
#[cfg(windows)]
fn terminate_single_process(pid: u32) {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE, TerminateProcess,
    };

    // SAFETY: 标准 Win32 调用；失败（进程已退出/无权限）时忽略。
    let handle = unsafe {
        OpenProcess(
            PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
            0,
            pid,
        )
    };
    if handle.is_null() {
        return;
    }
    // SAFETY: handle 有效且本函数独占；终止后关闭。
    unsafe {
        let _ = TerminateProcess(handle, 1);
        let _ = CloseHandle(handle);
    }
}

/// Windows：原生终止进程及其后代（替代 `taskkill /T /F`，不启动控制台窗口）。
///
/// 先对进程快照做父子索引，收集全部后代后从叶子向根 `TerminateProcess`；
/// 用于本进程自己启动的短生命周期工具进程（ffprobe/ffmpeg 工具宿主）与断开任务停止。
/// 与 POSIX `SIGTERM`/`SIGKILL` 不同，Windows 只有立即终止（宽限期由调用方轮询实现）。
#[cfg(windows)]
pub fn terminate_process_tree(pid: u32) {
    // 从叶子向根终止，避免父进程先退出导致子进程成为孤儿。
    for target in process_tree_pids(pid).iter().rev() {
        terminate_single_process(*target);
    }
}

// ---------------------------------------------------------------------------
// 断开任务进程控制端口：Windows 实现（PID + 进程创建时间 + 系统启动标识）
// ---------------------------------------------------------------------------

/// `FILETIME` 低/高 32 位 → 64 位 100ns ticks（1601-01-01 UTC 起）。
///
/// 拆成纯函数便于在任意平台单测（Windows API 调用集中在 `#[cfg(windows)]` 代码里）。
pub fn filetime_ticks(low: u32, high: u32) -> u64 {
    (u64::from(high) << 32) | u64::from(low)
}

/// `FILETIME` ticks（1601 起 100ns）→ Unix 秒（1970 起；1601–1969 为负数）。
pub fn filetime_to_unix_seconds(ticks: u64) -> i64 {
    /// 1601-01-01 → 1970-01-01 的秒数（Windows 纪元偏移）。
    const WINDOWS_EPOCH_TO_UNIX_SECONDS: i64 = 11_644_473_600;
    (ticks / 10_000_000) as i64 - WINDOWS_EPOCH_TO_UNIX_SECONDS
}

/// `FILETIME` ticks（1601 起 100ns）→ Unix 毫秒（1970 起；1601–1969 为负数）。
///
/// 用于 Windows 进程绝对启动时刻；不足 1ms 的 ticks 向下取整。
pub fn filetime_to_unix_millis(ticks: u64) -> i64 {
    /// 1601-01-01 → 1970-01-01 的毫秒数（Windows 纪元偏移）。
    const WINDOWS_EPOCH_TO_UNIX_MILLIS: i128 = 11_644_473_600_000;
    let millis = i128::from(ticks) / 10_000 - WINDOWS_EPOCH_TO_UNIX_MILLIS;
    millis as i64
}

/// Windows 断开任务的进程操作（Windows 无 POSIX 信号；映射关系单独定义便于单测）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowsProcessAction {
    /// 挂起整棵进程树（对应 `SIGSTOP`）。
    SuspendTree,
    /// 恢复整棵进程树（对应 `SIGCONT`）。
    ResumeTree,
    /// 立即终止整棵进程树（`SIGTERM`/`SIGKILL` 都映射为立即终止）。
    TerminateTree,
}

/// [`ProcessSignal`] → Windows 行为映射。
///
/// Windows 没有 POSIX 信号：暂停/恢复按线程挂起/恢复整棵进程树
/// （`SuspendThread`/`ResumeThread`，需要 `THREAD_SUSPEND_RESUME`），
/// 终止用 `TerminateProcess`（叶子→根）；`Terminate`（SIGTERM）与 `Kill`（SIGKILL）
/// 语义相同，引擎侧宽限期由「轮询进程身份是否消失」实现（core `signal_tree_with_grace`）。
pub fn windows_process_action(signal: ProcessSignal) -> WindowsProcessAction {
    match signal {
        ProcessSignal::Stop => WindowsProcessAction::SuspendTree,
        ProcessSignal::Continue => WindowsProcessAction::ResumeTree,
        ProcessSignal::Terminate | ProcessSignal::Kill => WindowsProcessAction::TerminateTree,
    }
}

// ---------------------------------------------------------------------------
// 整树挂起/恢复与亲和回读判定（平台无关）
//
// Windows 的 SuspendThread/ResumeThread、进程树枚举与 GetProcessAffinityMask 在
// `#[cfg(windows)]` 里；这里只放可在任意平台单测的判定逻辑，避免失败路径只能靠
// Windows 实机发现。Windows 运行时行为仍需 Windows 实机复核。
// ---------------------------------------------------------------------------

/// 整树操作中单个进程的结果（由注入闭包返回）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeStepOutcome {
    /// 至少一个线程被成功挂起/恢复。
    Applied,
    /// 进程已退出（没有可操作的线程），不算失败。
    Gone,
    /// 进程存在但操作失败（无权限等），必须聚合上报。
    Failed(String),
}

/// 整树挂起/恢复失败：根进程与后代分开聚合，便于引擎写任务日志。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeOperationError {
    /// 根进程失败原因（如果有）。
    pub root: Option<String>,
    /// 后代失败列表：pid + 原因。
    pub descendants: Vec<(u32, String)>,
    /// 本次已成功操作的进程（挂起/恢复），失败时据此回滚。
    pub applied: Vec<u32>,
    /// 回滚失败列表：pid + 原因（非空时表示回滚不完整，进程状态可能处于中间态）。
    pub rollback: Vec<(u32, String)>,
    /// 其他说明（如进程树长时间不稳定、根进程已退出）。
    pub note: Option<String>,
}

impl std::fmt::Display for TreeOperationError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut parts: Vec<String> = Vec::new();
        if let Some(root) = &self.root {
            parts.push(format!("根进程：{root}"));
        }
        if !self.descendants.is_empty() {
            let detail = self
                .descendants
                .iter()
                .map(|(pid, error)| format!("pid {pid}：{error}"))
                .collect::<Vec<_>>()
                .join("，");
            parts.push(format!(
                "{} 个后代进程操作失败（{detail}）",
                self.descendants.len()
            ));
        }
        if !self.rollback.is_empty() {
            let detail = self
                .rollback
                .iter()
                .map(|(pid, error)| format!("pid {pid}：{error}"))
                .collect::<Vec<_>>()
                .join("，");
            parts.push(format!("回滚失败：{detail}"));
        }
        if let Some(note) = &self.note {
            parts.push(note.clone());
        }
        write!(formatter, "{}", parts.join("；"))
    }
}

/// 反复枚举并操作新出现的后代，直到进程树稳定（一轮内没有新的、未处理过的 pid）。
///
/// 返回 `(本次成功操作的进程列表, 后代失败列表, 是否稳定)`；`done` 同时记录成功与已退出
/// （`Gone`）的进程，避免对同一进程重复 `SuspendThread`（重复挂起会叠加挂起计数，
/// 恢复一次不够）。成功操作的进程列表用于失败回滚。
fn stabilize_descendants<E, O>(
    root: u32,
    mut enumerate: E,
    operate: &mut O,
) -> (Vec<u32>, Vec<(u32, String)>, bool)
where
    E: FnMut() -> Vec<u32>,
    O: FnMut(u32) -> TreeStepOutcome,
{
    /// 防止进程树持续扩展导致死循环的上限（正常进程树远小于此值）。
    const MAX_ROUNDS: usize = 8;
    let mut done: Vec<u32> = vec![root];
    let mut applied: Vec<u32> = Vec::new();
    let mut failures: Vec<(u32, String)> = Vec::new();
    for _ in 0..MAX_ROUNDS {
        let mut tree = enumerate();
        tree.sort_unstable();
        tree.dedup();
        let pending: Vec<u32> = tree
            .into_iter()
            .filter(|pid| !done.contains(pid) && !failures.iter().any(|(failed, _)| failed == pid))
            .collect();
        if pending.is_empty() {
            return (applied, failures, true);
        }
        for pid in pending {
            match operate(pid) {
                TreeStepOutcome::Applied => {
                    done.push(pid);
                    applied.push(pid);
                }
                TreeStepOutcome::Gone => done.push(pid),
                TreeStepOutcome::Failed(message) => failures.push((pid, message)),
            }
        }
    }
    (applied, failures, false)
}

/// 失败时回滚本次已成功操作的进程（逆序执行 `rollback`），返回回滚失败列表。
fn rollback_applied<B>(applied: &[u32], rollback: &mut B) -> Vec<(u32, String)>
where
    B: FnMut(u32) -> TreeStepOutcome,
{
    applied
        .iter()
        .rev()
        .filter_map(|pid| match rollback(*pid) {
            TreeStepOutcome::Applied | TreeStepOutcome::Gone => None,
            TreeStepOutcome::Failed(message) => Some((*pid, message)),
        })
        .collect()
}

/// 挂起整棵进程树：先挂起根进程（阻止继续派生），再反复枚举并挂起新出现的后代，
/// 直到进程树稳定；任何存活后代挂起失败都会聚合为错误（不再静默）。
///
/// **事务语义**：失败时 `rollback` 逆序回滚本次已成功挂起的进程（通常是 `ResumeThread`），
/// 使 `Err` 表示整棵树没有被暂停（回滚失败会在错误里列明）；根进程失败时不操作后代。
/// 重复调用由调用方保证幂等（`ChildHandle::suspend` 先检查 `suspended`，避免挂起计数叠加）。
///
/// `enumerate` 返回当前树（含根与全部后代），`suspend` 对单个 pid 执行挂起，
/// `rollback` 对单个 pid 执行恢复。Windows 运行时行为仍需 Windows 实机复核；
/// 本函数为平台无关判定逻辑，可在 Linux 单测。
pub fn stabilize_suspend_tree<E, O, B>(
    root: u32,
    enumerate: E,
    mut suspend: O,
    mut rollback: B,
) -> Result<(), TreeOperationError>
where
    E: FnMut() -> Vec<u32>,
    O: FnMut(u32) -> TreeStepOutcome,
    B: FnMut(u32) -> TreeStepOutcome,
{
    let mut applied: Vec<u32> = Vec::new();
    match suspend(root) {
        TreeStepOutcome::Applied => applied.push(root),
        TreeStepOutcome::Gone => {
            return Err(TreeOperationError {
                root: Some(format!("进程 {root} 没有可挂起的线程（已退出或无权限）")),
                descendants: Vec::new(),
                applied,
                rollback: Vec::new(),
                note: None,
            });
        }
        TreeStepOutcome::Failed(message) => {
            return Err(TreeOperationError {
                root: Some(message),
                descendants: Vec::new(),
                applied,
                rollback: Vec::new(),
                note: None,
            });
        }
    }
    let (desc_applied, descendants, stable) = stabilize_descendants(root, enumerate, &mut suspend);
    applied.extend(desc_applied);
    if descendants.is_empty() && stable {
        return Ok(());
    }
    let rollback_failures = rollback_applied(&applied, &mut rollback);
    let note = (!stable).then(|| "进程树在多轮枚举后仍在扩展，可能存在未被挂起的后代".to_owned());
    Err(TreeOperationError {
        root: None,
        descendants,
        applied,
        rollback: rollback_failures,
        note,
    })
}

/// 恢复整棵进程树：先恢复全部后代（反复枚举至稳定），最后恢复根进程。
///
/// **事务语义**：后代恢复失败或进程树不稳定时，`rollback` 逆序回滚本次已恢复的后代
/// （通常是 `SuspendThread`），根进程保持挂起，使 `Err` 表示整棵树仍处于暂停状态；
/// 仅当后代全部恢复后才恢复根进程，根恢复失败时同样回滚后代。根进程已退出时不再回滚
/// （已恢复的后代继续运行，并在错误里说明）。Windows 运行时行为仍需 Windows 实机复核；
/// 本函数为平台无关判定逻辑，可在 Linux 单测。
pub fn stabilize_resume_tree<E, O, B>(
    root: u32,
    enumerate: E,
    mut resume: O,
    mut rollback: B,
) -> Result<(), TreeOperationError>
where
    E: FnMut() -> Vec<u32>,
    O: FnMut(u32) -> TreeStepOutcome,
    B: FnMut(u32) -> TreeStepOutcome,
{
    let (desc_applied, descendants, stable) = stabilize_descendants(root, enumerate, &mut resume);
    if !descendants.is_empty() || !stable {
        let rollback_failures = rollback_applied(&desc_applied, &mut rollback);
        let note =
            (!stable).then(|| "进程树在多轮枚举后仍在扩展，可能存在未被恢复的后代".to_owned());
        return Err(TreeOperationError {
            root: None,
            descendants,
            applied: desc_applied,
            rollback: rollback_failures,
            note,
        });
    }
    match resume(root) {
        TreeStepOutcome::Applied => Ok(()),
        TreeStepOutcome::Gone => Err(TreeOperationError {
            root: Some(format!("进程 {root} 没有可恢复的线程（已退出或无权限）")),
            descendants: Vec::new(),
            applied: desc_applied,
            rollback: Vec::new(),
            note: Some("根进程已退出；已恢复的后代继续运行".to_owned()),
        }),
        TreeStepOutcome::Failed(message) => {
            let rollback_failures = rollback_applied(&desc_applied, &mut rollback);
            Err(TreeOperationError {
                root: Some(message),
                descendants: Vec::new(),
                applied: desc_applied,
                rollback: rollback_failures,
                note: Some("根进程未恢复，已回滚已恢复的后代".to_owned()),
            })
        }
    }
}

/// 单个进程的亲和回读分类。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AffinityReadbackState {
    /// 回读成功且与期望掩码完全一致。
    Exact(usize),
    /// 回读成功但含期望之外的位（实际绑定范围更大）。
    Superset(usize),
    /// 回读成功但缺少期望中的位（实际绑定范围更小）。
    Subset(usize),
    /// 读不到掩码（进程已退出或无查询权限）。
    Unreadable,
}

impl AffinityReadbackState {
    fn describe(self, pid: u32) -> String {
        match self {
            Self::Exact(mask) => format!("pid {pid} 掩码 {mask:#x}"),
            Self::Superset(mask) => format!("pid {pid} 掩码 {mask:#x}（超出期望）"),
            Self::Subset(mask) => format!("pid {pid} 掩码 {mask:#x}（少于期望）"),
            Self::Unreadable => format!("pid {pid} 掩码不可读"),
        }
    }
}

/// 把一次回读结果分类（纯函数，便于跨平台单测）。
pub fn classify_affinity_readback(
    expected: usize,
    current: Option<usize>,
) -> AffinityReadbackState {
    match current {
        None => AffinityReadbackState::Unreadable,
        Some(current) if current == expected => AffinityReadbackState::Exact(current),
        Some(current) if current & !expected != 0 => AffinityReadbackState::Superset(current),
        Some(current) => AffinityReadbackState::Subset(current),
    }
}

/// 亲和回读失败：消息与是否值得重试（存在可读掩码但不一致时才重试）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AffinityReadbackFailure {
    /// 中文失败原因（含实际掩码与 Job/设置错误）。
    pub message: String,
    /// 需要重试设置的进程 pid。
    pub retry: Vec<u32>,
    /// 是否至少读到一个存活进程的掩码（决定重试是否有意义）。
    pub had_live_readback: bool,
}

/// 亲和回读判定：所有存活进程的回读掩码都必须与期望一致，且至少有一个可读掩码，
/// 才算绑定生效；全不可读、超集（含期望之外的位）或子集（缺少期望位）都返回带原因的
/// 错误，不再把「读不到掩码」当成成功。
///
/// 纯函数，便于在 Linux 单测覆盖失败路径；Windows 运行时行为仍需 Windows 实机复核。
pub fn affinity_readback_verdict(
    expected: usize,
    observed: &[(u32, Option<usize>)],
    job_error: Option<&str>,
    last_error: Option<&str>,
) -> Result<u64, AffinityReadbackFailure> {
    let mut live = 0usize;
    let mut offenders: Vec<(u32, AffinityReadbackState)> = Vec::new();
    for (pid, current) in observed {
        match classify_affinity_readback(expected, *current) {
            AffinityReadbackState::Unreadable => {}
            AffinityReadbackState::Exact(_) => live += 1,
            state => {
                live += 1;
                offenders.push((*pid, state));
            }
        }
    }
    let mut suffix = String::new();
    if let Some(error) = job_error {
        suffix.push_str(&format!("；Job 亲和不可用（{error}），已退化逐进程设置"));
    }
    if let Some(error) = last_error {
        suffix.push_str(&format!("；最后一次设置错误：{error}"));
    }
    if live == 0 {
        return Err(AffinityReadbackFailure {
            message: format!(
                "亲和性无法回读：{} 个进程均读不到处理器掩码（已退出或无查询权限），无法证明绑定生效{suffix}",
                observed.len()
            ),
            retry: Vec::new(),
            had_live_readback: false,
        });
    }
    if !offenders.is_empty() {
        let detail = offenders
            .iter()
            .map(|(pid, state)| state.describe(*pid))
            .collect::<Vec<_>>()
            .join("，");
        return Err(AffinityReadbackFailure {
            message: format!("亲和性未完全生效：期望掩码 {expected:#x}，实际 {detail}{suffix}"),
            retry: offenders.iter().map(|(pid, _)| *pid).collect(),
            had_live_readback: true,
        });
    }
    Ok(expected as u64)
}

/// 平台进程控制端口：Windows / Linux 用原生实现；其余平台沿用 core 默认实现
/// （macOS 等不支持平台 `supported() == false`，恢复时按已停止处理）。
///
/// app 在 `EngineConfig` 中注入本函数返回值。
///
/// 处理器核心绑定必须在这里落地：core 的默认实现不支持亲和性，
/// 旧代码由 core 直接 spawn `taskset`，在 Windows 上会失败并污染任务日志。
pub fn platform_process_control() -> Arc<dyn ProcessControl> {
    #[cfg(windows)]
    {
        Arc::new(WindowsProcessControl::new())
    }
    #[cfg(target_os = "linux")]
    {
        Arc::new(LinuxProcessControl::new())
    }
    #[cfg(all(not(windows), not(target_os = "linux")))]
    {
        Arc::new(ffmpegfreeui_rs_core::queue::SystemProcessControl::new())
    }
}

/// Linux 进程控制：复用 core 的 `/proc` 身份 + `kill` 信号实现，并补上原生亲和性
/// （`sched_setaffinity`，替代旧的 `taskset` 子进程）。
#[cfg(target_os = "linux")]
#[derive(Debug, Default, Clone, Copy)]
pub struct LinuxProcessControl(ffmpegfreeui_rs_core::queue::SystemProcessControl);

#[cfg(target_os = "linux")]
impl LinuxProcessControl {
    /// 新建。
    pub fn new() -> Self {
        Self(ffmpegfreeui_rs_core::queue::SystemProcessControl::new())
    }
}

#[cfg(target_os = "linux")]
impl ProcessControl for LinuxProcessControl {
    fn identity(&self, pid: u32) -> Option<ffmpegfreeui_rs_core::queue::ProcessIdentity> {
        self.0.identity(pid)
    }

    fn signal_group(
        &self,
        pgid: u32,
        signal: ProcessSignal,
    ) -> Result<(), ffmpegfreeui_rs_core::queue::ProcessError> {
        self.0.signal_group(pgid, signal)
    }

    fn supported(&self) -> bool {
        self.0.supported()
    }

    fn supports_affinity(&self) -> bool {
        true
    }

    fn identity_start_utc(
        &self,
        identity: &ffmpegfreeui_rs_core::queue::ProcessIdentity,
    ) -> Option<i64> {
        // 校验身份仍对应当前进程：PID 复用/进程已退出/跨启动都返回 None。
        let current = self.identity(identity.pid)?;
        if current.start_ticks != identity.start_ticks || current.boot_id != identity.boot_id {
            return None;
        }
        let boot_time_seconds = linux_boot_time_seconds()?;
        let ticks_per_second = linux_clock_ticks_per_second()?;
        unix_ms_from_boot_time_and_ticks(boot_time_seconds, identity.start_ticks, ticks_per_second)
    }
}

// ---------------------------------------------------------------------------
// Linux：进程绝对启动时刻（`/proc` starttime + boot time + `_SC_CLK_TCK`）
// ---------------------------------------------------------------------------

/// 读取 `/proc/stat` 的 `btime`（系统启动时刻，Unix 秒）。
#[cfg(target_os = "linux")]
fn linux_boot_time_seconds() -> Option<i64> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let btime = stat
        .lines()
        .find_map(|line| line.strip_prefix("btime "))?
        .trim()
        .parse::<i64>()
        .ok()?;
    (btime > 0).then_some(btime)
}

/// 系统时钟滴答频率（`sysconf(_SC_CLK_TCK)`，Linux 通常为 100）。
#[cfg(target_os = "linux")]
fn linux_clock_ticks_per_second() -> Option<u64> {
    // SAFETY: sysconf 为只读查询，失败返回 -1。
    let ticks = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
    u64::try_from(ticks).ok().filter(|ticks| *ticks > 0)
}

/// 由系统启动时刻（Unix 秒）、进程 `starttime`（clock tick）与滴答频率换算进程绝对
/// 启动时刻（Unix 毫秒 UTC）；任一分量无效或溢出返回 `None`。
#[cfg(target_os = "linux")]
fn unix_ms_from_boot_time_and_ticks(
    boot_time_seconds: i64,
    start_ticks: u64,
    ticks_per_second: u64,
) -> Option<i64> {
    if boot_time_seconds <= 0 || start_ticks == 0 || ticks_per_second == 0 {
        return None;
    }
    let millis = i128::from(boot_time_seconds) * 1_000
        + (i128::from(start_ticks) * 1_000) / i128::from(ticks_per_second);
    i64::try_from(millis).ok()
}

/// Windows 断开任务进程控制：PID + 进程创建时间（FILETIME）+ 系统启动标识。
///
/// 身份校验用「进程创建时间 + 系统启动标识」代替 Linux 的
/// `/proc/<pid>/stat starttime + /proc/sys/kernel/random/boot_id`，恢复队列时据此
/// 区分「同一进程」与「PID 复用」；身份读取失败返回 `None`，引擎按已停止处理，
/// **绝不向身份未知的进程发信号**。
///
/// **未实机验证**：本实现仅通过 Linux 上的 Windows 目标交叉编译检查，运行时行为待验证。
#[cfg(windows)]
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsProcessControl;

#[cfg(windows)]
impl WindowsProcessControl {
    /// 新建。
    pub fn new() -> Self {
        Self
    }
}

#[cfg(windows)]
impl ProcessControl for WindowsProcessControl {
    fn identity(&self, pid: u32) -> Option<ffmpegfreeui_rs_core::queue::ProcessIdentity> {
        windows_process_identity(pid)
    }

    fn signal_group(
        &self,
        pgid: u32,
        signal: ProcessSignal,
    ) -> Result<(), ffmpegfreeui_rs_core::queue::ProcessError> {
        if pgid == 0 {
            return Err(ffmpegfreeui_rs_core::queue::ProcessError::Operation(
                "进程组 id 为 0".to_owned(),
            ));
        }
        match windows_process_action(signal) {
            WindowsProcessAction::SuspendTree => win::suspend_tree(pgid).map_err(|error| {
                ffmpegfreeui_rs_core::queue::ProcessError::Operation(error.to_string())
            }),
            WindowsProcessAction::ResumeTree => win::resume_tree(pgid).map_err(|error| {
                ffmpegfreeui_rs_core::queue::ProcessError::Operation(error.to_string())
            }),
            WindowsProcessAction::TerminateTree => {
                terminate_process_tree(pgid);
                Ok(())
            }
        }
    }

    fn supported(&self) -> bool {
        true
    }

    fn supports_affinity(&self) -> bool {
        true
    }

    fn identity_start_utc(
        &self,
        identity: &ffmpegfreeui_rs_core::queue::ProcessIdentity,
    ) -> Option<i64> {
        // 校验身份仍对应当前进程：PID 复用/进程已退出/跨启动都返回 None。
        let current = self.identity(identity.pid)?;
        if current.start_ticks != identity.start_ticks || current.boot_id != identity.boot_id {
            return None;
        }
        Some(filetime_to_unix_millis(identity.start_ticks))
    }
}

/// 读取 Windows 进程身份（创建时间 + 系统启动标识）；进程不存在/无权限返回 `None`。
#[cfg(windows)]
fn windows_process_identity(pid: u32) -> Option<ffmpegfreeui_rs_core::queue::ProcessIdentity> {
    if pid == 0 {
        return None;
    }
    Some(ffmpegfreeui_rs_core::queue::ProcessIdentity {
        pid,
        start_ticks: windows_process_start_ticks(pid)?,
        boot_id: windows_boot_id()?,
    })
}

/// 进程创建时间（`FILETIME` ticks；100ns/1601 起的绝对值，足以区分 PID 复用）。
#[cfg(windows)]
fn windows_process_start_ticks(pid: u32) -> Option<u64> {
    use windows_sys::Win32::Foundation::{CloseHandle, FILETIME};
    use windows_sys::Win32::System::Threading::{
        GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    // SAFETY: 标准 Win32 调用；句柄在本函数内关闭。
    let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if handle.is_null() {
        return None;
    }
    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: handle 由 OpenProcess 返回且有效；四个 FILETIME 均为可写局部变量。
    let ok = unsafe { GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user) };
    // SAFETY: 关闭本函数持有的句柄。
    unsafe {
        let _ = CloseHandle(handle);
    }
    if ok == 0 {
        return None;
    }
    let ticks = filetime_ticks(creation.dwLowDateTime, creation.dwHighDateTime);
    (ticks > 0).then_some(ticks)
}

/// Windows 系统启动标识：`windows-boot-<Unix 秒>`。
///
/// 优先用 ntdll `NtQuerySystemInformation(SystemTimeOfDayInformation)` 的 `BootTime`
/// （内核维护的精确启动时刻，跨进程/跨调用稳定）；失败时回退到
/// `GetSystemTimeAsFileTime - GetTickCount64` 估算并量化到秒。
#[cfg(windows)]
fn windows_boot_id() -> Option<String> {
    let boot_ticks = windows_boot_time_ticks()?;
    Some(format!(
        "windows-boot-{}",
        filetime_to_unix_seconds(boot_ticks as u64)
    ))
}

#[cfg(windows)]
fn windows_boot_time_ticks() -> Option<i64> {
    system_time_of_day_boot_ticks().or_else(fallback_boot_time_ticks)
}

/// ntdll 系统时间信息（`SYSTEM_TIME_OF_DAY_INFORMATION.BootTime`）。
#[cfg(windows)]
fn system_time_of_day_boot_ticks() -> Option<i64> {
    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn NtQuerySystemInformation(
            system_information_class: u32,
            system_information: *mut core::ffi::c_void,
            system_information_length: u32,
            return_length: *mut u32,
        ) -> i32;
    }
    /// `SYSTEM_INFORMATION_CLASS::SystemTimeOfDayInformation`。
    const SYSTEM_TIME_OF_DAY_INFORMATION: u32 = 3;
    // 结构体首字段是 LARGE_INTEGER BootTime；64 字节缓冲区覆盖完整信息类
    // （x64 上 SYSTEM_TIMEOFDAY_INFORMATION 为 56 字节），i64 数组保证 8 字节对齐。
    let mut information = [0i64; 8];
    let mut returned = 0u32;
    // SAFETY: 缓冲区足够大且对齐；NtQuerySystemInformation 是只读查询。
    let status = unsafe {
        NtQuerySystemInformation(
            SYSTEM_TIME_OF_DAY_INFORMATION,
            information.as_mut_ptr().cast(),
            std::mem::size_of_val(&information) as u32,
            &mut returned,
        )
    };
    if status < 0 || information[0] <= 0 {
        return None;
    }
    Some(information[0])
}

/// 估算启动时刻（NtQuery 不可用时的兜底）：当前系统时间 - 开机时长，量化到秒。
#[cfg(windows)]
fn fallback_boot_time_ticks() -> Option<i64> {
    use windows_sys::Win32::Foundation::FILETIME;
    use windows_sys::Win32::System::SystemInformation::{GetSystemTimeAsFileTime, GetTickCount64};

    let mut now = FILETIME::default();
    // SAFETY: 标准 Win32 调用；写入本地 FILETIME。
    unsafe { GetSystemTimeAsFileTime(&mut now) };
    let now_ticks = filetime_ticks(now.dwLowDateTime, now.dwHighDateTime) as i64;
    // SAFETY: 无参数、无副作用的系统调用。
    let uptime_ticks = (unsafe { GetTickCount64() } as i64).saturating_mul(10_000);
    let boot_ticks = now_ticks.saturating_sub(uptime_ticks);
    if boot_ticks <= 0 {
        return None;
    }
    // 量化到秒：wall clock 与 uptime 两次读取的微小抖动不应改变启动标识。
    Some(boot_ticks / 10_000_000 * 10_000_000)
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

    #[test]
    fn filetime_ticks_combines_low_and_high_words() {
        assert_eq!(
            filetime_ticks(0x1234_5678, 0x9abc_def0),
            0x9abc_def0_1234_5678
        );
        assert_eq!(filetime_ticks(0, 0), 0);
    }

    #[test]
    fn filetime_to_unix_seconds_handles_epoch_boundaries() {
        // 1970-01-01T00:00:00Z 的 FILETIME = 116444736000000000 ticks。
        assert_eq!(filetime_to_unix_seconds(116_444_736_000_000_000), 0);
        // 1601-01-01T00:00:00Z（FILETIME 原点）。
        assert_eq!(filetime_to_unix_seconds(0), -11_644_473_600);
        // 1 秒的 ticks = 10_000_000。
        assert_eq!(
            filetime_to_unix_seconds(116_444_736_000_000_000 + 10_000_000),
            1
        );
    }

    #[test]
    fn filetime_to_unix_millis_handles_epoch_and_subsecond() {
        // 1970-01-01T00:00:00Z 的 FILETIME = 116444736000000000 ticks。
        assert_eq!(filetime_to_unix_millis(116_444_736_000_000_000), 0);
        // 1601-01-01T00:00:00Z（FILETIME 原点）。
        assert_eq!(filetime_to_unix_millis(0), -11_644_473_600_000);
        // 1 毫秒的 ticks = 10_000；不足 1ms 的 ticks 向下取整。
        assert_eq!(filetime_to_unix_millis(116_444_736_000_000_000 + 10_000), 1);
        assert_eq!(filetime_to_unix_millis(116_444_736_000_000_000 + 19_999), 1);
    }

    #[test]
    fn identity_start_utc_unsupported_default_none() {
        use ffmpegfreeui_rs_core::queue::{ProcessError, ProcessIdentity};

        /// 未覆盖绝对启动时间的平台实现：只实现必需方法，继承 trait 默认 `None`。
        struct NoAbsoluteStart;
        impl ProcessControl for NoAbsoluteStart {
            fn identity(&self, _pid: u32) -> Option<ProcessIdentity> {
                None
            }
            fn signal_group(&self, _pgid: u32, _signal: ProcessSignal) -> Result<(), ProcessError> {
                Ok(())
            }
        }

        let control = NoAbsoluteStart;
        let identity = ProcessIdentity {
            pid: std::process::id(),
            start_ticks: 1,
            boot_id: "boot".to_owned(),
        };
        assert_eq!(
            control.identity_start_utc(&identity),
            None,
            "未实现绝对启动时间的平台必须继承默认 None"
        );
    }

    #[test]
    fn windows_process_action_maps_engine_signals() {
        assert_eq!(
            windows_process_action(ProcessSignal::Stop),
            WindowsProcessAction::SuspendTree
        );
        assert_eq!(
            windows_process_action(ProcessSignal::Continue),
            WindowsProcessAction::ResumeTree
        );
        assert_eq!(
            windows_process_action(ProcessSignal::Terminate),
            WindowsProcessAction::TerminateTree
        );
        assert_eq!(
            windows_process_action(ProcessSignal::Kill),
            WindowsProcessAction::TerminateTree
        );
    }

    #[test]
    fn platform_process_control_preserves_platform_support() {
        let control = platform_process_control();
        // Windows / Linux 支持断开态控制；macOS 等其它平台维持「按已停止处理」的默认行为。
        assert_eq!(
            control.supported(),
            cfg!(any(windows, target_os = "linux")),
            "平台进程控制能力应与平台实现一致"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn platform_process_control_reads_self_identity_on_linux() {
        let control = platform_process_control();
        let identity = control
            .identity(std::process::id())
            .expect("Linux 下自身进程身份必须可读");
        assert_eq!(identity.pid, std::process::id());
        assert!(identity.start_ticks > 0, "starttime 必须为正");
        assert!(!identity.boot_id.is_empty(), "boot_id 必须非空");
        assert_eq!(
            control.identity(u32::MAX - 1),
            None,
            "不存在的 PID 必须返回 None"
        );
    }
}

/// Linux 进程绝对启动时刻（UTC）单测：`/proc` starttime + boot time + `_SC_CLK_TCK`。
#[cfg(all(test, target_os = "linux"))]
mod identity_start_utc_tests {
    use super::*;
    use ffmpegfreeui_rs_core::queue::ProcessIdentity;

    #[test]
    fn linux_identity_start_conversion_handles_seconds_and_ticks() {
        // btime 整数秒 + starttime/CLK_TCK 的小数秒 → Unix 毫秒。
        assert_eq!(
            unix_ms_from_boot_time_and_ticks(1_700_000_000, 100, 100),
            Some(1_700_000_001_000)
        );
        // 非整秒的 tick 向下取整到毫秒。
        assert_eq!(
            unix_ms_from_boot_time_and_ticks(1_700_000_000, 1, 3),
            Some(1_700_000_000_333)
        );
        // 非法输入返回 None。
        assert_eq!(unix_ms_from_boot_time_and_ticks(0, 100, 100), None);
        assert_eq!(
            unix_ms_from_boot_time_and_ticks(1_700_000_000, 0, 100),
            None
        );
        assert_eq!(
            unix_ms_from_boot_time_and_ticks(1_700_000_000, 100, 0),
            None
        );
    }

    #[test]
    fn process_identity_start_utc_self_matches_proc() {
        let control = platform_process_control();
        let pid = std::process::id();
        let identity = control.identity(pid).expect("自身进程身份必须可读");
        let start_utc = control
            .identity_start_utc(&identity)
            .expect("自身进程绝对启动时间必须可读");

        // 独立读 /proc 复算（不复用被测换算函数）。
        let stat =
            std::fs::read_to_string(format!("/proc/{pid}/stat")).expect("读取 /proc/self/stat");
        let after_comm = stat.rsplit_once(')').expect("stat 含 comm 结束括号").1;
        let start_ticks = after_comm
            .split_whitespace()
            .nth(19)
            .expect("stat 含 starttime 字段")
            .parse::<u64>()
            .expect("starttime 为整数");
        let btime = std::fs::read_to_string("/proc/stat")
            .expect("读取 /proc/stat")
            .lines()
            .find_map(|line| line.strip_prefix("btime "))
            .expect("/proc/stat 含 btime")
            .trim()
            .parse::<i64>()
            .expect("btime 为整数");
        // SAFETY: sysconf(_SC_CLK_TCK) 为只读查询，失败返回 -1。
        let ticks_per_second = unsafe { libc::sysconf(libc::_SC_CLK_TCK) };
        assert!(ticks_per_second > 0, "CLK_TCK 必须为正");
        let expected = btime * 1_000 + (start_ticks as i64) * 1_000 / ticks_per_second;
        let tolerance_ms = 1_000;
        assert!(
            (start_utc - expected).abs() <= tolerance_ms,
            "绝对启动时间 {start_utc} 应接近 /proc 复算值 {expected}（容差 {tolerance_ms}ms）"
        );
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("系统时间晚于 Unix 纪元")
            .as_millis() as i64;
        assert!(
            start_utc <= now_ms + tolerance_ms,
            "进程启动时间 {start_utc} 不应晚于当前时间 {now_ms}"
        );
    }

    #[test]
    fn identity_start_utc_invalid_pid_none() {
        let control = platform_process_control();
        // 不存在的 PID：即使伪造了看起来有效的 start_ticks 也必须是 None（防 PID 复用误认）。
        let nonexistent = ProcessIdentity {
            pid: u32::MAX - 1,
            start_ticks: 1,
            boot_id: "bogus".to_owned(),
        };
        assert_eq!(control.identity_start_utc(&nonexistent), None);
        // 身份中的 pid 置为无效值（其余字段取自真实自身进程）同样返回 None。
        let mut wrong_pid = control
            .identity(std::process::id())
            .expect("自身进程身份必须可读");
        wrong_pid.pid = u32::MAX - 1;
        assert_eq!(control.identity_start_utc(&wrong_pid), None);
        // PID 0 与空身份永不合法。
        assert_eq!(
            control.identity_start_utc(&ProcessIdentity::default()),
            None
        );
    }

    #[test]
    fn identity_start_utc_mismatched_identity_none() {
        let control = platform_process_control();
        let self_identity = control
            .identity(std::process::id())
            .expect("自身进程身份必须可读");
        // start_ticks 与当前进程不符（PID 复用/伪造身份）→ None。
        let mut stale_ticks = self_identity.clone();
        stale_ticks.start_ticks += 1;
        assert_eq!(control.identity_start_utc(&stale_ticks), None);
        // boot_id 不符（上次启动的身份）→ None。
        let mut other_boot = self_identity;
        other_boot.boot_id = "different-boot".to_owned();
        assert_eq!(control.identity_start_utc(&other_boot), None);
    }
}

/// Windows 专用单测：只能在 Windows 目标上运行（Linux 上仅交叉编译检查，未实机验证）。
#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn self_process_identity_is_complete() {
        let control = WindowsProcessControl::new();
        assert!(control.supported());
        let identity = control
            .identity(std::process::id())
            .expect("Windows 下自身进程身份必须可读");
        assert_eq!(identity.pid, std::process::id());
        assert!(identity.start_ticks > 0, "进程创建时间必须为正");
        assert!(
            identity.boot_id.starts_with("windows-boot-"),
            "启动标识格式不符：{}",
            identity.boot_id
        );
        assert_eq!(
            control.identity(u32::MAX - 1),
            None,
            "不存在的 PID 必须返回 None"
        );
    }

    #[test]
    fn boot_id_is_stable_across_calls() {
        let first = windows_boot_id().expect("启动标识必须可读");
        let second = windows_boot_id().expect("启动标识必须可读");
        assert_eq!(first, second, "同一台机器两次读取的启动标识必须一致");
    }

    #[test]
    fn process_creation_time_distinguishes_pid_reuse() {
        let own = windows_process_start_ticks(std::process::id()).expect("自身创建时间必须可读");
        assert!(own > 0);
        assert_eq!(windows_process_start_ticks(u32::MAX - 1), None);
    }

    #[test]
    fn identity_start_utc_self_is_plausible_and_rejects_invalid() {
        let control = WindowsProcessControl::new();
        let identity = control
            .identity(std::process::id())
            .expect("自身身份必须可读");
        let start_utc = control
            .identity_start_utc(&identity)
            .expect("自身绝对启动时间必须可读");
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("系统时间晚于 Unix 纪元")
            .as_millis() as i64;
        assert!(start_utc > 0, "绝对启动时间必须为正");
        assert!(
            start_utc <= now_ms + 1_000,
            "进程启动时间 {start_utc} 不应晚于当前时间 {now_ms}"
        );
        let mut invalid_pid = identity.clone();
        invalid_pid.pid = u32::MAX - 1;
        assert_eq!(control.identity_start_utc(&invalid_pid), None);
        let mut stale_ticks = identity;
        stale_ticks.start_ticks += 1;
        assert_eq!(control.identity_start_utc(&stale_ticks), None);
    }
}

// ---------------------------------------------------------------------------
// Linux：处理器核心绑定行为测试
//
// 绑定走 `sched_setaffinity`（根进程），子进程 fork 时继承；回读用
// `/proc/<pid>/status` 的 `Cpus_allowed_list` 复核，不依赖外部命令。
// ---------------------------------------------------------------------------

#[cfg(all(test, target_os = "linux"))]
mod linux_affinity_tests {
    use super::set_process_affinity;

    /// 解析 `Cpus_allowed_list`（形如 `0-15` 或 `0,2,4-5`）。
    fn parse_allowed_list(text: &str) -> Vec<u32> {
        let mut cores = Vec::new();
        for part in text.split(',') {
            match part.trim().split_once('-') {
                Some((start, end)) => {
                    if let (Ok(start), Ok(end)) =
                        (start.trim().parse::<u32>(), end.trim().parse::<u32>())
                    {
                        cores.extend(start..=end);
                    }
                }
                None => {
                    if let Ok(core) = part.trim().parse::<u32>() {
                        cores.push(core);
                    }
                }
            }
        }
        cores
    }

    fn cpus_allowed_list(pid: u32) -> Vec<u32> {
        std::fs::read_to_string(format!("/proc/{pid}/status"))
            .ok()
            .and_then(|text| {
                text.lines()
                    .find(|line| line.starts_with("Cpus_allowed_list:"))
                    .and_then(|line| line.split(':').nth(1))
                    .map(parse_allowed_list)
            })
            .unwrap_or_default()
    }

    #[test]
    fn linux_affinity_binds_self_to_single_core_and_restores() {
        let pid = std::process::id();
        let before = cpus_allowed_list(pid);
        assert!(!before.is_empty(), "必须能读取本进程 Cpus_allowed_list");
        let target = before[0];

        let mask = set_process_affinity(pid, &[target]).expect("sched_setaffinity 绑定单核应成功");
        assert_eq!(mask, 1u64 << target, "返回掩码应只含目标核 {target}");
        assert_eq!(
            cpus_allowed_list(pid),
            vec![target],
            "绑定后 Cpus_allowed_list 应只剩逻辑核 {target}"
        );

        set_process_affinity(pid, &before).expect("恢复原始处理器集合失败");
        assert_eq!(
            cpus_allowed_list(pid),
            before,
            "恢复后 Cpus_allowed_list 应与原始集合一致"
        );
    }

    #[test]
    fn linux_affinity_rejects_out_of_range_core() {
        let error = set_process_affinity(std::process::id(), &[u32::MAX])
            .expect_err("越界核心序号必须报错");
        assert!(error.to_string().contains("越界"), "{error}");
    }
}

// ---------------------------------------------------------------------------
// 整树挂起/恢复与亲和回读的失败路径单测
//
// 用注入闭包模拟 Windows 的进程树枚举与线程操作，覆盖「树扩展 / 后代失败 /
// 后代退出 / 根失败 / 全不可读 / 超集 / 子集 / 精确匹配」；Windows 运行时
// 行为仍需 Windows 实机复核。
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tree_and_affinity_verdict_tests {
    use super::{
        AffinityReadbackState, TreeStepOutcome, affinity_readback_verdict,
        classify_affinity_readback, stabilize_resume_tree, stabilize_suspend_tree,
    };
    use std::cell::RefCell;

    #[test]
    fn suspend_keeps_enumerating_until_tree_is_stable() {
        // 根挂起后派生出一个新后代：必须继续枚举并挂起它（不能只处理初始快照）。
        let tree = RefCell::new(vec![100u32]);
        let operated = RefCell::new(Vec::new());
        let rolled_back = RefCell::new(Vec::new());
        let result = stabilize_suspend_tree(
            100,
            || tree.borrow().clone(),
            |pid| {
                operated.borrow_mut().push(pid);
                if pid == 100 {
                    tree.borrow_mut().push(101);
                }
                TreeStepOutcome::Applied
            },
            |pid| {
                rolled_back.borrow_mut().push(pid);
                TreeStepOutcome::Applied
            },
        );
        assert!(result.is_ok(), "稳定后应成功：{result:?}");
        assert_eq!(*operated.borrow(), vec![100, 101], "根先挂起，再挂起新后代");
        assert!(rolled_back.borrow().is_empty(), "成功路径不应回滚");
    }

    #[test]
    fn suspend_aggregates_live_descendant_failures_and_rolls_back() {
        let rolled_back = RefCell::new(Vec::new());
        let result = stabilize_suspend_tree(
            100,
            || vec![100, 200, 300],
            |pid| match pid {
                200 => TreeStepOutcome::Failed("拒绝访问".to_owned()),
                300 => TreeStepOutcome::Failed("线程快照失败".to_owned()),
                _ => TreeStepOutcome::Applied,
            },
            |pid| {
                rolled_back.borrow_mut().push(pid);
                TreeStepOutcome::Applied
            },
        );
        let error = result.expect_err("存活后代挂起失败必须报错");
        assert_eq!(
            error.descendants,
            vec![
                (200, "拒绝访问".to_owned()),
                (300, "线程快照失败".to_owned())
            ]
        );
        assert_eq!(error.applied, vec![100], "只有根进程被成功挂起");
        assert_eq!(
            *rolled_back.borrow(),
            vec![100],
            "失败时必须回滚已挂起的根进程"
        );
        assert!(
            error.rollback.is_empty(),
            "回滚成功时不应有回滚失败：{error:?}"
        );
        let text = error.to_string();
        assert!(text.contains("200") && text.contains("拒绝访问"), "{text}");
        assert!(
            text.contains("300") && text.contains("线程快照失败"),
            "{text}"
        );
    }

    #[test]
    fn suspend_treats_exited_descendant_as_success() {
        // 后代在上一次快照后退出（Gone）不是失败，不应产生错误。
        let result = stabilize_suspend_tree(
            100,
            || vec![100, 200],
            |pid| {
                if pid == 100 {
                    TreeStepOutcome::Applied
                } else {
                    TreeStepOutcome::Gone
                }
            },
            |_pid| panic!("成功路径不应回滚"),
        );
        assert!(result.is_ok(), "后代退出不应让暂停失败：{result:?}");
    }

    #[test]
    fn suspend_reports_root_failure_without_touching_descendants() {
        let operated = RefCell::new(Vec::new());
        let result = stabilize_suspend_tree(
            100,
            || vec![100, 200],
            |pid| {
                operated.borrow_mut().push(pid);
                if pid == 100 {
                    TreeStepOutcome::Failed("无权限".to_owned())
                } else {
                    TreeStepOutcome::Applied
                }
            },
            |_pid| panic!("根进程失败时没有可回滚的进程"),
        );
        let error = result.expect_err("根进程挂起失败必须报错");
        assert!(error.root.is_some(), "错误应指明根进程：{error:?}");
        assert_eq!(error.descendants.len(), 0);
        assert!(error.applied.is_empty());
        assert_eq!(*operated.borrow(), vec![100], "根失败后不再操作后代");
    }

    #[test]
    fn suspend_reports_rollback_failure() {
        let result = stabilize_suspend_tree(
            100,
            || vec![100, 200],
            |pid| {
                if pid == 100 {
                    TreeStepOutcome::Applied
                } else {
                    TreeStepOutcome::Failed("拒绝访问".to_owned())
                }
            },
            |_pid| TreeStepOutcome::Failed("恢复失败".to_owned()),
        );
        let error = result.expect_err("后代挂起失败必须报错");
        assert_eq!(error.applied, vec![100]);
        assert_eq!(error.rollback, vec![(100, "恢复失败".to_owned())]);
        assert!(error.to_string().contains("回滚失败"), "{error}");
    }

    #[test]
    fn suspend_unstable_tree_rolls_back_applied_processes() {
        // 进程树持续扩展（每轮都出现新后代）时必须以回滚收尾，不能留下部分挂起状态。
        let tree = RefCell::new(vec![100u32]);
        let rolled_back = RefCell::new(Vec::new());
        let result = stabilize_suspend_tree(
            100,
            || tree.borrow().clone(),
            |pid| {
                tree.borrow_mut().push(pid + 1);
                TreeStepOutcome::Applied
            },
            |pid| {
                rolled_back.borrow_mut().push(pid);
                TreeStepOutcome::Applied
            },
        );
        let error = result.expect_err("树持续扩展必须报错");
        assert!(
            error
                .note
                .as_deref()
                .is_some_and(|note| note.contains("仍在扩展")),
            "错误应说明树未稳定：{error:?}"
        );
        assert!(!error.applied.is_empty());
        assert_eq!(
            rolled_back.borrow().len(),
            error.applied.len(),
            "所有已挂起进程都必须回滚"
        );
        assert!(error.rollback.is_empty());
    }

    #[test]
    fn resume_restores_descendants_before_root() {
        let operated = RefCell::new(Vec::new());
        let rolled_back = RefCell::new(Vec::new());
        let result = stabilize_resume_tree(
            100,
            || vec![100, 200],
            |pid| {
                operated.borrow_mut().push(pid);
                TreeStepOutcome::Applied
            },
            |pid| {
                rolled_back.borrow_mut().push(pid);
                TreeStepOutcome::Applied
            },
        );
        assert!(result.is_ok(), "稳定后应成功：{result:?}");
        assert_eq!(*operated.borrow(), vec![200, 100], "后代先恢复、根最后");
        assert!(rolled_back.borrow().is_empty());
    }

    #[test]
    fn resume_reports_root_failure_and_rolls_back_descendants() {
        let operated = RefCell::new(Vec::new());
        let rolled_back = RefCell::new(Vec::new());
        let result = stabilize_resume_tree(
            100,
            || vec![100, 200],
            |pid| {
                operated.borrow_mut().push(pid);
                if pid == 100 {
                    TreeStepOutcome::Failed("无权限".to_owned())
                } else {
                    TreeStepOutcome::Applied
                }
            },
            |pid| {
                rolled_back.borrow_mut().push(pid);
                TreeStepOutcome::Applied
            },
        );
        assert_eq!(*operated.borrow(), vec![200, 100], "后代先恢复、根最后");
        assert_eq!(
            *rolled_back.borrow(),
            vec![200],
            "根恢复失败必须回滚已恢复后代"
        );
        let error = result.expect_err("根恢复失败必须报错");
        assert!(error.root.is_some(), "错误应指明根进程：{error:?}");
        assert_eq!(error.applied, vec![200]);
    }

    #[test]
    fn resume_keeps_root_suspended_when_descendant_fails() {
        let operated = RefCell::new(Vec::new());
        let rolled_back = RefCell::new(Vec::new());
        let result = stabilize_resume_tree(
            100,
            || vec![100, 200, 300],
            |pid| {
                operated.borrow_mut().push(pid);
                if pid == 300 {
                    TreeStepOutcome::Failed("拒绝访问".to_owned())
                } else {
                    TreeStepOutcome::Applied
                }
            },
            |pid| {
                rolled_back.borrow_mut().push(pid);
                TreeStepOutcome::Applied
            },
        );
        let error = result.expect_err("后代恢复失败必须报错");
        assert_eq!(error.descendants, vec![(300, "拒绝访问".to_owned())]);
        assert_eq!(error.applied, vec![200]);
        assert_eq!(*rolled_back.borrow(), vec![200], "已恢复后代应回滚为挂起");
        assert_eq!(
            *operated.borrow(),
            vec![200, 300],
            "后代未全部恢复时根进程必须保持挂起（不调用恢复）"
        );
    }

    #[test]
    fn resume_reports_rollback_failure_when_descendant_fails() {
        let result = stabilize_resume_tree(
            100,
            || vec![100, 200, 300],
            |pid| {
                if pid == 300 {
                    TreeStepOutcome::Failed("拒绝访问".to_owned())
                } else {
                    TreeStepOutcome::Applied
                }
            },
            |_pid| TreeStepOutcome::Failed("仍是挂起失败".to_owned()),
        );
        let error = result.expect_err("后代恢复失败必须报错");
        assert_eq!(error.rollback, vec![(200, "仍是挂起失败".to_owned())]);
        assert!(error.to_string().contains("回滚失败"), "{error}");
    }

    #[test]
    fn affinity_readback_states_classify_all_cases() {
        let expected = 0b1011usize;
        assert_eq!(
            classify_affinity_readback(expected, Some(expected)),
            AffinityReadbackState::Exact(expected)
        );
        assert_eq!(
            classify_affinity_readback(expected, Some(0b1111)),
            AffinityReadbackState::Superset(0b1111)
        );
        assert_eq!(
            classify_affinity_readback(expected, Some(0b0011)),
            AffinityReadbackState::Subset(0b0011)
        );
        assert_eq!(
            classify_affinity_readback(expected, None),
            AffinityReadbackState::Unreadable
        );
    }

    #[test]
    fn affinity_verdict_rejects_all_unreadable_with_errors() {
        let failure = affinity_readback_verdict(
            0b11,
            &[(100, None), (200, None)],
            Some("Job 创建失败"),
            Some("拒绝访问"),
        )
        .expect_err("全部读不到掩码时必须报错");
        assert!(!failure.had_live_readback);
        assert!(failure.retry.is_empty());
        assert!(failure.message.contains("均读不到"), "{}", failure.message);
        assert!(
            failure.message.contains("Job 创建失败"),
            "必须带 Job 失败原因：{}",
            failure.message
        );
        assert!(
            failure.message.contains("拒绝访问"),
            "必须带最后一次设置错误：{}",
            failure.message
        );
    }

    #[test]
    fn affinity_verdict_rejects_all_unreadable_without_errors() {
        let failure =
            affinity_readback_verdict(0b11, &[(100, None)], None, None).expect_err("必须报错");
        assert!(!failure.had_live_readback);
        assert!(failure.message.contains("均读不到"), "{}", failure.message);
    }

    #[test]
    fn affinity_verdict_rejects_superset_and_subset() {
        let superset =
            affinity_readback_verdict(0b11, &[(100, Some(0b111))], None, None).expect_err("超集");
        assert!(superset.had_live_readback);
        assert_eq!(superset.retry, vec![100]);
        assert!(
            superset.message.contains("超出期望"),
            "{}",
            superset.message
        );

        let subset =
            affinity_readback_verdict(0b111, &[(100, Some(0b11))], None, None).expect_err("子集");
        assert!(subset.had_live_readback);
        assert_eq!(subset.retry, vec![100]);
        assert!(subset.message.contains("少于期望"), "{}", subset.message);
    }

    #[test]
    fn affinity_verdict_accepts_exact_readback_with_exited_siblings() {
        let mask =
            affinity_readback_verdict(0b1011, &[(100, Some(0b1011)), (200, None)], None, None)
                .expect("至少一个存活进程精确匹配即成功（已退出进程不算失败）");
        assert_eq!(mask, 0b1011);
    }
}

#[cfg(all(test, target_os = "linux"))]
mod linux_suspend_idempotency_tests {
    use super::{ProcessRunner, SpawnSpec, SystemProcessRunner};
    use std::time::{Duration, Instant};

    /// 状态轮询超时与间隔：SIGSTOP/SIGCONT 生效与 `/proc` 状态更新有调度延迟，
    /// 只轮询等待、不做「立即读一次就断言」的竞态假设。
    const STATE_POLL_TIMEOUT: Duration = Duration::from_millis(500);
    const STATE_POLL_INTERVAL: Duration = Duration::from_millis(5);

    /// 读取 `/proc/<pid>/stat` 的进程状态字符（`T` = 停止）。
    fn process_state(pid: u32) -> Option<char> {
        let text = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let rest = text.rsplit_once(')')?.1.trim_start();
        rest.chars().next()
    }

    /// 轮询 `/proc/<pid>/stat` 直到状态满足 `accept` 或超时；返回最后读到的状态。
    fn wait_for_state(pid: u32, accept: impl Fn(char) -> bool) -> Option<char> {
        let deadline = Instant::now() + STATE_POLL_TIMEOUT;
        loop {
            let state = process_state(pid);
            if state.is_some_and(&accept) {
                return state;
            }
            if Instant::now() >= deadline {
                return state;
            }
            std::thread::sleep(STATE_POLL_INTERVAL);
        }
    }

    #[test]
    fn repeated_suspend_is_idempotent_and_single_resume_restarts() {
        let runner = SystemProcessRunner::new();
        let spec = SpawnSpec::new("/bin/sh").args(["-c", "sleep 30"]);
        let mut child = runner.spawn(spec).expect("启动 sleep 子进程");
        let pid = child.pid();
        std::thread::sleep(Duration::from_millis(100));

        child.suspend().expect("首次暂停");
        child.suspend().expect("重复暂停应幂等（不叠加挂起计数）");
        assert!(child.is_suspended());
        assert_eq!(
            wait_for_state(pid, |state| state == 'T'),
            Some('T'),
            "暂停后 500ms 内进程状态应变为 T（SIGSTOP 生效）"
        );

        child.resume().expect("一次恢复");
        assert!(!child.is_suspended());
        let resumed_state = wait_for_state(pid, |state| state != 'T');
        assert_ne!(
            resumed_state,
            Some('T'),
            "恢复后 500ms 内进程不应仍处于停止态（SIGCONT 生效）"
        );
        assert!(child.is_running(), "恢复后子进程应继续运行");

        let _ = child.terminate_tree(Duration::from_secs(2));
    }
}
