//! 队列引擎测试共用工具：真实子进程运行器。
//!
//! 实现 `ffmpegfreeui_rs_core::queue::ProcessRunner` 端口：
//! - 用 `std::process::Command` + `process_group(0)` 启动真实子进程；
//! - 后台线程按 `\r` / `\n` 切行（兼容 ffmpeg 进度行），通过 crossbeam 通道投递；
//! - 暂停/恢复/终止用 `libc::kill` 向进程组发 SIGSTOP/SIGCONT/SIGTERM→SIGKILL；
//! - 记录 spawn 参数顺序、并发峰值、暂停/恢复/终止调用次数，供测试断言。
//!
//! 同时被 `queue_engine.rs`（假 planner + `sh` 脚本）与 `queue_integration.rs`
//! （真实 ffmpeg）引用。

#![allow(dead_code)] // 两个测试目标共用，各目标只用到其中一部分辅助方法。

use std::io::Read;
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use ffmpegfreeui_rs_core::queue::{
    ChildHandle, ExitInfo, LineEvent, ProcessError, ProcessRunner, SpawnSpec,
};

/// 启动失败属于「可执行文件正被写入」的短暂状态（Unix `ETXTBSY`）时的重试预算。
///
/// 并行测试写假可执行夹具（`fs::write` 短暂持有写 fd）时，其它测试 fork 出的子进程会
/// 继承该 fd 直到 exec；此时本测试 exec 自己的脚本会得到 `ETXTBSY`。在预算内小间隔
/// 重试即可，其它启动错误仍立即失败。
const SPAWN_BUSY_RETRY_BUDGET: Duration = Duration::from_secs(2);
/// `ETXTBSY` 重试间隔。
const SPAWN_BUSY_RETRY_INTERVAL: Duration = Duration::from_millis(10);

/// 测试临时目录守卫（Drop 时递归删除）。
pub struct TempDir {
    path: std::path::PathBuf,
}

impl TempDir {
    /// 创建唯一临时目录。
    pub fn new(tag: &str) -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("系统时间早于 UNIX_EPOCH")
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-engine-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&path).expect("创建测试临时目录");
        Self { path }
    }

    /// 目录路径。
    pub fn path(&self) -> &std::path::Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.path).ok();
    }
}

/// 真实子进程运行器（测试端口实现）。
#[derive(Clone, Default)]
pub struct StdRunner {
    spawn_argv: Arc<Mutex<Vec<Vec<String>>>>,
    spawn_program: Arc<Mutex<Vec<String>>>,
    current: Arc<AtomicUsize>,
    max_concurrent: Arc<AtomicUsize>,
    suspend_count: Arc<AtomicUsize>,
    resume_count: Arc<AtomicUsize>,
    terminate_count: Arc<AtomicUsize>,
    /// 读取线程启动前的延迟（正常测试为 0；回归测试用来确定性暴露 `try_wait` 竞态）。
    reader_delay: Duration,
}

impl StdRunner {
    /// 新建运行器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 构造一个让 stdout/stderr 读取线程延迟启动的测试运行器。
    ///
    /// 仅用于回归 `try_wait` 必须等待读取线程排空输出后才报告退出；生产测试默认用
    /// [`StdRunner::new`]（延迟 0）。
    pub fn with_reader_delay(delay: Duration) -> Self {
        Self {
            reader_delay: delay,
            ..Self::default()
        }
    }

    /// 每次 spawn 的 argv 序列（按调用顺序）。
    pub fn spawn_argv(&self) -> Vec<Vec<String>> {
        self.spawn_argv.lock().expect("spawn 记录锁").clone()
    }

    /// 每次 spawn 的 program 序列。
    pub fn spawn_programs(&self) -> Vec<String> {
        self.spawn_program.lock().expect("spawn 记录锁").clone()
    }

    /// 并发峰值（同时运行的子进程数）。
    pub fn max_concurrent(&self) -> usize {
        self.max_concurrent.load(Ordering::SeqCst)
    }

    /// suspend 调用次数。
    pub fn suspend_count(&self) -> usize {
        self.suspend_count.load(Ordering::SeqCst)
    }

    /// resume 调用次数。
    pub fn resume_count(&self) -> usize {
        self.resume_count.load(Ordering::SeqCst)
    }

    /// terminate_tree 调用次数。
    pub fn terminate_count(&self) -> usize {
        self.terminate_count.load(Ordering::SeqCst)
    }
}

impl ProcessRunner for StdRunner {
    fn spawn(&self, spec: SpawnSpec) -> Result<Box<dyn ChildHandle>, ProcessError> {
        let mut command = Command::new(&spec.program);
        command.args(&spec.argv);
        if let Some(cwd) = &spec.cwd {
            command.current_dir(cwd);
        }
        command
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // 独立进程组：便于暂停/恢复/终止整棵进程树。
        command.process_group(0);
        let spawn_deadline = Instant::now() + SPAWN_BUSY_RETRY_BUDGET;
        let mut child = loop {
            match command.spawn() {
                Ok(child) => break child,
                Err(error)
                    if error.raw_os_error() == Some(libc::ETXTBSY)
                        && Instant::now() < spawn_deadline =>
                {
                    thread::sleep(SPAWN_BUSY_RETRY_INTERVAL);
                }
                Err(error) => {
                    return Err(ProcessError::Spawn(format!("{:?}：{error}", spec.program)));
                }
            }
        };
        let pid = i32::try_from(child.id()).map_err(|_| ProcessError::Spawn("pid 溢出".into()))?;
        self.spawn_argv
            .lock()
            .expect("spawn 记录锁")
            .push(spec.argv.clone());
        self.spawn_program
            .lock()
            .expect("spawn 记录锁")
            .push(spec.program.display().to_string());
        let now = self.current.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_concurrent.fetch_max(now, Ordering::SeqCst);
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| ProcessError::Spawn("stdout 未重定向".into()))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| ProcessError::Spawn("stderr 未重定向".into()))?;
        let (stdout_tx, stdout_rx) = unbounded();
        let (stderr_tx, stderr_rx) = unbounded();
        let stdout_reader_done = Arc::new(AtomicBool::new(false));
        let stderr_reader_done = Arc::new(AtomicBool::new(false));
        let reader_delay = self.reader_delay;
        spawn_line_reader(
            stdout,
            stdout_tx,
            Arc::clone(&stdout_reader_done),
            reader_delay,
        );
        spawn_line_reader(
            stderr,
            stderr_tx,
            Arc::clone(&stderr_reader_done),
            reader_delay,
        );
        Ok(Box::new(StdChild {
            child,
            pid,
            stdout_rx,
            stderr_rx,
            stdout_reader_done,
            stderr_reader_done,
            current: self.current.clone(),
            suspend_count: self.suspend_count.clone(),
            resume_count: self.resume_count.clone(),
            terminate_count: self.terminate_count.clone(),
            exited: None,
            suspended: false,
        }))
    }
}

/// 真实子进程句柄（测试端口实现）。
struct StdChild {
    child: Child,
    pid: i32,
    stdout_rx: Receiver<LineEvent>,
    stderr_rx: Receiver<LineEvent>,
    /// stdout/stderr 读取线程是否已读到 EOF 并把全部行送入通道。
    ///
    /// 引擎以 `try_wait` 判定阶段结束，随后只用 `try_recv` 排空输出；若此时读取线程
    /// 尚未送达管道里的最后几行，校验/扫描累加器会拿到空输出（高并行负载下偶发）。
    /// 因此 `try_wait` 必须在两条读取线程都结束后才报告退出。
    stdout_reader_done: Arc<AtomicBool>,
    stderr_reader_done: Arc<AtomicBool>,
    current: Arc<AtomicUsize>,
    suspend_count: Arc<AtomicUsize>,
    resume_count: Arc<AtomicUsize>,
    terminate_count: Arc<AtomicUsize>,
    exited: Option<ExitInfo>,
    suspended: bool,
}

impl StdChild {
    fn mark_exit(&mut self, status: std::process::ExitStatus) {
        if self.exited.is_none() {
            self.exited = Some(ExitInfo {
                success: status.success(),
                code: status.code(),
            });
            self.current.fetch_sub(1, Ordering::SeqCst);
            self.suspended = false;
        }
    }
}

impl ChildHandle for StdChild {
    fn pid(&self) -> u32 {
        self.pid.unsigned_abs()
    }

    fn stdout_lines(&self) -> &Receiver<LineEvent> {
        &self.stdout_rx
    }

    fn stderr_lines(&self) -> &Receiver<LineEvent> {
        &self.stderr_rx
    }

    fn try_wait(&mut self) -> Result<Option<ExitInfo>, ProcessError> {
        if let Some(exit) = self.exited {
            return Ok(Some(exit));
        }
        match self
            .child
            .try_wait()
            .map_err(|error| ProcessError::Wait(error.to_string()))?
        {
            Some(status) => {
                // 子进程退出不等于输出已送达：等待读取线程排空管道，避免丢失末尾行。
                if !self.stdout_reader_done.load(Ordering::SeqCst)
                    || !self.stderr_reader_done.load(Ordering::SeqCst)
                {
                    return Ok(None);
                }
                self.mark_exit(status);
                Ok(self.exited)
            }
            None => Ok(None),
        }
    }

    fn wait(&mut self) -> Result<ExitInfo, ProcessError> {
        loop {
            if let Some(exit) = self.try_wait()? {
                return Ok(exit);
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn suspend(&mut self) -> Result<(), ProcessError> {
        self.suspend_count.fetch_add(1, Ordering::SeqCst);
        signal_group(self.pid, libc::SIGSTOP)?;
        self.suspended = true;
        Ok(())
    }

    fn resume(&mut self) -> Result<(), ProcessError> {
        self.resume_count.fetch_add(1, Ordering::SeqCst);
        signal_group(self.pid, libc::SIGCONT)?;
        self.suspended = false;
        Ok(())
    }

    fn terminate_tree(&mut self, grace: Duration) -> Result<(), ProcessError> {
        self.terminate_count.fetch_add(1, Ordering::SeqCst);
        if self.try_wait()?.is_some() {
            return Ok(());
        }
        if self.suspended {
            let _ = signal_group(self.pid, libc::SIGCONT);
            self.suspended = false;
        }
        let _ = signal_group(self.pid, libc::SIGTERM);
        let deadline = Instant::now() + grace;
        loop {
            if self.try_wait()?.is_some() {
                return Ok(());
            }
            if Instant::now() >= deadline {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        let _ = signal_group(self.pid, libc::SIGKILL);
        let kill_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if self.try_wait()?.is_some() {
                return Ok(());
            }
            if Instant::now() >= kill_deadline {
                return Err(ProcessError::Operation(format!(
                    "进程组 {} 在 SIGKILL 后仍未退出",
                    self.pid
                )));
            }
            thread::sleep(Duration::from_millis(10));
        }
    }
}

/// 向进程组（负 pid）发送信号。
fn signal_group(pid: i32, signal: i32) -> Result<(), ProcessError> {
    // SAFETY: `kill` 是线程安全的系统调用；pid 取自真实子进程且已建立独立进程组。
    let result = unsafe { libc::kill(-pid, signal) };
    if result == 0 {
        Ok(())
    } else {
        Err(ProcessError::Operation(format!(
            "向进程组 {pid} 发送信号 {signal} 失败：{}",
            std::io::Error::last_os_error()
        )))
    }
}

/// 后台读线程：按 `\r` / `\n`（CRLF 视为一个分隔符）切行并投递事件。
fn spawn_line_reader<R: Read + Send + 'static>(
    mut reader: R,
    tx: Sender<LineEvent>,
    done: Arc<AtomicBool>,
    start_delay: Duration,
) {
    thread::spawn(move || {
        struct DoneFlag(Arc<AtomicBool>);
        impl Drop for DoneFlag {
            fn drop(&mut self) {
                self.0.store(true, Ordering::SeqCst);
            }
        }
        let _done = DoneFlag(done);
        if !start_delay.is_zero() {
            thread::sleep(start_delay);
        }
        let mut chunk = [0u8; 4096];
        let mut pending: Vec<u8> = Vec::new();
        loop {
            match reader.read(&mut chunk) {
                Ok(0) => break,
                Ok(read) => {
                    for &byte in &chunk[..read] {
                        if byte == b'\n' || byte == b'\r' {
                            if !pending.is_empty() {
                                let text = String::from_utf8_lossy(&pending).into_owned();
                                pending.clear();
                                if tx.send(LineEvent::Line(text)).is_err() {
                                    return;
                                }
                            }
                        } else {
                            pending.push(byte);
                            if pending.len() > 256 * 1024 {
                                let text = String::from_utf8_lossy(&pending).into_owned();
                                pending.clear();
                                if tx
                                    .send(LineEvent::Truncated {
                                        text,
                                        dropped_bytes: 0,
                                    })
                                    .is_err()
                                {
                                    return;
                                }
                            }
                        }
                    }
                }
                Err(error) => {
                    let _ = tx.send(LineEvent::Error(error.to_string()));
                    return;
                }
            }
        }
        if !pending.is_empty() {
            let _ = tx.send(LineEvent::Line(
                String::from_utf8_lossy(&pending).into_owned(),
            ));
        }
    });
}
