//! 视频/音频编码器数据库与容器能力表（静态数据 + 本机 ffmpeg 能力可用性标记）。
//!
//! 数据来源：FFmpegFreeUI v6.2.42 的编码器数据库（行为参考，MIT），
//! 全量数据见 [`video::video_encoders`]（74 项）、[`audio::audio_encoders`]（39 项）与
//! [`container::capabilities`]；设计说明见 `项目设计说明`。
//!
//! 本模块**不依赖** `preset` 模块（避免循环依赖）：编码器大类使用本模块的
//! [`EncoderKind`]；跨 crate 公开接口以 `.superpowers/sdd/freefui-v1/interfaces.md`
//! 为准，下列 `pub use` 即为该契约。

pub mod audio;
pub mod container;
pub mod video;

pub use audio::{
    audio_command_fragment, audio_encoders, audio_quality_arg_candidates, find_audio_encoder,
    find_audio_encoder_by_display_name, resolve_audio_private_id, AudioEncoderData, AudioParam,
};
pub use container::{
    attachment_ext_for_mime, audio_ext_for_codec, capabilities, compatible_subtitle_codec,
    mime_for_attachment, mime_for_attachment_with_kind, mime_for_extension, normalize_extension,
    subtitle_ext_for_codec, video_ext_for_codec, AttachmentMimeKind, ContainerCaps,
    SubtitleCodecPolicy,
};
pub use video::{
    find_builtin_video_encoder, find_video_category, find_video_encoder, video_categories,
    video_categories_of, video_encoders, video_encoders_in_category, video_quality_arg_candidates,
    EncoderDoc, EncoderKind, ParamList, PictureQuality, ResolvedVideoEncoder, SpecialParam,
    VideoCategory, VideoEncoderData,
};

#[cfg(test)]
mod tests {
    /// 锁定 `interfaces.md` 约定的 `core::encoder::*` 公共路径全部可用。
    #[test]
    fn interfaces_contract_is_reexported() {
        use crate::encoder::{
            audio_ext_for_codec, audio_quality_arg_candidates, capabilities, find_audio_encoder,
            find_video_encoder, mime_for_attachment, subtitle_ext_for_codec, video_categories,
            video_ext_for_codec, AudioEncoderData, ContainerCaps, EncoderKind, ParamList,
            PictureQuality, SpecialParam, VideoCategory, VideoEncoderData,
        };

        let _: &[VideoEncoderData] = crate::encoder::video_encoders();
        let _: &[AudioEncoderData] = crate::encoder::audio_encoders();
        let _: &[VideoCategory] = video_categories();
        let _: ContainerCaps = capabilities("mkv");
        let _: EncoderKind = EncoderKind::Video;
        let _: ParamList = ParamList::default();
        let _: Option<PictureQuality> = None;
        let _: SpecialParam = SpecialParam::default();
        let _: Vec<String> = audio_quality_arg_candidates();
        let _: &str = video_ext_for_codec("h264");
        let _: &str = audio_ext_for_codec("aac");
        let _: &str = subtitle_ext_for_codec("subrip");
        let _: &str = mime_for_attachment("a.txt");
        let _ = find_video_encoder("libx264");
        let _ = find_audio_encoder("aac.native");

        assert_eq!(crate::encoder::video_encoders().len(), 74);
        assert_eq!(crate::encoder::audio_encoders().len(), 39);
        assert_eq!(video_categories().len(), 30);
    }
}
