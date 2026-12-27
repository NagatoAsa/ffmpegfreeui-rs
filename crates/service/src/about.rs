//! 关于页信息（Web 副标题 + 产品名 + 版本 + 可选 FFmpeg 主版本）。
//!
//! - 产品名固定为 `core::PRODUCT_NAME`（`ffmpegfreeui-rs`）；
//! - 副标题固定为 Web 专用 `service::api::PRODUCT_SUBTITLE_WEB`（`FFmpeg 图形界面（WebUI）`），
//!   与桌面 `core::PRODUCT_SUBTITLE`（含 `egui`）区分，不含 `egui`/上游项目名；
//! - 版本号由调用方传入（Web 路由传 `core::VERSION`，不在此硬编码）；
//! - `ffmpeg` 可选：`Some((major, legacy))` 表示已探测到的 FFmpeg 主版本与是否低于
//!   `MIN_SUPPORTED_MAJOR`；未探测到传 `None`（DTO 中省略该键）。

use ffmpegfreeui_rs_core::PRODUCT_NAME;

use crate::api::PRODUCT_SUBTITLE_WEB;
use crate::api::about::{AboutDto, AboutFfmpegDto};

/// 构造 `GET /about` 响应。
///
/// `version` 接受 `&str`/`String`（一般为 `core::VERSION`）；`ffmpeg` 为
/// `Some((major, legacy))` 时写入 `ffmpeg: {major, legacy}`，`None` 时省略。
#[must_use]
pub fn about(version: impl Into<String>, ffmpeg: Option<(u32, bool)>) -> AboutDto {
    AboutDto {
        product_name: PRODUCT_NAME.to_owned(),
        subtitle: PRODUCT_SUBTITLE_WEB.to_owned(),
        version: version.into(),
        ffmpeg: ffmpeg.map(|(major, legacy)| AboutFfmpegDto { major, legacy }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_core::{PRODUCT_SUBTITLE, VERSION};

    #[test]
    fn about_uses_web_subtitle_and_version() {
        let dto = about("0.11.1", Some((8, false)));
        assert_eq!(dto.product_name, PRODUCT_NAME);
        assert_eq!(dto.product_name, "ffmpegfreeui-rs");
        assert_eq!(dto.subtitle, PRODUCT_SUBTITLE_WEB);
        assert_eq!(dto.subtitle, "FFmpeg 图形界面（WebUI）");
        assert_eq!(dto.version, "0.11.1");
        assert_eq!(
            dto.ffmpeg,
            Some(AboutFfmpegDto {
                major: 8,
                legacy: false
            })
        );
        // 桌面副标题（含 egui）不得进入 Web DTO。
        assert_ne!(dto.subtitle, PRODUCT_SUBTITLE);

        // 版本从调用方传入（Web 传 core::VERSION），不在服务层硬编码。
        let current = about(VERSION, None);
        assert_eq!(current.version, VERSION);
        assert_eq!(current.ffmpeg, None);
    }

    #[test]
    fn about_subtitle_has_no_egui_or_upstream_names() {
        let dto = about(VERSION, None);
        for forbidden in ["egui", "FFmpegFreeUI", "3FUI", "LakeUI", "原版"] {
            assert!(
                !dto.subtitle.contains(forbidden),
                "Web 副标题不应包含「{forbidden}」：{}",
                dto.subtitle
            );
        }
        assert!(dto.subtitle.contains("WebUI"));
        assert!(dto.subtitle.contains("FFmpeg"));
    }

    #[test]
    fn about_ffmpeg_major_and_legacy_passthrough() {
        let legacy = about("0.11.1", Some((7, true)));
        assert_eq!(
            legacy.ffmpeg,
            Some(AboutFfmpegDto {
                major: 7,
                legacy: true
            })
        );

        let missing = about("0.11.1", None);
        assert!(missing.ffmpeg.is_none());
    }
}
