//! 审计日志（`<data>/Logs/web-audit.log`，JSONL）。
//!
//! 每条记录字段固定为 `ts,event,peer,outcome,detail?`：
//! - `ts`：Unix 秒（u64）；`event`：`login_ok/login_fail/logout/startup/shutdown/
//!   password_changed/lock_failed`；`peer`：对端 IP 或 `local`（启动/改密/锁失败/关闭）；
//!   `outcome`：`ok`/`invalid_credentials`/`rate_limited`/`busy` 等；`detail` 可选。
//! - **不记录密码、密码哈希、Cookie/会话 ID、CSRF 令牌或请求体/头**；`detail` 仅用固定
//!   原因字符串（`initialized`/`password_changed`/`corrupt_recovered`/`password`/`no_auth`）。
//! - 追加写入；写失败**不影响请求**（返回给调用方继续），但 stderr **只提示一次**。
//! - 文件以 0600 创建（Unix）；追加语义下不改变既有文件权限。

use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::SystemTime;

use serde::Serialize;

use super::unix_seconds;
use crate::LOG_PREFIX;

/// 审计文件名（`<data>/Logs/web-audit.log`）。
pub const AUDIT_LOG_FILE_NAME: &str = "web-audit.log";

/// JSONL 审计日志（线程安全；追加写入）。
#[derive(Debug)]
pub struct AuditLog {
    path: PathBuf,
    write_lock: Mutex<()>,
    failure_warned: AtomicBool,
    failure_count: AtomicU64,
}

#[derive(Debug, Serialize)]
struct AuditRecord<'a> {
    ts: u64,
    event: &'a str,
    peer: &'a str,
    outcome: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    detail: Option<&'a str>,
}

impl AuditLog {
    /// 指向指定 JSONL 文件创建审计日志（目录按需创建；文件首次打开时创建）。
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            write_lock: Mutex::new(()),
            failure_warned: AtomicBool::new(false),
            failure_count: AtomicU64::new(0),
        }
    }

    /// 审计文件路径。
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 追加一条审计记录；写失败不 panic、不阻塞调用方，stderr 仅提示一次。
    pub fn log(&self, event: &str, peer: &str, outcome: &str, detail: Option<&str>) {
        let _guard = self
            .write_lock
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Err(error) = self.append(event, peer, outcome, detail) {
            self.failure_count.fetch_add(1, Ordering::Relaxed);
            if !self.failure_warned.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "{LOG_PREFIX} [警告] 写入审计日志失败（{}）：{error}；后续失败不再重复提示",
                    self.path.display()
                );
            }
        }
    }

    /// 写入失败累计次数（诊断/测试用）。
    #[must_use]
    pub fn failure_count(&self) -> u64 {
        self.failure_count.load(Ordering::Relaxed)
    }

    fn append(
        &self,
        event: &str,
        peer: &str,
        outcome: &str,
        detail: Option<&str>,
    ) -> std::io::Result<()> {
        let record = AuditRecord {
            ts: unix_seconds(SystemTime::now()),
            event,
            peer,
            outcome,
            detail,
        };
        let mut line = serde_json::to_vec(&record).map_err(std::io::Error::other)?;
        line.push(b'\n');
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&self.path)?;
        file.write_all(&line)?;
        file.flush()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-web-audit-{tag}-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建审计单元测试临时目录");
        dir
    }

    #[test]
    fn appends_jsonl_records_with_fixed_fields_and_optional_detail() {
        let dir = temp_dir("jsonl");
        let path = dir.join("Logs").join("web-audit.log");
        let audit = AuditLog::new(&path);
        audit.log("startup", "local", "ok", Some("password"));
        audit.log("login_fail", "127.0.0.1", "invalid_credentials", None);
        let text = std::fs::read_to_string(&path).expect("读取审计日志");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "应追加两条 JSONL：{text}");
        let first: serde_json::Value = serde_json::from_str(lines[0]).expect("JSON");
        assert!(first["ts"].as_u64().is_some());
        assert_eq!(first["event"], "startup");
        assert_eq!(first["peer"], "local");
        assert_eq!(first["outcome"], "ok");
        assert_eq!(first["detail"], "password");
        let second: serde_json::Value = serde_json::from_str(lines[1]).expect("JSON");
        assert_eq!(second["event"], "login_fail");
        assert_eq!(second["peer"], "127.0.0.1");
        assert_eq!(second["outcome"], "invalid_credentials");
        assert!(
            second
                .as_object()
                .is_some_and(|object| !object.contains_key("detail")),
            "detail 缺省时不应写 JSON 键：{second}"
        );
        assert_eq!(audit.failure_count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_failure_is_counted_warned_once_and_never_panics() {
        let dir = temp_dir("failure");
        let path = dir.join("web-audit.log");
        // 让日志路径成为目录：追加写入必然失败。
        std::fs::create_dir_all(&path).expect("创建同名目录");
        let audit = AuditLog::new(&path);
        audit.log("startup", "local", "ok", None);
        audit.log("login_ok", "127.0.0.1", "ok", None);
        audit.log("shutdown", "local", "ok", None);
        assert_eq!(
            audit.failure_count(),
            3,
            "每次写失败都应计数（但仅提示一次）"
        );
        assert!(
            audit.failure_warned.load(Ordering::Relaxed),
            "首次失败后应标记已提示 stderr"
        );
        // 日志路径仍保持目录（未 panic、未破坏现场）。
        assert!(path.is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
