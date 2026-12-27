//! Browser input policy: there is no desktop wheel-lines setting.

/// System wheel scroll lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WheelScrollLines {
    /// Unknown / browser default.
    Unknown,
    /// Disabled.
    Disabled,
    /// Page.
    Page,
    /// Lines.
    Lines(u16),
}

/// Map a raw integer setting to [`WheelScrollLines`].
#[must_use]
pub fn wheel_scroll_lines_from_raw(raw: i32) -> WheelScrollLines {
    if raw == 0 {
        WheelScrollLines::Disabled
    } else if raw < 0 {
        WheelScrollLines::Page
    } else {
        WheelScrollLines::Lines(raw.min(i32::from(u16::MAX)) as u16)
    }
}

/// Browser has no such OS setting.
#[must_use]
pub fn wheel_scroll_lines() -> WheelScrollLines {
    WheelScrollLines::Unknown
}
