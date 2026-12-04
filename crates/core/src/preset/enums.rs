//! 3FUI v6 预设的 26 个枚举（Task 3）。
//!
//! 3FUI 使用 `System.Text.Json` 的 `JsonStringEnumConverter`：写出成员名字符串，
//! 读取时同时兼容「成员名字符串」与数字；枚举数值不连续（例如质量控制方式缺少 3）。
//! Rust 侧的行为契约：
//!
//! - 读取字符串：大小写不敏感匹配成员名；纯数字字符串按数值解析；
//! - 读取数值：映射到显式数值对应的变体，未知数值保留为 `Unknown(i32)`（便于回写/告警）；
//! - 未知字符串：保留为 `Unknown(-1)`（无法还原文本，仅标记未知，不拒绝整份预设）；
//! - 写出：已知变体写规范成员名字符串；`Unknown(n)` 写回数字 `n`。

#![allow(clippy::derivable_impls)] // 默认值取自 VB 字段初始化器（不一定是第一个变体），故意手写。

use serde::de::{self, Visitor};

/// 历史枚举成员名的导入兼容别名（只在读取时接受，永不写出）。
///
/// 自定义 serde 无法使用派生宏的 `#[serde(alias = "…")]`；这里提供等价兼容表。
/// 例如旧预设中的 `附加_3FUI` 读取为 [`AutoNamingOption::AppendCompat`]，
/// 导出时统一写新成员名 `附加_兼容后缀`。
fn legacy_member_aliases(canonical: &str) -> &'static [&'static str] {
    match canonical {
        "附加_兼容后缀" => &["附加_3FUI"],
        _ => &[],
    }
}

/// 声明一个 3FUI 兼容枚举：显式数值映射 + `Unknown(i32)` 兜底 + 自定义 serde。
///
/// 生成的 API（26 个枚举一致）：
/// - `as_3fui_name()`：规范成员名（写 JSON 用）；
/// - `as_i32()`：3FUI 数值；
/// - `from_i32(v)` / `from_3fui_name(s)`：容错读取；
/// - `is_unknown()`：是否未知值；
/// - `Display`：已知写成员名，未知写数值。
macro_rules! f3ui_enum {
    (
        $(#[$meta:meta])*
        pub enum $name:ident {
            $(
                $(#[$vmeta:meta])*
                $variant:ident = $value:literal => $canonical:literal
            ),+ $(,)?
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name {
            $(
                $(#[$vmeta])*
                $variant,
            )+
            /// 3FUI 中未知的枚举数值（保留原始值以便回写与告警）。
            Unknown(i32),
        }

        impl $name {
            /// 规范成员名（与 3FUI VB 枚举成员名一致，JSON 输出用）。
            pub fn as_3fui_name(&self) -> &'static str {
                match self {
                    $(Self::$variant => $canonical,)+
                    Self::Unknown(_) => "Unknown",
                }
            }

            /// 3FUI 数值（未知值返回原始数值）。
            pub fn as_i32(&self) -> i32 {
                match self {
                    $(Self::$variant => $value,)+
                    Self::Unknown(value) => *value,
                }
            }

            /// 由 3FUI 数值恢复；未知数值保留为 `Unknown`（不整个失败）。
            pub fn from_i32(value: i32) -> Self {
                match value {
                    $($value => Self::$variant,)+
                    other => Self::Unknown(other),
                }
            }

            /// 由成员名恢复（大小写不敏感，纯数字按数值）；未知名称返回 `Unknown(-1)`。
            pub fn from_3fui_name(text: &str) -> Self {
                let trimmed = text.trim();
                if let Ok(number) = trimmed.parse::<i32>() {
                    return Self::from_i32(number);
                }
                $(
                    if trimmed.eq_ignore_ascii_case($canonical)
                        || legacy_member_aliases($canonical)
                            .iter()
                            .any(|alias| trimmed.eq_ignore_ascii_case(alias))
                    {
                        return Self::$variant;
                    }
                )+
                Self::Unknown(-1)
            }

            /// 是否为未知枚举值（数值越界或无法识别的成员名）。
            pub fn is_unknown(&self) -> bool {
                matches!(self, Self::Unknown(_))
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                match self {
                    Self::Unknown(value) => write!(formatter, "{value}"),
                    known => formatter.write_str(known.as_3fui_name()),
                }
            }
        }

        impl serde::Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                match self {
                    Self::Unknown(value) => serializer.serialize_i32(*value),
                    known => serializer.serialize_str(known.as_3fui_name()),
                }
            }
        }

        impl<'de> serde::Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct F3uiEnumVisitor;

                impl<'de> Visitor<'de> for F3uiEnumVisitor {
                    type Value = $name;

                    fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                        formatter.write_str("预设枚举成员名字符串或数值")
                    }

                    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                        Ok($name::from_3fui_name(value))
                    }

                    fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                        Ok($name::from_3fui_name(&value))
                    }

                    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                        if value < i32::MIN as i64 || value > i32::MAX as i64 {
                            return Err(E::custom("枚举数值超出 i32 范围"));
                        }
                        Ok($name::from_i32(value as i32))
                    }

                    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                        if value > i32::MAX as u64 {
                            return Err(E::custom("枚举数值超出 i32 范围"));
                        }
                        Ok($name::from_i32(value as i32))
                    }

                    fn visit_f64<E: de::Error>(self, value: f64) -> Result<Self::Value, E> {
                        if value.fract() != 0.0 || value < i32::MIN as f64 || value > i32::MAX as f64
                        {
                            return Err(E::custom("枚举不支持小数数值"));
                        }
                        Ok($name::from_i32(value as i32))
                    }

                    /// 3FUI 枚举字段写出 null 属于脏数据：标记为未知而不是让整份预设失败。
                    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
                        Ok($name::Unknown(-1))
                    }
                }

                deserializer.deserialize_any(F3uiEnumVisitor)
            }
        }
    };
}

f3ui_enum! {
    /// 3FUI `输出文件参数使用方法` 枚举（默认：`Normal`）。
    pub enum OutputFileParamUsage {
        Normal = 0 => "正常使用",
        NoAttach = 1 => "不附加",
        DeclareDiscardOutput = 2 => "声明丢弃输出",
    }
}

f3ui_enum! {
    /// 3FUI `自动命名选项` 枚举（默认：`AppendIncrementTimestamp`）。
    pub enum AutoNamingOption {
        Disabled = 0 => "不使用自动命名",
        AppendIncrementTimestamp = 1 => "附加_递增时间戳",
        AppendIncrementNumber = 2 => "附加_递增数字",
        AppendCompat = 3 => "附加_兼容后缀",
        CommonEncodeAppendEncoderAndQuality = 4 => "常规压片_附加编码器和质量参数",
        AppendRandom8Digits = 5 => "附加_随机8位数字",
        AppendRandom8Letters = 6 => "附加_随机8位字母",
        AppendRandom8Alnum = 7 => "附加_随机8位数字和字母组合",
        AppendRandom16Digits = 8 => "附加_随机16位数字",
        AppendRandom16Letters = 9 => "附加_随机16位字母",
        AppendRandom16Alnum = 10 => "附加_随机16位数字和字母组合",
        Append2DigitSequence = 11 => "附加_2位结尾序号",
        Append3DigitSequence = 12 => "附加_3位结尾序号",
    }
}

f3ui_enum! {
    /// 3FUI `视频编码器类型` 枚举（默认：`NotSelected`）。
    pub enum VideoEncoderType {
        NotSelected = 0 => "未选择",
        Video = 1 => "视频",
        Image = 2 => "图片",
    }
}

f3ui_enum! {
    /// 3FUI `降噪方式` 枚举（默认：`NotSelected`）。
    pub enum DenoiseMethod {
        NotSelected = 0 => "未选择",
        Hqdn3d = 1 => "hqdn3d",
        Nlmeans = 2 => "nlmeans",
        Atadenoise = 3 => "atadenoise",
        Bm3d = 4 => "bm3d",
        BilateralCuda = 5 => "bilateral_cuda",
    }
}

f3ui_enum! {
    /// 3FUI `锐化方式` 枚举（默认：`NotSelected`）。
    pub enum SharpenMethod {
        NotSelected = 0 => "未选择",
        Cas = 1 => "cas",
        Unsharp = 2 => "unsharp",
    }
}

f3ui_enum! {
    /// 3FUI `胶片颗粒方式` 枚举（默认：`NotSelected`）。
    pub enum FilmGrainMethod {
        NotSelected = 0 => "未选择",
        NoiseAllPlanesDynamicUniform = 1 => "noise_全平面动态均匀颗粒",
        NoiseLumaDynamic = 2 => "noise_亮度为主动态颗粒",
        NoiseSoftAverage = 3 => "noise_柔和平均颗粒",
        LibplaceboApplyFilmGrainMetadata = 4 => "libplacebo_应用片源胶片颗粒元数据",
    }
}

f3ui_enum! {
    /// 3FUI `平滑断层方式` 枚举（默认：`NotSelected`）。
    pub enum DebandMethod {
        NotSelected = 0 => "未选择",
        DebandStandard = 1 => "deband_标准去色带",
        DebandStrong = 2 => "deband_强力去色带",
        GradfunFast = 3 => "gradfun_快速渐变平滑",
        LibplaceboGpuDebandGrain = 4 => "libplacebo_GPU去色带加颗粒",
    }
}

f3ui_enum! {
    /// 3FUI `扫描方式` 枚举（默认：`NotSelected`）。
    pub enum ScanMethod {
        NotSelected = 0 => "未选择",
        YadifFrameAutoSpatial = 1 => "yadif_单帧输入_自动场序_空间检查",
        YadifFrameTffSpatial = 2 => "yadif_单帧输入_顶场优先_空间检查",
        YadifFrameBffSpatial = 3 => "yadif_单帧输入_底场优先_空间检查",
        TinterlaceTop = 4 => "tinterlace_顶场优先",
        TinterlaceBottom = 5 => "tinterlace_底场优先",
        NtscStandardIvTc = 6 => "NTSC_标准IVTC_胶片32Pulldown转逐行",
        NtscPureInterlaced = 7 => "NTSC_纯隔行_非胶片转逐行",
        NtscAutoPulldownTo25 = 8 => "NTSC_自动检测Pulldown至25fps",
        PalStandardDeinterlace = 9 => "PAL_标准反交错",
        PalStandardDeinterlaceDouble = 10 => "PAL_标准反交错_双倍帧率",
        PalHighQualityDeinterlace = 11 => "PAL_高质量反交错",
        PalHighQualityDeinterlaceDouble = 12 => "PAL_高质量反交错_双倍帧率",
        YadifCudaAuto = 13 => "yadif_cuda_自动场序",
        BwdifCudaAuto = 14 => "bwdif_cuda_自动场序",
    }
}

f3ui_enum! {
    /// 3FUI `画面翻转角度` 枚举（默认：`NotSelected`）。
    pub enum FlipRotation {
        NotSelected = 0 => "未选择",
        Clockwise90 = 1 => "顺时针旋转90度",
        Clockwise180 = 2 => "顺时针旋转180度",
        Clockwise270 = 3 => "顺时针旋转270度",
        CounterClockwise90 = 4 => "逆时针旋转90度",
        CounterClockwise180 = 5 => "逆时针旋转180度",
        CounterClockwise270 = 6 => "逆时针旋转270度",
    }
}

f3ui_enum! {
    /// 3FUI `画面翻转镜像` 枚举（默认：`NotSelected`）。
    pub enum FlipMirror {
        NotSelected = 0 => "未选择",
        Horizontal = 1 => "水平镜像",
        Vertical = 2 => "垂直镜像",
    }
}

f3ui_enum! {
    /// 3FUI `烧字幕滤镜` 枚举（默认：`NotSelected`）。
    pub enum SubtitleBurnFilter {
        NotSelected = 0 => "未选择",
        Subtitles = 1 => "subtitles",
        Ass = 2 => "ass",
    }
}

f3ui_enum! {
    /// 3FUI `烧字幕来源` 枚举（默认：`NotSelected`）。
    pub enum SubtitleSource {
        NotSelected = 0 => "未选择",
        ExternalFile = 1 => "外部字幕文件",
        EmbeddedStream = 2 => "内嵌的流",
    }
}

f3ui_enum! {
    /// 3FUI `烧字幕格式` 枚举（默认：`NotSelected`）。
    pub enum SubtitleFormat {
        NotSelected = 0 => "未选择",
        Srt = 1 => "SRT",
        Ass = 2 => "ASS",
        Ssa = 3 => "SSA",
    }
}

f3ui_enum! {
    /// 3FUI `烧字幕边框样式` 枚举（默认：`NotSelected`）。
    pub enum SubtitleBorderStyle {
        NotSelected = 0 => "未选择",
        OutlineShadow = 1 => "边框_阴影",
        BackgroundBox = 2 => "背景框",
    }
}

f3ui_enum! {
    /// 3FUI `烧字幕对齐方位` 枚举（默认：`NotSelected`）。
    pub enum SubtitleAlignment {
        NotSelected = 0 => "未选择",
        BottomLeft = 1 => "左下角",
        BottomCenter = 2 => "底部居中",
        BottomRight = 3 => "右下角",
        MiddleLeft = 4 => "左居中",
        Center = 5 => "正中",
        MiddleRight = 6 => "右居中",
        TopLeft = 7 => "左上角",
        TopCenter = 8 => "顶部居中",
        TopRight = 9 => "右上角",
    }
}

f3ui_enum! {
    /// 3FUI `视频全局质量控制方式` 枚举（默认：`NotSelected`）。
    pub enum QualityControlMode {
        NotSelected = 0 => "未选择",
        Crf = 1 => "CRF",
        Vbr = 2 => "VBR",
        Cqp = 4 => "CQP",
        Cbr = 5 => "CBR",
        Tpe = 6 => "TPE",
    }
}

f3ui_enum! {
    /// 3FUI `命令行阶段` 枚举（默认：`NormalSingle`）。
    pub enum CommandStage {
        NormalSingle = 0 => "普通单次",
        ProbeDuration = 1 => "FFprobe获取时长",
        TwoPassFirst = 2 => "二次编码第一遍",
        TwoPassSecond = 3 => "二次编码第二遍",
    }
}

f3ui_enum! {
    /// 3FUI `滤镜标识符` 枚举（默认：`Unset`）。
    pub enum FilterIdentifier {
        Unset = 0 => "未设置",
        Crop = 1 => "裁剪",
        Scale = 2 => "缩放",
        FrameDrop = 3 => "抽帧",
        FrameInterp = 4 => "插帧",
        MotionBlur = 5 => "动态模糊",
        SuperResolution = 6 => "超分",
        Denoise = 7 => "降噪",
        Sharpen = 8 => "锐化",
        FilmGrain = 9 => "胶片颗粒",
        Deband = 10 => "平滑断层",
        Scan = 11 => "扫描方式",
        Flip = 12 => "画面翻转",
        SubtitleBurn = 13 => "烧录字幕",
        ColorConvert = 14 => "色彩转换",
        ColorAdjust = 15 => "调色",
        PixelFormatPreconvert = 16 => "像素格式预先转换",
        NvFruc = 18 => "NV_FRUC",
        AudioLoudnorm = 51 => "音频响度标准化",
        AudioFormatConvert = 52 => "音频格式转换",
        AudioResample = 53 => "音频重采样",
        CustomVideoFilter = 101 => "自定义视频滤镜",
        CustomAudioFilter = 102 => "自定义音频滤镜",
    }
}

f3ui_enum! {
    /// 3FUI `滤镜流类型` 枚举（默认：`Unset`）。
    pub enum FilterStreamType {
        Unset = 0 => "未设定",
        Video = 1 => "视频",
        Audio = 2 => "音频",
    }
}

f3ui_enum! {
    /// 3FUI `剪辑方法` 枚举（默认：`UnknownMethod`）。
    pub enum EditMethod {
        UnknownMethod = 0 => "未知",
        Rough = 1 => "粗剪",
        PreciseFromStart = 2 => "精剪从头解码",
        PreciseSeek = 3 => "精剪空降解码",
        TrimFilter = 4 => "Trim滤镜",
        CutBothEnds = 5 => "掐头去尾",
        RemoveMiddle = 6 => "剔除中间",
    }
}

f3ui_enum! {
    /// 3FUI `流控制字幕操作` 枚举（默认：`NotSelected`）。
    pub enum SubtitleOperation {
        NotSelected = 0 => "未选择",
        Copy = 1 => "复制流",
        ToMovText = 2 => "转为_mov_text",
        ToSrt = 3 => "转为_srt",
        ToAss = 4 => "转为_ass",
        ToSsa = 5 => "转为_ssa",
    }
}

f3ui_enum! {
    /// 3FUI `流控制元数据选项` 枚举（默认：`NotSelected`）。
    pub enum MetadataOption {
        NotSelected = 0 => "未选择",
        Keep = 1 => "保留元数据",
        Clear = 2 => "清除元数据",
        KeepMore = 3 => "保留更多元数据",
    }
}

f3ui_enum! {
    /// 3FUI `流控制章节选项` 枚举（默认：`NotSelected`）。
    pub enum ChapterOption {
        NotSelected = 0 => "未选择",
        Keep = 1 => "保留章节",
        Clear = 2 => "清除章节",
    }
}

f3ui_enum! {
    /// 3FUI `流控制附件选项` 枚举（默认：`NotSelected`）。
    pub enum AttachmentOption {
        NotSelected = 0 => "未选择",
        Keep = 1 => "保留附件",
        Clear = 2 => "清除附件",
    }
}

f3ui_enum! {
    /// 3FUI `章节来源` 枚举（默认：`NotSelected`）。
    pub enum ChapterSource {
        NotSelected = 0 => "未选择",
        TextFile = 1 => "文本文档",
        MediaFile = 2 => "媒体文件",
    }
}

f3ui_enum! {
    /// 3FUI `附件类型` 枚举（默认：`NotSelected`）。
    pub enum AttachmentType {
        NotSelected = 0 => "未选择",
        Image = 1 => "图片",
        Mp4Cover = 2 => "MP4封面图",
        MkvCover = 3 => "MKV封面图",
        FontFile = 4 => "字体文件",
        TextFile = 5 => "文本文档",
    }
}

impl QualityControlMode {
    /// 3FUI 兼容归一：历史数据中的数值 3（VB 已删除的 CQP 旧值）按 VBR 处理；
    /// 其他未定义数值按「未选择」处理（与 `标准化视频全局质量控制方式` 一致）。
    pub fn normalized(self) -> Self {
        match self {
            Self::Unknown(3) => Self::Vbr,
            Self::Unknown(_) => Self::NotSelected,
            known => known,
        }
    }
}

impl FilterIdentifier {
    /// 是否为用户自定义滤镜标识符。
    pub fn is_custom(&self) -> bool {
        matches!(self, Self::CustomVideoFilter | Self::CustomAudioFilter)
    }

    /// 滤镜作用的目标流类型（自定义滤镜按标识符区分，其余内置滤镜视频为主）。
    pub fn stream_type(&self) -> FilterStreamType {
        match self {
            Self::AudioLoudnorm | Self::AudioFormatConvert | Self::AudioResample => {
                FilterStreamType::Audio
            }
            Self::CustomAudioFilter => FilterStreamType::Audio,
            Self::CustomVideoFilter => FilterStreamType::Video,
            _ => FilterStreamType::Video,
        }
    }

    /// 排序页显示名（与 3FUI `获取滤镜显示名称` 一致）。
    pub fn display_name(&self) -> &'static str {
        match self {
            Self::Unset => "未设置",
            Self::NvFruc => "NVIDIA Vulkan FRUC",
            known => known.as_3fui_name(),
        }
    }
}

// ---- 与 VB 字段初始化器一致的显式默认值 ----

impl Default for OutputFileParamUsage {
    fn default() -> Self {
        Self::Normal
    }
}

impl Default for AutoNamingOption {
    fn default() -> Self {
        Self::AppendIncrementTimestamp
    }
}

impl Default for VideoEncoderType {
    fn default() -> Self {
        Self::NotSelected
    }
}

impl Default for DenoiseMethod {
    fn default() -> Self {
        Self::NotSelected
    }
}

impl Default for SharpenMethod {
    fn default() -> Self {
        Self::NotSelected
    }
}

impl Default for FilmGrainMethod {
    fn default() -> Self {
        Self::NotSelected
    }
}

impl Default for DebandMethod {
    fn default() -> Self {
        Self::NotSelected
    }
}

impl Default for ScanMethod {
    fn default() -> Self {
        Self::NotSelected
    }
}

impl Default for FlipRotation {
    fn default() -> Self {
        Self::NotSelected
    }
}

impl Default for FlipMirror {
    fn default() -> Self {
        Self::NotSelected
    }
}

impl Default for SubtitleBurnFilter {
    fn default() -> Self {
        Self::NotSelected
    }
}

impl Default for SubtitleSource {
    fn default() -> Self {
        Self::NotSelected
    }
}

impl Default for SubtitleFormat {
    fn default() -> Self {
        Self::NotSelected
    }
}

impl Default for SubtitleBorderStyle {
    fn default() -> Self {
        Self::NotSelected
    }
}

impl Default for SubtitleAlignment {
    fn default() -> Self {
        Self::NotSelected
    }
}

impl Default for QualityControlMode {
    fn default() -> Self {
        Self::NotSelected
    }
}

impl Default for CommandStage {
    fn default() -> Self {
        Self::NormalSingle
    }
}

impl Default for FilterIdentifier {
    fn default() -> Self {
        Self::Unset
    }
}

impl Default for FilterStreamType {
    fn default() -> Self {
        Self::Unset
    }
}

impl Default for EditMethod {
    fn default() -> Self {
        Self::UnknownMethod
    }
}

impl Default for SubtitleOperation {
    fn default() -> Self {
        Self::NotSelected
    }
}

impl Default for MetadataOption {
    fn default() -> Self {
        Self::NotSelected
    }
}

impl Default for ChapterOption {
    fn default() -> Self {
        Self::NotSelected
    }
}

impl Default for AttachmentOption {
    fn default() -> Self {
        Self::NotSelected
    }
}

impl Default for ChapterSource {
    fn default() -> Self {
        Self::NotSelected
    }
}

impl Default for AttachmentType {
    fn default() -> Self {
        Self::NotSelected
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enum_accepts_string_and_number() {
        // 字符串成员名（含大小写不敏感）
        let crf: QualityControlMode = serde_json::from_str("\"CRF\"").expect("CRF 字符串");
        assert_eq!(crf, QualityControlMode::Crf);
        let crf_lower: QualityControlMode = serde_json::from_str("\"crf\"").expect("小写 crf");
        assert_eq!(crf_lower, QualityControlMode::Crf);
        // 数字（JSON number 与数字字符串都接受）
        let cqp: QualityControlMode = serde_json::from_str("4").expect("数字 4");
        assert_eq!(cqp, QualityControlMode::Cqp);
        let cqp_str: QualityControlMode = serde_json::from_str("\"4\"").expect("数字字符串 4");
        assert_eq!(cqp_str, QualityControlMode::Cqp);
        // 颜色管理枚举
        let file: SubtitleSource = serde_json::from_str("\"外部字幕文件\"").expect("中文字符串");
        assert_eq!(file, SubtitleSource::ExternalFile);
        let embedded: SubtitleSource = serde_json::from_str("2").expect("数字 2");
        assert_eq!(embedded, SubtitleSource::EmbeddedStream);
        // ASCII 成员名（hqdn3d 等）
        let denoise: DenoiseMethod = serde_json::from_str("\"hqdn3d\"").expect("hqdn3d");
        assert_eq!(denoise, DenoiseMethod::Hqdn3d);
        let denoise_upper: DenoiseMethod = serde_json::from_str("\"HQDN3D\"").expect("大写");
        assert_eq!(denoise_upper, DenoiseMethod::Hqdn3d);
        // 默认值
        assert_eq!(
            AutoNamingOption::default(),
            AutoNamingOption::AppendIncrementTimestamp
        );
        assert_eq!(
            QualityControlMode::default(),
            QualityControlMode::NotSelected
        );
    }

    #[test]
    fn serialize_writes_member_name() {
        assert_eq!(
            serde_json::to_string(&QualityControlMode::Crf).expect("序列化 CRF"),
            "\"CRF\""
        );
        assert_eq!(
            serde_json::to_string(&AutoNamingOption::AppendIncrementTimestamp).expect("序列化"),
            "\"附加_递增时间戳\""
        );
        assert_eq!(
            serde_json::to_string(&FilterIdentifier::NvFruc).expect("序列化 NV_FRUC"),
            "\"NV_FRUC\""
        );
        assert_eq!(
            serde_json::to_string(&ScanMethod::NtscStandardIvTc).expect("序列化扫描方式"),
            "\"NTSC_标准IVTC_胶片32Pulldown转逐行\""
        );
        // 未知数值写回数字
        assert_eq!(
            serde_json::to_string(&FilterIdentifier::Unknown(17)).expect("序列化未知"),
            "17"
        );
    }

    #[test]
    fn unknown_enum_value_is_tolerated() {
        // 数值未知：保留原始值
        let unknown: QualityControlMode = serde_json::from_str("3").expect("未知数值 3");
        assert_eq!(unknown, QualityControlMode::Unknown(3));
        assert!(unknown.is_unknown());
        assert_eq!(unknown.as_i32(), 3);

        // 字符串未知：标记 Unknown(-1)，不报错
        let unknown_name: FilterIdentifier =
            serde_json::from_str("\"未来新增滤镜\"").expect("未知名称");
        assert_eq!(unknown_name, FilterIdentifier::Unknown(-1));
        assert!(unknown_name.is_unknown());

        // 数值与成员名往返
        for item in [
            FilterIdentifier::Unset,
            FilterIdentifier::Crop,
            FilterIdentifier::NvFruc,
            FilterIdentifier::AudioResample,
            FilterIdentifier::CustomVideoFilter,
        ] {
            let json = serde_json::to_string(&item).expect("序列化");
            let back: FilterIdentifier = serde_json::from_str(&json).expect("反序列化");
            assert_eq!(back, item);
            assert_eq!(back.as_i32(), item.as_i32());
        }
        // 全部枚举的成员名↔数值映射自洽（防止手抖写错映射）
        assert_eq!(
            QualityControlMode::from_3fui_name("tpe"),
            QualityControlMode::Tpe
        );
        assert_eq!(QualityControlMode::from_i32(6), QualityControlMode::Tpe);
        assert_eq!(
            QualityControlMode::from_i32(3),
            QualityControlMode::Unknown(3)
        );
        assert_eq!(CommandStage::from_i32(2), CommandStage::TwoPassFirst);
        assert_eq!(
            AttachmentType::from_3fui_name("mkv封面图"),
            AttachmentType::MkvCover
        );
    }

    #[test]
    fn quality_control_normalizes_legacy_3_to_vbr() {
        // 3FUI 缺失数值 3：历史版本曾把 3 当作 CQP，读取时归一为 VBR
        assert_eq!(
            QualityControlMode::normalized(QualityControlMode::Unknown(3)),
            QualityControlMode::Vbr
        );
        assert_eq!(
            QualityControlMode::normalized(QualityControlMode::Unknown(99)),
            QualityControlMode::NotSelected
        );
        assert_eq!(
            QualityControlMode::normalized(QualityControlMode::Cqp),
            QualityControlMode::Cqp
        );
    }

    #[test]
    fn filter_identifier_helpers() {
        assert_eq!(
            FilterIdentifier::NvFruc.display_name(),
            "NVIDIA Vulkan FRUC"
        );
        assert_eq!(FilterIdentifier::Unset.display_name(), "未设置");
        assert_eq!(FilterIdentifier::Scale.display_name(), "缩放");
        assert_eq!(
            FilterIdentifier::AudioLoudnorm.stream_type(),
            FilterStreamType::Audio
        );
        assert_eq!(
            FilterIdentifier::Scale.stream_type(),
            FilterStreamType::Video
        );
        assert!(FilterIdentifier::CustomAudioFilter.is_custom());
        assert!(!FilterIdentifier::Crop.is_custom());
        assert_eq!(
            FilterIdentifier::from_i32(17),
            FilterIdentifier::Unknown(17)
        );
    }

    /// 26 个枚举的「默认值 → 规范成员名 JSON → 反序列化」往返自洽。
    ///
    /// 这个数组有 26 项：新增/删除枚举时编译期与运行期都会提醒维护者更新契约。
    #[test]
    fn all_26_enums_roundtrip_default() {
        fn roundtrip<T>() -> bool
        where
            T: serde::Serialize
                + serde::de::DeserializeOwned
                + PartialEq
                + std::fmt::Debug
                + Default,
        {
            let value = T::default();
            let json = serde_json::to_string(&value).expect("枚举默认值序列化");
            let back: T = serde_json::from_str(&json).expect("枚举默认值反序列化");
            back == value
        }

        let checks: [fn() -> bool; 26] = [
            roundtrip::<OutputFileParamUsage>,
            roundtrip::<AutoNamingOption>,
            roundtrip::<VideoEncoderType>,
            roundtrip::<DenoiseMethod>,
            roundtrip::<SharpenMethod>,
            roundtrip::<FilmGrainMethod>,
            roundtrip::<DebandMethod>,
            roundtrip::<ScanMethod>,
            roundtrip::<FlipRotation>,
            roundtrip::<FlipMirror>,
            roundtrip::<SubtitleBurnFilter>,
            roundtrip::<SubtitleSource>,
            roundtrip::<SubtitleFormat>,
            roundtrip::<SubtitleBorderStyle>,
            roundtrip::<SubtitleAlignment>,
            roundtrip::<QualityControlMode>,
            roundtrip::<CommandStage>,
            roundtrip::<FilterIdentifier>,
            roundtrip::<FilterStreamType>,
            roundtrip::<EditMethod>,
            roundtrip::<SubtitleOperation>,
            roundtrip::<MetadataOption>,
            roundtrip::<ChapterOption>,
            roundtrip::<AttachmentOption>,
            roundtrip::<ChapterSource>,
            roundtrip::<AttachmentType>,
        ];
        assert_eq!(checks.len(), 26, "3FUI 预设模型应有 26 个枚举");
        assert!(
            checks.iter().all(|check| check()),
            "所有枚举默认值都应可往返"
        );
    }

    /// 自动命名兼容别名：旧成员名只用于读取，导出始终写新成员名。
    #[test]
    fn auto_naming_compat_reads_legacy_member_name() {
        assert_eq!(
            AutoNamingOption::from_i32(3),
            AutoNamingOption::AppendCompat
        );
        assert_eq!(AutoNamingOption::AppendCompat.as_i32(), 3);
        assert_eq!(
            AutoNamingOption::from_3fui_name("附加_3FUI"),
            AutoNamingOption::AppendCompat
        );
        let parsed: AutoNamingOption =
            serde_json::from_str("\"附加_3FUI\"").expect("旧成员名应可读取");
        assert_eq!(parsed, AutoNamingOption::AppendCompat);
        assert_eq!(
            serde_json::to_string(&AutoNamingOption::AppendCompat).expect("序列化新成员名"),
            "\"附加_兼容后缀\""
        );
        assert_eq!(
            AutoNamingOption::from_3fui_name("附加_兼容后缀"),
            AutoNamingOption::AppendCompat
        );
    }
}
