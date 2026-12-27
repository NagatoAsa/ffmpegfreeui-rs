//! 预设 schema 元数据（接口契约）。
//!
//! [`preset_schema`] 返回 13 个参数分组 × 191 个根字段（`core::preset::PRESET_FIELD_KEYS`
//! 恰好各一次）与 13 个滤镜弹窗的完整元数据：
//!
//! - **分组**：`output`、`decode`、`video-encoder`、`frame`、`quality`、`color`、`audio`、
//!   `clip`、`filter-order`、`custom-args`、`stream-control`、`extras`、`frame-server`
//!   （id/标题与桌面 `ParamPage` 一致；`overview`/`manager` 不是表单分组）。
//! - **字段**：标签、控件 `kind`、`options`（枚举规范值 + 简体中文标签）、`default`、
//!   数值范围 `min`/`max`/`step`、`unit`、`path`（`PresetV6` 的英文 snake 字段名，分组内唯一）。
//! - **滤镜弹窗**：`burn_subtitles`/`crop`/`deband`/`denoise`/`flip`/`frame_extract`/`fruc`/
//!   `grain`/`interlace`/`interp`/`motion_blur`/`sharpen`/`superres`。非方式相关弹窗的字段
//!   复用 `frame` 分组中对应预设键的元数据（顺序按桌面弹窗控件顺序）；降噪/锐化/胶片颗粒/
//!   平滑断层四个弹窗的“方式相关参数”按方式展开为多条变体字段（见下）。
//!
//! 约定（前端按此渲染）：
//! - `kind`：`bool` 复选框；`int`/`float` 数字输入；`text` 单行输入（带 `options` 时为可编辑
//!   下拉/建议）；`textarea` 多行；`enum` 下拉（`options` 必填）；`string_list`/`struct_list`
//!   可增删列表；`color` 字幕颜色结构；`duration` 时间/时长文本；`custom` 专门组件
//!   （按 `path` 映射：输出目录/字幕与字体文件夹/章节文件/脚本用路径选择；`filter_order`
//!   滤镜排序表；`stream_*_map` 流选择器；`video_resolution_crop_params` 裁剪交互；
//!   `video_sr_direct_panel` 超分面板；`custom_full_command` 完全自己写编辑器）。
//! - `options[].value` 类型与预设 JSON 一致：字符串枚举写 3FUI 规范名；整数枚举（分段时长/
//!   输入要求）写数字；可编辑下拉的 `""` 表示不指定/不选择。
//! - `default`：桌面参数面板的初始/回退默认。除以下例外，其余字段严格等于
//!   `PresetV6::default()` 对应键的 JSON 值：7 个滑块回退数值字段（颜色亮度/对比度/饱和度/
//!   伽马、响度目标/动态范围/峰值）；2 个不持久化运行时字段（默认 `false`）；14 个方式相关
//!   参数的默认取首个方式（hqdn3d/cas/all_planes/standard）的桌面 `default_text()`；
//!   `video_film_grain_param4`（无方式使用）保留预设默认 `""`。
//! - **方式相关滤镜参数**（降噪 4、锐化 3、胶片颗粒 4、平滑断层 4 个根字段）：
//!   - `filters[denoise|sharpen|grain|deband].fields` = 方式字段 + 各方式变体；
//!     变体顺序 = 方式字段 `options` 顺序（跳过“未选择”/无参数项），每组从 `参数1` 起，
//!     条数 = 该方式实际参数个数（如 bilateral_cuda 3 个、cas 2 个、libplacebo 1 个）。
//!   - 每个变体：`key` = 写回的预设根键（同一 key 在弹窗内按方式重复）；`path` =
//!     `{分组 path}_{方式 slug}`（弹窗内唯一）；`label`/`min`/`max`/`step`/`default` 为该方式
//!     下的真实桌面元数据（`default` = 桌面 `ParamSliderSpec::default_text()`）。
//!   - 前端按当前方式值在方式字段 `options` 中的下标（第 0 项“未选择”无参数）取第
//!     `下标-1` 组变体渲染；写回预设时用变体的 `key`。
//!   - 分组 `frame` 中同名的 15 个根字段保留 191 键覆盖/往返；其元数据取首个可用方式的
//!     真实元数据（降噪 hqdn3d、锐化 cas、胶片颗粒 all_planes、平滑断层 standard），
//!     `video_film_grain_param4` 标 `advanced` 且无范围（3FUI 遗留、无方式使用）。
//! - 枚举字段的 `default` 若为非空值必属于 `options`；编码标准/具体编码器的 `options` 为
//!   core 编码器数据库动态列表，空默认值（未选择）不列入选项。

use std::collections::{BTreeMap, BTreeSet};

use serde_json::{Value, json};

use ffmpegfreeui_rs_core::encoder::{
    ParamList, VideoEncoderData, audio_encoders, audio_quality_arg_candidates, video_categories,
    video_encoders,
};
use ffmpegfreeui_rs_core::preset::PresetV6;
use ffmpegfreeui_rs_core::segment::{MIN_INPUT_OPTIONS, MINUTE_OPTIONS};

use crate::api::presets::{
    FieldKind, FieldMeta, FieldOption, FilterDialogMeta, PresetGroup, PresetSchemaDto,
};

type Defaults = BTreeMap<String, Value>;

impl FieldMeta {
    fn opt(mut self, options: Vec<FieldOption>) -> Self {
        self.options = Some(options);
        self
    }

    fn range(mut self, min: f64, max: f64, step: f64) -> Self {
        self.min = Some(min);
        self.max = Some(max);
        self.step = Some(step);
        self
    }

    fn unit(mut self, unit: &str) -> Self {
        self.unit = Some(unit.to_owned());
        self
    }

    fn adv(mut self) -> Self {
        self.advanced = Some(true);
        self
    }
}

fn field(defaults: &Defaults, key: &str, path: &str, label: &str, kind: FieldKind) -> FieldMeta {
    FieldMeta {
        key: key.to_owned(),
        path: path.to_owned(),
        label: label.to_owned(),
        kind,
        options: None,
        default: defaults.get(key).cloned(),
        min: None,
        max: None,
        step: None,
        unit: None,
        advanced: None,
    }
}

fn o_str(value: &str, label: &str) -> FieldOption {
    FieldOption {
        value: Value::String(value.to_owned()),
        label: label.to_owned(),
    }
}

fn o_int(value: i64, label: &str) -> FieldOption {
    FieldOption {
        value: json!(value),
        label: label.to_owned(),
    }
}

/// 字符串枚举：`value` 为 3FUI 规范名，`label` 为桌面简体中文显示文本。
fn enum_pairs(pairs: &[(&str, &str)]) -> Vec<FieldOption> {
    pairs
        .iter()
        .map(|(value, label)| o_str(value, label))
        .collect()
}

/// 字符串枚举（值即显示文本）：空值显示「不选择」。
fn enum_values(values: &[&str]) -> Vec<FieldOption> {
    values
        .iter()
        .map(|value| {
            if value.is_empty() {
                o_str(value, "不选择")
            } else {
                o_str(value, value)
            }
        })
        .collect()
}

/// 可编辑下拉建议：空值显示 `empty_label`，其余值即显示文本。
fn suggestions(values: &[&str], empty_label: &str) -> Vec<FieldOption> {
    values
        .iter()
        .map(|value| {
            if value.is_empty() {
                o_str(value, empty_label)
            } else {
                o_str(value, value)
            }
        })
        .collect()
}

/// 桌面参数面板初始/回退默认（见模块文档）。
fn schema_defaults() -> Defaults {
    let mut map = Defaults::new();
    if let Value::Object(object) =
        serde_json::to_value(PresetV6::default()).expect("默认预设可序列化")
    {
        map.extend(object);
    }
    // 两个不持久化的运行时字段（serde skip）。
    map.insert("额外保存输出位置".to_owned(), Value::Bool(false));
    map.insert("运行时使用输出位置".to_owned(), Value::Bool(false));
    // 7 个滑块回退默认（预设默认空串；桌面滑块按这些回退值显示/启用）。
    for (key, value) in [
        ("视频参数_色彩管理_亮度", "0"),
        ("视频参数_色彩管理_对比度", "1"),
        ("视频参数_色彩管理_饱和度", "1"),
        ("视频参数_色彩管理_伽马", "1"),
        ("音频参数_响度标准化_目标响度", "-24"),
        ("音频参数_响度标准化_动态范围", "1"),
        ("音频参数_响度标准化_峰值电平", "-1"),
    ] {
        map.insert(key.to_owned(), Value::String(value.to_owned()));
    }
    map
}

// ---------------------------------------------------------------------------
// 动态选项（core 编码器数据库 / 音频数据库）
// ---------------------------------------------------------------------------

fn video_category_options() -> Vec<FieldOption> {
    let mut seen = BTreeSet::new();
    let mut options = Vec::new();
    for category in video_categories() {
        if seen.insert(category.name.clone()) {
            options.push(o_str(&category.name, &category.name));
        }
    }
    options
}

fn video_codec_options() -> Vec<FieldOption> {
    let mut seen = BTreeSet::new();
    let mut options = Vec::new();
    for encoder in video_encoders() {
        if seen.insert(encoder.name.clone()) {
            options.push(o_str(&encoder.name, &encoder.name));
        }
    }
    options
}

fn encoder_param_options(select: impl Fn(&VideoEncoderData) -> &ParamList) -> Vec<FieldOption> {
    let mut seen = BTreeSet::new();
    let mut options = vec![o_str("", "不指定")];
    for encoder in video_encoders() {
        for value in &select(encoder).values {
            if seen.insert(value.clone()) {
                options.push(o_str(value, value));
            }
        }
    }
    options
}

fn audio_encoder_options() -> Vec<FieldOption> {
    let mut seen = BTreeSet::new();
    let mut options = vec![o_str("", "不选择")];
    for encoder in audio_encoders() {
        if seen.insert(encoder.private_id.clone()) {
            options.push(o_str(&encoder.private_id, &encoder.display_name));
        }
    }
    options
}

fn audio_quality_name_options() -> Vec<FieldOption> {
    audio_quality_arg_candidates()
        .into_iter()
        .map(|value| {
            if value.is_empty() {
                o_str("", "不指定")
            } else {
                o_str(&value, &value)
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 常量选项表
// ---------------------------------------------------------------------------

const AUTO_NAMING_OPTIONS: [(&str, &str); 13] = [
    ("不使用自动命名", "不使用自动命名（危险）"),
    ("附加_递增时间戳", "附加 _递增时间戳（默认）"),
    ("附加_递增数字", "附加 ~递增数字"),
    ("附加_兼容后缀", "附加兼容后缀"),
    (
        "常规压片_附加编码器和质量参数",
        "常规压片，附加编码器和质量参数",
    ),
    ("附加_随机8位数字", "附加 _随机8位数字"),
    ("附加_随机8位字母", "附加 _随机8位字母"),
    ("附加_随机8位数字和字母组合", "附加 _随机8位数字和字母组合"),
    ("附加_随机16位数字", "附加 _随机16位数字"),
    ("附加_随机16位字母", "附加 _随机16位字母"),
    (
        "附加_随机16位数字和字母组合",
        "附加 _随机16位数字和字母组合",
    ),
    ("附加_2位结尾序号", "附加 2 位结尾递增序号"),
    ("附加_3位结尾序号", "附加 3 位结尾递增序号"),
];

const QUALITY_MODE_OPTIONS: [(&str, &str); 6] = [
    ("未选择", "未选择"),
    ("CRF", "恒定质量 CRF - CPU 编码首选"),
    ("VBR", "动态码率 VBR - GPU 编码首选"),
    ("CQP", "恒定量化 CQP - 不常用 / 不推荐"),
    ("CBR", "恒定速率 CBR - 仅旧场景"),
    ("TPE", "二次编码 TPE - 使用基础码率"),
];

const SCAN_METHOD_OPTIONS: [(&str, &str); 15] = [
    ("未选择", "未选择"),
    (
        "yadif_单帧输入_自动场序_空间检查",
        "隔行转逐行 - yadif 单帧输入+自动场序+空间检查",
    ),
    (
        "yadif_单帧输入_顶场优先_空间检查",
        "隔行转逐行 - yadif 单帧输入+顶场优先+空间检查",
    ),
    (
        "yadif_单帧输入_底场优先_空间检查",
        "隔行转逐行 - yadif 单帧输入+底场优先+空间检查",
    ),
    ("tinterlace_顶场优先", "逐行转隔行 - tinterlace 顶场优先"),
    ("tinterlace_底场优先", "逐行转隔行 - tinterlace 底场优先"),
    (
        "NTSC_标准IVTC_胶片32Pulldown转逐行",
        "NTSC 标准 IVTC 胶片 3:2 pulldown 转逐行",
    ),
    ("NTSC_纯隔行_非胶片转逐行", "NTSC 纯隔行 非胶片 转逐行"),
    (
        "NTSC_自动检测Pulldown至25fps",
        "NTSC 自动检测 pulldown 模式至 25fps",
    ),
    ("PAL_标准反交错", "PAL 标准反交错"),
    ("PAL_标准反交错_双倍帧率", "PAL 标准反交错 双倍帧率"),
    ("PAL_高质量反交错", "PAL 高质量反交错"),
    ("PAL_高质量反交错_双倍帧率", "PAL 高质量反交错 双倍帧率"),
    (
        "yadif_cuda_自动场序",
        "CUDA 隔行转逐行 - yadif_cuda 自动场序",
    ),
    (
        "bwdif_cuda_自动场序",
        "CUDA 高质量反交错 - bwdif_cuda 自动场序",
    ),
];

const DENOISE_METHOD_OPTIONS: [(&str, &str); 6] = [
    ("未选择", "未选择"),
    ("hqdn3d", "hqdn3d - 时空域降噪，适合普通噪声"),
    ("nlmeans", "nlmeans - 高级降噪，效果更好速度更慢"),
    ("atadenoise", "atadenoise - 轻量级时间域降噪"),
    ("bm3d", "bm3d - 高质量降噪，适合严重噪声"),
    (
        "bilateral_cuda",
        "bilateral_cuda - CUDA 加速双边滤波（需要专门编译的 ffmpeg）",
    ),
];

const SHARPEN_METHOD_OPTIONS: [(&str, &str); 3] = [
    ("未选择", "未选择"),
    ("cas", "cas - 自适应对比度锐化"),
    ("unsharp", "unsharp - 传统反遮罩锐化"),
];

const FILM_GRAIN_METHOD_OPTIONS: [(&str, &str); 5] = [
    ("未选择", "未选择"),
    ("noise_全平面动态均匀颗粒", "noise - 全平面动态均匀颗粒"),
    ("noise_亮度为主动态颗粒", "noise - 亮度为主动态颗粒"),
    ("noise_柔和平均颗粒", "noise - 柔和平均颗粒"),
    (
        "libplacebo_应用片源胶片颗粒元数据",
        "libplacebo - 应用片源胶片颗粒元数据",
    ),
];

const DEBAND_METHOD_OPTIONS: [(&str, &str); 5] = [
    ("未选择", "未选择"),
    ("deband_标准去色带", "deband - 标准去色带"),
    ("deband_强力去色带", "deband - 强力去色带"),
    ("gradfun_快速渐变平滑", "gradfun - 快速渐变平滑"),
    (
        "libplacebo_GPU去色带加颗粒",
        "libplacebo - GPU 去色带加颗粒",
    ),
];

const FLIP_ROTATION_OPTIONS: [(&str, &str); 7] = [
    ("未选择", "未选择"),
    ("顺时针旋转90度", "顺时针旋转 90°"),
    ("顺时针旋转180度", "顺时针旋转 180°"),
    ("顺时针旋转270度", "顺时针旋转 270°"),
    ("逆时针旋转90度", "逆时针旋转 90°"),
    ("逆时针旋转180度", "逆时针旋转 180°"),
    ("逆时针旋转270度", "逆时针旋转 270°"),
];

const FLIP_MIRROR_OPTIONS: [(&str, &str); 3] = [
    ("未选择", "未选择"),
    ("水平镜像", "水平镜像"),
    ("垂直镜像", "垂直镜像"),
];

const SUBTITLE_BURN_OPTIONS: [(&str, &str); 3] = [
    ("未选择", "未选择"),
    ("subtitles", "subtitles"),
    ("ass", "ass"),
];

const SUBTITLE_SOURCE_OPTIONS: [(&str, &str); 3] = [
    ("未选择", "未选择"),
    ("外部字幕文件", "外部文件"),
    ("内嵌的流", "内嵌的流"),
];

const SUBTITLE_BORDER_OPTIONS: [(&str, &str); 3] = [
    ("未选择", "未选择"),
    ("边框_阴影", "边框+阴影"),
    ("背景框", "背景框"),
];

const SUBTITLE_ALIGNMENT_OPTIONS: [(&str, &str); 10] = [
    ("未选择", "未选择"),
    ("左下角", "左下角"),
    ("底部居中", "底部居中"),
    ("右下角", "右下角"),
    ("左居中", "左居中"),
    ("正中", "正中"),
    ("右居中", "右居中"),
    ("左上角", "左上角"),
    ("顶部居中", "顶部居中"),
    ("右上角", "右上角"),
];

const EDIT_METHOD_OPTIONS: [(&str, &str); 7] = [
    ("未知", "未选择"),
    ("粗剪", "粗剪（立即响应，最快，取关键帧）"),
    ("精剪从头解码", "精剪（从头解码，需要等，重编码才准）"),
    ("精剪空降解码", "精剪（空降解码，不怎么等，重编码才准）"),
    (
        "Trim滤镜",
        "Trim 滤镜（从头解码，必须重编码，最准，可剪掉要烧的字幕）",
    ),
    ("掐头去尾", "掐头去尾（额外需要 ffprobe，重编码才准）"),
    ("剔除中间", "剔除中间（保留两边并拼接，重编码才准）"),
];

const SUBTITLE_OPERATION_OPTIONS: [(&str, &str); 6] = [
    ("未选择", "未选择"),
    ("复制流", "复制流"),
    ("转为_mov_text", "转为 mov_text"),
    ("转为_srt", "转为 srt"),
    ("转为_ass", "转为 ass"),
    ("转为_ssa", "转为 ssa"),
];

const METADATA_OPTION_OPTIONS: [(&str, &str); 4] = [
    ("未选择", "未选择"),
    ("保留元数据", "保留元数据"),
    ("清除元数据", "清除元数据"),
    ("保留更多元数据", "保留更多元数据"),
];

const CHAPTER_OPTION_OPTIONS: [(&str, &str); 3] = [
    ("未选择", "未选择"),
    ("保留章节", "保留章节"),
    ("清除章节", "清除章节"),
];

const ATTACHMENT_OPTION_OPTIONS: [(&str, &str); 2] =
    [("未选择", "未选择"), ("保留附件", "保留附件")];

const CHAPTER_SOURCE_OPTIONS: [(&str, &str); 3] = [
    ("未选择", "未选择"),
    ("文本文档", "来自文本文档"),
    ("媒体文件", "来自其他媒体"),
];

const SEGMENT_DURATION_LABELS: [&str; 10] = [
    "关闭",
    "每 1 分钟",
    "每 2 分钟",
    "每 3 分钟",
    "每 5 分钟",
    "每 10 分钟",
    "每 15 分钟",
    "每 20 分钟",
    "每 30 分钟",
    "每 1 小时",
];

const SEGMENT_MIN_INPUT_LABELS: [&str; 5] = [
    "任何长度都使用",
    "原片 ≥ 10 分钟",
    "原片 ≥ 20 分钟",
    "原片 ≥ 30 分钟",
    "原片 ≥ 1 小时",
];

const VIDEO_SUFFIXES: [&str; 11] = [
    ".mp4", ".mkv", ".flv", ".mov", ".webm", ".m2ts", ".wmv", ".avi", ".rmvb", ".ts", ".3gp",
];
const AUDIO_SUFFIXES: [&str; 11] = [
    ".mp3", ".aac", ".opus", ".m4a", ".wav", ".flac", ".alac", ".aiff", ".ac3", ".ogg", ".mka",
];
const IMAGE_SUFFIXES: [&str; 9] = [
    ".png", ".jpg", ".jpeg", ".jxl", ".webp", ".avif", ".bmp", ".gif", ".ico",
];

// ---------------------------------------------------------------------------
// 滤镜弹窗可变参数（按“方式”切换）：桌面 `ParamSliderSpec` + 标签
// ---------------------------------------------------------------------------

/// 一条随“方式”变化的滤镜参数规格（镜像桌面 `ParamSliderSpec` + 标签）。
#[derive(Debug, Clone, Copy)]
struct MethodParamSpec {
    label: &'static str,
    min: f64,
    max: f64,
    default: f64,
    decimals: usize,
    step: f64,
}

const fn param(
    label: &'static str,
    min: f64,
    max: f64,
    default: f64,
    decimals: usize,
    step: f64,
) -> MethodParamSpec {
    MethodParamSpec {
        label,
        min,
        max,
        default,
        decimals,
        step,
    }
}

/// 一个“方式”及其参数行（顺序与桌面 `param_fields().zip(params(method))` 一致）。
#[derive(Debug, Clone, Copy)]
struct MethodParams {
    slug: &'static str,
    params: &'static [MethodParamSpec],
}

/// 预设字段文本 = 桌面 `ParamSliderSpec::default_text()`（按方式的小数位补零，如 `4.0`/`0.020`）。
fn param_default_text(spec: &MethodParamSpec) -> String {
    format!("{:.*}", spec.decimals, spec.default)
}

const DENOISE_METHODS: [MethodParams; 5] = [
    MethodParams {
        slug: "hqdn3d",
        params: &[
            param("亮度空间强度 luma_spatial 默认 4", 0.0, 10.0, 4.0, 1, 0.1),
            param("色度空间强度 chroma_spatial 默认 3", 0.0, 10.0, 3.0, 1, 0.1),
            param("亮度时间强度 luma_tmp 默认 6", 0.0, 12.0, 6.0, 1, 0.1),
            param("色度时间强度 chroma_tmp 默认 4.5", 0.0, 12.0, 4.5, 1, 0.1),
        ],
    },
    MethodParams {
        slug: "nlmeans",
        params: &[
            param("降噪强度 s (strength) 默认 1.0", 1.0, 10.0, 1.0, 1, 0.1),
            param(
                "参考像素块大小 p (patch size) 默认 7，须奇数",
                0.0,
                11.0,
                7.0,
                0,
                1.0,
            ),
            param(
                "色度参考像素块大小 pc 默认 0，须奇数",
                0.0,
                11.0,
                0.0,
                0,
                1.0,
            ),
            param(
                "搜索半径 r (research size) 默认 15",
                0.0,
                21.0,
                15.0,
                0,
                1.0,
            ),
        ],
    },
    MethodParams {
        slug: "atadenoise",
        params: &[
            param("亮度静态帧加权 0a 默认 0.02", 0.0, 0.3, 0.02, 2, 0.01),
            param("亮度动态帧加权 0b 默认 0.04", 0.0, 0.3, 0.04, 2, 0.01),
            param("色度静态加权 1a 默认 0.02", 0.0, 0.3, 0.02, 2, 0.01),
            param("色度动态加权 1b 默认 0.04", 0.0, 0.3, 0.04, 2, 0.01),
        ],
    },
    MethodParams {
        slug: "bm3d",
        params: &[
            param("噪声强度 sigma 默认 1", 0.0, 30.0, 1.0, 1, 0.1),
            param("块大小 block 默认 16", 8.0, 32.0, 16.0, 0, 1.0),
            param("块步长 bstep 默认 4", 1.0, 8.0, 4.0, 0, 1.0),
            param("相似块数量 group 默认 1", 1.0, 32.0, 1.0, 0, 1.0),
        ],
    },
    MethodParams {
        slug: "bilateral_cuda",
        params: &[
            param("空间 sigma sigmaS 默认 0.1", 0.1, 10.0, 0.1, 1, 0.1),
            param("范围 sigma sigmaR 默认 0.1", 0.1, 10.0, 0.1, 1, 0.1),
            param("邻域窗口大小 window_size 默认 1", 1.0, 31.0, 1.0, 0, 1.0),
        ],
    },
];

const SHARPEN_METHODS: [MethodParams; 2] = [
    MethodParams {
        slug: "cas",
        params: &[
            param(
                "锐化强度 strength 默认 0，建议 0.20~0.35",
                0.0,
                1.0,
                0.25,
                2,
                0.01,
            ),
            param(
                "处理颜色平面 planes 默认 7，1/2/4 分别对应前三个平面",
                0.0,
                15.0,
                7.0,
                0,
                1.0,
            ),
        ],
    },
    MethodParams {
        slug: "unsharp",
        params: &[
            param(
                "横向矩阵尺寸 luma_msize_x 默认 5，范围 3~23",
                3.0,
                23.0,
                5.0,
                0,
                1.0,
            ),
            param(
                "纵向矩阵尺寸 luma_msize_y 默认 5，范围 3~23",
                3.0,
                23.0,
                5.0,
                0,
                1.0,
            ),
            param(
                "锐化强度 luma_amount 默认 1，范围 -2~5",
                -2.0,
                5.0,
                1.0,
                1,
                0.1,
            ),
        ],
    },
];

const GRAIN_METHODS: [MethodParams; 4] = [
    MethodParams {
        slug: "all_planes",
        params: &[
            param(
                "颗粒强度 all_strength 默认 6，范围 0~100",
                0.0,
                100.0,
                6.0,
                0,
                1.0,
            ),
            param(
                "随机种子 all_seed 默认 -1 自动随机",
                -1.0,
                2_147_483_647.0,
                -1.0,
                0,
                1.0,
            ),
        ],
    },
    MethodParams {
        slug: "luma_dynamic",
        params: &[
            param(
                "亮度颗粒强度 c0_strength 默认 6，范围 0~100",
                0.0,
                100.0,
                6.0,
                0,
                1.0,
            ),
            param(
                "色度颗粒强度 c1/c2_strength 默认 2，范围 0~100",
                0.0,
                100.0,
                2.0,
                0,
                1.0,
            ),
            param(
                "随机种子 all_seed 默认 -1 自动随机",
                -1.0,
                2_147_483_647.0,
                -1.0,
                0,
                1.0,
            ),
        ],
    },
    MethodParams {
        slug: "soft_average",
        params: &[
            param(
                "柔和颗粒强度 all_strength 默认 5，范围 0~100",
                0.0,
                100.0,
                5.0,
                0,
                1.0,
            ),
            param(
                "随机种子 all_seed 默认 -1 自动随机",
                -1.0,
                2_147_483_647.0,
                -1.0,
                0,
                1.0,
            ),
        ],
    },
    MethodParams {
        slug: "libplacebo",
        params: &[param(
            "应用片源 film grain 元数据 固定 true",
            1.0,
            1.0,
            1.0,
            0,
            1.0,
        )],
    },
];

// 3FUI 方向滑块原文范围为 -6.28..6.28（不是 TAU 近似值）；与桌面 UI 同用 allow。
#[allow(clippy::approx_constant)]
const DEBAND_METHODS: [MethodParams; 4] = [
    MethodParams {
        slug: "standard",
        params: &[
            param(
                "阈值 1thr/2thr/3thr 默认 0.020，范围 0.00003~0.5",
                0.00003,
                0.5,
                0.02,
                3,
                0.001,
            ),
            param(
                "采样范围 range 默认 16，可按画面尺寸提高",
                1.0,
                128.0,
                16.0,
                0,
                1.0,
            ),
            param(
                "方向 direction 默认 0，范围 -6.28~6.28",
                -6.28,
                6.28,
                0.0,
                2,
                0.01,
            ),
            param("平面耦合 coupling 默认 0，0/1", 0.0, 1.0, 0.0, 0, 1.0),
        ],
    },
    MethodParams {
        slug: "strong",
        params: &[
            param(
                "强力阈值 1thr/2thr/3thr 默认 0.035，范围 0.00003~0.5",
                0.00003,
                0.5,
                0.035,
                3,
                0.001,
            ),
            param(
                "强力采样范围 range 默认 32，可按画面尺寸提高",
                1.0,
                256.0,
                32.0,
                0,
                1.0,
            ),
            param(
                "方向 direction 默认 0，范围 -6.28~6.28",
                -6.28,
                6.28,
                0.0,
                2,
                0.01,
            ),
            param("平面耦合 coupling 默认 1，0/1", 0.0, 1.0, 1.0, 0, 1.0),
        ],
    },
    MethodParams {
        slug: "gradfun",
        params: &[
            param(
                "平滑强度 strength 默认 1.2，范围 0.51~64",
                0.51,
                64.0,
                1.2,
                2,
                0.01,
            ),
            param(
                "渐变拟合半径 radius 默认 16，范围 4~32",
                4.0,
                32.0,
                16.0,
                0,
                1.0,
            ),
        ],
    },
    MethodParams {
        slug: "libplacebo",
        params: &[
            param(
                "迭代次数 deband_iterations 默认 1，范围 0~16",
                0.0,
                16.0,
                1.0,
                0,
                1.0,
            ),
            param(
                "阈值 deband_threshold 默认 4，范围 0~1024",
                0.0,
                1024.0,
                4.0,
                1,
                0.1,
            ),
            param(
                "半径 deband_radius 默认 16，范围 0~1024",
                0.0,
                1024.0,
                16.0,
                1,
                0.1,
            ),
            param(
                "补偿颗粒 deband_grain 默认 6，范围 0~1024",
                0.0,
                1024.0,
                6.0,
                1,
                0.1,
            ),
        ],
    },
];

fn spec_field(
    d: &Defaults,
    key: &str,
    path: &str,
    fallback_label: &str,
    spec: &MethodParamSpec,
) -> FieldMeta {
    let mut field = field(d, key, path, fallback_label, FieldKind::Float);
    field.label = spec.label.to_owned();
    field.default = Some(Value::String(param_default_text(spec)));
    field.min = Some(spec.min);
    field.max = Some(spec.max);
    field.step = Some(spec.step);
    field
}

/// 分组（`frame`）内 15 个方法相关参数：取首个可用方式的真实元数据（抽查/无弹窗上下文回退）。
fn denoise_param_fields(d: &Defaults) -> Vec<FieldMeta> {
    let specs = DENOISE_METHODS[0].params;
    vec![
        spec_field(
            d,
            "视频参数_降噪_参数1",
            "video_denoise_param1",
            "参数 1",
            &specs[0],
        ),
        spec_field(
            d,
            "视频参数_降噪_参数2",
            "video_denoise_param2",
            "参数 2",
            &specs[1],
        ),
        spec_field(
            d,
            "视频参数_降噪_参数3",
            "video_denoise_param3",
            "参数 3",
            &specs[2],
        ),
        spec_field(
            d,
            "视频参数_降噪_参数4",
            "video_denoise_param4",
            "参数 4",
            &specs[3],
        ),
    ]
}

fn sharpen_param_fields(d: &Defaults) -> Vec<FieldMeta> {
    let cas = SHARPEN_METHODS[0].params;
    let unsharp = SHARPEN_METHODS[1].params;
    vec![
        spec_field(
            d,
            "视频参数_锐化_参数1",
            "video_sharpen_param1",
            "参数 1",
            &cas[0],
        ),
        spec_field(
            d,
            "视频参数_锐化_参数2",
            "video_sharpen_param2",
            "参数 2",
            &cas[1],
        ),
        spec_field(
            d,
            "视频参数_锐化_参数3",
            "video_sharpen_param3",
            "参数 3",
            &unsharp[2],
        ),
    ]
}

fn grain_param_fields(d: &Defaults) -> Vec<FieldMeta> {
    let all_planes = GRAIN_METHODS[0].params;
    let luma = GRAIN_METHODS[1].params;
    let mut unused = field(
        d,
        "视频参数_胶片颗粒_参数4",
        "video_film_grain_param4",
        "胶片颗粒参数 4（未使用）",
        FieldKind::Float,
    );
    unused.advanced = Some(true);
    vec![
        spec_field(
            d,
            "视频参数_胶片颗粒_参数1",
            "video_film_grain_param1",
            "参数 1",
            &all_planes[0],
        ),
        spec_field(
            d,
            "视频参数_胶片颗粒_参数2",
            "video_film_grain_param2",
            "参数 2",
            &all_planes[1],
        ),
        spec_field(
            d,
            "视频参数_胶片颗粒_参数3",
            "video_film_grain_param3",
            "参数 3",
            &luma[1],
        ),
        unused,
    ]
}

fn deband_param_fields(d: &Defaults) -> Vec<FieldMeta> {
    let specs = DEBAND_METHODS[0].params;
    vec![
        spec_field(
            d,
            "视频参数_平滑断层_参数1",
            "video_deband_param1",
            "参数 1",
            &specs[0],
        ),
        spec_field(
            d,
            "视频参数_平滑断层_参数2",
            "video_deband_param2",
            "参数 2",
            &specs[1],
        ),
        spec_field(
            d,
            "视频参数_平滑断层_参数3",
            "video_deband_param3",
            "参数 3",
            &specs[2],
        ),
        spec_field(
            d,
            "视频参数_平滑断层_参数4",
            "video_deband_param4",
            "参数 4",
            &specs[3],
        ),
    ]
}

/// 按方式构建弹窗字段：方式字段 + 各方式的参数行（顺序 = 方式 options 跳过“未选择”）。
///
/// 每个变体：`key` = 写回的预设根键；`path` = `{分组 path}_{方式 slug}`（前端唯一 id）；
/// `label`/`min`/`max`/`step`/`default` 为该方式下的真实桌面元数据；
/// `default` 为桌面 `ParamSliderSpec::default_text()`（切换方式时写入预设的文本）。
fn method_dialog_fields(
    by_key: &BTreeMap<&str, &FieldMeta>,
    method_key: &str,
    param_keys: &[&str],
    methods: &[MethodParams],
) -> Vec<FieldMeta> {
    let method_field = by_key
        .get(method_key)
        .unwrap_or_else(|| panic!("滤镜弹窗引用了不存在的方式键：{method_key}"));
    let param_fields: Vec<&FieldMeta> = param_keys
        .iter()
        .map(|key| {
            *by_key
                .get(key)
                .unwrap_or_else(|| panic!("滤镜弹窗引用了不存在的参数键：{key}"))
        })
        .collect();
    let mut fields = vec![FieldMeta::clone(method_field)];
    for method in methods {
        for (slot, spec) in method.params.iter().enumerate() {
            let base = param_fields[slot];
            let mut variant = FieldMeta::clone(base);
            variant.path = format!("{}_{}", base.path, method.slug);
            variant.label = spec.label.to_owned();
            variant.default = Some(Value::String(param_default_text(spec)));
            variant.min = Some(spec.min);
            variant.max = Some(spec.max);
            variant.step = Some(spec.step);
            fields.push(variant);
        }
    }
    fields
}

// ---------------------------------------------------------------------------
// 各分组
// ---------------------------------------------------------------------------

fn output_group(d: &Defaults) -> PresetGroup {
    let mut suffixes: Vec<&str> = Vec::new();
    for suffix in VIDEO_SUFFIXES
        .iter()
        .chain(AUDIO_SUFFIXES.iter())
        .chain(IMAGE_SUFFIXES.iter())
    {
        if !suffixes.contains(suffix) {
            suffixes.push(suffix);
        }
    }
    let fields = vec![
        field(d, "预设备注", "preset_note", "预设备注", FieldKind::Text),
        field(
            d,
            "预设文件版本",
            "preset_file_version",
            "预设文件版本",
            FieldKind::Int,
        )
        .adv(),
        field(
            d,
            "额外保存输出位置",
            "extra_save_output_location",
            "额外保存输出位置",
            FieldKind::Bool,
        ),
        field(d, "输出容器", "output_container", "后缀", FieldKind::Text)
            .opt(suggestions(&suffixes, "不指定")),
        field(
            d,
            "输出_输出文件参数使用方法",
            "output_file_param_usage",
            "输出模式",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&[
            ("正常使用", "常规模式：正常附加输出文件参数"),
            ("不附加", "[高危] 特殊用途：不附加输出文件参数"),
            ("声明丢弃输出", "[高危] 特殊用途：附加丢弃输出文件参数"),
        ])),
        field(
            d,
            "输出_MP4索引前置",
            "output_mp4_faststart",
            "MP4 索引前置 / 快速启动",
            FieldKind::Bool,
        ),
        field(
            d,
            "输出目录",
            "output_dir",
            "输出目录（旧版兼容字段）",
            FieldKind::Text,
        )
        .adv(),
        field(
            d,
            "输出_自动命名选项",
            "auto_naming_option",
            "自动命名方式",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&AUTO_NAMING_OPTIONS)),
        field(
            d,
            "输出命名_开头文本",
            "naming_prefix_text",
            "开头文本",
            FieldKind::Text,
        ),
        field(
            d,
            "输出命名_替代文本",
            "naming_replacement_text",
            "替代文件名",
            FieldKind::Text,
        ),
        field(
            d,
            "输出命名_结尾文本",
            "naming_suffix_text",
            "结尾文本",
            FieldKind::Text,
        ),
        field(
            d,
            "输出命名_保留创建时间",
            "naming_keep_creation_time",
            "保留创建时间",
            FieldKind::Bool,
        ),
        field(
            d,
            "输出命名_保留修改时间",
            "naming_keep_modification_time",
            "保留修改时间",
            FieldKind::Bool,
        ),
        field(
            d,
            "输出命名_保留访问时间",
            "naming_keep_access_time",
            "保留访问时间",
            FieldKind::Bool,
        ),
        field(
            d,
            "输出位置",
            "output_location",
            "输出目录",
            FieldKind::Custom,
        ),
        field(
            d,
            "输出位置_保留子文件夹结构起始点",
            "output_location_structure_root",
            "保留子文件夹结构的起始点",
            FieldKind::Custom,
        ),
        field(
            d,
            "运行时使用输出位置",
            "runtime_use_output_location",
            "运行时使用输出位置",
            FieldKind::Bool,
        )
        .adv(),
        field(
            d,
            "计算机名称",
            "machine_name",
            "保存的计算机名称",
            FieldKind::Text,
        )
        .adv(),
    ];
    PresetGroup {
        id: "output".to_owned(),
        title: "输出文件设置".to_owned(),
        fields,
    }
}

fn decode_group(d: &Defaults) -> PresetGroup {
    let fields = vec![
        field(
            d,
            "解码参数_解码器",
            "decode_decoder",
            "解码器",
            FieldKind::Text,
        )
        .opt(suggestions(
            &[
                "", "d3d11va", "d3d12va", "cuda", "qsv", "amf", "vulkan", "dxva2", "vaapi",
                "opencl",
            ],
            "不指定",
        )),
        field(
            d,
            "解码参数_CPU解码线程数",
            "decode_cpu_threads",
            "CPU 解码线程数",
            FieldKind::Text,
        ),
        field(
            d,
            "解码参数_解码数据格式",
            "decode_data_format",
            "解码数据格式",
            FieldKind::Text,
        )
        .opt(suggestions(
            &["", "nv12", "yuv420p", "p010", "d3d11", "cuda"],
            "不指定",
        )),
        field(
            d,
            "解码参数_指定硬件的参数名",
            "decode_hw_param_name",
            "硬件解码设备参数名",
            FieldKind::Text,
        )
        .opt(suggestions(
            &["", "-hwaccel_device", "-init_hw_device", "-qsv_device"],
            "不指定",
        )),
        field(
            d,
            "解码参数_指定硬件的参数",
            "decode_hw_param_value",
            "硬件解码设备参数值",
            FieldKind::Text,
        ),
    ];
    PresetGroup {
        id: "decode".to_owned(),
        title: "解码设置".to_owned(),
        fields,
    }
}

fn video_encoder_group(d: &Defaults) -> PresetGroup {
    let segment_options: Vec<FieldOption> = MINUTE_OPTIONS
        .iter()
        .zip(SEGMENT_DURATION_LABELS)
        .map(|(minutes, label)| o_int(i64::from(*minutes), label))
        .collect();
    let min_input_options: Vec<FieldOption> = MIN_INPUT_OPTIONS
        .iter()
        .zip(SEGMENT_MIN_INPUT_LABELS)
        .map(|(minutes, label)| o_int(i64::from(*minutes), label))
        .collect();
    let fields = vec![
        field(
            d,
            "视频参数_编码器_类型",
            "video_encoder_type",
            "媒体类型",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&[
            ("未选择", "未选择"),
            ("视频", "视频"),
            ("图片", "图片"),
        ])),
        field(
            d,
            "视频参数_编码器_分类名称",
            "video_encoder_category",
            "编码标准",
            FieldKind::Enum,
        )
        .opt(video_category_options()),
        field(
            d,
            "视频参数_编码器_具体编码",
            "video_encoder_codec",
            "编码器",
            FieldKind::Enum,
        )
        .opt(video_codec_options()),
        field(
            d,
            "视频参数_编码器_图片编码器质量值",
            "video_encoder_image_quality",
            "图片编码器质量值",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_编码器_编码预设",
            "video_encoder_preset",
            "编码预设",
            FieldKind::Enum,
        )
        .opt(encoder_param_options(|encoder| &encoder.preset)),
        field(
            d,
            "视频参数_编码器_配置文件",
            "video_encoder_profile",
            "配置文件",
            FieldKind::Enum,
        )
        .opt(encoder_param_options(|encoder| &encoder.profile)),
        field(
            d,
            "视频参数_编码器_场景优化",
            "video_encoder_tune",
            "场景优化",
            FieldKind::Enum,
        )
        .opt(encoder_param_options(|encoder| &encoder.tune)),
        field(
            d,
            "视频参数_编码器_gpu",
            "video_encoder_gpu",
            "GPU 索引",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_编码器_threads",
            "video_encoder_threads",
            "CPU 编码线程数",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_分段分钟",
            "video_segment_minutes",
            "分段时长",
            FieldKind::Enum,
        )
        .opt(segment_options)
        .unit("分钟"),
        field(
            d,
            "视频参数_分段最低分钟",
            "video_segment_min_minutes",
            "输入要求",
            FieldKind::Enum,
        )
        .opt(min_input_options)
        .unit("分钟"),
    ];
    PresetGroup {
        id: "video-encoder".to_owned(),
        title: "视频参数 | 编码器".to_owned(),
        fields,
    }
}

fn frame_group(d: &Defaults) -> PresetGroup {
    let mut fields = vec![
        // ---- 分辨率 ----
        field(
            d,
            "视频参数_分辨率",
            "video_resolution",
            "直接指定",
            FieldKind::Text,
        )
        .opt(suggestions(
            &[
                "1024x576",
                "1280x720",
                "1600x900",
                "1920x1080",
                "2560x1440",
                "3840x2160",
            ],
            "不指定",
        )),
        field(
            d,
            "视频参数_分辨率自动计算_宽度",
            "video_resolution_auto_width",
            "宽度",
            FieldKind::Text,
        )
        .opt(suggestions(&["", "iw", "iw/2", "iw*2"], "自动")),
        field(
            d,
            "视频参数_分辨率自动计算_高度",
            "video_resolution_auto_height",
            "高度",
            FieldKind::Text,
        )
        .opt(suggestions(&["", "ih", "ih/2", "ih*2"], "自动")),
        field(
            d,
            "视频参数_分辨率自动计算_缩放滤镜",
            "video_resolution_auto_scale_filter",
            "缩放滤镜",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&[
            ("", "不选择"),
            ("scale", "默认 CPU scale"),
            ("scale_cuda", "NVIDIA 专用 scale_cuda"),
        ])),
        field(
            d,
            "视频参数_分辨率自动计算_缩放算法",
            "video_resolution_auto_scale_algorithm",
            "算法",
            FieldKind::Enum,
        )
        .opt(enum_values(&[
            "",
            "lanczos",
            "bilinear",
            "fast_bilinear",
            "bicubic",
            "neighbor",
            "area",
            "bicublin",
            "gauss",
            "sinc",
            "spline",
            "nearest",
        ])),
        field(
            d,
            "视频参数_分辨率_裁剪滤镜参数",
            "video_resolution_crop_params",
            "裁剪滤镜参数",
            FieldKind::Custom,
        ),
        // ---- 帧率 ----
        field(
            d,
            "视频参数_帧速率",
            "video_frame_rate",
            "指定帧率",
            FieldKind::Text,
        )
        .opt(suggestions(
            &[
                "", "15", "23.97", "24", "25", "30", "50", "59.94", "60", "90", "120",
            ],
            "不指定",
        )),
        field(
            d,
            "视频参数_帧速率模式",
            "video_frame_rate_mode",
            "强调帧率模式",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&[
            ("", "不选择"),
            ("cfr", "固定帧率 CFR"),
            ("vfr", "动态帧率 VFR"),
        ])),
        // ---- 抽帧（mpdecimate） ----
        field(
            d,
            "视频参数_抽帧_max",
            "video_mpdecimate_max",
            "连续丢帧数量",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_抽帧_keep",
            "video_mpdecimate_keep",
            "连续相似要求",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_抽帧_hi",
            "video_mpdecimate_hi",
            "高阈值",
            FieldKind::Text,
        )
        .opt(suggestions(&["64*8", "64*10", "64*12"], "不指定")),
        field(
            d,
            "视频参数_抽帧_lo",
            "video_mpdecimate_lo",
            "低阈值",
            FieldKind::Text,
        )
        .opt(suggestions(&["64*4", "64*6", "64*8", "64*10"], "不指定")),
        field(
            d,
            "视频参数_抽帧_frac",
            "video_mpdecimate_frac",
            "允许超过低阈值的最大占比",
            FieldKind::Text,
        ),
        // ---- CPU 简易插帧（minterpolate） ----
        field(
            d,
            "视频参数_插帧_目标帧率",
            "video_interp_target_fps",
            "目标帧率",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_插帧_插帧模式",
            "video_interp_mode",
            "插帧模式",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&[
            ("", "不选择"),
            ("blend", "两帧加权平均"),
            ("mci", "运动补偿插值"),
        ])),
        field(
            d,
            "视频参数_插帧_运动估计模式",
            "video_interp_me_mode",
            "运动估计模式",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&[
            ("", "不选择"),
            ("bidir", "双向运动估计"),
            ("bilat", "双侧运动估计"),
        ])),
        field(
            d,
            "视频参数_插帧_运动估计算法",
            "video_interp_me_algorithm",
            "运动估计算法",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&[
            ("", "不选择"),
            ("esa", "穷举搜索"),
            ("tss", "三步搜索"),
            ("tdls", "二维对数搜索"),
            ("ntss", "新三步搜索"),
            ("fss", "四步搜索"),
            ("ds", "菱形搜索"),
            ("hexbs", "基于 Hexagon"),
            ("epzs", "增强的预测区域"),
            ("umh", "不均匀多六边形"),
        ])),
        field(
            d,
            "视频参数_插帧_运动补偿模式",
            "video_interp_mc_mode",
            "运动补偿模式",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&[
            ("", "不选择"),
            ("obmc", "重叠块运动补偿"),
            ("aobmc", "加权 obmc"),
        ])),
        field(
            d,
            "视频参数_插帧_可变块大小的运动补偿",
            "video_interp_variable_block",
            "可变块大小的运动补偿",
            FieldKind::Bool,
        ),
        field(
            d,
            "视频参数_插帧_块大小",
            "video_interp_block_size",
            "块大小",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_插帧_搜索范围",
            "video_interp_search_range",
            "搜索范围",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_插帧_场景变化检测强度",
            "video_interp_scene_change_strength",
            "场景变化检测强度",
            FieldKind::Text,
        ),
        // ---- NV FRUC ----
        field(
            d,
            "视频参数_NV_FRUC_目标帧率",
            "video_nv_fruc_target_fps",
            "目标帧率",
            FieldKind::Text,
        )
        .opt(suggestions(
            &["", "source_fps*2", "48", "60", "120"],
            "不指定",
        )),
        field(
            d,
            "视频参数_NV_FRUC_质量和速度",
            "video_nv_fruc_quality_speed",
            "质量和速度",
            FieldKind::Enum,
        )
        .opt(enum_values(&["", "slow", "medium", "fast"])),
        field(
            d,
            "视频参数_NV_FRUC_网格大小",
            "video_nv_fruc_grid_size",
            "网格大小",
            FieldKind::Enum,
        )
        .opt(enum_values(&["", "auto", "1", "2", "4", "8"])),
        // ---- 动态模糊（tmix） ----
        field(
            d,
            "视频参数_动态模糊_连续混合帧数",
            "video_tmix_frames",
            "连续混合帧数",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_动态模糊_每帧权重",
            "video_tmix_weights",
            "每帧的权重",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_动态模糊_输出缩放系数",
            "video_tmix_scale",
            "输出缩放系数",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_动态模糊_处理颜色平面",
            "video_tmix_planes",
            "处理哪些颜色平面",
            FieldKind::Text,
        ),
        // ---- 着色器超分 ----
        field(
            d,
            "视频参数_超分_直接面板",
            "video_sr_direct_panel",
            "超分直接面板",
            FieldKind::Custom,
        ),
        field(
            d,
            "视频参数_超分_滤镜叠加策略组",
            "video_sr_strategy_group",
            "滤镜叠加策略组",
            FieldKind::StructList,
        ),
        // ---- 降噪 ----
        field(
            d,
            "视频参数_降噪_方式",
            "video_denoise_method",
            "降噪方式",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&DENOISE_METHOD_OPTIONS)),
        // ---- 锐化 ----
        field(
            d,
            "视频参数_锐化_方式",
            "video_sharpen_method",
            "锐化方式",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&SHARPEN_METHOD_OPTIONS)),
        // ---- 胶片颗粒 ----
        field(
            d,
            "视频参数_胶片颗粒_方式",
            "video_film_grain_method",
            "胶片颗粒方式",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&FILM_GRAIN_METHOD_OPTIONS)),
        // ---- 平滑断层 ----
        field(
            d,
            "视频参数_平滑断层_方式",
            "video_deband_method",
            "平滑断层方式",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&DEBAND_METHOD_OPTIONS)),
        // ---- 扫描方式 / 画面翻转 ----
        field(
            d,
            "视频参数_处理扫描方式",
            "video_scan_method",
            "扫描方式",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&SCAN_METHOD_OPTIONS)),
        field(
            d,
            "视频参数_画面翻转_角度翻转",
            "video_flip_rotation",
            "角度翻转",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&FLIP_ROTATION_OPTIONS)),
        field(
            d,
            "视频参数_画面翻转_镜像翻转",
            "video_flip_mirror",
            "镜像翻转",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&FLIP_MIRROR_OPTIONS)),
        // ---- 烧录字幕 ----
        field(
            d,
            "视频参数_烧录字幕_滤镜选择",
            "subtitle_burn_filter",
            "滤镜选择",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&SUBTITLE_BURN_OPTIONS)),
        field(
            d,
            "视频参数_烧录字幕_字幕来源是外部文件",
            "subtitle_source",
            "字幕来源",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&SUBTITLE_SOURCE_OPTIONS)),
        field(
            d,
            "视频参数_烧录字幕_字幕格式优先级",
            "subtitle_format_priority",
            "后缀优先级",
            FieldKind::StringList,
        )
        .opt(enum_values(&["SRT", "ASS", "SSA"])),
        field(
            d,
            "视频参数_烧录字幕_外部字幕文件名",
            "subtitle_external_file_name",
            "字幕文件名多余字符",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_烧录字幕_外部字幕文件夹位置",
            "subtitle_external_folder",
            "字幕文件路径",
            FieldKind::Custom,
        ),
        field(
            d,
            "视频参数_烧录字幕_指定内嵌的流",
            "subtitle_embedded_stream",
            "内嵌流索引",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_烧录字幕_基本样式_名称",
            "subtitle_style_name",
            "字体名称",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_烧录字幕_基本样式_大小",
            "subtitle_style_size",
            "字体大小",
            FieldKind::Float,
        )
        .range(0.0, 400.0, 1.0),
        field(
            d,
            "视频参数_烧录字幕_基本样式_粗体",
            "subtitle_style_bold",
            "粗体",
            FieldKind::Bool,
        ),
        field(
            d,
            "视频参数_烧录字幕_基本样式_斜体",
            "subtitle_style_italic",
            "斜体",
            FieldKind::Bool,
        ),
        field(
            d,
            "视频参数_烧录字幕_基本样式_下划线",
            "subtitle_style_underline",
            "下划线",
            FieldKind::Bool,
        ),
        field(
            d,
            "视频参数_烧录字幕_基本样式_删除线",
            "subtitle_style_strikeout",
            "删除线",
            FieldKind::Bool,
        ),
        field(
            d,
            "视频参数_烧录字幕_边框样式",
            "subtitle_border_style",
            "边框类型",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&SUBTITLE_BORDER_OPTIONS)),
        field(
            d,
            "视频参数_烧录字幕_描边宽度",
            "subtitle_outline_width",
            "描边宽度",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_烧录字幕_阴影距离",
            "subtitle_shadow_distance",
            "阴影距离",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_烧录字幕_主要颜色",
            "subtitle_primary_color",
            "主要颜色",
            FieldKind::Color,
        ),
        field(
            d,
            "视频参数_烧录字幕_次要颜色",
            "subtitle_secondary_color",
            "次要颜色",
            FieldKind::Color,
        ),
        field(
            d,
            "视频参数_烧录字幕_描边颜色",
            "subtitle_outline_color",
            "描边颜色",
            FieldKind::Color,
        ),
        field(
            d,
            "视频参数_烧录字幕_背景颜色",
            "subtitle_background_color",
            "背景颜色",
            FieldKind::Color,
        ),
        field(
            d,
            "视频参数_烧录字幕_字体文件夹",
            "subtitle_fonts_dir",
            "字体文件夹",
            FieldKind::Custom,
        ),
        field(
            d,
            "视频参数_烧录字幕_对齐方位",
            "subtitle_alignment",
            "对齐方位",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&SUBTITLE_ALIGNMENT_OPTIONS)),
        field(
            d,
            "视频参数_烧录字幕_垂直边距",
            "subtitle_margin_vertical",
            "垂直边距",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_烧录字幕_左边距",
            "subtitle_margin_left",
            "左边距",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_烧录字幕_右边距",
            "subtitle_margin_right",
            "右边距",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_烧录字幕_字距",
            "subtitle_spacing",
            "字距",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_烧录字幕_行距",
            "subtitle_line_spacing",
            "行距",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_烧录字幕_补充样式",
            "subtitle_extra_style",
            "补充样式 (force_style)",
            FieldKind::Textarea,
        ),
        field(
            d,
            "视频参数_烧录字幕_自己写滤镜取代所有设置",
            "subtitle_custom_filter",
            "自己写滤镜",
            FieldKind::Textarea,
        ),
    ];
    fields.extend(denoise_param_fields(d));
    fields.extend(sharpen_param_fields(d));
    fields.extend(grain_param_fields(d));
    fields.extend(deband_param_fields(d));
    PresetGroup {
        id: "frame".to_owned(),
        title: "视频参数 | 画面帧".to_owned(),
        fields,
    }
}

fn quality_group(d: &Defaults) -> PresetGroup {
    let fields = vec![
        field(
            d,
            "视频参数_比特率_控制方式",
            "video_quality_control_mode",
            "质量控制方式",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&QUALITY_MODE_OPTIONS)),
        field(
            d,
            "视频参数_质量控制_参数名",
            "video_quality_param_name",
            "质量参数名",
            FieldKind::Text,
        )
        .opt(suggestions(
            &["", "-crf", "-cq", "-global_quality", "-qp"],
            "不指定",
        )),
        field(
            d,
            "视频参数_质量控制_值",
            "video_quality_value",
            "质量值",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_比特率_基础",
            "video_bitrate_base",
            "基础比特率",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_比特率_最低值",
            "video_bitrate_min",
            "最低比特率",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_比特率_最高值",
            "video_bitrate_max",
            "最高比特率",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_比特率_缓冲区",
            "video_bitrate_buffer",
            "缓冲区",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_质量控制_进阶参数集",
            "video_quality_advanced_params",
            "进阶质量控制",
            FieldKind::Textarea,
        ),
    ];
    PresetGroup {
        id: "quality".to_owned(),
        title: "视频参数 | 质量".to_owned(),
        fields,
    }
}

fn color_group(d: &Defaults) -> PresetGroup {
    let fields = vec![
        field(
            d,
            "视频参数_色彩管理_像素格式",
            "color_pixel_format",
            "最终输出像素格式",
            FieldKind::Text,
        ),
        field(
            d,
            "视频参数_色彩管理_像素格式预先转换",
            "color_pixel_format_preconvert",
            "预先转换像素格式",
            FieldKind::Text,
        )
        .opt(suggestions(
            &[
                "",
                "yuv420p",
                "yuv420p10le",
                "yuv422p",
                "yuv422p10le",
                "yuv444p",
                "yuv444p10le",
                "p010le",
            ],
            "不指定",
        )),
        field(
            d,
            "视频参数_色彩管理_滤镜选择",
            "color_filter_choice",
            "色彩滤镜",
            FieldKind::Enum,
        )
        .opt(enum_values(&["", "zscale", "libplacebo"])),
        field(
            d,
            "视频参数_色彩管理_矩阵系数",
            "color_matrix",
            "矩阵系数",
            FieldKind::Enum,
        )
        .opt(enum_values(&[
            "",
            "auto",
            "bt709",
            "bt2020nc",
            "bt2020c",
            "rgb",
            "gbr",
            "bt470bg",
            "smpte170m",
            "smpte240m",
            "fcc",
            "ictcp",
            "ycgco",
            "xyz",
        ])),
        field(
            d,
            "视频参数_色彩管理_色域",
            "color_primaries",
            "色域",
            FieldKind::Enum,
        )
        .opt(enum_values(&[
            "",
            "auto",
            "bt709",
            "bt2020",
            "smpte428",
            "smpte431",
            "smpte432",
            "film",
            "bt470m",
            "bt470bg",
            "smpte170m",
            "smpte240m",
            "jedec-p22",
            "ebu3213",
        ])),
        field(
            d,
            "视频参数_色彩管理_传输特性",
            "color_transfer",
            "传输特性",
            FieldKind::Enum,
        )
        .opt(enum_values(&[
            "",
            "auto",
            "bt709",
            "bt2020-10",
            "bt2020-12",
            "smpte2084",
            "bt470m",
            "bt470bg",
            "log",
            "log_sqrt",
            "linear",
            "bt1361e",
            "iec61966-2-1",
            "iec61966-2-4",
            "smpte170m",
            "smpte240m",
            "gamma22",
            "gamma28",
            "arib-std-b67",
        ])),
        field(
            d,
            "视频参数_色彩管理_范围",
            "color_range",
            "色彩范围",
            FieldKind::Enum,
        )
        .opt(enum_values(&["", "tv 有限 16~235", "pc 全范围 0~255"])),
        field(
            d,
            "视频参数_色彩管理_色调映射算法",
            "color_tonemap_algorithm",
            "色调映射算法",
            FieldKind::Enum,
        )
        .opt(enum_values(&[
            "",
            "auto",
            "clip",
            "st2094-40",
            "st2094-10",
            "bt.2390",
            "bt.2446a",
            "spline",
            "reinhard",
            "mobius",
            "hable",
            "gamma",
            "linear",
        ])),
        field(
            d,
            "视频参数_色彩管理_处理方式",
            "color_process_mode",
            "操作方式",
            FieldKind::Enum,
        )
        .opt(enum_values(&[
            "",
            "写入元数据并转换",
            "仅写入元数据",
            "仅转换",
        ])),
        field(
            d,
            "视频参数_色彩管理_启用调整亮度",
            "color_adjust_brightness_enabled",
            "启用亮度调整",
            FieldKind::Bool,
        ),
        field(
            d,
            "视频参数_色彩管理_亮度",
            "color_brightness",
            "亮度",
            FieldKind::Float,
        )
        .range(-1.0, 1.0, 0.01),
        field(
            d,
            "视频参数_色彩管理_启用调整对比度",
            "color_adjust_contrast_enabled",
            "启用对比度调整",
            FieldKind::Bool,
        ),
        field(
            d,
            "视频参数_色彩管理_对比度",
            "color_contrast",
            "对比度",
            FieldKind::Float,
        )
        .range(0.0, 2.0, 0.01),
        field(
            d,
            "视频参数_色彩管理_启用调整饱和度",
            "color_adjust_saturation_enabled",
            "启用饱和度调整",
            FieldKind::Bool,
        ),
        field(
            d,
            "视频参数_色彩管理_饱和度",
            "color_saturation",
            "饱和度",
            FieldKind::Float,
        )
        .range(0.0, 3.0, 0.01),
        field(
            d,
            "视频参数_色彩管理_启用调整伽马",
            "color_adjust_gamma_enabled",
            "启用伽马调整",
            FieldKind::Bool,
        ),
        field(
            d,
            "视频参数_色彩管理_伽马",
            "color_gamma",
            "伽马",
            FieldKind::Float,
        )
        .range(0.1, 10.0, 0.01),
    ];
    PresetGroup {
        id: "color".to_owned(),
        title: "视频参数 | 色彩管理".to_owned(),
        fields,
    }
}

fn audio_group(d: &Defaults) -> PresetGroup {
    let quality_names = audio_quality_name_options();
    let fields = vec![
        field(
            d,
            "音频参数_编码器_代号",
            "audio_encoder_id",
            "音频编码器",
            FieldKind::Enum,
        )
        .opt(audio_encoder_options()),
        field(
            d,
            "音频参数_比特率",
            "audio_bitrate",
            "比特率",
            FieldKind::Text,
        )
        .opt(suggestions(
            &[
                "", "96k", "128k", "192k", "256k", "320k", "384k", "448k", "512k", "640k", "1411k",
            ],
            "不指定",
        )),
        field(
            d,
            "音频参数_质量参数名",
            "audio_quality_param_name",
            "质量参数名",
            FieldKind::Text,
        )
        .opt(quality_names.clone()),
        field(
            d,
            "音频参数_质量值",
            "audio_quality_value",
            "质量值",
            FieldKind::Text,
        ),
        field(
            d,
            "音频参数_质量参数名2",
            "audio_quality_param_name2",
            "第二质量参数名",
            FieldKind::Text,
        )
        .opt(quality_names),
        field(
            d,
            "音频参数_质量值2",
            "audio_quality_value2",
            "第二质量值",
            FieldKind::Text,
        ),
        field(
            d,
            "音频参数_声道数",
            "audio_channels",
            "声道布局",
            FieldKind::Text,
        )
        .opt(suggestions(
            &[
                "",
                "mono",
                "stereo",
                "2.1",
                "4.0",
                "5.0",
                "5.1",
                "6.1",
                "7.1",
                "hexagonal",
                "octagonal",
            ],
            "不指定",
        )),
        field(
            d,
            "音频参数_位深度",
            "audio_bit_depth",
            "位深度",
            FieldKind::Text,
        )
        .opt(suggestions(
            &["", "s8", "s16", "s24", "s32", "s64"],
            "不指定",
        )),
        field(
            d,
            "音频参数_采样率",
            "audio_sample_rate",
            "采样率",
            FieldKind::Text,
        )
        .opt(suggestions(
            &[
                "", "192000", "96000", "48000", "44100", "32000", "24000", "22050", "16000",
                "11025", "8000",
            ],
            "不指定",
        )),
        field(
            d,
            "音频参数_响度标准化_启用调整目标响度",
            "loudnorm_target_enabled",
            "启用目标响度调整",
            FieldKind::Bool,
        ),
        field(
            d,
            "音频参数_响度标准化_目标响度",
            "loudnorm_target",
            "目标响度",
            FieldKind::Float,
        )
        .range(-36.0, -8.0, 1.0)
        .unit("LUFS"),
        field(
            d,
            "音频参数_响度标准化_启用调整动态范围",
            "loudnorm_range_enabled",
            "启用动态范围调整",
            FieldKind::Bool,
        ),
        field(
            d,
            "音频参数_响度标准化_动态范围",
            "loudnorm_range",
            "动态范围",
            FieldKind::Float,
        )
        .range(1.0, 40.0, 1.0)
        .unit("LU"),
        field(
            d,
            "音频参数_响度标准化_启用调整峰值电平",
            "loudnorm_peak_enabled",
            "启用峰值电平调整",
            FieldKind::Bool,
        ),
        field(
            d,
            "音频参数_响度标准化_峰值电平",
            "loudnorm_peak",
            "峰值电平",
            FieldKind::Float,
        )
        .range(-5.0, 0.0, 0.1)
        .unit("dBTP"),
    ];
    PresetGroup {
        id: "audio".to_owned(),
        title: "音频参数".to_owned(),
        fields,
    }
}

fn clip_group(d: &Defaults) -> PresetGroup {
    let fields = vec![
        field(
            d,
            "剪辑区间_方法",
            "clip_method",
            "剪辑模式",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&EDIT_METHOD_OPTIONS)),
        field(
            d,
            "剪辑区间_入点",
            "clip_start",
            "入点",
            FieldKind::Duration,
        ),
        field(d, "剪辑区间_出点", "clip_end", "出点", FieldKind::Duration),
        field(
            d,
            "剪辑区间_向前解码多久秒",
            "clip_decode_seconds",
            "向前解码秒数",
            FieldKind::Duration,
        )
        .opt(suggestions(
            &["", "10", "20", "30", "60", "120", "360", "600"],
            "不指定",
        ))
        .unit("秒"),
    ];
    PresetGroup {
        id: "clip".to_owned(),
        title: "剪辑区间".to_owned(),
        fields,
    }
}

fn filter_order_group(d: &Defaults) -> PresetGroup {
    let fields = vec![
        field(
            d,
            "滤镜排序系统",
            "filter_order",
            "滤镜排序",
            FieldKind::StructList,
        ),
        field(
            d,
            "自定义参数_视频滤镜",
            "custom_video_filters",
            "旧版自定义视频滤镜",
            FieldKind::Textarea,
        )
        .adv(),
        field(
            d,
            "自定义参数_音频滤镜",
            "custom_audio_filters",
            "旧版自定义音频滤镜",
            FieldKind::Textarea,
        )
        .adv(),
    ];
    PresetGroup {
        id: "filter-order".to_owned(),
        title: "滤镜排序".to_owned(),
        fields,
    }
}

fn custom_args_group(d: &Defaults) -> PresetGroup {
    let fields = vec![
        field(
            d,
            "自定义参数_视频参数",
            "custom_video_params",
            "视频流参数",
            FieldKind::Textarea,
        ),
        field(
            d,
            "自定义参数_音频参数",
            "custom_audio_params",
            "音频流参数",
            FieldKind::Textarea,
        ),
        field(
            d,
            "自定义参数_开头参数",
            "custom_leading_params",
            "开头参数",
            FieldKind::Textarea,
        ),
        field(
            d,
            "自定义参数_之前参数",
            "custom_before_input_params",
            "之前参数",
            FieldKind::Textarea,
        ),
        field(
            d,
            "自定义参数_之后参数",
            "custom_after_params",
            "之后参数",
            FieldKind::Textarea,
        ),
        field(
            d,
            "自定义参数_最后参数",
            "custom_trailing_params",
            "最后参数",
            FieldKind::Textarea,
        ),
        field(
            d,
            "自定义参数_完全自己写",
            "custom_full_command",
            "完全自己写",
            FieldKind::Custom,
        ),
    ];
    PresetGroup {
        id: "custom-args".to_owned(),
        title: "自定义参数".to_owned(),
        fields,
    }
}

fn stream_control_group(d: &Defaults) -> PresetGroup {
    let fields = vec![
        field(
            d,
            "流控制_将视频参数应用于指定流",
            "stream_video_map",
            "视频流选择",
            FieldKind::StringList,
        ),
        field(
            d,
            "流控制_启用保留其他视频流",
            "stream_keep_other_video",
            "然后保留其他视频流",
            FieldKind::Bool,
        ),
        field(
            d,
            "流控制_将音频参数应用于指定流",
            "stream_audio_map",
            "音频流选择",
            FieldKind::StringList,
        ),
        field(
            d,
            "流控制_启用保留其他音频流",
            "stream_keep_other_audio",
            "然后保留其他音频流",
            FieldKind::Bool,
        ),
        field(
            d,
            "流控制_将字幕参数应用于指定流",
            "stream_subtitle_map",
            "字幕流选择",
            FieldKind::StringList,
        ),
        field(
            d,
            "流控制_如何操作指定的字幕",
            "stream_subtitle_operation",
            "字幕流操作方式",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&SUBTITLE_OPERATION_OPTIONS)),
        field(
            d,
            "流控制_启用保留其他字幕流",
            "stream_keep_other_subtitle",
            "然后保留其他字幕流",
            FieldKind::Bool,
        ),
        field(
            d,
            "流控制_自动混流SRT",
            "stream_auto_mux_srt",
            "自动混流 SRT",
            FieldKind::Bool,
        ),
        field(
            d,
            "流控制_自动混流ASS",
            "stream_auto_mux_ass",
            "自动混流 ASS",
            FieldKind::Bool,
        ),
        field(
            d,
            "流控制_自动混流SSA",
            "stream_auto_mux_ssa",
            "自动混流 SSA",
            FieldKind::Bool,
        ),
        field(
            d,
            "流控制_自动混流的字幕转为MOVTEXT",
            "stream_auto_mux_to_movtext",
            "自动混流转为 mov_text",
            FieldKind::Bool,
        ),
        field(
            d,
            "流控制_元数据选项",
            "metadata_option",
            "元数据选项",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&METADATA_OPTION_OPTIONS)),
        field(
            d,
            "流控制_章节选项",
            "chapter_option",
            "章节选项",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&CHAPTER_OPTION_OPTIONS)),
        field(
            d,
            "流控制_附件选项",
            "attachment_option",
            "附件选项",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&ATTACHMENT_OPTION_OPTIONS)),
    ];
    PresetGroup {
        id: "stream-control".to_owned(),
        title: "流控制".to_owned(),
        fields,
    }
}

fn extras_group(d: &Defaults) -> PresetGroup {
    let fields = vec![
        field(
            d,
            "元数据_要写入的信息",
            "metadata_items",
            "元数据",
            FieldKind::StructList,
        ),
        field(
            d,
            "章节_来源",
            "chapter_source",
            "章节来源",
            FieldKind::Enum,
        )
        .opt(enum_pairs(&CHAPTER_SOURCE_OPTIONS)),
        field(
            d,
            "章节_文件路径",
            "chapter_file_path",
            "章节文件",
            FieldKind::Custom,
        ),
        field(
            d,
            "附件_要写入的附件",
            "attachment_items",
            "附件",
            FieldKind::StructList,
        ),
    ];
    PresetGroup {
        id: "extras".to_owned(),
        title: "附加内容".to_owned(),
        fields,
    }
}

fn frame_server_group(d: &Defaults) -> PresetGroup {
    let fields = vec![
        field(
            d,
            "视频参数_视频帧服务器_使用AviSynth",
            "frameserver_use_avisynth",
            "使用 AviSynth",
            FieldKind::Bool,
        ),
        field(
            d,
            "视频参数_视频帧服务器_avs脚本文件",
            "frameserver_avs_script",
            "AviSynth 脚本文件",
            FieldKind::Custom,
        ),
        field(
            d,
            "视频参数_视频帧服务器_使用VapourSynth",
            "frameserver_use_vapoursynth",
            "使用 VapourSynth",
            FieldKind::Bool,
        ),
        field(
            d,
            "视频参数_视频帧服务器_vpy脚本文件",
            "frameserver_vpy_script",
            "VapourSynth 脚本文件",
            FieldKind::Custom,
        ),
    ];
    PresetGroup {
        id: "frame-server".to_owned(),
        title: "视频帧服务器".to_owned(),
        fields,
    }
}

// ---------------------------------------------------------------------------
// 滤镜弹窗
// ---------------------------------------------------------------------------

fn filter_dialogs(groups: &[PresetGroup]) -> Vec<FilterDialogMeta> {
    let by_key: BTreeMap<&str, &FieldMeta> = groups
        .iter()
        .flat_map(|group| group.fields.iter())
        .map(|field| (field.key.as_str(), field))
        .collect();
    let pick = |keys: &[&str]| -> Vec<FieldMeta> {
        keys.iter()
            .map(|key| {
                let field = by_key
                    .get(key)
                    .unwrap_or_else(|| panic!("滤镜弹窗引用了不存在的预设键：{key}"));
                FieldMeta::clone(field)
            })
            .collect()
    };

    vec![
        FilterDialogMeta {
            id: "burn_subtitles".to_owned(),
            title: "烧录字幕".to_owned(),
            fields: pick(&[
                "视频参数_烧录字幕_滤镜选择",
                "视频参数_烧录字幕_字幕来源是外部文件",
                "视频参数_烧录字幕_字幕格式优先级",
                "视频参数_烧录字幕_外部字幕文件名",
                "视频参数_烧录字幕_外部字幕文件夹位置",
                "视频参数_烧录字幕_指定内嵌的流",
                "视频参数_烧录字幕_基本样式_名称",
                "视频参数_烧录字幕_基本样式_大小",
                "视频参数_烧录字幕_基本样式_粗体",
                "视频参数_烧录字幕_基本样式_斜体",
                "视频参数_烧录字幕_基本样式_下划线",
                "视频参数_烧录字幕_基本样式_删除线",
                "视频参数_烧录字幕_边框样式",
                "视频参数_烧录字幕_描边宽度",
                "视频参数_烧录字幕_阴影距离",
                "视频参数_烧录字幕_主要颜色",
                "视频参数_烧录字幕_次要颜色",
                "视频参数_烧录字幕_描边颜色",
                "视频参数_烧录字幕_背景颜色",
                "视频参数_烧录字幕_字体文件夹",
                "视频参数_烧录字幕_对齐方位",
                "视频参数_烧录字幕_垂直边距",
                "视频参数_烧录字幕_左边距",
                "视频参数_烧录字幕_右边距",
                "视频参数_烧录字幕_字距",
                "视频参数_烧录字幕_行距",
                "视频参数_烧录字幕_补充样式",
                "视频参数_烧录字幕_自己写滤镜取代所有设置",
            ]),
        },
        FilterDialogMeta {
            id: "crop".to_owned(),
            title: "画面区域选择".to_owned(),
            fields: pick(&["视频参数_分辨率_裁剪滤镜参数"]),
        },
        FilterDialogMeta {
            id: "deband".to_owned(),
            title: "平滑断层".to_owned(),
            fields: method_dialog_fields(
                &by_key,
                "视频参数_平滑断层_方式",
                &[
                    "视频参数_平滑断层_参数1",
                    "视频参数_平滑断层_参数2",
                    "视频参数_平滑断层_参数3",
                    "视频参数_平滑断层_参数4",
                ],
                &DEBAND_METHODS,
            ),
        },
        FilterDialogMeta {
            id: "denoise".to_owned(),
            title: "降噪".to_owned(),
            fields: method_dialog_fields(
                &by_key,
                "视频参数_降噪_方式",
                &[
                    "视频参数_降噪_参数1",
                    "视频参数_降噪_参数2",
                    "视频参数_降噪_参数3",
                    "视频参数_降噪_参数4",
                ],
                &DENOISE_METHODS,
            ),
        },
        FilterDialogMeta {
            id: "flip".to_owned(),
            title: "画面翻转".to_owned(),
            fields: pick(&["视频参数_画面翻转_角度翻转", "视频参数_画面翻转_镜像翻转"]),
        },
        FilterDialogMeta {
            id: "frame_extract".to_owned(),
            title: "视频抽帧".to_owned(),
            fields: pick(&[
                "视频参数_抽帧_max",
                "视频参数_抽帧_keep",
                "视频参数_抽帧_hi",
                "视频参数_抽帧_lo",
                "视频参数_抽帧_frac",
            ]),
        },
        FilterDialogMeta {
            id: "fruc".to_owned(),
            title: "NVIDIA Vulkan FRUC 光流加速插帧".to_owned(),
            fields: pick(&[
                "视频参数_NV_FRUC_目标帧率",
                "视频参数_NV_FRUC_质量和速度",
                "视频参数_NV_FRUC_网格大小",
            ]),
        },
        FilterDialogMeta {
            id: "grain".to_owned(),
            title: "胶片颗粒".to_owned(),
            fields: method_dialog_fields(
                &by_key,
                "视频参数_胶片颗粒_方式",
                &[
                    "视频参数_胶片颗粒_参数1",
                    "视频参数_胶片颗粒_参数2",
                    "视频参数_胶片颗粒_参数3",
                    "视频参数_胶片颗粒_参数4",
                ],
                &GRAIN_METHODS,
            ),
        },
        FilterDialogMeta {
            id: "interlace".to_owned(),
            title: "扫描方式".to_owned(),
            fields: pick(&["视频参数_处理扫描方式"]),
        },
        FilterDialogMeta {
            id: "interp".to_owned(),
            title: "简易插帧".to_owned(),
            fields: pick(&[
                "视频参数_插帧_目标帧率",
                "视频参数_插帧_插帧模式",
                "视频参数_插帧_运动估计模式",
                "视频参数_插帧_运动估计算法",
                "视频参数_插帧_运动补偿模式",
                "视频参数_插帧_可变块大小的运动补偿",
                "视频参数_插帧_块大小",
                "视频参数_插帧_搜索范围",
                "视频参数_插帧_场景变化检测强度",
            ]),
        },
        FilterDialogMeta {
            id: "motion_blur".to_owned(),
            title: "动态模糊".to_owned(),
            fields: pick(&[
                "视频参数_动态模糊_连续混合帧数",
                "视频参数_动态模糊_每帧权重",
                "视频参数_动态模糊_输出缩放系数",
                "视频参数_动态模糊_处理颜色平面",
            ]),
        },
        FilterDialogMeta {
            id: "sharpen".to_owned(),
            title: "锐化".to_owned(),
            fields: method_dialog_fields(
                &by_key,
                "视频参数_锐化_方式",
                &[
                    "视频参数_锐化_参数1",
                    "视频参数_锐化_参数2",
                    "视频参数_锐化_参数3",
                ],
                &SHARPEN_METHODS,
            ),
        },
        FilterDialogMeta {
            id: "superres".to_owned(),
            title: "着色器超分".to_owned(),
            fields: pick(&["视频参数_超分_直接面板", "视频参数_超分_滤镜叠加策略组"]),
        },
    ]
}

/// 构建 `GET /presets/schema` 的完整元数据（13 分组 × 191 字段 + 13 滤镜弹窗）。
#[must_use]
pub fn preset_schema() -> PresetSchemaDto {
    let defaults = schema_defaults();
    let groups = vec![
        output_group(&defaults),
        decode_group(&defaults),
        video_encoder_group(&defaults),
        frame_group(&defaults),
        quality_group(&defaults),
        color_group(&defaults),
        audio_group(&defaults),
        clip_group(&defaults),
        filter_order_group(&defaults),
        custom_args_group(&defaults),
        stream_control_group(&defaults),
        extras_group(&defaults),
        frame_server_group(&defaults),
    ];
    let filters = filter_dialogs(&groups);
    PresetSchemaDto {
        version: 1,
        groups,
        filters,
    }
}
