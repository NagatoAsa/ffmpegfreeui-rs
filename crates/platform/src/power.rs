//! 有任务运行时阻止系统休眠/显示器休眠（3FUI `有任务时系统状态` 的跨平台实现）。
//!
//! - Linux：启动 `systemd-inhibit` 子进程持有 logind inhibitor（无 systemd 时返回错误，
//!   调用方降级并提示；不阻塞队列）；
//! - Windows：调用 `SetThreadExecutionState`（必须在 UI 主线程调用；`ES_CONTINUOUS`
//!   在进程退出/模式重置时清除）；
//! - macOS：启动 `caffeinate` 子进程（`-i`/`-s` 防系统休眠，`-d` 防显示器休眠）。
//!
//! 语义是「best-effort」：平台工具缺失/权限不足时返回中文错误，不影响编码本身。
//! 模式切换是幂等的：同一模式重复调用不会重复启动子进程；inhibitor 子进程若被外部
//! 终止，下一次同模式调用会重新拉起（仅一次，不做高频重试）。
//!
//! 验证状态：Linux 已实机验证（`systemd-inhibit` 持有/切换/释放，见
//! `tests/power_inhibit_linux.rs`）；Windows/macOS 仅通过交叉编译检查，**运行时未验证**。

use std::process::Child;
use std::sync::Mutex;

/// 有任务运行时的系统状态（对应 3FUI 三态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PowerMode {
    /// 默认状态（不阻止）。
    Default,
    /// 阻止系统休眠（显示器可关闭）。
    PreventSleep,
    /// 阻止系统休眠与显示器超时关闭。
    PreventDisplaySleep,
}

impl PowerMode {
    /// Linux `systemd-inhibit --what=` 的取值。
    ///
    /// `idle` 只阻止空闲动作（显示器关闭），系统仍可休眠；因此「阻止显示器休眠」
    /// 必须同时阻止 `sleep`，与 Windows `ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED`
    /// 的语义对齐。
    #[must_use]
    pub fn linux_what(self) -> Option<&'static str> {
        match self {
            Self::Default => None,
            Self::PreventSleep => Some("sleep"),
            Self::PreventDisplaySleep => Some("sleep:idle"),
        }
    }

    /// macOS `caffeinate` 参数。
    ///
    /// `-i` 阻止空闲休眠、`-s` 阻止系统休眠；`-d` 追加阻止显示器休眠。
    /// 「阻止显示器休眠」同样保留系统不休眠（否则显示器断言无意义）。
    #[must_use]
    pub fn macos_args(self) -> &'static [&'static str] {
        match self {
            Self::Default => &[],
            Self::PreventSleep => &["-i", "-s"],
            Self::PreventDisplaySleep => &["-i", "-s", "-d"],
        }
    }
}

/// 当前 inhibitor 状态。
struct PowerState {
    mode: PowerMode,
    child: Option<Child>,
    /// 最近一次启动失败的说明（避免重复尝试/刷屏）。
    last_error: Option<String>,
}

impl PowerState {
    const fn new() -> Self {
        Self {
            mode: PowerMode::Default,
            child: None,
            last_error: None,
        }
    }

    /// 模式切换核心（`spawn` 可注入，便于单测不依赖真实 systemd/caffeinate）。
    ///
    /// - 同一模式重复调用：空操作；但 inhibitor 子进程已被外部终止时重新拉起一次
    ///   （上次启动失败的模式不重试，避免每帧刷失败日志）；
    /// - 模式变化：先释放旧 inhibitor，再按新模式启动；启动失败记录错误并返回 `Err`。
    fn transition(
        &mut self,
        mode: PowerMode,
        spawn: &mut dyn FnMut(PowerMode) -> Result<Option<Child>, String>,
    ) -> Result<(), String> {
        if self.mode == mode {
            // 同模式且上次启动失败：保持降级，不重复尝试。
            if self.last_error.is_some() {
                return Ok(());
            }
            // 同模式但 inhibitor 子进程已退出（被外部杀死）：允许重新拉起一次。
            let exited = match self.child.as_mut() {
                Some(child) => matches!(child.try_wait(), Ok(Some(_))),
                None => false,
            };
            if !exited {
                return Ok(());
            }
        }
        stop_child(self);
        self.mode = mode;
        self.last_error = None;
        if mode == PowerMode::Default {
            apply_default();
            return Ok(());
        }
        match spawn(mode) {
            Ok(child) => {
                self.child = child;
                Ok(())
            }
            Err(error) => {
                self.last_error = Some(error.clone());
                Err(error)
            }
        }
    }

    /// 释放 inhibitor 并回到默认状态（退出用；幂等）。
    fn release(&mut self) {
        stop_child(self);
        self.mode = PowerMode::Default;
        self.last_error = None;
        apply_default();
    }
}

static STATE: Mutex<PowerState> = Mutex::new(PowerState::new());

fn lock_state() -> std::sync::MutexGuard<'static, PowerState> {
    match STATE.lock() {
        Ok(guard) => guard,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// 设置系统状态；模式未变化时为幂等空操作。
///
/// 返回 `Err` 仅表示本次切换启动平台 inhibitor 失败；状态会保留为请求模式，
/// 在下次模式变化或 [`shutdown`] 前不会重复尝试。
///
/// Windows 下必须在 UI 主线程调用（`SetThreadExecutionState` 按线程生效）。
pub fn set_mode(mode: PowerMode) -> Result<(), String> {
    let mut state = lock_state();
    state.transition(mode, &mut start_inhibitor)
}

/// 退出/关闭时释放 inhibitor（幂等；无 inhibitor 时无副作用）。
pub fn shutdown() {
    lock_state().release();
}

/// 最近一次失败说明（诊断/日志用）。
pub fn last_error() -> Option<String> {
    lock_state().last_error.clone()
}

fn stop_child(state: &mut PowerState) {
    if let Some(mut child) = state.child.take() {
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(target_os = "linux")]
fn start_inhibitor(mode: PowerMode) -> Result<Option<Child>, String> {
    let what = mode
        .linux_what()
        .ok_or_else(|| "默认状态不需要 inhibitor".to_owned())?;
    let mut command = crate::command::new("systemd-inhibit");
    command
        .args([
            "--what",
            what,
            "--who",
            "ffmpegfreeui-rs",
            "--why",
            "有编码任务正在运行",
            "--mode",
            "block",
            "sleep",
            "infinity",
        ])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    command
        .spawn()
        .map(Some)
        .map_err(|error| format!("启动 systemd-inhibit 失败（需要 systemd/logind）：{error}"))
}

#[cfg(target_os = "macos")]
fn start_inhibitor(mode: PowerMode) -> Result<Option<Child>, String> {
    let args = mode.macos_args();
    let mut command = crate::command::new("caffeinate");
    command
        .args(args)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    command
        .spawn()
        .map(Some)
        .map_err(|error| format!("启动 caffeinate 失败：{error}"))
}

#[cfg(windows)]
fn start_inhibitor(mode: PowerMode) -> Result<Option<Child>, String> {
    apply_windows(mode).map(|()| None)
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn start_inhibitor(_mode: PowerMode) -> Result<Option<Child>, String> {
    Err("当前平台未实现系统休眠抑制".to_owned())
}

#[cfg(windows)]
fn apply_windows(mode: PowerMode) -> Result<(), String> {
    use windows_sys::Win32::System::Power::{
        ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED, SetThreadExecutionState,
    };

    let flags = match mode {
        PowerMode::Default => ES_CONTINUOUS,
        PowerMode::PreventSleep => ES_CONTINUOUS | ES_SYSTEM_REQUIRED,
        PowerMode::PreventDisplaySleep => ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED,
    };
    // SAFETY: SetThreadExecutionState 是标准 Win32 调用，无指针参数。
    let result = unsafe { SetThreadExecutionState(flags) };
    if result == 0 {
        return Err(format!(
            "SetThreadExecutionState 失败：{}",
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

fn apply_default() {
    #[cfg(windows)]
    {
        // 清除本线程的连续执行状态；失败不阻塞退出。
        let _ = apply_windows(PowerMode::Default);
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;

    /// 全局 `STATE` 被多个测试共享，涉及全局状态的用例必须串行。
    static GLOBAL_LOCK: Mutex<()> = Mutex::new(());

    /// 不启动真实平台进程的假启动器：记录调用次数，返回 `None`（无子进程）。
    fn counting_spawner<'a>(
        calls: &'a Cell<usize>,
        result: Result<(), String>,
    ) -> impl FnMut(PowerMode) -> Result<Option<Child>, String> + 'a {
        move |_mode| {
            calls.set(calls.get() + 1);
            result.clone().map(|()| None)
        }
    }

    #[test]
    fn linux_what_mapping() {
        assert_eq!(PowerMode::Default.linux_what(), None);
        assert_eq!(PowerMode::PreventSleep.linux_what(), Some("sleep"));
        assert_eq!(
            PowerMode::PreventDisplaySleep.linux_what(),
            Some("sleep:idle"),
            "阻止显示器休眠必须同时阻止系统休眠"
        );
    }

    #[test]
    fn macos_caffeinate_args() {
        assert!(PowerMode::Default.macos_args().is_empty());
        assert_eq!(PowerMode::PreventSleep.macos_args(), ["-i", "-s"]);
        assert_eq!(
            PowerMode::PreventDisplaySleep.macos_args(),
            ["-i", "-s", "-d"],
            "阻止显示器休眠必须同时保留系统休眠断言"
        );
    }

    #[test]
    fn transition_same_mode_is_idempotent_and_only_spawns_once() {
        let mut state = PowerState::new();
        let calls = Cell::new(0);
        let mut spawn = counting_spawner(&calls, Ok(()));
        assert!(
            state
                .transition(PowerMode::PreventSleep, &mut spawn)
                .is_ok()
        );
        assert!(
            state
                .transition(PowerMode::PreventSleep, &mut spawn)
                .is_ok()
        );
        assert!(
            state
                .transition(PowerMode::PreventSleep, &mut spawn)
                .is_ok()
        );
        assert_eq!(calls.get(), 1, "同一模式重复请求不得重复启动 inhibitor");
        assert_eq!(state.mode, PowerMode::PreventSleep);
        assert!(state.last_error.is_none());
    }

    #[test]
    fn transition_mode_change_restarts_inhibitor_and_default_releases() {
        let mut state = PowerState::new();
        let calls = Cell::new(0);
        let mut spawn = counting_spawner(&calls, Ok(()));
        assert!(
            state
                .transition(PowerMode::PreventSleep, &mut spawn)
                .is_ok()
        );
        assert!(
            state
                .transition(PowerMode::PreventDisplaySleep, &mut spawn)
                .is_ok()
        );
        assert_eq!(calls.get(), 2, "模式变化应重新启动 inhibitor");
        assert_eq!(state.mode, PowerMode::PreventDisplaySleep);
        // 回到默认：不启动新进程，状态清空。
        assert!(state.transition(PowerMode::Default, &mut spawn).is_ok());
        assert_eq!(calls.get(), 2, "默认状态不需要启动进程");
        assert_eq!(state.mode, PowerMode::Default);
        assert!(state.child.is_none());
        assert!(state.last_error.is_none());
    }

    #[test]
    fn transition_failure_is_recorded_and_same_mode_is_not_retried() {
        let mut state = PowerState::new();
        let calls = Cell::new(0);
        let mut spawn = counting_spawner(&calls, Err("模拟失败".to_owned()));
        let first = state.transition(PowerMode::PreventSleep, &mut spawn);
        assert_eq!(first, Err("模拟失败".to_owned()));
        assert_eq!(calls.get(), 1);
        // 失败后保持降级：同模式重复请求不重试、不再报错（平台层幂等）。
        assert!(
            state
                .transition(PowerMode::PreventSleep, &mut spawn)
                .is_ok()
        );
        assert_eq!(calls.get(), 1, "启动失败后同模式不得重复尝试");
        assert_eq!(state.last_error.as_deref(), Some("模拟失败"));
        // 模式变化后允许重新尝试，并清除旧错误。
        let mut ok = counting_spawner(&calls, Ok(()));
        assert!(
            state
                .transition(PowerMode::PreventDisplaySleep, &mut ok)
                .is_ok()
        );
        assert_eq!(calls.get(), 2);
        assert!(state.last_error.is_none());
    }

    /// inhibitor 子进程被外部杀死后，同模式请求允许重新拉起一次。
    #[cfg(unix)]
    #[test]
    fn transition_respawns_when_inhibitor_child_exited_externally() {
        let mut state = PowerState::new();
        let calls = Cell::new(0);
        let mut dying = |_mode: PowerMode| -> Result<Option<Child>, String> {
            calls.set(calls.get() + 1);
            // `true` 立即退出，模拟抑制剂进程被外部终止/意外结束。
            std::process::Command::new("true")
                .spawn()
                .map(Some)
                .map_err(|error| error.to_string())
        };
        assert!(
            state
                .transition(PowerMode::PreventSleep, &mut dying)
                .is_ok()
        );
        assert_eq!(calls.get(), 1);
        // 等待子进程退出，再发同模式请求 → 应重新拉起。
        let mut respawned = false;
        for _ in 0..200 {
            let mut spawn = counting_spawner(&calls, Ok(()));
            let _ = state.transition(PowerMode::PreventSleep, &mut spawn);
            if calls.get() == 2 {
                respawned = true;
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert!(respawned, "inhibitor 子进程退出后应能重新拉起");
    }

    /// 退出清理：释放子进程、状态归零，且重复调用（幂等）不再启动进程。
    #[cfg(unix)]
    #[test]
    fn release_kills_child_and_resets_state() {
        let mut state = PowerState::new();
        let calls = Cell::new(0);
        let mut spawn = |_mode: PowerMode| -> Result<Option<Child>, String> {
            calls.set(calls.get() + 1);
            std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .map(Some)
                .map_err(|error| error.to_string())
        };
        assert!(
            state
                .transition(PowerMode::PreventSleep, &mut spawn)
                .is_ok()
        );
        let pid = state.child.as_ref().expect("应有 inhibitor 子进程").id();
        assert!(state.last_error.is_none());
        state.release();
        assert_eq!(calls.get(), 1);
        assert_eq!(state.mode, PowerMode::Default);
        assert!(state.child.is_none(), "退出时不得残留 inhibitor 子进程");
        assert!(state.last_error.is_none());
        // 幂等：再次 release 不产生副作用。
        state.release();
        assert_eq!(calls.get(), 1);
        // 子进程应已被终止并回收（Linux 检查 /proc；其它 Unix 仅验证状态）。
        #[cfg(target_os = "linux")]
        {
            let proc_path = std::path::Path::new("/proc").join(pid.to_string());
            for _ in 0..100 {
                if !proc_path.exists() {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            assert!(!proc_path.exists(), "退出后 inhibitor 子进程应已终止");
        }
    }

    #[test]
    fn global_default_mode_and_shutdown_are_idempotent() {
        let _guard = GLOBAL_LOCK.lock().expect("全局测试锁可用");
        shutdown();
        assert!(set_mode(PowerMode::Default).is_ok());
        assert!(set_mode(PowerMode::Default).is_ok());
        assert!(last_error().is_none());
        shutdown();
        shutdown();
        let state = lock_state();
        assert_eq!(state.mode, PowerMode::Default);
        assert!(state.child.is_none());
        assert!(state.last_error.is_none());
    }
}
