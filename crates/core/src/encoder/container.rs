//! 输出容器能力表、扩展名映射与附件 MIME 表（Task 7）。
//!
//! 数据来源：
//! - 附件/封面图/字幕策略/默认主视频·音频补齐：`预设区段_高级流控制_v6.vb`、
//!   `预设面板总览_兼容性_v6.vb`（WebM 白名单）；
//! - 编码器 → 推荐扩展名：`集成工具/Form_v6_集成工具_抽流.vb` 的 `流扩展名映射` 与
//!   `附件Mime扩展名映射`。
//!
//! 与 3FUI 一致：常规附件仅 MKV 系；封面图 MP4/MOV/3GP/MKV 系；字幕 mov_text/webvtt
//! 按容器改写。另保留「音视频黑名单/白名单」字段供兼容性检查使用（3FUI 只对 WebM
//! 做白名单校验，其余容器不限制）。

/// 字幕编码策略：容器对字幕编码的要求。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtitleCodecPolicy {
    /// 不限制（MKV/MKV 系等）：请求什么写什么。
    Passthrough,
    /// 仅兼容 mov_text（MP4/MOV/3GP 系）。
    MovText,
    /// 仅兼容 webvtt（WebM）。
    WebVtt,
}

impl SubtitleCodecPolicy {
    /// 容器唯一推荐的字幕编码；`Passthrough` 无推荐值。
    pub fn preferred_codec(self) -> Option<&'static str> {
        match self {
            Self::Passthrough => None,
            Self::MovText => Some("mov_text"),
            Self::WebVtt => Some("webvtt"),
        }
    }
}

/// 输出容器能力表（对应 3FUI 高级流控制/兼容性总览中使用的容器能力）。
///
/// 说明：3FUI 只对 WebM 做编码器白名单校验（`WebM支持视频编码器/音频编码器`），
/// 其余容器不限制编码器；`video_blacklist`/`audio_blacklist` 字段为后续「按本机
/// ffmpeg muxer 能力探测」预留（当前数据为空），检查时白名单优先于黑名单。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ContainerCaps {
    /// 是否支持常规附件（`-attach`，仅 MKV 系）。
    pub attachments: bool,
    /// 是否支持 attached_pic 封面图（MP4/MOV/3GP/MKV 系）。
    pub attached_pic: bool,
    /// 字幕编码策略。
    pub subtitle_codec: SubtitleCodecPolicy,
    /// 是否纯音频容器（不承载视频流）。
    pub audio_only: bool,
    /// 高级流控制「默认映射主视频」：未自定义映射时是否补 `-map 0:v?`。
    pub default_map_main_video: bool,
    /// 高级流控制「默认映射主音频」：未自定义映射时是否补 `-map 0:a?`。
    pub default_map_main_audio: bool,
    /// 视频编码器黑名单（命令行编码器名首词，小写；空 = 不限制）。
    pub video_blacklist: &'static [&'static str],
    /// 音频编码器黑名单（命令行编码器名首词，小写；空 = 不限制）。
    pub audio_blacklist: &'static [&'static str],
    /// 视频编码器白名单（非空时优先于黑名单，WebM 使用）。
    pub video_whitelist: &'static [&'static str],
    /// 音频编码器白名单（非空时优先于黑名单，WebM 使用）。
    pub audio_whitelist: &'static [&'static str],
}

impl ContainerCaps {
    /// 容器是否允许该视频编码器（按命令行名首个词比较，大小写不敏感）。
    pub fn video_encoder_allowed(&self, command_name: &str) -> bool {
        codec_allowed(command_name, self.video_whitelist, self.video_blacklist)
    }

    /// 容器是否允许该音频编码器（按命令行名首个词比较，大小写不敏感）。
    pub fn audio_encoder_allowed(&self, command_name: &str) -> bool {
        codec_allowed(command_name, self.audio_whitelist, self.audio_blacklist)
    }
}

/// 白名单/黑名单匹配：白名单非空时只允许白名单成员，否则只拒绝黑名单成员。
fn codec_allowed(
    command_name: &str,
    whitelist: &'static [&'static str],
    blacklist: &'static [&'static str],
) -> bool {
    let word = first_command_word(command_name);
    if word.is_empty() {
        return false;
    }
    if !whitelist.is_empty() {
        return whitelist
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(&word));
    }
    !blacklist
        .iter()
        .any(|denied| denied.eq_ignore_ascii_case(&word))
}

/// 命令行编码器名的首个词（如 `ffv1 -level 3` → `ffv1`），小写。
fn first_command_word(command_name: &str) -> String {
    command_name
        .split_whitespace()
        .next()
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// 附件 MIME 兜底类型（对应 VB `附件单片结构.附件类型` 中影响 mimetype 的几类）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AttachmentMimeKind {
    /// 图片（含 MKV 封面图）。
    Image,
    /// 字体文件。
    Font,
    /// 文本文档。
    Text,
    /// 其他（默认）。
    #[default]
    Other,
}

/// 支持常规附件（`-attach`）的容器扩展名（VB `输出容器支持附件`）。
const ATTACHMENT_CONTAINERS: &[&str] = &["mkv", "mka", "mks", "mk3d"];
/// 支持附加封面图（`attached_pic`）的容器扩展名（VB `输出容器支持附加封面图`）。
const ATTACHED_PIC_CONTAINERS: &[&str] = &[
    "mp4", "m4v", "m4a", "mov", "3gp", "3g2", "mkv", "mka", "mks", "mk3d",
];
/// 使用 mov_text 字幕的容器扩展名（VB `输出容器支持MovText字幕`）。
const MOV_TEXT_CONTAINERS: &[&str] = &["mp4", "m4v", "m4a", "mov", "3gp", "3g2"];
/// 使用 webvtt 字幕的容器扩展名（VB `输出容器支持WebVtt字幕`）。
const WEBVTT_CONTAINERS: &[&str] = &["webm"];

/// 纯音频容器扩展名（不承载视频流）。
///
/// 仅用于 UI/能力提示（如“纯音频容器”文案），**不参与命令生成**（审计 A-10）：
/// 是否为“纯音频”与 3FUI `附加片段默认映射主视频` 是两套独立数据，后者见下一常量。
/// 该列表比 3FUI 的映射名单更全，便于提示；命令生成只使用 VB 原表。
const AUDIO_CONTAINERS: &[&str] = &[
    "mp2", "mp3", "m4a", "m4b", "aac", "ac3", "eac3", "ac4", "dts", "dca", "thd", "truehd", "mlp",
    "flac", "wav", "wave", "ogg", "oga", "opus", "wma", "mka", "tta", "wv", "wavpack", "amr",
    "awb", "ape", "au", "snd", "aif", "aiff", "caf", "ra",
];

/// 高级流控制「默认映射主视频」为 false 的扩展名（逐字对齐 VB `附加片段默认映射主视频` 列表）。
///
/// 审计 A-10：此前的 “Rust 补齐” 扩展项会改变 apng/tif/ac3 等列表外容器的 `-map` 行为，
/// 与 3FUI 不一致；此处回退为 VB 原列表，不再自行扩表。
const NO_DEFAULT_MAIN_VIDEO: &[&str] = &[
    "mp3", "m4a", "aac", "flac", "wav", "ogg", "opus", "wma", "mka", "srt", "ass", "ssa", "vtt",
    "sup", "jpg", "jpeg", "jxl", "png", "webp", "bmp", "gif", "raw", "yuv", "h264", "h265", "hevc",
    "av1", "ivf",
];

/// 高级流控制「默认映射主音频」为 false 的扩展名（逐字对齐 VB `附加片段默认映射主音频` 列表）。
///
/// 审计 A-10：同 [`NO_DEFAULT_MAIN_VIDEO`]，回退 VB 原列表（纯音频容器仍默认补 `-map 0:a:0?`）。
const NO_DEFAULT_MAIN_AUDIO: &[&str] = &[
    "jpg", "jpeg", "jxl", "png", "webp", "bmp", "gif", "srt", "ass", "ssa", "vtt", "sup", "raw",
    "yuv", "h264", "h265", "hevc", "av1", "ivf",
];

/// WebM 支持的视频编码器（VB `WebM支持视频编码器`，白名单）。
const WEBM_VIDEO_WHITELIST: &[&str] = &[
    "libvpx",
    "libvpx-vp9",
    "libsvt_vp9",
    "vp9_qsv",
    "libaom-av1",
    "libsvtav1",
    "librav1e",
    "av1_nvenc",
    "av1_qsv",
    "av1_amf",
    "av1_d3d12va",
    "av1_vulkan",
];

/// WebM 支持的音频编码器（VB `WebM支持音频编码器`，白名单）。
const WEBM_AUDIO_WHITELIST: &[&str] = &["libopus", "opus", "libvorbis", "vorbis"];

/// 归一化扩展名/后缀：接受 `mkv`、`.mkv`、`output.MKV`、完整路径，输出无点小写扩展名。
pub fn normalize_extension(ext_or_suffix: &str) -> String {
    let value = ext_or_suffix.trim();
    if value.is_empty() {
        return String::new();
    }
    // 兼容 Windows `\` 与 Unix `/` 路径分隔符：只看最后一段。
    let file_name = value.rsplit(['/', '\\']).next().unwrap_or(value);
    match file_name.rfind('.') {
        Some(dot) => file_name[dot + 1..].to_ascii_lowercase(),
        None => file_name.trim_start_matches('.').to_ascii_lowercase(),
    }
}

/// 查询容器能力（`ext_or_suffix` 可为裸后缀/带点后缀/输出文件名）。
///
/// 未知扩展名返回保守默认：不支持附件/封面图、字幕不限制、默认补主视频与主音频。
pub fn capabilities(ext_or_suffix: &str) -> ContainerCaps {
    let ext = normalize_extension(ext_or_suffix);
    let audio_only = AUDIO_CONTAINERS.contains(&ext.as_str());
    let subtitle_codec = if MOV_TEXT_CONTAINERS.contains(&ext.as_str()) {
        SubtitleCodecPolicy::MovText
    } else if WEBVTT_CONTAINERS.contains(&ext.as_str()) {
        SubtitleCodecPolicy::WebVtt
    } else {
        SubtitleCodecPolicy::Passthrough
    };
    let is_webm = ext == "webm";
    ContainerCaps {
        attachments: ATTACHMENT_CONTAINERS.contains(&ext.as_str()),
        attached_pic: ATTACHED_PIC_CONTAINERS.contains(&ext.as_str()),
        subtitle_codec,
        audio_only,
        // A-10：默认映射只按 VB 原表判断；`audio_only` 不参与命令生成（仅供 UI 提示）。
        default_map_main_video: !NO_DEFAULT_MAIN_VIDEO.contains(&ext.as_str()),
        default_map_main_audio: !NO_DEFAULT_MAIN_AUDIO.contains(&ext.as_str()),
        video_blacklist: &[],
        audio_blacklist: &[],
        video_whitelist: if is_webm { WEBM_VIDEO_WHITELIST } else { &[] },
        audio_whitelist: if is_webm { WEBM_AUDIO_WHITELIST } else { &[] },
    }
}

/// 容器兼容字幕编码（VB `获取容器兼容字幕编码`）。
///
/// - mov_text 容器：请求 copy 且非自动混流时保留 copy，否则改写 mov_text；
/// - webvtt 容器：同上，否则改写 webvtt；
/// - 支持附件的容器（MKV 系）把 mov_text 请求还原为 copy；
/// - 其余原样返回。请求编码为空返回空串。
pub fn compatible_subtitle_codec(
    ext_or_suffix: &str,
    requested_codec: &str,
    auto_mixing: bool,
) -> String {
    let caps = capabilities(ext_or_suffix);
    let codec = requested_codec.trim();
    if codec.is_empty() {
        return String::new();
    }
    let is_copy = codec.eq_ignore_ascii_case("copy");
    match caps.subtitle_codec {
        SubtitleCodecPolicy::MovText => {
            if is_copy && !auto_mixing {
                return codec.to_owned();
            }
            return "mov_text".to_owned();
        }
        SubtitleCodecPolicy::WebVtt => {
            if is_copy && !auto_mixing {
                return codec.to_owned();
            }
            return "webvtt".to_owned();
        }
        SubtitleCodecPolicy::Passthrough => {}
    }
    if caps.attachments && codec.eq_ignore_ascii_case("mov_text") {
        return "copy".to_owned();
    }
    codec.to_owned()
}

/// 编码器名规范化（VB `规范化编码器`）：去空格/括号/逗号后小写。
fn normalize_codec(codec_name: &str) -> String {
    let value = codec_name.trim();
    if value.is_empty() {
        return String::new();
    }
    let head = value
        .split([' ', '(', ','])
        .next()
        .unwrap_or(value)
        .trim()
        .to_ascii_lowercase();
    head
}

/// 视频编码器 → 推荐输出扩展名（VB 抽流 `流扩展名映射` 视频部分）。
///
/// 返回不带点的扩展名；未知编码器按容器类型回退 `mkv`。
pub fn video_ext_for_codec(codec_name: &str) -> &'static str {
    const MAPPING: &[(&str, &str)] = &[
        ("h264", "h264"),
        ("avc", "h264"),
        ("hevc", "h265"),
        ("h265", "h265"),
        ("mpeg1video", "m1v"),
        ("mpeg2video", "m2v"),
        ("mpeg4", "m4v"),
        ("vc1", "vc1"),
        ("vp8", "ivf"),
        ("vp9", "ivf"),
        ("av1", "ivf"),
        ("theora", "ogv"),
        ("prores", "mov"),
        ("mjpeg", "mjpg"),
        ("jpegxl", "jxl"),
        ("rawvideo", "raw"),
    ];
    let codec = normalize_codec(codec_name);
    MAPPING
        .iter()
        .find(|(name, _)| *name == codec)
        .map(|(_, ext)| *ext)
        .unwrap_or("mkv")
}

/// 音频编码器 → 推荐输出扩展名（VB 抽流 `流扩展名映射` 音频部分）。
///
/// 返回不带点的扩展名；`pcm_*` 一律 `wav`；未知编码器回退 `mka`。
pub fn audio_ext_for_codec(codec_name: &str) -> &'static str {
    const MAPPING: &[(&str, &str)] = &[
        ("aac", "aac"),
        ("ac3", "ac3"),
        ("eac3", "eac3"),
        ("truehd", "thd"),
        ("mlp", "mlp"),
        ("dts", "dts"),
        ("dca", "dts"),
        ("mp1", "mp1"),
        ("mp2", "mp2"),
        ("mp3", "mp3"),
        ("flac", "flac"),
        ("opus", "opus"),
        ("vorbis", "ogg"),
        ("alac", "m4a"),
        ("ape", "ape"),
        ("tta", "tta"),
        ("wavpack", "wv"),
        ("amr_nb", "amr"),
        ("amr_wb", "amr"),
    ];
    let codec = normalize_codec(codec_name);
    if let Some((_, ext)) = MAPPING.iter().find(|(name, _)| *name == codec) {
        return ext;
    }
    if codec.starts_with("pcm_") {
        return "wav";
    }
    "mka"
}

/// 字幕编码器 → 推荐输出扩展名（VB 抽流 `流扩展名映射` 字幕部分）。
///
/// 返回不带点的扩展名；`mov_text` 提取为 `srt`；未知编码器回退 `mks`。
pub fn subtitle_ext_for_codec(codec_name: &str) -> &'static str {
    const MAPPING: &[(&str, &str)] = &[
        ("subrip", "srt"),
        ("ass", "ass"),
        ("ssa", "ssa"),
        ("webvtt", "vtt"),
        ("mov_text", "srt"),
        ("hdmv_pgs_subtitle", "sup"),
        ("dvd_subtitle", "sub"),
        ("dvb_subtitle", "dvb"),
    ];
    let codec = normalize_codec(codec_name);
    MAPPING
        .iter()
        .find(|(name, _)| *name == codec)
        .map(|(_, ext)| *ext)
        .unwrap_or("mks")
}

/// 扩展名 → 附件 MIME（VB `获取附件Mimetype` 的扩展名表；不含兜底）。
pub fn mime_for_extension(ext_or_suffix: &str) -> Option<&'static str> {
    let ext = normalize_extension(ext_or_suffix);
    const MAPPING: &[(&str, &str)] = &[
        ("jpg", "image/jpeg"),
        ("jpeg", "image/jpeg"),
        ("jxl", "image/jxl"),
        ("png", "image/png"),
        ("webp", "image/webp"),
        ("bmp", "image/bmp"),
        ("gif", "image/gif"),
        ("ttf", "application/x-truetype-font"),
        ("otf", "application/vnd.ms-opentype"),
        ("ttc", "application/x-font-ttf"),
        ("woff", "font/woff"),
        ("woff2", "font/woff2"),
        ("txt", "text/plain"),
        ("md", "text/plain"),
        ("nfo", "text/plain"),
        ("json", "application/json"),
        ("xml", "application/xml"),
    ];
    MAPPING
        .iter()
        .find(|(name, _)| *name == ext)
        .map(|(_, mime)| *mime)
}

/// 附件路径 → MIME（VB `获取附件Mimetype`，未知扩展名回退 octet-stream）。
pub fn mime_for_attachment(path: &str) -> &'static str {
    mime_for_attachment_with_kind(path, AttachmentMimeKind::Other)
}

/// 附件路径 + 附件类型 → MIME（未知扩展名按附件类型兜底：文本 → text/plain，其余 octet-stream）。
pub fn mime_for_attachment_with_kind(path: &str, kind: AttachmentMimeKind) -> &'static str {
    if let Some(mime) = mime_for_extension(path) {
        return mime;
    }
    match kind {
        AttachmentMimeKind::Text => "text/plain",
        AttachmentMimeKind::Image | AttachmentMimeKind::Font | AttachmentMimeKind::Other => {
            "application/octet-stream"
        }
    }
}

/// MIME → 附件默认扩展名（VB 抽流 `附件Mime扩展名映射`，返回不带点扩展名）。
pub fn attachment_ext_for_mime(mime: &str) -> Option<&'static str> {
    const MAPPING: &[(&str, &str)] = &[
        ("font/ttf", "ttf"),
        ("font/otf", "otf"),
        ("font/woff", "woff"),
        ("font/woff2", "woff2"),
        ("application/x-truetype-font", "ttf"),
        ("application/x-font-ttf", "ttf"),
        ("application/vnd.ms-opentype", "otf"),
        ("image/jpeg", "jpg"),
        ("image/jpg", "jpg"),
        ("image/jxl", "jxl"),
        ("image/png", "png"),
        ("image/webp", "webp"),
        ("image/gif", "gif"),
        ("text/plain", "txt"),
        ("text/xml", "xml"),
        ("application/json", "json"),
    ];
    MAPPING
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(mime.trim()))
        .map(|(_, ext)| *ext)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn container_capabilities_match_3fui() {
        // 扩展名归一化：接受裸后缀、带点后缀、带路径文件名、大小写与空白。
        assert_eq!(normalize_extension(".MKV"), "mkv");
        assert_eq!(normalize_extension("output.WEBM"), "webm");
        assert_eq!(normalize_extension("  mp4 "), "mp4");
        assert_eq!(normalize_extension("C:\\dir\\out.MOV"), "mov");
        assert_eq!(normalize_extension("/tmp/out.mkv"), "mkv");
        assert_eq!(normalize_extension(""), "");

        // MKV 系：常规附件 + 封面图，其他能力不受限。
        let mkv = capabilities("mkv");
        assert!(mkv.attachments && mkv.attached_pic);
        assert_eq!(mkv.subtitle_codec, SubtitleCodecPolicy::Passthrough);
        assert!(!mkv.audio_only);
        assert!(mkv.default_map_main_video && mkv.default_map_main_audio);
        assert!(mkv.video_blacklist.is_empty() && mkv.audio_blacklist.is_empty());
        assert!(mkv.video_whitelist.is_empty() && mkv.audio_whitelist.is_empty());
        assert!(mkv.video_encoder_allowed("libx264"));
        assert!(mkv.audio_encoder_allowed("aac"));
        for ext in ["mka", "mks", "mk3d"] {
            assert!(capabilities(ext).attachments, "{ext} 应支持附件");
            assert!(capabilities(ext).attached_pic, "{ext} 应支持封面图");
        }

        // MP4/MOV/3GP 系：封面图 + mov_text 字幕，不支持常规附件。
        for ext in ["mp4", "m4v", "m4a", "mov", "3gp", "3g2"] {
            let caps = capabilities(ext);
            assert!(!caps.attachments, "{ext} 不应支持常规附件");
            assert!(caps.attached_pic, "{ext} 应支持封面图");
            assert_eq!(
                caps.subtitle_codec,
                SubtitleCodecPolicy::MovText,
                "{ext} 字幕策略"
            );
            assert_eq!(caps.subtitle_codec.preferred_codec(), Some("mov_text"));
        }
        let mp4 = capabilities(".MP4");
        assert!(mp4.default_map_main_video && mp4.default_map_main_audio);

        // WebM：仅 webvtt 字幕；音视频编码器白名单来自 VB `WebM支持*编码器`。
        let webm = capabilities("out.webm");
        assert!(!webm.attachments && !webm.attached_pic);
        assert_eq!(webm.subtitle_codec, SubtitleCodecPolicy::WebVtt);
        assert_eq!(webm.subtitle_codec.preferred_codec(), Some("webvtt"));
        for allowed in [
            "libvpx",
            "libvpx-vp9",
            "libsvt_vp9",
            "vp9_qsv",
            "libaom-av1",
            "libsvtav1",
            "librav1e",
            "av1_nvenc",
            "av1_qsv",
            "av1_amf",
            "av1_d3d12va",
            "av1_vulkan",
        ] {
            assert!(webm.video_encoder_allowed(allowed), "WebM 应允许 {allowed}");
        }
        for denied in [
            "libx264",
            "libx265",
            "hevc_nvenc",
            "prores_ks",
            "ffv1",
            "av1_mf",
            "copy",
        ] {
            assert!(
                !webm.video_encoder_allowed(denied),
                "WebM 不应允许 {denied}"
            );
        }
        for allowed in ["libopus", "opus", "libvorbis", "vorbis"] {
            assert!(webm.audio_encoder_allowed(allowed), "WebM 应允许 {allowed}");
        }
        for denied in ["aac", "libmp3lame", "flac", "ac3", "pcm_s16le", "copy"] {
            assert!(
                !webm.audio_encoder_allowed(denied),
                "WebM 不应允许 {denied}"
            );
        }
        // 命令名可能带参数/大小写，按首个命令词比较。
        assert!(!webm.video_encoder_allowed("ffv1 -level 3"));
        assert!(webm.video_encoder_allowed("LIBVPX-VP9"));
        assert!(webm.audio_encoder_allowed("libopus "));

        // 纯音频容器：`audio_only` 只用于能力提示，不再参与 `-map` 决策（审计 A-10）。
        // 主视频是否补 `-map 0:v:0?` 完全取决于 VB `附加片段默认映射主视频` 原表：
        // mp3/m4a/aac/flac/wav/ogg/opus/wma/mka 在表内 → 不补；eac3/dts/truehd/tta 不在表内 → 补。
        for ext in [
            "mp3", "m4a", "aac", "flac", "wav", "ogg", "opus", "wma", "mka",
        ] {
            let caps = capabilities(ext);
            assert!(caps.audio_only, "{ext} 应为纯音频容器");
            assert!(!caps.default_map_main_video, "{ext} 默认不补主视频");
            assert!(caps.default_map_main_audio, "{ext} 默认补主音频");
        }
        for ext in ["eac3", "dts", "truehd", "tta"] {
            let caps = capabilities(ext);
            assert!(caps.audio_only, "{ext} 应为纯音频容器");
            assert!(
                caps.default_map_main_video,
                "{ext} 不在 VB 主视频映射表内，应保持补主视频（? 可选映射）"
            );
            assert!(caps.default_map_main_audio, "{ext} 默认补主音频");
        }
        assert!(capabilities("m4a").attached_pic);
        assert!(capabilities("mka").attachments);

        // 字幕 / 图片 / 裸视频容器：VB 原表内的扩展名既不加主视频也不加主音频。
        for ext in ["srt", "ass", "ssa", "vtt", "sup"] {
            let caps = capabilities(ext);
            assert!(!caps.audio_only, "{ext} 不是音频容器");
            assert!(!caps.default_map_main_video && !caps.default_map_main_audio);
        }
        for ext in ["png", "jpg", "jpeg", "jxl", "webp", "bmp", "gif"] {
            let caps = capabilities(ext);
            assert!(!caps.audio_only, "{ext} 不是音频容器");
            assert!(!caps.default_map_main_video && !caps.default_map_main_audio);
        }
        for ext in ["h264", "h265", "hevc", "av1", "ivf", "raw", "yuv"] {
            let caps = capabilities(ext);
            assert!(!caps.default_map_main_video && !caps.default_map_main_audio);
        }

        // A-10 回归：3FUI 原表未列出的扩展名不再由 Rust 自行扩表，命令行为与 3FUI 一致
        // （默认补主视频/主音频；`?` 为可选映射，不存在对应流时 ffmpeg 不会报错）。
        for ext in [
            "apng", "tif", "tiff", "dpx", "exr", "hdr", "jp2", "j2k", "sub", "mks", "dvb", "m1v",
            "m2v",
        ] {
            let caps = capabilities(ext);
            assert!(
                caps.default_map_main_video,
                "{ext} 不在 VB 原表，应默认补主视频（审计 A-10）"
            );
            assert!(
                caps.default_map_main_audio,
                "{ext} 不在 VB 原表，应默认补主音频（审计 A-10）"
            );
        }
        // `audio_only` 与映射解耦：ac3 是纯音频容器，但主视频映射仍按 VB 原表为 true。
        let ac3 = capabilities("ac3");
        assert!(ac3.audio_only && ac3.default_map_main_video && ac3.default_map_main_audio);

        // 未知扩展名：保守默认（不限制、默认补主视频/音频）。
        let unknown = capabilities("weird");
        assert!(!unknown.attachments && !unknown.attached_pic);
        assert_eq!(unknown.subtitle_codec, SubtitleCodecPolicy::Passthrough);
        assert!(!unknown.audio_only);
        assert!(unknown.default_map_main_video && unknown.default_map_main_audio);
    }

    #[test]
    fn subtitle_codec_policy_maps_container() {
        // VB 获取容器兼容字幕编码。
        assert_eq!(compatible_subtitle_codec("mp4", "copy", false), "copy");
        assert_eq!(compatible_subtitle_codec("mp4", "copy", true), "mov_text");
        assert_eq!(compatible_subtitle_codec("mp4", "srt", false), "mov_text");
        assert_eq!(compatible_subtitle_codec("mp4", "ass", false), "mov_text");
        assert_eq!(compatible_subtitle_codec("mov", "copy", false), "copy");
        assert_eq!(compatible_subtitle_codec("webm", "copy", false), "copy");
        assert_eq!(compatible_subtitle_codec("webm", "ass", true), "webvtt");
        // MKV 系支持附件，因此 mov_text 请求退化为 copy。
        assert_eq!(compatible_subtitle_codec("mkv", "mov_text", false), "copy");
        assert_eq!(compatible_subtitle_codec("mkv", "srt", false), "srt");
        assert_eq!(compatible_subtitle_codec("mp4", "", false), "");
        assert_eq!(
            SubtitleCodecPolicy::MovText.preferred_codec(),
            Some("mov_text")
        );
        assert_eq!(
            SubtitleCodecPolicy::WebVtt.preferred_codec(),
            Some("webvtt")
        );
        assert_eq!(SubtitleCodecPolicy::Passthrough.preferred_codec(), None);
    }

    #[test]
    fn extension_mappings_match_extract_tool() {
        // 视频：`流扩展名映射` + 按类型回退 mkv。
        assert_eq!(video_ext_for_codec("h264"), "h264");
        assert_eq!(video_ext_for_codec("avc"), "h264");
        assert_eq!(video_ext_for_codec("hevc"), "h265");
        assert_eq!(video_ext_for_codec("h265"), "h265");
        assert_eq!(video_ext_for_codec("mpeg1video"), "m1v");
        assert_eq!(video_ext_for_codec("mpeg2video"), "m2v");
        assert_eq!(video_ext_for_codec("mpeg4"), "m4v");
        assert_eq!(video_ext_for_codec("vc1"), "vc1");
        assert_eq!(video_ext_for_codec("vp8"), "ivf");
        assert_eq!(video_ext_for_codec("vp9"), "ivf");
        assert_eq!(video_ext_for_codec("av1"), "ivf");
        assert_eq!(video_ext_for_codec("theora"), "ogv");
        assert_eq!(video_ext_for_codec("prores"), "mov");
        assert_eq!(video_ext_for_codec("mjpeg"), "mjpg");
        assert_eq!(video_ext_for_codec("jpegxl"), "jxl");
        assert_eq!(video_ext_for_codec("rawvideo"), "raw");
        // 规范化：去空格/括号/逗号后小写。
        assert_eq!(
            video_ext_for_codec("Hevc (High Efficiency Video Coding)"),
            "h265"
        );
        assert_eq!(video_ext_for_codec("未知编码"), "mkv");

        // 音频：回退 mka。
        assert_eq!(audio_ext_for_codec("aac"), "aac");
        assert_eq!(audio_ext_for_codec("ac3"), "ac3");
        assert_eq!(audio_ext_for_codec("eac3"), "eac3");
        assert_eq!(audio_ext_for_codec("truehd"), "thd");
        assert_eq!(audio_ext_for_codec("mlp"), "mlp");
        assert_eq!(audio_ext_for_codec("dts"), "dts");
        assert_eq!(audio_ext_for_codec("dca"), "dts");
        assert_eq!(audio_ext_for_codec("mp2"), "mp2");
        assert_eq!(audio_ext_for_codec("mp3"), "mp3");
        assert_eq!(audio_ext_for_codec("flac"), "flac");
        assert_eq!(audio_ext_for_codec("opus"), "opus");
        assert_eq!(audio_ext_for_codec("vorbis"), "ogg");
        assert_eq!(audio_ext_for_codec("alac"), "m4a");
        assert_eq!(audio_ext_for_codec("tta"), "tta");
        assert_eq!(audio_ext_for_codec("wavpack"), "wv");
        assert_eq!(audio_ext_for_codec("amr_nb"), "amr");
        assert_eq!(audio_ext_for_codec("pcm_s16le"), "wav");
        assert_eq!(audio_ext_for_codec("pcm_f64le"), "wav");
        assert_eq!(audio_ext_for_codec("未知编码"), "mka");

        // 字幕：回退 mks。
        assert_eq!(subtitle_ext_for_codec("subrip"), "srt");
        assert_eq!(subtitle_ext_for_codec("ass"), "ass");
        assert_eq!(subtitle_ext_for_codec("ssa"), "ssa");
        assert_eq!(subtitle_ext_for_codec("webvtt"), "vtt");
        assert_eq!(subtitle_ext_for_codec("mov_text"), "srt");
        assert_eq!(subtitle_ext_for_codec("hdmv_pgs_subtitle"), "sup");
        assert_eq!(subtitle_ext_for_codec("dvd_subtitle"), "sub");
        assert_eq!(subtitle_ext_for_codec("dvb_subtitle"), "dvb");
        assert_eq!(subtitle_ext_for_codec("未知编码"), "mks");
    }

    #[test]
    fn mime_table_matches_attachment_rules() {
        // VB 获取附件Mimetype：扩展名优先（大小写不敏感）。
        assert_eq!(mime_for_attachment("cover.JPG"), "image/jpeg");
        assert_eq!(mime_for_attachment("pic.jpeg"), "image/jpeg");
        assert_eq!(mime_for_attachment("pic.jxl"), "image/jxl");
        assert_eq!(mime_for_attachment("pic.png"), "image/png");
        assert_eq!(mime_for_attachment("pic.webp"), "image/webp");
        assert_eq!(mime_for_attachment("pic.bmp"), "image/bmp");
        assert_eq!(mime_for_attachment("pic.gif"), "image/gif");
        assert_eq!(
            mime_for_attachment("font.ttf"),
            "application/x-truetype-font"
        );
        assert_eq!(
            mime_for_attachment("font.otf"),
            "application/vnd.ms-opentype"
        );
        assert_eq!(mime_for_attachment("font.ttc"), "application/x-font-ttf");
        assert_eq!(mime_for_attachment("font.woff"), "font/woff");
        assert_eq!(mime_for_attachment("font.woff2"), "font/woff2");
        assert_eq!(mime_for_attachment("note.txt"), "text/plain");
        assert_eq!(mime_for_attachment("note.md"), "text/plain");
        assert_eq!(mime_for_attachment("note.nfo"), "text/plain");
        assert_eq!(mime_for_attachment("data.json"), "application/json");
        assert_eq!(mime_for_attachment("data.xml"), "application/xml");
        assert_eq!(
            mime_for_attachment("unknown.bin"),
            "application/octet-stream"
        );

        // 未知扩展名按附件类型兜底（文本文档 → text/plain，其余 octet-stream）。
        assert_eq!(
            mime_for_attachment_with_kind("note.unknown", AttachmentMimeKind::Text),
            "text/plain"
        );
        assert_eq!(
            mime_for_attachment_with_kind("font.unknown", AttachmentMimeKind::Font),
            "application/octet-stream"
        );
        assert_eq!(
            mime_for_attachment_with_kind("pic.unknown", AttachmentMimeKind::Image),
            "application/octet-stream"
        );
        // 已知扩展名不受附件类型影响。
        assert_eq!(
            mime_for_attachment_with_kind("pic.png", AttachmentMimeKind::Font),
            "image/png"
        );

        // MIME 反查扩展名（VB 附件Mime扩展名映射，用于附件默认扩展名）。
        assert_eq!(attachment_ext_for_mime("font/ttf"), Some("ttf"));
        assert_eq!(attachment_ext_for_mime("font/otf"), Some("otf"));
        assert_eq!(attachment_ext_for_mime("font/woff"), Some("woff"));
        assert_eq!(attachment_ext_for_mime("font/woff2"), Some("woff2"));
        assert_eq!(
            attachment_ext_for_mime("application/x-truetype-font"),
            Some("ttf")
        );
        assert_eq!(
            attachment_ext_for_mime("application/x-font-ttf"),
            Some("ttf")
        );
        assert_eq!(
            attachment_ext_for_mime("application/vnd.ms-opentype"),
            Some("otf")
        );
        assert_eq!(attachment_ext_for_mime("image/jpeg"), Some("jpg"));
        assert_eq!(attachment_ext_for_mime("image/jpg"), Some("jpg"));
        assert_eq!(attachment_ext_for_mime("image/jxl"), Some("jxl"));
        assert_eq!(attachment_ext_for_mime("image/png"), Some("png"));
        assert_eq!(attachment_ext_for_mime("image/webp"), Some("webp"));
        assert_eq!(attachment_ext_for_mime("image/gif"), Some("gif"));
        assert_eq!(attachment_ext_for_mime("text/plain"), Some("txt"));
        assert_eq!(attachment_ext_for_mime("text/xml"), Some("xml"));
        assert_eq!(attachment_ext_for_mime("application/json"), Some("json"));
        assert_eq!(attachment_ext_for_mime("application/octet-stream"), None);
        assert_eq!(mime_for_extension(".PNG"), Some("image/png"));
        assert_eq!(mime_for_extension("unknown"), None);
    }
}
