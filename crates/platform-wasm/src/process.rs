//! Browser process-runner stubs.
//!
//! A browser tab cannot spawn FFmpeg. The real port moves queue/FFmpeg execution
//! to the server and consumes it through the HTTP/SSE API. These stubs keep the
//! existing benchmark/probe UI modules compiling and fail explicitly at runtime.

use std::path::PathBuf;
use std::sync::mpsc::Receiver;
use std::time::Duration;

/// One line from a child process.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineEvent {
    /// Normal line.
    Line(String),
    /// Truncated line.
    Truncated {
        /// Kept text.
        text: String,
        /// Dropped bytes.
        dropped_bytes: usize,
    },
    /// Read error.
    Error(String),
}

impl LineEvent {
    /// Text payload.
    #[must_use]
    pub fn text(&self) -> &str {
        match self {
            Self::Line(text) | Self::Truncated { text, .. } => text,
            Self::Error(message) => message,
        }
    }

    /// Complete line?
    #[must_use]
    pub fn is_line(&self) -> bool {
        matches!(self, Self::Line(_))
    }
}

impl std::fmt::Display for LineEvent {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.text())
    }
}

/// Child-process error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessError {
    message: String,
}

impl ProcessError {
    /// Construct an error.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl std::fmt::Display for ProcessError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ProcessError {}

/// Exit status placeholder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitStatus {
    code: i32,
}

impl ExitStatus {
    /// Exit code.
    #[must_use]
    pub fn code(&self) -> Option<i32> {
        Some(self.code)
    }
}

/// Spawn specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnSpec {
    /// Program.
    pub program: PathBuf,
    /// Arguments.
    pub argv: Vec<String>,
    /// Working directory.
    pub cwd: Option<PathBuf>,
    /// Whether stdout carries progress.
    pub extra_redirect_progress: bool,
}

impl SpawnSpec {
    /// New spec.
    #[must_use]
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            argv: Vec::new(),
            cwd: None,
            extra_redirect_progress: false,
        }
    }

    /// Append an argument.
    #[must_use]
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.argv.push(arg.into());
        self
    }

    /// Append arguments.
    #[must_use]
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.argv.extend(args.into_iter().map(Into::into));
        self
    }

    /// Set cwd.
    #[must_use]
    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    /// Set progress redirection.
    #[must_use]
    pub fn extra_redirect_progress(mut self, enabled: bool) -> Self {
        self.extra_redirect_progress = enabled;
        self
    }
}

/// Running child handle; never produced in the browser stub.
#[derive(Debug)]
pub struct ChildHandle {
    _stdout: Option<Receiver<LineEvent>>,
    _stderr: Option<Receiver<LineEvent>>,
}

impl ChildHandle {
    /// Pid.
    #[must_use]
    pub fn pid(&self) -> u32 {
        0
    }

    /// Take stdout receiver.
    pub fn take_stdout_events(&mut self) -> Option<Receiver<LineEvent>> {
        self._stdout.take()
    }

    /// Take stderr receiver.
    pub fn take_stderr_events(&mut self) -> Option<Receiver<LineEvent>> {
        self._stderr.take()
    }

    /// Non-blocking wait: 浏览器端没有子进程，显式失败（不伪装“仍在运行”）。
    pub fn try_wait(&mut self) -> Result<Option<ExitStatus>, ProcessError> {
        Err(ProcessError::new(
            "Web 端不支持查询本地子进程状态；请通过远端 service API 执行",
        ))
    }

    /// Wait: 浏览器端没有子进程，显式失败（不伪造退出状态）。
    pub fn wait(&mut self) -> Result<ExitStatus, ProcessError> {
        Err(ProcessError::new(
            "Web 端不支持等待本地子进程；请通过远端 service API 执行",
        ))
    }

    /// Wait with timeout: 浏览器端没有子进程，显式失败（不伪造“超时/仍运行”）。
    pub fn wait_timeout(&mut self, _timeout: Duration) -> Result<Option<ExitStatus>, ProcessError> {
        Err(ProcessError::new(
            "Web 端不支持等待本地子进程；请通过远端 service API 执行",
        ))
    }

    /// Terminate process tree: 浏览器端没有子进程，显式失败（不伪装终止成功）。
    pub fn terminate_tree(&mut self, _grace: Duration) -> Result<(), ProcessError> {
        Err(ProcessError::new(
            "Web 端不支持终止本地子进程；请通过远端 service API 执行",
        ))
    }
}

/// Process runner abstraction.
pub trait ProcessRunner: Send + Sync {
    /// Spawn.
    fn spawn(&self, spec: SpawnSpec) -> Result<ChildHandle, ProcessError>;
}

/// System runner is unavailable in the browser.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemProcessRunner;

impl SystemProcessRunner {
    /// New runner.
    #[must_use]
    pub fn new() -> Self {
        Self
    }
}

impl ProcessRunner for SystemProcessRunner {
    fn spawn(&self, _spec: SpawnSpec) -> Result<ChildHandle, ProcessError> {
        Err(ProcessError::new(
            "Web 端不支持本地子进程；请通过远端 service API 执行",
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn child_handle_operations_never_fake_success() {
        let mut handle = ChildHandle {
            _stdout: None,
            _stderr: None,
        };
        assert!(handle.try_wait().is_err());
        assert!(handle.wait().is_err());
        assert!(handle.wait_timeout(Duration::from_secs(1)).is_err());
        assert!(handle.terminate_tree(Duration::from_secs(1)).is_err());
    }
}
