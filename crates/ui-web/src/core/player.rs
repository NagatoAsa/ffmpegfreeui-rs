//! Pure player model for the browser WebUI.
//!
//! The browser plays media through a native `<video controls>` / `<audio controls>`
//! element overlaid on the egui canvas content area and fed by the same-origin
//! `/api/v1/media?path=` endpoint (Cookie session, Range/206). This module holds
//! the target-independent parts so they are unit-tested natively:
//!
//! - same-origin media URL with byte-wise percent-encoded path;
//! - `<video>` vs `<audio>` element choice from the file extension (audio
//!   extensions mirror the shared `FilePicker` audio filter; everything else is
//!   a video element, including unknown extensions so the browser reports an
//!   unsupported-format error);
//! - the media state machine (`Loading/Ready/Playing/Paused/Ended/Error`),
//!   including Chinese error mapping (media error codes + HTTP preflight status)
//!   and generation guards so late errors from a closed/replaced element are
//!   dropped;
//! - CSS overlay rect conversion: egui logical points × `pixels_per_point`,
//!   then physical canvas pixels → CSS pixels + canvas origin;
//! - the fixed-position style above the WebGL canvas.
//!
//! The DOM adapter (`crate::player::DomPlayer`) owns element creation/listeners
//! and delegates every decision to this model. No local ffplay/ffmpeg, no
//! background audio and no custom decoding are involved.

use std::path::{Path, PathBuf};

use ffmpegfreeui_rs_ui::file_picker::is_audio_extension;
use ffmpegfreeui_rs_ui::remote::player::{PlayerState, PlayerStatusView};

/// Same-origin media endpoint (`GET/HEAD /api/v1/media?path=`).
pub const MEDIA_ENDPOINT: &str = "/api/v1/media";
/// DOM id of the overlay element (unique: only one player exists at a time).
pub const PLAYER_ELEMENT_ID: &str = "ffmpegfreeui-player";
/// CSS z-index placing the overlay above the WebGL canvas (which has no z-index).
pub const PLAYER_Z_INDEX: i32 = 1;

/// Which media element represents the opened file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MediaElementKind {
    /// `<video controls>`.
    #[default]
    Video,
    /// `<audio controls>`.
    Audio,
}

impl MediaElementKind {
    /// HTML tag name.
    #[must_use]
    pub fn tag(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Audio => "audio",
        }
    }
}

/// Percent-encode a URI component (RFC 3986 unreserved bytes kept; everything
/// else encoded byte-wise as UTF-8 `%XX` uppercase). Avoids a new dependency
/// and matches the server's query percent-decoding (`+` → `%2B`, space → `%20`).
#[must_use]
pub fn percent_encode(input: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(char::from(HEX[usize::from(byte >> 4)]));
            out.push(char::from(HEX[usize::from(byte & 0x0f)]));
        }
    }
    out
}

/// Same-origin media URL (`/api/v1/media?path=<encoded>`); the relative URL
/// sends the session cookie automatically and satisfies CSP `media-src 'self'`.
#[must_use]
pub fn media_url(path: &Path) -> String {
    format!(
        "{MEDIA_ENDPOINT}?path={}",
        percent_encode(&path.to_string_lossy())
    )
}

/// Element kind for a media path: audio extensions use `<audio>`, everything
/// else uses `<video>` (the browser decides decodability).
///
/// Reuses the shared [`is_audio_extension`] classifier from the `FilePicker`
/// audio filter (single source of truth for audio suffixes).
#[must_use]
pub fn element_kind(path: &Path) -> MediaElementKind {
    match path.extension().and_then(|extension| extension.to_str()) {
        Some(extension) if is_audio_extension(extension) => MediaElementKind::Audio,
        _ => MediaElementKind::Video,
    }
}

/// CSS-pixel overlay rect.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CssRect {
    /// Left offset (CSS px).
    pub left: f64,
    /// Top offset (CSS px).
    pub top: f64,
    /// Width (CSS px).
    pub width: f64,
    /// Height (CSS px).
    pub height: f64,
}

/// Convert an egui logical-point rect to physical pixels (`× pixels_per_point`).
///
/// Invalid/non-positive `ppp` falls back to 1. Inverted rects clamp width/height
/// to 0 so the feature never yields negative CSS sizes.
#[must_use]
pub fn scale_rect(min_x: f32, min_y: f32, max_x: f32, max_y: f32, ppp: f32) -> CssRect {
    let ppp = if ppp.is_finite() && ppp > 0.0 {
        f64::from(ppp)
    } else {
        1.0
    };
    let min_x = f64::from(if min_x.is_finite() { min_x } else { 0.0 });
    let min_y = f64::from(if min_y.is_finite() { min_y } else { 0.0 });
    let max_x = f64::from(if max_x.is_finite() {
        max_x
    } else {
        min_x as f32
    });
    let max_y = f64::from(if max_y.is_finite() {
        max_y
    } else {
        min_y as f32
    });
    CssRect {
        left: min_x * ppp,
        top: min_y * ppp,
        width: (max_x - min_x).max(0.0) * ppp,
        height: (max_y - min_y).max(0.0) * ppp,
    }
}

/// Convert physical canvas pixels to CSS pixels and add the canvas origin.
///
/// egui's `pixels_per_point` includes the browser DPR; CSS layout pixels are
/// `canvas.clientWidth / canvas.width` per physical pixel. The result overlays
/// the exact egui content rect on the canvas.
#[must_use]
pub fn place_rect(
    rect: CssRect,
    css_scale_x: f64,
    css_scale_y: f64,
    origin_x: f64,
    origin_y: f64,
) -> CssRect {
    let finite = |value: f64, fallback: f64| {
        if value.is_finite() { value } else { fallback }
    };
    let scale_x = finite(css_scale_x, 1.0);
    let scale_y = finite(css_scale_y, 1.0);
    let origin_x = finite(origin_x, 0.0);
    let origin_y = finite(origin_y, 0.0);
    CssRect {
        left: origin_x + rect.left * scale_x,
        top: origin_y + rect.top * scale_y,
        width: rect.width * scale_x,
        height: rect.height * scale_y,
    }
}

/// Fixed-position style overlaying the canvas content area; `visible = false`
/// hides (does not remove) the element while an error message is displayed.
#[must_use]
pub fn element_style(rect: &CssRect, visible: bool) -> String {
    format!(
        "position:fixed;left:{:.2}px;top:{:.2}px;width:{:.2}px;height:{:.2}px;z-index:{};background:#000;object-fit:contain;display:{};",
        rect.left,
        rect.top,
        rect.width,
        rect.height,
        PLAYER_Z_INDEX,
        if visible { "block" } else { "none" },
    )
}

/// DOM player event (listener → model).
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PlayerEvent {
    /// `loadedmetadata`: duration is `None` when unknown (live/stream).
    LoadedMetadata {
        /// Total duration in seconds.
        duration: Option<f64>,
    },
    /// `durationchange`: updates a known duration.
    DurationChanged {
        /// Total duration in seconds.
        duration: Option<f64>,
    },
    /// `play`.
    Play,
    /// `pause`.
    Pause,
    /// `timeupdate`: current playback position in seconds.
    TimeUpdate {
        /// Current position in seconds.
        position: f64,
    },
    /// `ended`.
    Ended,
    /// `error` with `HTMLMediaElement.error.code`.
    Error {
        /// `MediaError.code` (1 aborted, 2 network, 3 decode, 4 src not supported).
        code: Option<u16>,
    },
}

/// Chinese message for an `HTMLMediaElement.error.code`.
#[must_use]
pub fn map_media_error(code: Option<u16>) -> String {
    match code {
        Some(1) => "媒体加载已中止".to_owned(),
        Some(2) => "网络错误：无法加载媒体".to_owned(),
        Some(3) => "媒体解码失败".to_owned(),
        Some(4) => "不支持的媒体格式".to_owned(),
        _ => "媒体播放失败".to_owned(),
    }
}

/// Chinese message for a media HEAD preflight HTTP status (404 outside root and
/// missing files both map to the server's fixed 404).
#[must_use]
pub fn map_http_error(status: u16) -> String {
    match status {
        400 => "媒体路径无效".to_owned(),
        403 => "没有权限访问该媒体文件".to_owned(),
        404 => "文件不存在或不在媒体根内".to_owned(),
        416 => "媒体范围请求无效".to_owned(),
        500..=599 => "服务器读取媒体文件失败".to_owned(),
        other => format!("媒体加载失败（HTTP {other}）"),
    }
}

/// Where a failed media load's error came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorSource {
    /// `HTMLMediaElement.error.code`.
    Media(Option<u16>),
    /// A HEAD preflight response status (`/api/v1/media`).
    Http(u16),
    /// The HEAD preflight failed at the transport layer.
    Network,
}

/// Map a failed load to its user-visible Chinese message, preferring the HTTP
/// preflight status (404/400/403/5xx) over the media element code.
#[must_use]
pub fn error_message(source: ErrorSource) -> String {
    match source {
        ErrorSource::Http(status) => map_http_error(status),
        ErrorSource::Media(code) => map_media_error(code),
        ErrorSource::Network => map_media_error(Some(2)),
    }
}

/// Pure HTML media player state machine.
///
/// `element_active` is true exactly while the DOM element is mounted and visible;
/// errors and `close()` clear it (the DOM adapter then hides/removes the element).
/// Every `open`/`close` bumps `generation` so an async HEAD preflight started for
/// an older element cannot overwrite the current state.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct PlayerModel {
    status: PlayerStatusView,
    media_url: Option<String>,
    kind: Option<MediaElementKind>,
    path: Option<PathBuf>,
    element_active: bool,
    generation: u64,
}

impl PlayerModel {
    /// Create an idle player (state `Closed`).
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Open a media path: same-origin URL + element kind, state `Loading`,
    /// element mounted. Never autoplays (browser autoplay policy: the user starts
    /// playback with the native controls).
    pub fn open(&mut self, path: &Path) {
        self.generation = self.generation.wrapping_add(1);
        self.status = PlayerStatusView {
            state: PlayerState::Loading,
            duration: None,
            position: None,
        };
        self.media_url = Some(media_url(path));
        self.kind = Some(element_kind(path));
        self.path = Some(path.to_path_buf());
        self.element_active = true;
    }

    /// Close/stop: clear state, URL, kind and path; bump generation.
    pub fn close(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        *self = Self {
            generation,
            ..Self::default()
        };
    }

    /// Current status snapshot.
    #[must_use]
    pub fn status(&self) -> PlayerStatusView {
        self.status.clone()
    }

    /// Current state.
    #[must_use]
    pub fn state(&self) -> PlayerState {
        self.status.state.clone()
    }

    /// Current same-origin media URL.
    #[must_use]
    pub fn media_url(&self) -> Option<&str> {
        self.media_url.as_deref()
    }

    /// Element kind for the opened path.
    #[must_use]
    pub fn kind(&self) -> Option<MediaElementKind> {
        self.kind
    }

    /// Opened path.
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Whether the DOM element is mounted and visible.
    #[must_use]
    pub fn element_active(&self) -> bool {
        self.element_active
    }

    /// Monotonic open/close generation (async error guard).
    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Apply a DOM media event; ignored when no element is mounted (closed or
    /// already errored), so late events cannot resurrect a removed element.
    pub fn apply_event(&mut self, event: PlayerEvent) {
        if !self.element_active {
            return;
        }
        match event {
            PlayerEvent::LoadedMetadata { duration } => {
                self.status.duration = sanitize_duration(duration);
                if matches!(
                    self.status.state,
                    PlayerState::Loading | PlayerState::Ready | PlayerState::Paused
                ) {
                    self.status.state = PlayerState::Ready;
                }
            }
            PlayerEvent::DurationChanged { duration } => {
                if let Some(duration) = sanitize_duration(duration) {
                    self.status.duration = Some(duration);
                }
            }
            PlayerEvent::Play => {
                self.status.state = PlayerState::Playing;
            }
            PlayerEvent::Pause => {
                if self.status.state != PlayerState::Ended {
                    self.status.state = PlayerState::Paused;
                }
            }
            PlayerEvent::TimeUpdate { position } => {
                if position.is_finite() && position >= 0.0 {
                    self.status.position = Some(position);
                }
            }
            PlayerEvent::Ended => {
                self.status.state = PlayerState::Ended;
                if let Some(duration) = self.status.duration {
                    self.status.position = Some(duration);
                }
            }
            PlayerEvent::Error { code } => {
                self.status.state = PlayerState::Error(map_media_error(code));
                self.status.position = None;
                self.element_active = false;
            }
        }
    }

    /// Fail the current open if it is still the given generation and mounted
    /// (used by the async HEAD preflight after an element error); returns whether
    /// the error was applied. Late results for closed/replaced elements are
    /// dropped.
    pub fn fail_if_current(&mut self, generation: u64, message: String) -> bool {
        if self.generation != generation || !self.element_active {
            return false;
        }
        self.status.state = PlayerState::Error(message);
        self.status.position = None;
        self.element_active = false;
        true
    }
}

fn sanitize_duration(duration: Option<f64>) -> Option<f64> {
    duration.filter(|value| value.is_finite() && *value > 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_and_close_cycle_resets_state() {
        let mut model = PlayerModel::new();
        assert_eq!(model.state(), PlayerState::Closed);
        model.open(Path::new("/media/in/clip.webm"));
        assert_eq!(model.state(), PlayerState::Loading);
        model.close();
        assert_eq!(model.status(), PlayerStatusView::default());
        assert!(!model.element_active());
    }

    #[test]
    fn loaded_metadata_does_not_downgrade_playing() {
        let mut model = PlayerModel::new();
        model.open(Path::new("/media/in/clip.webm"));
        model.apply_event(PlayerEvent::Play);
        assert_eq!(model.state(), PlayerState::Playing);
        model.apply_event(PlayerEvent::LoadedMetadata {
            duration: Some(3.0),
        });
        assert_eq!(model.state(), PlayerState::Playing);
        assert_eq!(model.status().duration, Some(3.0));
    }
}
