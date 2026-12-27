//! Browser window backend: no native X11/Wayland selection.

/// Host platform for the window-backend setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WindowBackendHost {
    /// Linux desktop.
    Linux,
    /// Windows desktop.
    Windows,
    /// macOS desktop.
    MacOs,
    /// Browser/other.
    Other,
}

impl WindowBackendHost {
    /// Current host; a browser build is never a native windowing host.
    #[must_use]
    pub fn current() -> Self {
        Self::Other
    }
}

/// Window backend setting is only meaningful on native Linux.
#[must_use]
pub fn window_backend_setting_available(host: WindowBackendHost) -> bool {
    host == WindowBackendHost::Linux
}

/// Current-host convenience.
#[must_use]
pub fn window_backend_setting_available_here() -> bool {
    window_backend_setting_available(WindowBackendHost::current())
}
