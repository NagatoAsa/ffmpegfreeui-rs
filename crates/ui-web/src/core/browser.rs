//! Pure model for browser-side auxiliary state: the leave-page guard
//! switch. Kept free of `web_sys`/`wasm_bindgen` so it is unit-tested natively.
//!
//! The shared download/copy helpers (URL/file name builders, failure notices
//! and the dirty-guard de-duplication) live in
//! `ffmpegfreeui_rs_ui::remote::browser` so the shared pages and the browser
//! adapter use one implementation; this module only models the DOM listener
//! state machine used by `crate::browser`.

/// `beforeunload` guard state machine: only emit a listener transition when
/// the desired enabled state actually changes.
///
/// `set` returns `Some(enabled)` when the browser adapter must install/remove
/// its listener, and `None` when the desired state is unchanged.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DirtyGuardSwitch {
    /// Whether `set` has been called at least once.
    installed: bool,
    /// Last applied enabled state.
    enabled: bool,
}

impl DirtyGuardSwitch {
    /// Request the guard state; returns the transition to apply, if any.
    #[must_use]
    pub fn set(&mut self, enabled: bool) -> Option<bool> {
        if self.installed && self.enabled == enabled {
            return None;
        }
        self.installed = true;
        self.enabled = enabled;
        Some(enabled)
    }
}

/// 非安全上下文剪贴板 fallback 的隐藏元素描述。
///
/// 必须使用 `<textarea>` 而不是 `<input type=text>`：后者是单行输入，会剥离多行
/// 路径/命令行/任务日志中的换行，导致“复制成功”但内容已损坏。fallback 以原样
/// 文本写入 textarea（`select()` 后 `execCommand('copy')`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FallbackCopyElement {
    /// 元素标签（恒为 `textarea`）。
    pub tag: &'static str,
    /// 原样写入的文本（保留换行）。
    pub value: String,
}

/// 构造 fallback 复制元素（保留多行文本原样）。
#[must_use]
pub fn fallback_copy_element(text: &str) -> FallbackCopyElement {
    FallbackCopyElement {
        tag: "textarea",
        value: text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::{DirtyGuardSwitch, fallback_copy_element};

    #[test]
    fn dirty_guard_switch_only_emits_changes() {
        let mut switch = DirtyGuardSwitch::default();
        assert_eq!(switch.set(true), Some(true));
        assert_eq!(switch.set(true), None);
        assert_eq!(switch.set(false), Some(false));
        assert_eq!(switch.set(false), None);
        assert_eq!(switch.set(true), Some(true));
    }

    #[test]
    fn fallback_copy_uses_textarea_and_preserves_multiline_text() {
        let text = "/media/out/a.mp4\n/media/in/a.mkv\nffmpeg -i in -c:v libx264\nline";
        let element = fallback_copy_element(text);
        assert_eq!(
            element.tag, "textarea",
            "input[type=text] would strip newlines"
        );
        assert_eq!(element.value, text);
        assert!(element.value.matches('\n').count() == 3);
    }
}
