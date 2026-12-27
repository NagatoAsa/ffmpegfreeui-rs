//! 登录限速（10 次失败/5 分钟/对端 IP，成功清零，429 带 `Retry-After`）。
//!
//! 固定窗口：以该对端 IP 的首次尝试为窗口起点（5 分钟）。每次尝试在密码校验前通过
//! [`LoginLimiter::try_acquire`] **原子地检查并占用**一个额度（单锁内完成）：达到 10 次后
//! 直接拒绝并返回剩余秒数（向上取整，至少 1 秒），不再执行密码校验；校验失败时占用即
//! 失败计数（无需二次记账），成功登录调用 [`LoginLimiter::record_success`] 清零该对端 IP
//! 的记录。窗口到期后自动重新计数。并发尝试无法在“检查”和“计数”之间超限。
//!
//! 仅按 TCP 对端 IP 计数（反代后为反代 IP；**不读取 `X-Forwarded-For` 等转发头**）。
//! 时间由调用方显式传入（`AuthService` 用 `SystemTime::now()`，测试可注入），窗口到期
//! 无需真实等待。

use std::collections::HashMap;
use std::net::IpAddr;
use std::time::{Duration, SystemTime};

/// 每对端 IP 的窗口内最大失败次数。
pub const MAX_LOGIN_FAILURES: u32 = 10;
/// 失败计数窗口长度（5 分钟）。
pub const LOGIN_FAILURE_WINDOW_SECS: u64 = 300;
/// 超过该条目数时清理过期窗口，避免长期运行下无限增长。
const PRUNE_THRESHOLD: usize = 1024;

#[derive(Debug, Clone)]
struct FailureWindow {
    failures: u32,
    window_start: SystemTime,
}

/// 登录失败限速器（按对端 IP 的固定窗口）。
#[derive(Debug, Default)]
pub struct LoginLimiter {
    max_failures: u32,
    window: Duration,
    windows: HashMap<IpAddr, FailureWindow>,
}

impl LoginLimiter {
    /// 生产默认：10 次失败 / 5 分钟 / 对端 IP。
    #[must_use]
    pub fn new() -> Self {
        Self::with_limits(
            MAX_LOGIN_FAILURES,
            Duration::from_secs(LOGIN_FAILURE_WINDOW_SECS),
        )
    }

    /// 自定义上限（测试/嵌入用）。
    #[must_use]
    pub fn with_limits(max_failures: u32, window: Duration) -> Self {
        Self {
            max_failures,
            window,
            windows: HashMap::new(),
        }
    }

    /// 是否被限速：被限速时返回 `Retry-After` 秒数（向上取整，>= 1）。
    #[must_use]
    pub fn is_limited(&self, peer: IpAddr, now: SystemTime) -> Option<u64> {
        let entry = self.windows.get(&peer)?;
        if entry.failures < self.max_failures {
            return None;
        }
        remaining_seconds(entry.window_start, self.window, now)
            .map(|seconds| seconds.min(self.window.as_secs().max(1)))
    }

    /// 原子地检查并占用一次尝试额度（窗口过期则开启新窗口）。
    ///
    /// - 未达上限：`Ok(())`，占用 1 次（按潜在失败计数；密码校验失败后无需再次记账）；
    /// - 已达上限：`Err(retry_after_secs)`，不占用、不延长窗口（调用方应直接 429）。
    ///
    /// 调用方必须在同一把互斥锁内调用本方法（`AuthService` 持有 `Mutex<LoginLimiter>`），
    /// 使“检查 + 占用”与并发线程/请求原子化；成功登录后调用 [`Self::record_success`] 清零。
    pub fn try_acquire(&mut self, peer: IpAddr, now: SystemTime) -> Result<(), u64> {
        if self.windows.len() >= PRUNE_THRESHOLD {
            self.prune(now);
        }
        let max_failures = self.max_failures;
        let window = self.window;
        let entry = self.windows.entry(peer).or_insert(FailureWindow {
            failures: 0,
            window_start: now,
        });
        if remaining_seconds(entry.window_start, window, now).is_none() {
            entry.failures = 0;
            entry.window_start = now;
        }
        if entry.failures >= max_failures {
            let retry_after = remaining_seconds(entry.window_start, window, now)
                .unwrap_or(1)
                .min(window.as_secs().max(1));
            return Err(retry_after);
        }
        entry.failures = entry.failures.saturating_add(1);
        Ok(())
    }

    /// 成功登录：清零该对端 IP 的失败记录。
    pub fn record_success(&mut self, peer: IpAddr) {
        self.windows.remove(&peer);
    }

    /// 清理所有已过期窗口。
    pub fn prune(&mut self, now: SystemTime) {
        self.windows
            .retain(|_, entry| remaining_seconds(entry.window_start, self.window, now).is_some());
    }
}

/// 窗口剩余秒数（向上取整）；窗口已到期/时间溢出返回 `None`。
fn remaining_seconds(window_start: SystemTime, window: Duration, now: SystemTime) -> Option<u64> {
    let end = window_start.checked_add(window)?;
    let remaining = end.duration_since(now).ok()?;
    if remaining.is_zero() {
        return None;
    }
    let seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0);
    Some(seconds.max(1))
}
