//! Browser drag-and-drop is handled by the web shell, not winit.

use std::path::PathBuf;

/// No native file-drop queue in the browser WebUI.
#[must_use]
pub fn take_dropped_paths() -> Vec<PathBuf> {
    Vec::new()
}
