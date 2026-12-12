#![cfg(target_os = "linux")]

//! Linux `systemd-inhibit` 实机验收：验证「有任务时阻止系统休眠」的开关真能持有与释放。
//!
//! 普通 `cargo test` 不依赖外部程序：未设置环境变量 `FFMPEGFREEUI_RS_REAL_INHIBIT=1`
//! 或环境无 systemd/logind 时直接跳过（只打印跳过原因，不算失败）。
//!
//! 运行（有 systemd 的桌面机）：
//!
//! ```bash
//! FFMPEGFREEUI_RS_REAL_INHIBIT=1 \
//!   scripts/cargo.sh test -p ffmpegfreeui-rs-platform --test power_inhibit_linux -- --nocapture
//! ```
//!
//! 验收点：
//! - `PreventSleep`：`systemd-inhibit --list` 出现本程序的 `what=sleep`、`mode=block` 持有者；
//! - 切到 `PreventDisplaySleep`：旧子进程终止、新持有者为 `what=sleep:idle`（同时阻止系统休眠）；
//! - 切回 `Default`：持有者与子进程都消失（开关释放）；
//! - 再次持有后 `power::shutdown()`：同样释放（退出清理）。

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use ffmpegfreeui_rs_platform::power::{self, PowerMode};

/// inhibitor 的 WHO（与 `power.rs` 中 `--who` 保持一致）。
const WHO: &str = "ffmpegfreeui-rs";
/// 实机验证开关（默认跳过，避免 CI/无 systemd 环境依赖外部程序）。
const ENV_REAL_INHIBIT: &str = "FFMPEGFREEUI_RS_REAL_INHIBIT";
/// 等待 inhibitor 注册/释放的上限。
const WAIT_LIMIT: Duration = Duration::from_secs(5);

/// `systemd-inhibit --list` 中的一行本程序 inhibitor。
#[derive(Debug, Clone, PartialEq, Eq)]
struct Holder {
    /// `systemd-inhibit` 进程（持有 inhibitor 的 `sleep infinity` 子进程）pid。
    pid: u32,
    /// `--what=` 列（`sleep` / `sleep:idle` / ...）。
    what: String,
    /// `--mode=` 列（`block` / `delay`）。
    mode: String,
}

/// 退出兜底：用例失败/提前返回也不残留 inhibitor。
struct ReleaseOnDrop;

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        power::shutdown();
    }
}

/// 列出本程序当前持有的 inhibitor（无 systemd/logind 时返回 `Err`）。
fn holders() -> Result<Vec<Holder>, String> {
    let output = Command::new("systemd-inhibit")
        .args(["--list", "--no-legend"])
        .output()
        .map_err(|error| format!("无法执行 systemd-inhibit：{error}"))?;
    if !output.status.success() {
        return Err(format!(
            "systemd-inhibit --list 失败（无 logind 环境？）：{}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut result = Vec::new();
    for line in stdout.lines() {
        // 列：WHO UID USER PID COMM WHAT WHY MODE（WHY 为中文且不含空格）。
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 7 || fields[0] != WHO {
            continue;
        }
        let Ok(pid) = fields[3].parse::<u32>() else {
            continue;
        };
        result.push(Holder {
            pid,
            what: fields[5].to_owned(),
            mode: fields.last().copied().unwrap_or_default().to_owned(),
        });
    }
    Ok(result)
}

/// 等待本程序出现满足 `predicate` 的 inhibitor。
fn wait_for_holder(predicate: impl Fn(&Holder) -> bool) -> Result<Holder, String> {
    let deadline = Instant::now() + WAIT_LIMIT;
    let mut last = String::new();
    while Instant::now() < deadline {
        match holders() {
            Ok(list) => {
                if let Some(holder) = list.into_iter().find(|holder| predicate(holder)) {
                    return Ok(holder);
                }
                last = "未出现匹配的持有者".to_owned();
            }
            Err(error) => last = error,
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(format!("等待 inhibitor 超时：{last}"))
}

/// 等待给定 pid 的 inhibitor 子进程从 `/proc` 消失（被终止并回收）。
fn wait_until_process_gone(pids: &[u32]) -> Result<(), String> {
    let deadline = Instant::now() + WAIT_LIMIT;
    while Instant::now() < deadline {
        if pids
            .iter()
            .all(|pid| !Path::new("/proc").join(pid.to_string()).exists())
        {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Err(format!("等待 inhibitor 子进程终止超时：{pids:?}"))
}

/// 等待本程序不再持有任何 inhibitor，且给定子进程已终止。
fn wait_until_released(pids: &[u32]) -> Result<(), String> {
    let deadline = Instant::now() + WAIT_LIMIT;
    let mut last = String::new();
    while Instant::now() < deadline {
        let list_empty = match holders() {
            Ok(list) if list.is_empty() => true,
            Ok(list) => {
                last = format!("列表仍显示 {} 个持有者：{list:?}", list.len());
                false
            }
            Err(error) => {
                // 列表失败不影响「子进程已终止」这一半证据，继续等待进程消失。
                last = error;
                true
            }
        };
        let processes_gone = pids
            .iter()
            .all(|pid| !Path::new("/proc").join(pid.to_string()).exists());
        if list_empty && processes_gone {
            return Ok(());
        }
        if list_empty {
            last = format!("inhibitor 子进程仍存活：{pids:?}");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    Err(format!("等待 inhibitor 释放超时：{last}"))
}

#[test]
fn systemd_inhibit_holds_switches_and_releases() {
    if std::env::var_os(ENV_REAL_INHIBIT).is_none() {
        eprintln!(
            "[跳过] 未设置 {ENV_REAL_INHIBIT}=1：systemd-inhibit 实机验证只在有 systemd/logind 的桌面机执行"
        );
        return;
    }
    let _release = ReleaseOnDrop;

    // 0）基线：本程序不应残留 inhibitor（上次异常退出的兜底）。
    power::shutdown();
    let baseline = match holders() {
        Ok(list) => list,
        Err(error) => {
            eprintln!("[跳过] 当前环境不可用（{error}），跳过 systemd-inhibit 实机验证");
            return;
        }
    };
    assert!(
        baseline.is_empty(),
        "初始不应有本程序的 inhibitor：{baseline:?}"
    );

    // 1）阻止系统休眠（对应设置 0 / Windows ES_SYSTEM_REQUIRED）。
    power::set_mode(PowerMode::PreventSleep).expect("有 systemd/logind 时应能持有 inhibitor");
    assert!(power::last_error().is_none(), "成功持有后不应有错误");
    let sleep_holder = wait_for_holder(|holder| holder.what == "sleep")
        .expect("PreventSleep 应注册 what=sleep 的 inhibitor");
    assert_eq!(sleep_holder.mode, "block", "应使用 block 模式");
    eprintln!("PreventSleep 持有者：{sleep_holder:?}");

    // 2）阻止显示器休眠：旧子进程终止，新持有者同时阻止 sleep+idle。
    power::set_mode(PowerMode::PreventDisplaySleep).expect("切换模式应能重新持有 inhibitor");
    let display_holder = wait_for_holder(|holder| holder.what == "sleep:idle")
        .expect("PreventDisplaySleep 应注册 what=sleep:idle 的 inhibitor");
    assert_eq!(display_holder.mode, "block");
    assert_ne!(
        display_holder.pid, sleep_holder.pid,
        "模式切换应重启 inhibitor 子进程"
    );
    wait_until_process_gone(&[sleep_holder.pid]).expect("切换模式后旧 inhibitor 子进程应已终止");
    eprintln!("PreventDisplaySleep 持有者：{display_holder:?}");

    // 3）回到默认：释放 inhibitor 与子进程。
    power::set_mode(PowerMode::Default).expect("回到默认状态不应失败");
    wait_until_released(&[display_holder.pid]).expect("Default 应释放 inhibitor 并终止子进程");
    eprintln!("Default：inhibitor 已释放");

    // 4）再次持有后 shutdown：退出清理路径同样释放。
    power::set_mode(PowerMode::PreventSleep).expect("再次持有 inhibitor");
    let shutdown_holder =
        wait_for_holder(|holder| holder.what == "sleep").expect("再次持有应注册 inhibitor");
    power::shutdown();
    power::shutdown(); // 幂等
    wait_until_released(&[shutdown_holder.pid]).expect("shutdown 应释放 inhibitor 并终止子进程");
    eprintln!("shutdown：inhibitor 已释放");
}
