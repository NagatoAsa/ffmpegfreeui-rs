//! 窗口后端启动选择与环境探测。
//!
//! Linux 的 X11 强制路径不修改进程环境：本模块只读环境并给出决定，UI 创建事件循环时通过
//! winit 的 `EventLoopBuilderExtX11::with_x11()` 强制 X11，避免在多线程进程中写环境变量。

use ffmpegfreeui_rs_core::settings::LinuxBackend;

/// Linux 窗口后端环境变量（`auto` / `wayland` / `x11`，优先于设置；重启生效）。
#[cfg(target_os = "linux")]
const LINUX_BACKEND_ENV: &str = "FFMPEGFREEUI_RS_BACKEND";

/// 宿主机平台（用于可测试地判断 Linux 专属“窗口后端”设置是否有效）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowBackendHost {
    /// Linux（X11 / Wayland 后端设置生效）。
    Linux,
    /// Windows（窗口后端设置无效，应隐藏/禁用）。
    Windows,
    /// macOS（窗口后端设置无效）。
    MacOs,
    /// 其它平台（窗口后端设置无效）。
    Other,
}

impl WindowBackendHost {
    /// 当前编译/运行宿主平台。
    #[must_use]
    pub fn current() -> Self {
        #[cfg(target_os = "linux")]
        {
            Self::Linux
        }
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
        {
            Self::Other
        }
    }
}

/// 指定宿主上「设置 → 界面显示 → 窗口后端」是否有效（仅 Linux 的 X11/Wayland 需要）。
///
/// Windows/macOS 的窗口由系统管理，`ui.linux_backend` 设置无作用，设置页应隐藏该行。
#[must_use]
pub fn window_backend_setting_available(host: WindowBackendHost) -> bool {
    host == WindowBackendHost::Linux
}

/// 当前宿主上「窗口后端」设置是否有效。
#[must_use]
pub fn window_backend_setting_available_here() -> bool {
    window_backend_setting_available(WindowBackendHost::current())
}

/// 已完成解析与必要环境准备的窗口后端选择。
///
/// 非 Linux 平台不读取或修改窗口环境，实例为空结构。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedWindowBackend {
    /// Linux 进程启动时最终采用的后端信息。
    #[cfg(target_os = "linux")]
    pub linux: LinuxWindowBackend,
}

/// Linux 窗口后端的启动解析结果（用于 UI 原样输出既有诊断日志）。
#[cfg(target_os = "linux")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinuxWindowBackend {
    /// `FFMPEGFREEUI_RS_BACKEND` 原始取值；未设置时为 `None`。
    pub backend_override: Option<String>,
    /// 设置项与 `FFMPEGFREEUI_RS_BACKEND` 合并后请求的后端；`Auto` 仍表示自动探测。
    pub requested: LinuxBackend,
    /// 请求 X11 且 `DISPLAY` 非空；是否需由 winit builder 强制由 [`Self::force_x11`] 决定。
    pub use_x11: bool,
    /// 需要通过 winit builder 强制 X11，精确复现旧实现清除 `WAYLAND_DISPLAY` 后的实际分支。
    ///
    /// 若 `WAYLAND_SOCKET` 非空，旧实现清掉 `WAYLAND_DISPLAY` 后 winit 仍会选择 Wayland；
    /// 此时本字段为 `false`，保留该行为，不额外强制后端。
    pub force_x11: bool,
    /// 强制 X11 生效后的会话呈现状态；X11 生效时为 `false`，否则按当前环境探测。
    pub wayland: bool,
}

/// 解析窗口后端与 Linux 会话环境，返回给 UI 的只读启动决定。
///
/// 本函数只读取进程环境，不调用 `set_var`/`remove_var`，可在任意线程安全调用。
/// Linux 选择 X11 且存在 `DISPLAY` 时返回 `use_x11 = true`；需要强制 winit 时
/// `force_x11 = true`（`WAYLAND_SOCKET` 为空），UI 在创建事件循环时据此调用
/// `winit::platform::x11::EventLoopBuilderExtX11::with_x11()` 选择 XWayland，
/// 从而保留拖放支持而无需改动进程级环境。项目主路径在 `app::main` 加载设置后尽早调用
/// 一次并把结果传给 UI，避免启动期间重复探测。
pub fn prepare_window_backend(configured: LinuxBackend) -> PreparedWindowBackend {
    #[cfg(target_os = "linux")]
    {
        let backend_override = std::env::var(LINUX_BACKEND_ENV).ok();
        let requested = resolve_linux_backend(configured, backend_override.as_deref());
        let display_available = std::env::var_os("DISPLAY").is_some_and(|value| !value.is_empty());
        let use_x11 = requested == LinuxBackend::X11 && display_available;
        let wayland_socket =
            std::env::var_os("WAYLAND_SOCKET").is_some_and(|value| !value.is_empty());
        let force_x11 = use_x11 && !wayland_socket;
        // 原实现通过清除 WAYLAND_DISPLAY 让 winit 自动选 X11；现在改为 builder 强制 X11，
        // 因此强制生效时对外呈现的 Wayland 状态恒为 false，其余情况仍按环境探测。
        let wayland = !use_x11 && detect_wayland();
        PreparedWindowBackend {
            linux: LinuxWindowBackend {
                backend_override,
                requested,
                use_x11,
                force_x11,
                wayland,
            },
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = configured;
        PreparedWindowBackend {}
    }
}

/// 解析 Linux 窗口后端：环境变量(`FFMPEGFREEUI_RS_BACKEND`)优先于设置。
///
/// `Auto` 保持当前会话默认（有 Wayland 用 Wayland，否则 X11）；`X11` 会让 UI
/// 通过 winit builder 强制 XWayland（用户反馈：Wayland 原生模式无法拖拽文件）。
#[cfg(target_os = "linux")]
fn resolve_linux_backend(mode: LinuxBackend, env_override: Option<&str>) -> LinuxBackend {
    match env_override.map(str::trim) {
        Some(value) if value.eq_ignore_ascii_case("x11") => LinuxBackend::X11,
        Some(value) if value.eq_ignore_ascii_case("wayland") => LinuxBackend::Wayland,
        Some(value) if value.eq_ignore_ascii_case("auto") => mode,
        _ => mode,
    }
}

/// 当前会话是否应视为 Wayland。
///
/// 条件：`WAYLAND_DISPLAY` 非空，且 `WINIT_UNIX_BACKEND` 未被显式设为 `x11`
/// （兼容旧 winit 的 X11 强制约定）。显式 X11 会话由 UI 通过
/// `EventLoopBuilderExtX11::with_x11()` 强制，本探测仅用于未强制 X11 时的状态展示。
#[cfg(target_os = "linux")]
fn detect_wayland() -> bool {
    let has_wayland_display =
        std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty());
    let forced_x11 =
        std::env::var("WINIT_UNIX_BACKEND").is_ok_and(|value| value.eq_ignore_ascii_case("x11"));
    has_wayland_display && !forced_x11
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn linux_backend_env_and_settings_resolve() {
        assert_eq!(
            resolve_linux_backend(LinuxBackend::Auto, None),
            LinuxBackend::Auto
        );
        assert_eq!(
            resolve_linux_backend(LinuxBackend::Wayland, None),
            LinuxBackend::Wayland
        );
        assert_eq!(
            resolve_linux_backend(LinuxBackend::Auto, Some("x11")),
            LinuxBackend::X11
        );
        assert_eq!(
            resolve_linux_backend(LinuxBackend::X11, Some("wayland")),
            LinuxBackend::Wayland
        );
        assert_eq!(
            resolve_linux_backend(LinuxBackend::Auto, Some(" X11 ")),
            LinuxBackend::X11
        );
        assert_eq!(
            resolve_linux_backend(LinuxBackend::Wayland, Some("bogus")),
            LinuxBackend::Wayland
        );
    }
}

#[cfg(test)]
mod host_tests {
    use super::*;

    #[test]
    fn window_backend_setting_is_linux_only() {
        assert!(window_backend_setting_available(WindowBackendHost::Linux));
        assert!(!window_backend_setting_available(
            WindowBackendHost::Windows
        ));
        assert!(!window_backend_setting_available(WindowBackendHost::MacOs));
        assert!(!window_backend_setting_available(WindowBackendHost::Other));
        // 当前宿主结果与平台条件一致。
        #[cfg(target_os = "linux")]
        assert!(window_backend_setting_available_here());
        #[cfg(not(target_os = "linux"))]
        assert!(!window_backend_setting_available_here());
    }
}
