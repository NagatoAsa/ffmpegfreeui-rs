//! 视频/图片编码器数据库。
//!
//! 数据逐条移植自 FFmpegFreeUI 的 `视频编码器数据库_v6.vb`（v6.2.42 基线，
//! 已同步 6.6.x 的跨平台参数修正；AV2 条目按 6.6.13 同步为 `avmenc`/`libsvtav2`；
//! 14 个视频分类 57 项 + 16 个图片分类 17 项 = 74 项），
//! 保留 3FUI 的全部文案、参数候选、默认值与文档字段。
//!
//! 与 3FUI 的差异（依据 建议与 修正项）：
//! - 视频「默认附加参数」按数据意图可转成命令行片段（FFv1 `-level 3`/`-level 1`），
//!   3FUI 只存不用。
//!
//! 未知名称解析为自定义编码器，`command_name` 为空、命令生成层不写 `-c:v`
//! （与 3FUI 一致，见 [`find_video_encoder`]）。
//!
//! 本模块不依赖 `preset` 模块（避免循环依赖）：编码器大类用本模块的 [`EncoderKind`]。

use std::sync::LazyLock;

/// 编码器大类（对应 VB `预设数据_v6.视频编码器类型`，此处独立定义避免依赖 preset）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EncoderKind {
    /// 视频编码器。
    Video,
    /// 图片编码器。
    Image,
}

impl EncoderKind {
    /// 中文显示名（UI 分类标签使用）。
    pub fn label(self) -> &'static str {
        match self {
            Self::Video => "视频",
            Self::Image => "图片",
        }
    }
}

/// 编码器参数列表（下拉候选 + 默认值 + 值范围说明），对应 VB `编码器参数列表数据`。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParamList {
    /// 参数名（如 `-preset`；空串表示该编码器没有此类参数）。
    pub arg: String,
    /// 下拉候选值（按 3FUI 数据库顺序）。
    pub values: Vec<String>,
    /// 默认值（空串 = 不预填；预设加载时用预设值覆盖）。
    pub default: String,
    /// 值范围说明（tooltip 文案）。
    pub range_help: String,
}

impl ParamList {
    /// 构造参数列表。
    pub fn new(arg: &str, range_help: &str, default: &str, values: &[&str]) -> Self {
        Self {
            arg: arg.to_owned(),
            values: values.iter().map(|v| (*v).to_owned()).collect(),
            default: default.to_owned(),
            range_help: range_help.to_owned(),
        }
    }

    /// 是否没有此参数（参数名为空）。
    pub fn is_empty(&self) -> bool {
        self.arg.is_empty()
    }
}

/// 图片质量参数（VB `图片质量参数数据`）：参数名/默认值/值范围说明。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PictureQuality {
    /// 参数名（如 `-q:v`）。
    pub arg: String,
    /// 默认值（仅作为 UI watermark；空串 = 不预填）。
    pub default: String,
    /// 值范围说明（tooltip 文案）。
    pub range_help: String,
}

impl PictureQuality {
    /// 构造图片质量参数。
    pub fn new(arg: &str, range_help: &str, default: &str) -> Self {
        Self {
            arg: arg.to_owned(),
            default: default.to_owned(),
            range_help: range_help.to_owned(),
        }
    }
}

/// 编码器特殊参数（对应 VB `编码器特殊参数数据`：参数名 + 描述）。
///
/// 视频侧还有 [`SpecialParam::value`] 用于「默认附加参数」的固定命令行值
/// （3FUI 只从描述里体现值，例如 FFv1 `-level 3`；Rust 另存 value 以便真正输出）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpecialParam {
    /// 参数名（VB `提取特殊参数名`：描述首个空白之前的部分）。
    pub name: String,
    /// 参数说明（VB `提取特殊参数说明`：参数名之后的规范化文本）。
    pub description: String,
    /// 固定命令行值（仅视频「默认附加参数」使用；为空则命令行只写参数名）。
    pub value: String,
}

impl SpecialParam {
    /// 直接构造（参数名 + 描述）。
    pub fn new(name: &str, description: &str) -> Self {
        Self {
            name: name.to_owned(),
            description: description.to_owned(),
            value: String::new(),
        }
    }

    /// 构造带固定命令行值的参数（用于视频默认附加参数）。
    pub fn with_value(name: &str, description: &str, value: &str) -> Self {
        Self {
            name: name.to_owned(),
            description: description.to_owned(),
            value: value.to_owned(),
        }
    }

    /// 复刻 VB `特殊(描述)`：规范化描述，再按首个空白拆成参数名 + 说明。
    pub fn parse(raw: &str) -> Self {
        let text = normalize_special_description(raw);
        if text.is_empty() {
            return Self::default();
        }
        match text.find(' ') {
            Some(split) => Self {
                name: text[..split].to_owned(),
                description: text[split + 1..].trim().to_owned(),
                value: String::new(),
            },
            None => Self {
                name: text,
                description: String::new(),
                value: String::new(),
            },
        }
    }

    /// 转命令行文本：`-level 3`；无 value 时只有参数名。
    pub fn command_text(&self) -> String {
        if self.name.is_empty() {
            String::new()
        } else if self.value.is_empty() {
            self.name.clone()
        } else {
            format!("{} {}", self.name, self.value)
        }
    }
}

/// 复刻 VB `规范化特殊参数描述`：`；`→`，`、`~` 两侧去空白、折叠空白、去尾部标点。
fn normalize_special_description(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let replaced: String = trimmed
        .chars()
        .map(|c| if c == '；' || c == ';' { '，' } else { c })
        .collect();
    // `\s+` → 单个空格。
    let mut collapsed = String::with_capacity(replaced.len());
    let mut previous_space = false;
    for c in replaced.chars() {
        if c.is_whitespace() {
            if !previous_space {
                collapsed.push(' ');
            }
            previous_space = true;
        } else {
            collapsed.push(c);
            previous_space = false;
        }
    }
    // `\s*~\s*` → `~`。
    let mut text = String::with_capacity(collapsed.len());
    for (index, part) in collapsed.split('~').enumerate() {
        if index > 0 {
            text.push('~');
        }
        text.push_str(part.trim());
    }
    // 折叠重复的「，」。
    while text.contains("，，") {
        text = text.replace("，，", "，");
    }
    text.trim_matches(|c| c == ' ' || c == '，').to_owned()
}

/// 编码器文档层字段（描述之外的说明类数据，3FUI 直接展示在 UI tooltip）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct EncoderDoc {
    /// 可用性说明（3FUI 数据库从未赋值，保留字段）。
    pub availability_note: String,
    /// 视觉体积均衡点（CRF/CQ 参考值）。
    pub balance_note: String,
    /// 无损模式说明。
    pub lossless_note: String,
    /// 是否支持二次编码（3FUI 的生成逻辑未读取，Rust 保留供命令生成使用）。
    pub supports_two_pass: bool,
}

impl EncoderDoc {
    /// 按 VB `获取默认视觉体积均衡点` / `获取默认无损模式说明` 计算文档默认值。
    fn computed(kind: EncoderKind, category: &str, is_copy: bool, is_disabled: bool) -> Self {
        Self {
            availability_note: String::new(),
            balance_note: default_balance_note(kind, category, is_copy, is_disabled),
            lossless_note: default_lossless_note(kind, category, is_copy, is_disabled),
            supports_two_pass: false,
        }
    }
}

/// 默认「视觉体积均衡点」（VB `获取默认视觉体积均衡点`）。
fn default_balance_note(
    kind: EncoderKind,
    category: &str,
    is_copy: bool,
    is_disabled: bool,
) -> String {
    if is_copy || is_disabled || kind != EncoderKind::Video {
        return String::new();
    }
    match category {
        "ProRes" => "不适用，ProRes 是剪辑中间格式。",
        "FFv1" => "不适用，FFv1 是无损存档编码。",
        _ => "",
    }
    .to_owned()
}

/// 默认「无损模式说明」（VB `获取默认无损模式说明`）。
fn default_lossless_note(
    kind: EncoderKind,
    category: &str,
    is_copy: bool,
    is_disabled: bool,
) -> String {
    if is_copy || is_disabled {
        return String::new();
    }
    if kind == EncoderKind::Image {
        return match category {
            "PNG" | "APNG" | "BMP" | "DPX" | "HDR (Radiance RGBE)" => "格式本身为无损或未压缩。",
            "JPEG\\JPG" => "JPEG/JPG 为有损格式。",
            "WEBP 静图" | "WEBP 动图" => "使用 -lossless 1。",
            "JPEG XL" => "使用 -distance 0 即为无损。",
            "JPEG LS" => "默认无损/近无损；不要额外设置有损近似参数。",
            "OpenJPEG" => "使用 -irreversible 0；不要同时设置有损质量目标。",
            "GIF" => "仅能无损保存量化后的 256 色调色板画面。",
            "OpenEXR" | "TIFF" => "常用压缩为无损；实际取决于像素格式和算法。",
            _ => "",
        }
        .to_owned();
    }
    match category {
        "FFv1" => "本身无损；常用 -c:v ffv1 -level 3。",
        "ProRes" => "不支持严格数学无损；ProRes 是高码率中间格式。",
        _ => "不支持明确的无损模式。",
    }
    .to_owned()
}

/// 视频/图片编码器数据库条目（对应 VB `视频编码器数据`，20 个字段全保留）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoEncoderData {
    /// 显示名称（UI 键，非稳定 ID；如 `ffv1 -level 3`）。
    pub name: String,
    /// 命令行编码器名（→ `-c:v`；内置为空时回退显示名，FFv1 显示名带参数）。
    pub command_name: String,
    /// 描述。
    pub description: String,
    /// 分类名称。
    pub category: String,
    /// 类型（视频 / 图片）。
    pub kind: EncoderKind,
    /// 编码预设参数（`-preset` 等）。
    pub preset: ParamList,
    /// 配置文件参数（`-profile:v` 等）。
    pub profile: ParamList,
    /// 场景优化参数（`-tune`/`-usage` 等）。
    pub tune: ParamList,
    /// 像素格式候选（参数名 `-pix_fmt`，仅 UI 候选）。
    pub pixel_formats: ParamList,
    /// 图片质量参数（仅图片编码器）。
    pub picture_quality: Option<PictureQuality>,
    /// 特殊参数列表（tooltip 文档，不直接参与命令生成）。
    pub special: Vec<SpecialParam>,
    /// 必要参数列表（tooltip 分组，不参与命令生成）。
    pub required: Vec<SpecialParam>,
    /// 默认附加参数列表（3FUI 视频侧不消费；Rust 按数据意图输出，如 FFv1 `-level`）。
    pub extra_default: Vec<SpecialParam>,
    /// 是否复制流。
    pub is_copy: bool,
    /// 是否禁用。
    pub is_disabled: bool,
    /// 文档层字段。
    pub doc: EncoderDoc,
}

impl VideoEncoderData {
    /// 构造空参数编码器（文档默认值按分类自动计算，命令行名回退显示名）。
    fn base(name: &str, description: &str, category: &str, kind: EncoderKind) -> Self {
        Self {
            name: name.to_owned(),
            command_name: name.to_owned(),
            description: description.to_owned(),
            category: category.to_owned(),
            kind,
            preset: ParamList::default(),
            profile: ParamList::default(),
            tune: ParamList::default(),
            pixel_formats: ParamList::default(),
            picture_quality: None,
            special: Vec::new(),
            required: Vec::new(),
            extra_default: Vec::new(),
            is_copy: false,
            is_disabled: false,
            doc: EncoderDoc::computed(kind, category, false, false),
        }
    }

    /// 设置编码预设参数。
    fn with_preset(mut self, preset: ParamList) -> Self {
        self.preset = preset;
        self
    }

    /// 设置配置文件参数。
    fn with_profile(mut self, profile: ParamList) -> Self {
        self.profile = profile;
        self
    }

    /// 设置场景优化参数。
    fn with_tune(mut self, tune: ParamList) -> Self {
        self.tune = tune;
        self
    }

    /// 设置像素格式候选。
    fn with_pixel_formats(mut self, pixel_formats: ParamList) -> Self {
        self.pixel_formats = pixel_formats;
        self
    }

    /// 设置图片质量参数。
    fn with_picture_quality(mut self, picture_quality: PictureQuality) -> Self {
        self.picture_quality = Some(picture_quality);
        self
    }

    /// 设置特殊参数列表。
    fn with_special(mut self, special: Vec<SpecialParam>) -> Self {
        self.special = special;
        self
    }

    /// 设置必要参数列表。
    fn with_required(mut self, required: Vec<SpecialParam>) -> Self {
        self.required = required;
        self
    }

    /// 设置默认附加参数列表。
    fn with_extra_default(mut self, extra_default: Vec<SpecialParam>) -> Self {
        self.extra_default = extra_default;
        self
    }

    /// 覆盖命令行编码器名（FFv1 显示名带参数时使用）。
    fn with_command_name(mut self, command_name: &str) -> Self {
        self.command_name = command_name.to_owned();
        self
    }

    /// 标记为复制流，并重算文档默认值。
    fn with_copy(mut self) -> Self {
        self.is_copy = true;
        self.doc = EncoderDoc::computed(self.kind, &self.category, true, false);
        self
    }

    /// 标记为禁用，并重算文档默认值。
    fn with_disabled(mut self) -> Self {
        self.is_disabled = true;
        self.doc = EncoderDoc::computed(self.kind, &self.category, false, true);
        self
    }

    /// 覆盖视觉体积均衡点。
    fn with_balance_note(mut self, note: &str) -> Self {
        self.doc.balance_note = note.to_owned();
        self
    }

    /// 覆盖无损模式说明。
    fn with_lossless_note(mut self, note: &str) -> Self {
        self.doc.lossless_note = note.to_owned();
        self
    }

    /// 标记支持二次编码。
    fn with_two_pass(mut self) -> Self {
        self.doc.supports_two_pass = true;
        self
    }

    /// 默认附加参数转命令行片段（空参数名会被跳过）。
    pub fn extra_default_args(&self) -> Vec<String> {
        self.extra_default
            .iter()
            .map(SpecialParam::command_text)
            .filter(|text| !text.is_empty())
            .collect()
    }

    /// 特殊参数名列表（VB `特殊参数名列表`：四个参数列表 + 图片质量 + 三类特殊参数去重）。
    pub fn special_param_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = Vec::new();
        for list in [&self.preset, &self.profile, &self.tune, &self.pixel_formats] {
            if !list.arg.is_empty() && !names.contains(&list.arg.as_str()) {
                names.push(&list.arg);
            }
        }
        if let Some(picture) = &self.picture_quality
            && !picture.arg.is_empty()
            && !names.contains(&picture.arg.as_str())
        {
            names.push(&picture.arg);
        }
        for param in self
            .special
            .iter()
            .chain(self.required.iter())
            .chain(self.extra_default.iter())
        {
            if !param.name.is_empty() && !names.contains(&param.name.as_str()) {
                names.push(&param.name);
            }
        }
        names
    }
}

/// 视频编码器分类（对应 VB `视频编码器分类数据`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoCategory {
    /// 分类所属类型（视频 / 图片）。
    pub kind: EncoderKind,
    /// 分类名称（UI 键）。
    pub name: String,
    /// 分类描述。
    pub description: String,
    /// 分类成员（按编码器数据库顺序；「自定义」分类为空，由设置动态提供）。
    pub encoder_names: Vec<String>,
}

/// 查找结果：内置编码器（静态数据）或自定义编码器（按显示名动态构造）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResolvedVideoEncoder {
    /// 命中内置数据库。
    Builtin(&'static VideoEncoderData),
    /// 未知名称 → 自定义编码器数据（`command_name` 为空，与 3FUI 一致：不写 `-c:v`）。
    ///
    /// 用 `Box` 包裹避免枚举被大结构体撑大（内置变体只是静态引用）。
    Custom(Box<VideoEncoderData>),
}

impl ResolvedVideoEncoder {
    /// 编码器数据（两种形态统一访问）。
    pub fn data(&self) -> &VideoEncoderData {
        match self {
            Self::Builtin(data) => data,
            Self::Custom(data) => data,
        }
    }

    /// 命令行编码器名（→ `-c:v`）。
    pub fn command_name(&self) -> &str {
        &self.data().command_name
    }

    /// 是否为自定义编码器（未知名称）。
    pub fn is_custom(&self) -> bool {
        matches!(self, Self::Custom(_))
    }

    /// 内置数据（自定义时返回 `None`）。
    pub fn builtin(&self) -> Option<&'static VideoEncoderData> {
        match self {
            Self::Builtin(data) => Some(data),
            Self::Custom(_) => None,
        }
    }
}

/// 分类定义表 `(类型, 分类名, 分类描述)`，顺序与 VB `初始化分类()` 完全一致。
const CATEGORY_DEFS: &[(EncoderKind, &str, &str)] = &[
    (
        EncoderKind::Video,
        "复制流",
        "不重编码，保留原视频；修复封装或元数据问题时适用。图片流也属于视频流。",
    ),
    (EncoderKind::Video, "AV2", "等待 FFmpeg 添加支持。"),
    (
        EncoderKind::Video,
        "H.266/VVC",
        "目前仅 libvvenc，默秒全，国家电网战略合作伙伴。",
    ),
    (
        EncoderKind::Video,
        "AV1",
        "当前适合个人存储的高压缩编码；建议优先考虑 NVIDIA 和 Intel。",
    ),
    (
        EncoderKind::Video,
        "H.265/HEVC",
        "目前主流编码，要对外发布优先考虑。",
    ),
    (
        EncoderKind::Video,
        "H.264/AVC",
        "建议仅作为旧设备兼容备选，优先考虑 HEVC。",
    ),
    (
        EncoderKind::Video,
        "ProRes",
        "高码率剪辑中间格式，不适合最终存储。",
    ),
    (EncoderKind::Video, "VP9 # VP8", "Google 视频格式。"),
    (EncoderKind::Video, "FFv1", "博物馆级别无损存档格式。"),
    (EncoderKind::Video, "DNxHD/DNxHR", "Avid 剪辑中间格式。"),
    (EncoderKind::Video, "其他现代编码", "较新或生态较弱的编码。"),
    (
        EncoderKind::Video,
        "老旧编码",
        "用于旧设备、光盘和广播兼容。",
    ),
    (EncoderKind::Video, "禁用", "不输出视频流。"),
    (
        EncoderKind::Video,
        "自定义",
        "在配置文件中定义；重启后生效。手动编辑前请退出程序。",
    ),
    (EncoderKind::Image, "PNG", "无损静图；质量值控制压缩速度。"),
    (
        EncoderKind::Image,
        "APNG",
        "PNG 动图；循环和末帧延迟在必要参数中设置。",
    ),
    (
        EncoderKind::Image,
        "JPEG\\JPG",
        "常用有损静图；质量值越小越清晰。",
    ),
    (
        EncoderKind::Image,
        "WEBP 静图",
        "支持有损、无损和用途预设。",
    ),
    (
        EncoderKind::Image,
        "WEBP 动图",
        "WebP 动图；循环次数在必要参数中设置。",
    ),
    (
        EncoderKind::Image,
        "GIF",
        "调色板动图；建议启用调色板滤镜。",
    ),
    (EncoderKind::Image, "BMP", "未压缩位图，体积大、兼容性好。"),
    (
        EncoderKind::Image,
        "OpenJPEG",
        "JPEG 2000，适合归档和影院规范。",
    ),
    (EncoderKind::Image, "JPEG XL", "新一代有损/无损图片。"),
    (EncoderKind::Image, "JPEG LS", "无损或近无损图片。"),
    (
        EncoderKind::Image,
        "SVT JPEG XS",
        "需要含 libsvtjpegxs 的 FFmpeg。",
    ),
    (
        EncoderKind::Image,
        "HDR (Radiance RGBE)",
        "Radiance RGBE HDR 图片。",
    ),
    (
        EncoderKind::Image,
        "TIFF",
        "TIFF 静图；压缩算法可单独设置。",
    ),
    (EncoderKind::Image, "DPX", "电影制作常用图像序列。"),
    (
        EncoderKind::Image,
        "OpenEXR",
        "高动态范围图像，常用于 VFX 和线性工作流。",
    ),
    (EncoderKind::Image, "QOI", "支持 RGB/RGBA 的快速无损静图。"),
];

/// 参数列表构造器：`参数(参数名, 值范围说明, 默认值, 值列表...)`。
fn param(arg: &str, range_help: &str, default: &str, values: &[&str]) -> ParamList {
    ParamList::new(arg, range_help, default, values)
}

/// 像素格式构造器：空格分隔的值列表，参数名固定 `-pix_fmt`。
fn pixfmt(values: &str) -> ParamList {
    ParamList {
        arg: "-pix_fmt".to_owned(),
        values: values.split_whitespace().map(str::to_owned).collect(),
        default: String::new(),
        range_help: "可用的常见像素格式".to_owned(),
    }
}

/// 图片质量构造器：`图片质量(参数名, 值范围说明, 默认值)`。
fn picture_quality(arg: &str, range_help: &str, default: &str) -> PictureQuality {
    PictureQuality::new(arg, range_help, default)
}

/// 特殊参数列表构造器（逐条解析 VB `特殊(...)` 的原始描述）。
fn specials(raws: &[&str]) -> Vec<SpecialParam> {
    raws.iter().map(|raw| SpecialParam::parse(raw)).collect()
}

/// 单个特殊参数（解析 VB `特殊(...)` 的原始描述）。
fn special(raw: &str) -> SpecialParam {
    SpecialParam::parse(raw)
}

/// 编码器构造器：`基础(名称, 描述, 分类名称, 类型)`。
fn venc(name: &str, description: &str, category: &str, kind: EncoderKind) -> VideoEncoderData {
    VideoEncoderData::base(name, description, category, kind)
}

/// NVENC 硬件编码器共用质量参数（VB `NVENC质量参数`）。
fn nvenc_quality_specials(cq_range: &str, qp_range: &str) -> Vec<SpecialParam> {
    specials(&[
        "-rc 码率模式：constqp 用 -qp；vbr 用 -cq；cbr 用 -b:v",
        &format!("-cq 恒定质量（需 -rc vbr）：{cq_range}"),
        &format!("-qmin 最小 QP，限制最高质量：{qp_range}"),
        &format!("-qmax 最大 QP，限制最低质量：{qp_range}"),
        "-rc-lookahead 前瞻帧数：0 起；越大延迟和显存占用越高",
        "-multipass 分析精度：disabled=单遍，qres=四分辨率，fullres=全分辨率",
        "-spatial-aq 空间自适应量化，0/1",
        "-temporal-aq 时间自适应量化，0/1",
        "-aq-strength 空间 AQ 强度：1~15，默认 8；越高越激进",
        "-lookahead_level 前瞻级别：-1=自动，0~15；越高越慢",
        "-tf_level 时间滤波：-1=自动，0 起；越高越强",
    ])
}

/// QSV 硬件编码器共用质量参数（VB `QSV质量参数`）。
fn qsv_quality_specials(is_h264: bool) -> Vec<SpecialParam> {
    let mut result = specials(&[
        "-global_quality ICQ/LA_ICQ 质量：常用 1~51；越低越清晰",
        "-extbrc 扩展码率控制：-1=自动，0=关闭，1=开启",
        "-look_ahead_depth 前瞻深度：0~100；AV1/HEVC 需启用 -extbrc，越大延迟和显存占用越高",
    ]);
    if is_h264 {
        result.push(special(
            "-look_ahead H.264 前瞻码率控制；启用后配合 -look_ahead_depth，0/1",
        ));
    }
    result
}

/// AMF 硬件编码器共用质量参数（VB `AMF质量参数`，`is_av1` 对应 VB `是否AV1`）。
fn amf_quality_specials(qp_range: &str, with_b_frame_qp: bool, is_av1: bool) -> Vec<SpecialParam> {
    let mut result = specials(&[
        "-rc 码率模式：cqp=固定 QP，cbr/hqcbr=恒定码率，vbr_latency/vbr_peak=受限可变码率，qvbr/hqvbr=质量优先",
        "-qvbr_quality_level QVBR 质量（配合 -rc qvbr）：-1=自动，0~51；越低越清晰",
        &format!("-qp_i I 帧 QP：{qp_range}"),
        &format!("-qp_p P 帧 QP：{qp_range}"),
        "-high_motion_quality_boost_enable 高运动质量增强：auto=驱动决定，0/1",
        "-preanalysis 预分析：auto=驱动决定，0=关闭，1=开启；启用后可设置 -pa_* 参数",
        "-pa_paq_mode 感知自适应量化：-1=自动，none=关闭，caq=内容自适应",
        "-pa_taq_mode 时间自适应量化：-1=自动，0=关闭，1/2=模式",
        "-pa_caq_strength 内容自适应量化强度：-1=自动，0=低，1=中，2=高",
        "-pa_lookahead_buffer_depth 前瞻缓冲帧数：-1=自动；实际可用范围取决于驱动，越大延迟和显存占用越高",
    ]);
    // AV1 的 AMF 参数用 `-aq_mode` 代替 `-vbaq`，插入在 QP 参数之后（与 VB 顺序一致）。
    let aq = if is_av1 {
        special("-aq_mode 自适应量化模式：-1=驱动决定，none=关闭，caq=上下文自适应量化")
    } else {
        special("-vbaq 方差自适应量化：auto=驱动决定，0=关闭，1=开启")
    };
    result.insert(4, aq);
    if with_b_frame_qp {
        result.push(special(&format!("-qp_b B 帧 QP：{qp_range}")));
    }
    result
}

/// D3D12VA 硬件编码器共用质量参数（VB `D3D12VA质量参数`）。
fn d3d12va_quality_specials(qp_range: &str) -> Vec<SpecialParam> {
    specials(&[
        "-rc_mode 码率模式：auto/CQP/CBR/VBR/QVBR；CQP=固定 QP，CBR=固定码率，QVBR=质量优先",
        &format!("-qp 固定 QP（配合 CQP）：{qp_range}"),
    ])
}

/// Vulkan 硬件编码器共用质量参数（VB `Vulkan质量参数`）。
fn vulkan_quality_specials(qp_range: &str) -> Vec<SpecialParam> {
    specials(&[
        "-quality 质量/速度取舍：0 起；越高通常越慢、搜索越充分",
        "-rc_mode 码率模式：auto/driver/cqp/cbr/vbr；cqp=固定 QP，cbr=固定码率，vbr=可变码率",
        &format!("-qp 固定 QP（配合 cqp）：{qp_range}"),
    ])
}

/// Media Foundation 编码器共用参数（VB `MediaFoundation参数`）。
fn media_foundation_specials() -> Vec<SpecialParam> {
    specials(&[
        "-rate_control 码率模式：default/cbr/pc_vbr/u_vbr/quality/ld_vbr/g_vbr/gld_vbr",
        "-scenario 场景：default/display_remoting/video_conference/archive/live_streaming/camera_record/display_remoting_with_feature_map",
        "-quality 质量：-1=自动，0~100",
        "-hw_encoding 强制硬件编码：0/1",
    ])
}

/// 构建全量 74 项视频/图片编码器数据库（顺序与 VB `初始化编码器()` 一致）。
fn build_video_encoders() -> Vec<VideoEncoderData> {
    let mut list = Vec::with_capacity(74);

    // ---- 复制流 / 禁用哨兵 ----
    list.push(
        venc(
            "copy",
            "复制视频流，不重新编码。",
            "复制流",
            EncoderKind::Video,
        )
        .with_copy(),
    );
    list.push(venc("-vn", "禁用视频流输出。", "禁用", EncoderKind::Video).with_disabled());

    // ---- AV2 ----
    // 6.6.13（81e7b84）同步：成员为 avmenc、libsvtav2（av2 不再内置）。
    list.push(venc("avmenc", "", "AV2", EncoderKind::Video));
    list.push(venc("libsvtav2", "", "AV2", EncoderKind::Video));

    // ---- H.266/VVC ----
    list.push(
        venc(
            "libvvenc",
            "VVC/H.266 软件编码。",
            "H.266/VVC",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-preset",
            "slower 最慢 ~ faster 最快",
            "faster",
            &["slower", "slow", "medium", "fast", "faster"],
        ))
        .with_pixel_formats(pixfmt("yuv420p10le"))
        .with_special(specials(&[
            "-qp 恒定量化：-1=自动，0~63；越低越清晰",
            "-qpa 感知自适应量化，默认开启，0/1",
            "-vvenc-params vvenc 原生参数：key=value:key=value",
        ]))
        .with_two_pass(),
    );

    // ---- AV1 ----
    list.push(
        venc(
            "libaom-av1",
            "AOM 官方 AV1 标准实现，倾向单线程，压缩强但速度慢。",
            "AV1",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-cpu-used",
            "0 最慢 ~ 8 最快",
            "5",
            &["0", "1", "2", "3", "4", "5", "6", "7", "8"],
        ))
        .with_profile(param(
            "-profile:v",
            "0 main / 1 high / 2 professional",
            "",
            &["0", "1", "2"],
        ))
        .with_tune(param("-tune", "psnr 或 ssim", "", &["psnr", "ssim"]))
        .with_pixel_formats(pixfmt(
            "yuv420p yuv422p yuv444p gbrp yuv420p10le yuv422p10le yuv444p10le yuv420p12le yuv422p12le yuv444p12le gbrp10le gbrp12le gray gray10le gray12le",
        ))
        .with_special(specials(&[
            "-crf 恒定质量：-1=自动，0~63；越低越清晰",
            "-usage 用途：good=质量，realtime=实时，allintra=全帧内",
            "-lag-in-frames alt-ref 前瞻：-1=自动，0 起；越大延迟越高",
            "-aq-mode 自适应量化：-1=自动，0=关闭，1=方差，2=复杂度，3=循环刷新",
            "-arnr-strength alt-ref 降噪：-1=自动，0~6；越高越强",
            "-aom-params libaom 原生参数：key=value:key=value",
        ]))
        .with_lossless_note("使用 -crf 0 -b:v 0，并避免有损像素格式转换。")
        .with_two_pass(),
    );
    list.push(
        venc(
            "libsvtav1",
            "SVT-AV1 软件编码，速度与压缩效率均衡。",
            "AV1",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-preset",
            "-2 自动；0 最慢 ~ 13 最快",
            "6",
            &[
                "-2", "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12", "13",
            ],
        ))
        .with_profile(param("-profile:v", "main", "", &["main"]))
        .with_pixel_formats(pixfmt("yuv420p yuv420p10le"))
        .with_special(specials(&[
            "-crf 恒定质量：0~63；越低越清晰",
            "-qp 固定 QP：0~63；越低越清晰",
            "-svtav1-params SVT-AV1 原生参数：key=value:key=value",
        ]))
        .with_lossless_note("不支持。"),
    );
    list.push(
        venc(
            "av1_nvenc",
            "NVIDIA NVENC AV1 硬件编码。",
            "AV1",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-preset",
            "p7 最慢最好 ~ p1 最快",
            "p7",
            &["p7", "p6", "p5", "p4", "p3", "p2", "p1"],
        ))
        .with_tune(param(
            "-tune",
            "hq/uhq/ll/ull/lossless",
            "",
            &["hq", "uhq", "ll", "ull", "lossless"],
        ))
        .with_pixel_formats(pixfmt(
            "yuv420p nv12 p010le yuv444p p012le nv24 p016le nv16 p210le p212le p216le yuv444p10msble yuv444p12msble yuv444p16le p410le p412le p416le bgr0 bgra rgb0 rgba x2rgb10le x2bgr10le gbrp gbrp10msble gbrp16le cuda cuarray d3d11",
        ))
        .with_special({
            let mut params = specials(&["-gpu GPU：-2=list 列出设备，-1=any 自动，0 起为编号"]);
            params.extend(nvenc_quality_specials(
                "0=自动；1~63，越低越清晰",
                "-1=自动；0~255，越低越清晰",
            ));
            params
        })
        .with_balance_note("RTX 50 参考：标准 cq 36；UHQ cq 38；极简内容可试 cq 42。")
        .with_lossless_note(
            "使用 -tune lossless；也可用 -rc constqp -qp 0，取决于硬件和驱动。",
        ),
    );
    list.push(
        venc(
            "av1_qsv",
            "Intel Quick Sync AV1 硬件编码。",
            "AV1",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-preset",
            "veryslow 最慢 ~ veryfast 最快",
            "veryslow",
            &[
                "veryslow", "slower", "slow", "medium", "fast", "faster", "veryfast",
            ],
        ))
        .with_profile(param("-profile:v", "main", "", &["main"]))
        .with_pixel_formats(pixfmt("nv12 p010le qsv"))
        .with_special({
            let mut params = qsv_quality_specials(false);
            params.push(special("-qsv_params QSV 原生参数：key=value:key=value"));
            params
        }),
    );
    list.push(
        venc(
            "av1_amf",
            "AMD AMF AV1 硬件编码。",
            "AV1",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-quality",
            "high_quality 最好 ~ speed 最快",
            "high_quality",
            &["high_quality", "quality", "balanced", "speed"],
        ))
        .with_profile(param("-profile:v", "main", "", &["main"]))
        .with_tune(param(
            "-usage",
            "transcoding/low latency/high quality",
            "",
            &[
                "transcoding",
                "ultralowlatency",
                "lowlatency",
                "webcam",
                "high_quality",
                "lowlatency_high_quality",
            ],
        ))
        .with_pixel_formats(pixfmt(
            "nv12 yuv420p d3d11 dxva2_vld p010le amf bgr0 rgb0 bgra argb rgba x2bgr10le rgbaf16le",
        ))
        .with_special(amf_quality_specials(
            "-1=自动；0~255，越低越清晰",
            true,
            true,
        ))
        .with_lossless_note("不支持；最低量化可用 -rc cqp -qp_i 0 -qp_p 0 -qp_b 0。"),
    );
    list.push(
        venc(
            "av1_d3d12va",
            "D3D12VA AV1 硬件编码器占位项。",
            "AV1",
            EncoderKind::Video,
        )
        .with_profile(param(
            "-profile:v",
            "main/high/professional",
            "",
            &["main", "high", "professional"],
        ))
        .with_pixel_formats(pixfmt("d3d12")),
    );
    list.push(
        venc(
            "av1_mf",
            "Windows Media Foundation AV1 编码。",
            "AV1",
            EncoderKind::Video,
        )
        .with_pixel_formats(pixfmt("nv12 yuv420p d3d11"))
        .with_special(media_foundation_specials()),
    );
    list.push(
        venc(
            "librav1e",
            "rav1e AV1 软件编码。",
            "AV1",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-speed",
            "0 最慢 ~ 10 最快",
            "",
            &["0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10"],
        ))
        .with_pixel_formats(pixfmt(
            "yuv420p yuvj420p yuv420p10le yuv420p12le yuv422p yuvj422p yuv422p10le yuv422p12le yuv444p yuvj444p yuv444p10le yuv444p12le",
        ))
        .with_special(specials(&[
            "-qp 固定量化：-1=自动，0~255；越低越清晰",
            "-rav1e-params rav1e 原生参数：key=value:key=value",
        ]))
        .with_lossless_note("使用 -qp 0，并避免有损像素格式转换。"),
    );
    list.push(
        venc(
            "av1_vulkan",
            "Vulkan AV1 硬件编码。",
            "AV1",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-quality",
            "5 最慢 ~ 0 最快",
            "",
            &["5", "4", "3", "2", "1", "0"],
        ))
        .with_profile(param(
            "-profile:v",
            "main/high/professional",
            "",
            &["main", "high", "professional"],
        ))
        .with_tune(param(
            "-tune",
            "default/hq/ll/ull/lossless",
            "",
            &["default", "hq", "ll", "ull", "lossless"],
        ))
        .with_pixel_formats(pixfmt("vulkan"))
        .with_special({
            let mut params = vulkan_quality_specials("-1=自动；0~255，越低越清晰");
            params.push(special(
                "-usage 用途：transcode=转码，stream=直播，record=录制，conference=会议",
            ));
            params
        })
        .with_lossless_note(
            "使用 -tune lossless；建议配合 -rc_mode cqp -qp 0，取决于 Vulkan 驱动。",
        ),
    );

    // ---- H.265/HEVC ----
    list.push(
        venc(
            "libx265",
            "x265 HEVC 软件编码。",
            "H.265/HEVC",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-preset",
            "veryslow 最慢 ~ ultrafast 最快",
            "slow",
            &[
                "veryslow", "slower", "slow", "medium", "fast", "faster", "veryfast",
                "superfast", "ultrafast",
            ],
        ))
        .with_profile(param(
            "-profile:v",
            "main/main10/main12/mainstillpicture",
            "",
            &["main", "main10", "main12", "mainstillpicture"],
        ))
        .with_tune(param(
            "-tune",
            "psnr/ssim/grain/fastdecode/zerolatency",
            "",
            &[
                "psnr",
                "ssim",
                "grain",
                "fastdecode",
                "zerolatency",
                "animation",
                "stillimage",
            ],
        ))
        .with_pixel_formats(pixfmt(
            "yuv420p yuvj420p yuv422p yuvj422p yuv444p yuvj444p gbrp yuv420p10le yuv422p10le yuv444p10le gbrp10le yuv420p12le yuv422p12le yuv444p12le gbrp12le gray gray10le gray12le yuva420p yuva420p10le",
        ))
        .with_special(specials(&[
            "-crf 恒定质量：-1=自动，常用 0~51；越低越清晰",
            "-qp 固定 QP：-1=自动，0 起；越低越清晰",
            "-x265-params x265 原生参数：key=value:key=value",
        ]))
        .with_lossless_note("使用 -x265-params lossless=1。")
        .with_two_pass(),
    );
    list.push(
        venc(
            "hevc_nvenc",
            "NVIDIA NVENC HEVC 硬件编码。",
            "H.265/HEVC",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-preset",
            "p7 最慢最好 ~ p1 最快",
            "p7",
            &["p7", "p6", "p5", "p4", "p3", "p2", "p1"],
        ))
        .with_profile(param(
            "-profile:v",
            "main/main10/rext/mv",
            "",
            &["main", "main10", "rext", "mv"],
        ))
        .with_tune(param(
            "-tune",
            "hq/uhq/ll/ull/lossless",
            "",
            &["hq", "uhq", "ll", "ull", "lossless"],
        ))
        .with_pixel_formats(pixfmt(
            "yuv420p nv12 p010le yuv444p p012le nv24 p016le nv16 p210le p212le p216le yuv444p10msble yuv444p12msble yuv444p16le p410le p412le p416le bgr0 bgra rgb0 rgba x2rgb10le x2bgr10le gbrp gbrp10msble gbrp16le cuda cuarray d3d11",
        ))
        .with_special({
            let mut params = specials(&[
                "-gpu GPU：-2=list 列出设备，-1=any 自动，0 起为编号",
                "-tier HEVC 层级：main/high",
            ]);
            params.extend(nvenc_quality_specials(
                "0=自动；1~51，越低越清晰",
                "-1=自动；0~51，越低越清晰",
            ));
            params
        })
        .with_balance_note("RTX 50 参考：标准 cq 26；UHQ cq 28。")
        .with_lossless_note(
            "使用 -tune lossless；也可用 -rc constqp -qp 0，取决于硬件和驱动。",
        ),
    );
    list.push(
        venc(
            "hevc_qsv",
            "Intel Quick Sync HEVC 硬件编码。",
            "H.265/HEVC",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-preset",
            "veryslow 最慢 ~ veryfast 最快",
            "veryslow",
            &[
                "veryslow", "slower", "slow", "medium", "fast", "faster", "veryfast",
            ],
        ))
        .with_profile(param(
            "-profile:v",
            "main/main10/mainsp/rext/scc",
            "",
            &["main", "main10", "mainsp", "rext", "scc"],
        ))
        .with_pixel_formats(pixfmt(
            "nv12 p010le p012le yuyv422 y210le qsv bgra x2rgb10le vuyx xv30le",
        ))
        .with_special({
            let mut params = qsv_quality_specials(false);
            params.push(special("-tier HEVC tier，main/high"));
            params
        }),
    );
    list.push(
        venc(
            "hevc_amf",
            "AMD AMF HEVC 硬件编码。",
            "H.265/HEVC",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-quality",
            "high_quality/quality/balanced/speed",
            "quality",
            &["high_quality", "quality", "balanced", "speed"],
        ))
        .with_profile(param("-profile:v", "main/main10", "", &["main", "main10"]))
        .with_tune(param(
            "-usage",
            "transcoding/low latency/high quality",
            "",
            &[
                "transcoding",
                "ultralowlatency",
                "lowlatency",
                "webcam",
                "high_quality",
                "lowlatency_high_quality",
            ],
        ))
        .with_pixel_formats(pixfmt(
            "nv12 yuv420p d3d11 dxva2_vld p010le amf bgr0 rgb0 bgra argb rgba x2bgr10le rgbaf16le",
        ))
        .with_special({
            let mut params = amf_quality_specials("-1=自动；0~51，越低越清晰", false, false);
            params.push(special("-profile_tier HEVC 层级：main/high"));
            params
        })
        .with_lossless_note("不支持；最低量化可用 -rc cqp -qp_i 0 -qp_p 0。"),
    );
    list.push(
        venc(
            "hevc_d3d12va",
            "D3D12VA HEVC 硬件编码。",
            "H.265/HEVC",
            EncoderKind::Video,
        )
        .with_profile(param("-profile:v", "main/main10", "", &["main", "main10"]))
        .with_pixel_formats(pixfmt("d3d12"))
        .with_special(d3d12va_quality_specials("0~52；越低越清晰")),
    );
    list.push(
        venc(
            "hevc_mf",
            "Windows Media Foundation HEVC 编码。",
            "H.265/HEVC",
            EncoderKind::Video,
        )
        .with_pixel_formats(pixfmt("nv12 yuv420p d3d11"))
        .with_special(media_foundation_specials()),
    );
    list.push(
        venc(
            "hevc_vulkan",
            "Vulkan HEVC 硬件编码。",
            "H.265/HEVC",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-quality",
            "5 最慢 ~ 0 最快",
            "",
            &["5", "4", "3", "2", "1", "0"],
        ))
        .with_profile(param(
            "-profile:v",
            "main/main10/rext",
            "",
            &["main", "main10", "rext"],
        ))
        .with_tune(param(
            "-tune",
            "default/hq/ll/ull/lossless",
            "",
            &["default", "hq", "ll", "ull", "lossless"],
        ))
        .with_pixel_formats(pixfmt("vulkan"))
        .with_special(vulkan_quality_specials("-1=自动；0~255，越低越清晰"))
        .with_lossless_note(
            "使用 -tune lossless；建议配合 -rc_mode cqp -qp 0，取决于 Vulkan 驱动。",
        ),
    );
    list.push(
        venc(
            "libkvazaar",
            "Kvazaar HEVC 软件编码。",
            "H.265/HEVC",
            EncoderKind::Video,
        )
        .with_pixel_formats(pixfmt("yuv420p"))
        .with_special(specials(&[
            "-kvazaar-params Kvazaar 原生参数：key=value,key=value",
        ]))
        .with_lossless_note("使用 -kvazaar-params lossless=1。"),
    );
    list.push(
        venc(
            "libsvt_hevc",
            "SVT-HEVC 软件编码。",
            "H.265/HEVC",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-preset",
            "0 最慢 ~ 12 最快",
            "7",
            &[
                "0", "1", "2", "3", "4", "5", "6", "7", "8", "9", "10", "11", "12",
            ],
        ))
        .with_profile(param("-profile:v", "1 ~ 4", "", &["1", "2", "3", "4"]))
        .with_tune(param("-tune", "sq/oq/vmaf", "", &["sq", "oq", "vmaf"]))
        .with_pixel_formats(pixfmt(
            "yuv420p yuv420p10le yuv422p yuv422p10le yuv444p yuv444p10le",
        ))
        .with_special(specials(&[
            "-qp QP：0~51，越低越清晰",
            "-rc 码率模式：cqp=固定 QP，vbr=目标码率",
            "-la_depth 前瞻：-1=自动，0~256；越大延迟和内存占用越高",
            "-thread_count 线程数：0=自动，1 起为固定值",
        ])),
    );

    // ---- H.264/AVC ----
    list.push(
        venc(
            "libx264",
            "x264 H.264 软件编码。",
            "H.264/AVC",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-preset",
            "veryslow 最慢 ~ ultrafast 最快",
            "slower",
            &[
                "veryslow", "slower", "slow", "medium", "fast", "faster", "veryfast",
                "superfast", "ultrafast",
            ],
        ))
        .with_profile(param(
            "-profile:v",
            "baseline/main/high/high10/high422/high444",
            "",
            &["baseline", "main", "high", "high10", "high422", "high444"],
        ))
        .with_tune(param(
            "-tune",
            "film/animation/grain/stillimage/psnr/ssim/fastdecode/zerolatency",
            "",
            &[
                "film",
                "animation",
                "grain",
                "stillimage",
                "psnr",
                "ssim",
                "fastdecode",
                "zerolatency",
            ],
        ))
        .with_pixel_formats(pixfmt(
            "yuv420p yuvj420p yuv422p yuvj422p yuv444p yuvj444p nv12 nv16 nv21 yuv420p10le yuv422p10le yuv444p10le nv20le gray gray10le",
        ))
        .with_special(specials(&[
            "-crf 恒定质量：-1=自动，常用 0~51；越低越清晰",
            "-crf_max CRF+VBV 的最低质量限制：-1=自动，常用 0~51；越低限制越严格",
            "-qp 固定 QP：-1=自动，0 起；越低越清晰",
            "-aq-mode 自适应量化：-1=自动，0=关闭，1=方差，2=自动方差，3=暗场景自动方差",
            "-aq-strength AQ 强度：-1=自动，0 起；越高越强",
            "-x264-params x264 原生参数：key=value:key=value",
        ]))
        .with_lossless_note("使用 -qp 0 或 -crf 0。")
        .with_two_pass(),
    );
    list.push(
        venc(
            "libx264rgb",
            "x264 RGB 输入编码。",
            "H.264/AVC",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-preset",
            "veryslow 最慢 ~ ultrafast 最快",
            "slower",
            &[
                "veryslow",
                "slower",
                "slow",
                "medium",
                "fast",
                "faster",
                "veryfast",
                "superfast",
                "ultrafast",
            ],
        ))
        .with_profile(param(
            "-profile:v",
            "high/high444",
            "",
            &["high", "high444"],
        ))
        .with_tune(param(
            "-tune",
            "film/animation/grain/stillimage/psnr/ssim/fastdecode/zerolatency",
            "",
            &[
                "film",
                "animation",
                "grain",
                "stillimage",
                "psnr",
                "ssim",
                "fastdecode",
                "zerolatency",
            ],
        ))
        .with_pixel_formats(pixfmt("bgr0 bgr24 rgb24"))
        .with_special(specials(&[
            "-crf 恒定质量：-1=自动，常用 0~51；越低越清晰",
            "-crf_max CRF+VBV 的最低质量限制：-1=自动，常用 0~51；越低限制越严格",
            "-qp 固定 QP：-1=自动，0 起；越低越清晰",
            "-aq-mode 自适应量化：-1=自动，0=关闭，1=方差，2=自动方差，3=暗场景自动方差",
            "-aq-strength AQ 强度：-1=自动，0 起；越高越强",
            "-x264-params x264 原生参数：key=value:key=value",
        ]))
        .with_lossless_note("使用 -qp 0 或 -crf 0。")
        .with_two_pass(),
    );
    list.push(
        venc(
            "libopenh264",
            "OpenH264，适合基础兼容需求。",
            "H.264/AVC",
            EncoderKind::Video,
        )
        .with_profile(param(
            "-profile:v",
            "constrained_baseline/main/high",
            "",
            &["constrained_baseline", "main", "high"],
        ))
        .with_pixel_formats(pixfmt("yuv420p yuvj420p"))
        .with_special(specials(&[
            "-rc_mode 码率模式：quality=质量优先，bitrate=目标码率，buffer=缓冲约束，timestamp=按时间戳调节",
        ])),
    );
    list.push(
        venc(
            "h264_nvenc",
            "NVIDIA NVENC H.264 硬件编码。",
            "H.264/AVC",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-preset",
            "p7 最慢最好 ~ p1 最快",
            "p7",
            &["p7", "p6", "p5", "p4", "p3", "p2", "p1"],
        ))
        .with_profile(param(
            "-profile:v",
            "baseline/main/high/high10/high422/high444p",
            "",
            &[
                "baseline",
                "main",
                "high",
                "high10",
                "high422",
                "high444p",
            ],
        ))
        .with_tune(param(
            "-tune",
            "hq/ll/ull/lossless",
            "",
            &["hq", "ll", "ull", "lossless"],
        ))
        .with_pixel_formats(pixfmt(
            "yuv420p nv12 p010le yuv444p p012le nv24 p016le nv16 p210le p212le p216le yuv444p10msble yuv444p12msble yuv444p16le p410le p412le p416le bgr0 bgra rgb0 rgba x2rgb10le x2bgr10le gbrp gbrp10msble gbrp16le cuda cuarray d3d11",
        ))
        .with_special({
            let mut params = specials(&["-gpu GPU：-2=list 列出设备，-1=any 自动，0 起为编号"]);
            params.extend(nvenc_quality_specials(
                "0=自动；1~51，越低越清晰",
                "-1=自动；0~51，越低越清晰",
            ));
            params
        })
        .with_lossless_note(
            "使用 -tune lossless；也可用 -rc constqp -qp 0，取决于硬件和驱动。",
        ),
    );
    list.push(
        venc(
            "h264_qsv",
            "Intel Quick Sync H.264 硬件编码。",
            "H.264/AVC",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-preset",
            "veryslow 最慢 ~ veryfast 最快",
            "veryslow",
            &[
                "veryslow", "slower", "slow", "medium", "fast", "faster", "veryfast",
            ],
        ))
        .with_profile(param(
            "-profile:v",
            "baseline/main/high",
            "",
            &["baseline", "main", "high"],
        ))
        .with_pixel_formats(pixfmt("nv12 qsv"))
        .with_special(qsv_quality_specials(true)),
    );
    list.push(
        venc(
            "h264_amf",
            "AMD AMF H.264 硬件编码。",
            "H.264/AVC",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-quality",
            "high_quality/quality/balanced/speed",
            "quality",
            &["high_quality", "quality", "balanced", "speed"],
        ))
        .with_profile(param(
            "-profile:v",
            "main/high/constrained_baseline/constrained_high",
            "",
            &["main", "high", "constrained_baseline", "constrained_high"],
        ))
        .with_tune(param(
            "-usage",
            "transcoding/low latency/high quality",
            "",
            &[
                "transcoding",
                "ultralowlatency",
                "lowlatency",
                "webcam",
                "high_quality",
                "lowlatency_high_quality",
            ],
        ))
        .with_pixel_formats(pixfmt(
            "nv12 yuv420p d3d11 dxva2_vld p010le amf bgr0 rgb0 bgra argb rgba x2bgr10le rgbaf16le",
        ))
        .with_special(amf_quality_specials(
            "-1=自动；0~51，越低越清晰",
            true,
            false,
        ))
        .with_lossless_note("不支持；最低量化可用 -rc cqp -qp_i 0 -qp_p 0 -qp_b 0。"),
    );
    list.push(
        venc(
            "h264_d3d12va",
            "D3D12VA H.264 硬件编码。",
            "H.264/AVC",
            EncoderKind::Video,
        )
        .with_profile(param(
            "-profile:v",
            "main/high/high10",
            "",
            &["main", "high", "high10"],
        ))
        .with_pixel_formats(pixfmt("d3d12"))
        .with_special({
            let mut params = d3d12va_quality_specials("0~52；越低越清晰");
            params.push(special(
                "-coder 熵编码：cabac=压缩更好、解码更重，cavlc=兼容且简单",
            ));
            params
        }),
    );
    list.push(
        venc(
            "h264_mf",
            "Windows Media Foundation H.264 编码。",
            "H.264/AVC",
            EncoderKind::Video,
        )
        .with_pixel_formats(pixfmt("nv12 yuv420p d3d11"))
        .with_special(media_foundation_specials()),
    );
    list.push(
        venc(
            "h264_vulkan",
            "Vulkan H.264 硬件编码。",
            "H.264/AVC",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-quality",
            "5 最慢 ~ 0 最快",
            "",
            &["5", "4", "3", "2", "1", "0"],
        ))
        .with_profile(param(
            "-profile:v",
            "constrained_baseline/main/high/high444p",
            "",
            &["constrained_baseline", "main", "high", "high444p"],
        ))
        .with_tune(param(
            "-tune",
            "default/hq/ll/ull/lossless",
            "",
            &["default", "hq", "ll", "ull", "lossless"],
        ))
        .with_pixel_formats(pixfmt("vulkan"))
        .with_special(vulkan_quality_specials("-1=自动；0~255，越低越清晰"))
        .with_lossless_note(
            "使用 -tune lossless；建议配合 -rc_mode cqp -qp 0，取决于 Vulkan 驱动。",
        ),
    );

    // ---- ProRes ----
    list.push(
        venc(
            "prores_ks",
            "Apple ProRes，剪辑中间格式。",
            "ProRes",
            EncoderKind::Video,
        )
        .with_profile(param(
            "-profile:v",
            "proxy/lt/standard/hq/4444/4444xq",
            "",
            &["auto", "proxy", "lt", "standard", "hq", "4444", "4444xq"],
        ))
        .with_pixel_formats(pixfmt("yuv422p10le yuv444p10le yuva444p10le"))
        .with_special(specials(&[
            "-quant_mat 量化矩阵：auto/default/proxy/lt/standard/hq",
        ])),
    );
    list.push(
        venc(
            "prores_aw",
            "Apple ProRes，功能较简。",
            "ProRes",
            EncoderKind::Video,
        )
        .with_pixel_formats(pixfmt("yuv422p10le yuv444p10le yuva444p10le")),
    );
    list.push(
        venc(
            "prores_ks_vulkan",
            "Vulkan ProRes 编码。",
            "ProRes",
            EncoderKind::Video,
        )
        .with_profile(param(
            "-profile:v",
            "auto/proxy/lt/standard/hq/4444/4444xq",
            "",
            &["auto", "proxy", "lt", "standard", "hq", "4444", "4444xq"],
        ))
        .with_pixel_formats(pixfmt("vulkan"))
        .with_special(specials(&[
            "-mbs_per_slice 每片宏块数：1~8",
            "-bits_per_mb 每宏块目标位数：0~8192",
            "-alpha_bits Alpha 位数：0~16",
            "-async_depth 并行深度：1 起",
        ])),
    );

    // ---- VP9 # VP8 ----
    list.push(
        venc(
            "libvpx-vp9",
            "libvpx VP9 软件编码器；速度由 -cpu-used 控制。",
            "VP9 # VP8",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-cpu-used",
            "-8 最慢 ~ 8 最快",
            "",
            &["0", "1", "2", "3", "4", "5", "6", "7", "8"],
        ))
        .with_tune(param("-tune", "psnr 或 ssim", "", &["psnr", "ssim"]))
        .with_pixel_formats(pixfmt(
            "yuv420p yuva420p yuv422p yuva422p yuv440p yuv444p yuva444p yuv420p10le yuva420p10le yuv422p10le yuva422p10le yuv440p10le yuv444p10le yuva444p10le yuv420p12le yuv422p12le yuv440p12le yuv444p12le yuva444p12le gbrp gbrap gbrp10le gbrap10le gbrp12le gbrap12le",
        ))
        .with_special(specials(&[
            "-crf 恒定质量：-1=自动，0~63；越低越清晰。通常配合 -b:v 0",
            "-lossless 无损模式：-1=自动，0=关闭，1=开启",
            "-deadline 编码策略：best=最慢最好，good=均衡，realtime=实时",
            "-lag-in-frames alt-ref 前瞻：-1=自动，0 起；越大延迟越高",
            "-auto-alt-ref alt-ref：-1=自动，0=关闭，1 及以上=不同策略；二次编码常用",
            "-aq-mode 自适应量化：-1=自动，0=关闭，1=方差，2=复杂度，3=循环刷新",
            "-arnr-strength alt-ref 降噪：-1=自动，0 起；越高越强",
            "-tune-content 内容：default=视频，screen=屏幕",
        ]))
        .with_lossless_note("使用 -lossless 1。"),
    );
    list.push(
        venc(
            "libsvt_vp9",
            "SVT-VP9 软件编码。",
            "VP9 # VP8",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-preset",
            "0 最慢 ~ 9 最快",
            "",
            &["0", "1", "2", "3", "4", "5", "6", "7", "8", "9"],
        ))
        .with_tune(param("-tune", "vq/ssim/vmaf", "", &["vq", "ssim", "vmaf"]))
        .with_pixel_formats(pixfmt("yuv420p")),
    );
    list.push(
        venc(
            "vp9_qsv",
            "Intel Quick Sync VP9 硬件编码。",
            "VP9 # VP8",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-preset",
            "veryslow 最慢 ~ veryfast 最快",
            "veryslow",
            &[
                "veryslow", "slower", "slow", "medium", "fast", "faster", "veryfast",
            ],
        ))
        .with_profile(param(
            "-profile:v",
            "profile0/profile1/profile2/profile3",
            "",
            &["profile0", "profile1", "profile2", "profile3"],
        ))
        .with_pixel_formats(pixfmt("nv12 p010le vuyx qsv xv30le"))
        .with_special(specials(&[
            "-global_quality ICQ 质量：常用 1~51；越低越清晰",
        ])),
    );
    list.push(
        venc(
            "libvpx",
            "libvpx VP8 软件编码器；速度由 -cpu-used 控制。",
            "VP9 # VP8",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-cpu-used",
            "-16 最慢 ~ 16 最快",
            "",
            &["0", "1", "2", "3", "4", "5", "6", "7", "8"],
        ))
        .with_tune(param("-tune", "psnr 或 ssim", "", &["psnr", "ssim"]))
        .with_pixel_formats(pixfmt("yuv420p yuva420p"))
        .with_special(specials(&[
            "-crf 恒定质量：-1=自动，0~63；越低越清晰。通常配合 -b:v 0",
            "-deadline 编码策略：best=最慢最好，good=均衡，realtime=实时",
            "-lag-in-frames alt-ref 前瞻：-1=自动，0 起；越大延迟越高",
            "-auto-alt-ref alt-ref：-1=自动，0=关闭，1/2=不同策略；二次编码常用",
            "-arnr-strength alt-ref 降噪：-1=自动，0 起；越高越强",
        ]))
        .with_lossless_note("不支持。"),
    );

    // ---- FFv1 ----
    list.push(
        venc(
            "ffv1 -level 3",
            "FFv1 level 3，推荐的无损存档级别。",
            "FFv1",
            EncoderKind::Video,
        )
        .with_command_name("ffv1")
        .with_extra_default(vec![SpecialParam::with_value(
            "-level",
            "FFv1 级别：3，必要",
            "3",
        )])
        .with_pixel_formats(pixfmt(
            "yuv420p yuva420p yuva422p yuv444p yuva444p yuv440p yuv422p yuv411p yuv410p bgr0 bgra yuv420p16le yuv422p16le yuv444p16le yuv444p9le yuv422p9le yuv420p9le yuv420p10le yuv422p10le yuv444p10le yuv420p12le yuv422p12le yuv444p12le yuva444p16le yuva422p16le yuva420p16le yuva444p12le yuva422p12le yuva444p10le yuva422p10le yuva420p10le yuva444p9le yuva422p9le yuva420p9le gray16le gray gbrp9le gbrp10le gbrp12le gbrp14le gbrap14le gbrap10le gbrap12le ya8 gray10le gray12le gray14le gbrp16le rgb48le gbrap16le rgba64le gray9le yuv420p14le yuv422p14le yuv444p14le yuv440p10le yuv440p12le",
        ))
        .with_special(specials(&[
            "-coder 熵编码：rice/range_def/range_tab",
            "-qtable 无损量化表：default/8bit/greater8bit",
        ])),
    );
    list.push(
        venc(
            "ffv1 -level 1",
            "FFv1 level 1，旧版兼容选项。",
            "FFv1",
            EncoderKind::Video,
        )
        .with_command_name("ffv1")
        .with_extra_default(vec![SpecialParam::with_value(
            "-level",
            "FFv1 级别：1，必要",
            "1",
        )])
        .with_pixel_formats(pixfmt(
            "yuv420p yuva420p yuv444p bgr0 bgra yuv420p16le yuv444p16le gray16le gray",
        ))
        .with_special(specials(&[
            "-coder 熵编码：rice/range_def/range_tab",
            "-qtable 无损量化表：default/8bit/greater8bit",
        ])),
    );
    list.push(
        venc(
            "ffv1_vulkan",
            "FFv1 Vulkan 硬件编码。",
            "FFv1",
            EncoderKind::Video,
        )
        .with_pixel_formats(pixfmt("vulkan"))
        .with_special(specials(&[
            "-level FFv1 级别：3=现代无损存档，1=旧兼容；可用 1/3/4",
            "-coder 熵编码：rice=简单快速，range_def/range_tab=范围编码",
            "-qtable 无损量化表：default=自动，8bit/greater8bit 按位深选择",
            "-force_pcm 所有切片使用 PCM，仅特殊兼容场景使用，0/1",
        ])),
    );

    // ---- 其他现代编码 ----
    list.push(
        venc(
            "libxeve",
            "MPEG-5 EVC 软件编码。",
            "其他现代编码",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-preset",
            "placebo 最慢 ~ fast 最快",
            "",
            &["placebo", "slow", "medium", "fast"],
        ))
        .with_profile(param(
            "-profile:v",
            "baseline/main",
            "",
            &["baseline", "main"],
        ))
        .with_tune(param(
            "-tune",
            "none/zerolatency/psnr",
            "",
            &["none", "zerolatency", "psnr"],
        ))
        .with_pixel_formats(pixfmt("yuv420p yuv420p10le"))
        .with_special(specials(&[
            "-rc_mode 码率模式：CQP=固定 QP，ABR=平均码率，CRF=恒定质量",
            "-qp 固定 QP：0~51，越低越清晰",
            "-crf 恒定质量：10~49，越低越清晰",
            "-xeve-params xeve 原生参数：key=value:key=value",
        ]))
        .with_lossless_note("不支持；最低量化可用 -qp 0。"),
    );
    list.push(
        venc(
            "libxavs",
            "AVS 软件编码。",
            "其他现代编码",
            EncoderKind::Video,
        )
        .with_pixel_formats(pixfmt("yuv420p"))
        .with_special(specials(&[
            "-crf 恒定质量：-1=自动；越低越清晰",
            "-qp 固定 QP：-1=自动，0 起；越低越清晰",
            "-cplxblur QP 曲线平滑：-1=自动，0 起；越高越平滑",
        ]))
        .with_lossless_note("不支持；最低量化可用 -qp 0。"),
    );
    list.push(
        venc(
            "libxavs2",
            "AVS2 软件编码。",
            "其他现代编码",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-speed_level",
            "9 最慢 ~ 0 最快",
            "",
            &["9", "8", "7", "6", "5", "4", "3", "2", "1", "0"],
        ))
        .with_pixel_formats(pixfmt("yuv420p"))
        .with_special(specials(&[
            "-initial_qp 初始 QP：1~63，越低越清晰",
            "-qp QP：1~63，越低越清晰",
            "-min_qp 最小 QP：0~63，限制最高质量",
            "-max_qp 最大 QP：0~63，限制最低质量",
            "-xavs2-params xavs2 原生参数：key=value:key=value",
        ]))
        .with_lossless_note("不支持；-qp 范围为 1~63。"),
    );
    list.push(
        venc(
            "libuavs3e",
            "AVS3 软件编码。",
            "其他现代编码",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-speed",
            "0 最慢 ~ 6 最快",
            "",
            &["0", "1", "2", "3", "4", "5", "6"],
        ))
        .with_pixel_formats(pixfmt("yuv420p yuv420p10le"))
        .with_special(specials(&[
            "-rc_type 码率类型：0=默认/固定 QP；1/2 的含义随版本变化",
            "-crf 恒定质量：1~63，越低越清晰",
            "-qp QP：1~63，越低越清晰",
        ]))
        .with_lossless_note("不支持；-qp/-crf 范围为 1~63。"),
    );
    list.push(
        venc(
            "liboapv",
            "APV 软件编码。",
            "其他现代编码",
            EncoderKind::Video,
        )
        .with_preset(param(
            "-preset",
            "placebo 最慢 ~ fastest 最快",
            "",
            &["placebo", "slow", "medium", "fast", "fastest"],
        ))
        .with_pixel_formats(pixfmt(
            "gray10le yuv422p10le yuv422p12le yuv444p10le yuv444p12le yuva444p10le yuva444p12le",
        ))
        .with_special(specials(&[
            "-qp QP：0~63，越低越清晰",
            "-oapv-params APV 原生参数：key=value:key=value",
        ]))
        .with_lossless_note("不支持；最低量化可用 -qp 0。"),
    );
    list.push(
        venc(
            "apv_vulkan",
            "Vulkan APV 编码。",
            "其他现代编码",
            EncoderKind::Video,
        )
        .with_pixel_formats(pixfmt("vulkan"))
        .with_special(specials(&[
            "-qp 亮度量化：0~255；越低越清晰",
            "-qp_chroma 色度量化：0=同亮度，1~255",
            "-qmatrix 量化矩阵：flat/hevc",
            "-tile_width 图块宽度：0=自动，1~32 宏块",
            "-tile_height 图块高度：0=自动，1~16 宏块",
            "-async_depth 并行深度：1 起",
        ])),
    );
    list.push(
        venc(
            "pdv",
            "Playdate 视频编码。",
            "其他现代编码",
            EncoderKind::Video,
        )
        .with_pixel_formats(pixfmt("monob"))
        .with_special(specials(&["-strict 实验性编码器：-2"])),
    );

    // ---- DNxHD/DNxHR ----
    list.push(
        venc(
            "dnxhd",
            "Avid DNxHD/DNxHR 帧内编码。DNxHD 的分辨率、帧率和码率必须匹配；DNxHR 由所选档位决定。",
            "DNxHD/DNxHR",
            EncoderKind::Video,
        )
        .with_profile(param(
            "-profile:v",
            "dnxhd/dnxhr_lb/dnxhr_sq/dnxhr_hq/dnxhr_hqx/dnxhr_444",
            "dnxhr_sq",
            &[
                "dnxhd",
                "dnxhr_lb",
                "dnxhr_sq",
                "dnxhr_hq",
                "dnxhr_hqx",
                "dnxhr_444",
            ],
        ))
        .with_pixel_formats(pixfmt("yuv422p yuv422p10le yuv444p10le gbrp10le")),
    );

    // ---- 老旧编码 ----
    list.push(
        venc(
            "mpeg2video",
            "MPEG-2 视频，适用于 DVD 和传统广播工作流。",
            "老旧编码",
            EncoderKind::Video,
        )
        .with_pixel_formats(pixfmt("yuv420p yuv422p"))
        .with_special(specials(&[
            "-q:v 固定量化：越低越清晰；也可用 -b:v 设置目标码率",
            "-alternate_scan 隔行素材可启用交替扫描，0/1",
        ])),
    );
    for name in ["mpeg4", "libxvid", "rv20", "rv10", "wmv2", "wmv1"] {
        list.push(
            venc(
                name,
                "旧式编码器，仅用于旧设备兼容。",
                "老旧编码",
                EncoderKind::Video,
            )
            .with_pixel_formats(pixfmt("yuv420p")),
        );
    }

    // ---- 图片编码器 ----
    list.push(
        venc("png", "PNG 无损静图。", "PNG", EncoderKind::Image)
            .with_pixel_formats(pixfmt(
                "rgb24 rgba rgb48be rgba64be pal8 gray ya8 gray16be ya16be monob",
            ))
            .with_picture_quality(picture_quality(
                "-compression_level",
                "压缩强度：0=最快，9=体积最小",
                "6",
            ))
            .with_special(specials(&["-pred PNG 预测：none/sub/up/avg/paeth/mixed"])),
    );
    list.push(
        venc("apng", "APNG 动图。", "APNG", EncoderKind::Image)
            .with_pixel_formats(pixfmt(
                "rgb24 rgba rgb48be rgba64be pal8 gray ya8 gray16be ya16be",
            ))
            .with_picture_quality(picture_quality(
                "-compression_level",
                "压缩强度：0=最快，9=体积最小",
                "6",
            ))
            .with_required(specials(&[
                "-plays 循环次数：0=无限，1=不循环，必要",
                "-final_delay 末帧延迟：0~65535",
            ])),
    );
    list.push(
        venc(
            "mjpeg",
            "JPEG/JPG 有损静图。",
            "JPEG\\JPG",
            EncoderKind::Image,
        )
        .with_pixel_formats(pixfmt("yuvj420p yuvj422p yuvj444p yuv420p yuv422p yuv444p"))
        .with_picture_quality(picture_quality("-q:v", "质量：1=最清晰，31=最模糊", "2")),
    );
    list.push(
        venc("libwebp", "WebP 静图。", "WEBP 静图", EncoderKind::Image)
            .with_pixel_formats(pixfmt("bgra yuv420p yuva420p"))
            .with_picture_quality(picture_quality(
                "-quality",
                "质量：0=最模糊，100=最清晰",
                "75",
            ))
            .with_special(specials(&[
                "-lossless 无损模式：0=关闭，1=开启；开启后 quality 控制压缩强度",
                "-preset 用途：photo=照片，picture=图片，drawing=线稿，icon=图标，text=文字",
            ])),
    );
    list.push(
        venc(
            "libwebp_anim",
            "WebP 动图。",
            "WEBP 动图",
            EncoderKind::Image,
        )
        .with_pixel_formats(pixfmt("bgra yuv420p yuva420p"))
        .with_picture_quality(picture_quality(
            "-quality",
            "质量：0=最模糊，100=最清晰",
            "75",
        ))
        .with_required(specials(&["-loop 循环次数：0=无限，1=播放一次，必要"]))
        .with_special(specials(&[
            "-lossless 无损模式：0=关闭，1=开启；开启后 quality 控制压缩强度",
        ])),
    );
    list.push(
        venc("gif", "GIF 调色板动图。", "GIF", EncoderKind::Image)
            .with_pixel_formats(pixfmt("rgb8 bgr8 rgb4_byte bgr4_byte gray pal8"))
            // GIF 图片质量参数为 `-loop`（规范化为无尾随空格的参数名）
            // 默认 0 = 无限循环；空值表示不追加参数（使用 ffmpeg 默认）。
            .with_picture_quality(picture_quality(
                "-loop",
                "循环次数：-1=不循环，0=无限（默认）；范围 -1~65535",
                "0",
            ))
            .with_required(specials(&[
                "-loop 循环次数：默认 -1=不循环，0=无限",
                "传统调色板滤镜：palettegen/paletteuse，已不推荐",
                "每帧 FCC 晶格调色板滤镜：latticepal 从 FFmpeg 9.1 开始可用：",
                "    density：每个颜色轴的晶格步数，1~255，默认 20；alpha=1 时上限为 64",
                "    max_colors：最大调色板颜色数，2~256，默认 256",
                "    alpha：是否在四维晶格中同时量化 alpha 通道，默认 0/false=关闭，1/true=开启",
                "    refine：精化方式，默认 none/0=不精化，full/1=使用最终调色板重新扩散整帧误差，residual/2=仅扩散被移除颜色的残差，batched/3=按几何批次交替移除颜色与重新扩散误差",
                "    dither：抖动方式，默认 floyd_steinberg，none/0=无抖动，bayer/1=8×8 Bayer 有序抖动，blue_noise/2=空隙聚类蓝噪声抖动，floyd_steinberg/3=Floyd-Steinberg 误差扩散",
            ])),
    );
    list.push(
        venc("bmp", "BMP 未压缩位图。", "BMP", EncoderKind::Image).with_pixel_formats(pixfmt(
            "bgra bgr24 rgb565le rgb555le rgb444le rgb8 bgr8 rgb4_byte bgr4_byte gray pal8 monob",
        )),
    );
    list.push(
        venc(
            "libopenjpeg",
            "OpenJPEG JPEG 2000。",
            "OpenJPEG",
            EncoderKind::Image,
        )
        .with_pixel_formats(pixfmt(
            "rgb24 rgba rgb48le rgba64le gbrp gbrp9le gbrp10le gbrp12le gbrp14le gbrp16le gray ya8 gray16le ya16le gray10le gray12le gray14le yuv420p yuv422p yuva420p yuv440p yuv444p yuva422p yuv411p yuv410p yuva444p yuv420p9le yuv422p9le yuv444p9le yuva420p9le yuva422p9le yuva444p9le yuv420p10le yuv422p10le yuv444p10le yuva420p10le yuva422p10le yuva444p10le yuv420p12le yuv422p12le yuv444p12le yuv420p14le yuv422p14le yuv444p14le yuv420p16le yuv422p16le yuv444p16le yuva420p16le yuva422p16le yuva444p16le xyz12le",
        ))
        .with_picture_quality(picture_quality(
            "-q:v",
            "质量：0.0=有损最大，1.0=无损",
            "",
        ))
        .with_profile(param(
            "-profile:v",
            "jpeg2000/cinema2k/cinema4k",
            "",
            &["jpeg2000", "cinema2k", "cinema4k"],
        ))
        .with_special(specials(&[
            "-format 封装：j2k=裸码流，jp2=JP2 文件",
            "-irreversible 小波：0=可逆/无损，1=不可逆/有损",
        ])),
    );
    list.push(
        venc(
            "libjxl",
            "libjxl JPEG XL 静图，使用 -distance 在无损和有损模式间切换。",
            "JPEG XL",
            EncoderKind::Image,
        )
        .with_preset(param(
            "-effort",
            "编码强度：1=最快，9=最慢/压缩更充分",
            "7",
            &["9", "8", "7", "6", "5", "4", "3", "2", "1"],
        ))
        .with_pixel_formats(pixfmt(
            "rgb24 rgba rgb48le rgba64le rgbf32le rgbaf32le gray ya8 gray16le ya16le grayf32le",
        ))
        .with_picture_quality(picture_quality(
            "-distance",
            "最大 Butteraugli 距离：无损 0 清晰 1~15 模糊",
            "1",
        ))
        .with_special(specials(&[
            "-modular 强制 Modular 模式：0=关闭，1=开启，无损模式强制开启",
            "-xyb 有损编码使用 XYB 色彩空间：0=关闭，1=开启",
        ])),
    );
    list.push(
        venc(
            "libjxl_anim",
            "libjxl JPEG XL 动图。",
            "JPEG XL",
            EncoderKind::Image,
        )
        .with_preset(param(
            "-effort",
            "编码强度：1=最快，9=最慢/压缩更充分",
            "7",
            &["9", "8", "7", "6", "5", "4", "3", "2", "1"],
        ))
        .with_pixel_formats(pixfmt(
            "rgb24 rgba rgb48le rgba64le rgbf32le rgbaf32le gray ya8 gray16le ya16le grayf32le",
        ))
        .with_picture_quality(picture_quality(
            "-distance",
            "最大 Butteraugli 距离：无损 0 清晰 1~15 模糊",
            "1",
        ))
        .with_special(specials(&[
            "-modular 强制 Modular 模式：0=关闭，1=开启，无损模式强制开启",
            "-xyb 有损编码使用 XYB 色彩空间：0=关闭，1=开启",
        ])),
    );
    list.push(
        venc(
            "jpegls",
            "JPEG-LS 无损/近无损图片。",
            "JPEG LS",
            EncoderKind::Image,
        )
        .with_pixel_formats(pixfmt("bgr24 rgb24 gray gray16le"))
        .with_special(specials(&["-pred 预测方式：left/plane/median"])),
    );
    list.push(
        venc(
            "libsvtjpegxs",
            "SVT JPEG XS 帧内编码，使用 -b:v 设置目标码率。",
            "SVT JPEG XS",
            EncoderKind::Image,
        )
        .with_pixel_formats(pixfmt(
            "yuv420p yuv422p yuv444p yuv420p10le yuv422p10le yuv444p10le yuv420p12le yuv422p12le yuv444p12le yuv420p14le yuv422p14le yuv444p14le",
        ))
        .with_special(specials(&[
            "-b:v 目标码率",
            "-decomp_v 垂直分解级别：-1=自动，0~2",
            "-decomp_h 水平分解级别：-1=自动，0~5",
            "-quantization 量化方式：-1=自动，deadzone/uniform",
        ])),
    );
    list.push(
        venc(
            "hdr",
            "Radiance RGBE HDR 图片。",
            "HDR (Radiance RGBE)",
            EncoderKind::Image,
        )
        .with_pixel_formats(pixfmt("gbrpf32le")),
    );
    list.push(
        venc("tiff", "TIFF 静图。", "TIFF", EncoderKind::Image)
            .with_pixel_formats(pixfmt(
                "rgb24 rgb48le pal8 rgba rgba64le gray ya8 gray16le ya16le monob monow yuv420p yuv422p yuv440p yuv444p yuv410p yuv411p",
            ))
            .with_special(specials(&[
                "-compression_algo 压缩算法：packbits/raw/lzw/deflate",
            ])),
    );
    list.push(
        venc("dpx", "DPX 图像序列。", "DPX", EncoderKind::Image).with_pixel_formats(pixfmt(
            "gray rgb24 rgba abgr gray16le gray16be rgb48le rgb48be rgba64le rgba64be gbrp10le gbrp10be gbrp12le gbrp12be",
        )),
    );
    list.push(
        venc(
            "exr",
            "OpenEXR 高动态范围图片。",
            "OpenEXR",
            EncoderKind::Image,
        )
        .with_pixel_formats(pixfmt("grayf32le gbrpf32le gbrapf32le"))
        .with_special(specials(&[
            "-compression 压缩：none/rle/zips/zip",
            "-format 像素类型：half/float",
        ])),
    );
    list.push(
        venc("qoi", "QOI 无损静图。", "QOI", EncoderKind::Image)
            .with_pixel_formats(pixfmt("rgba rgb24")),
    );

    list
}

/// 全量视频/图片编码器数据库（74 项，构建一次后静态复用）。
static VIDEO_ENCODERS: LazyLock<Vec<VideoEncoderData>> = LazyLock::new(build_video_encoders);

/// 全量视频/图片分类（30 个：14 视频 + 16 图片）。
static VIDEO_CATEGORIES: LazyLock<Vec<VideoCategory>> = LazyLock::new(|| {
    CATEGORY_DEFS
        .iter()
        .map(|(kind, name, description)| {
            let encoder_names = if *name == "自定义" {
                // 「自定义」分类的成员由设置动态提供，数据库不静态列举。
                Vec::new()
            } else {
                VIDEO_ENCODERS
                    .iter()
                    .filter(|encoder| encoder.category == *name)
                    .map(|encoder| encoder.name.clone())
                    .collect()
            };
            VideoCategory {
                kind: *kind,
                name: (*name).to_owned(),
                description: (*description).to_owned(),
                encoder_names,
            }
        })
        .collect()
});

/// 全部视频/图片编码器（74 项，含分类顺序：复制流/禁用哨兵在前，图片编码器在后）。
pub fn video_encoders() -> &'static [VideoEncoderData] {
    &VIDEO_ENCODERS
}

/// 全部视频/图片分类（30 个，14 视频 + 16 图片，顺序与 3FUI 一致）。
pub fn video_categories() -> &'static [VideoCategory] {
    &VIDEO_CATEGORIES
}

/// 按类型筛选分类（视频 14 / 图片 16）。
pub fn video_categories_of(kind: EncoderKind) -> Vec<&'static VideoCategory> {
    VIDEO_CATEGORIES
        .iter()
        .filter(|category| category.kind == kind)
        .collect()
}

/// 按分类名称查找分类（不区分 ASCII 大小写）。
pub fn find_video_category(name: &str) -> Option<&'static VideoCategory> {
    VIDEO_CATEGORIES
        .iter()
        .find(|category| category.name.eq_ignore_ascii_case(name))
}

/// 按分类名称取成员编码器（未知分类返回空）。
pub fn video_encoders_in_category(name: &str) -> Vec<&'static VideoEncoderData> {
    let Some(category) = find_video_category(name) else {
        return Vec::new();
    };
    category
        .encoder_names
        .iter()
        .filter_map(|encoder_name| find_builtin_video_encoder(encoder_name))
        .collect()
}

/// 按显示名称查找内置视频编码器（不区分 ASCII 大小写，复刻 VB OrdinalIgnoreCase 索引）。
pub fn find_builtin_video_encoder(display_name: &str) -> Option<&'static VideoEncoderData> {
    VIDEO_ENCODERS
        .iter()
        .find(|encoder| encoder.name.eq_ignore_ascii_case(display_name))
}

/// 视频质量参数名候选（3FUI 全局固定列表，与当前编码器无关）。
pub fn video_quality_arg_candidates() -> Vec<String> {
    ["", "-crf", "-cq", "-global_quality", "-qp"]
        .iter()
        .map(|value| (*value).to_owned())
        .collect()
}

/// 解析视频编码器显示名称：命中内置返回静态数据，未知名称返回自定义编码器数据。
///
/// 3FUI `视频编码器数据库_v6.vb:52-57,602-604`：未知名称返回「自定义」数据，
/// `命令行编码器名 = ""`；命令生成层因此不会写 `-c:v`（交给 FFmpeg 默认编码器）。
pub fn find_video_encoder(display_name: &str) -> ResolvedVideoEncoder {
    let trimmed = display_name.trim();
    match find_builtin_video_encoder(trimmed) {
        Some(data) => ResolvedVideoEncoder::Builtin(data),
        None => {
            let mut data = venc(
                trimmed,
                "用户自定义编码器，参数由用户维护。",
                "自定义",
                EncoderKind::Video,
            );
            data.command_name.clear();
            ResolvedVideoEncoder::Custom(Box::new(data))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 对照 VB `初始化分类()` 的 30 个分类（14 视频 + 16 图片）与成员顺序。
    const EXPECTED_CATEGORIES: &[(&str, EncoderKind, &[&str])] = &[
        ("复制流", EncoderKind::Video, &["copy"]),
        ("AV2", EncoderKind::Video, &["avmenc", "libsvtav2"]),
        ("H.266/VVC", EncoderKind::Video, &["libvvenc"]),
        (
            "AV1",
            EncoderKind::Video,
            &[
                "libaom-av1",
                "libsvtav1",
                "av1_nvenc",
                "av1_qsv",
                "av1_amf",
                "av1_d3d12va",
                "av1_mf",
                "librav1e",
                "av1_vulkan",
            ],
        ),
        (
            "H.265/HEVC",
            EncoderKind::Video,
            &[
                "libx265",
                "hevc_nvenc",
                "hevc_qsv",
                "hevc_amf",
                "hevc_d3d12va",
                "hevc_mf",
                "hevc_vulkan",
                "libkvazaar",
                "libsvt_hevc",
            ],
        ),
        (
            "H.264/AVC",
            EncoderKind::Video,
            &[
                "libx264",
                "libx264rgb",
                "libopenh264",
                "h264_nvenc",
                "h264_qsv",
                "h264_amf",
                "h264_d3d12va",
                "h264_mf",
                "h264_vulkan",
            ],
        ),
        (
            "ProRes",
            EncoderKind::Video,
            &["prores_ks", "prores_aw", "prores_ks_vulkan"],
        ),
        (
            "VP9 # VP8",
            EncoderKind::Video,
            &["libvpx-vp9", "libsvt_vp9", "vp9_qsv", "libvpx"],
        ),
        (
            "FFv1",
            EncoderKind::Video,
            &["ffv1 -level 3", "ffv1 -level 1", "ffv1_vulkan"],
        ),
        ("DNxHD/DNxHR", EncoderKind::Video, &["dnxhd"]),
        (
            "其他现代编码",
            EncoderKind::Video,
            &[
                "libxeve",
                "libxavs",
                "libxavs2",
                "libuavs3e",
                "liboapv",
                "apv_vulkan",
                "pdv",
            ],
        ),
        (
            "老旧编码",
            EncoderKind::Video,
            &[
                "mpeg2video",
                "mpeg4",
                "libxvid",
                "rv20",
                "rv10",
                "wmv2",
                "wmv1",
            ],
        ),
        ("禁用", EncoderKind::Video, &["-vn"]),
        ("自定义", EncoderKind::Video, &[]),
        ("PNG", EncoderKind::Image, &["png"]),
        ("APNG", EncoderKind::Image, &["apng"]),
        ("JPEG\\JPG", EncoderKind::Image, &["mjpeg"]),
        ("WEBP 静图", EncoderKind::Image, &["libwebp"]),
        ("WEBP 动图", EncoderKind::Image, &["libwebp_anim"]),
        ("GIF", EncoderKind::Image, &["gif"]),
        ("BMP", EncoderKind::Image, &["bmp"]),
        ("OpenJPEG", EncoderKind::Image, &["libopenjpeg"]),
        ("JPEG XL", EncoderKind::Image, &["libjxl", "libjxl_anim"]),
        ("JPEG LS", EncoderKind::Image, &["jpegls"]),
        ("SVT JPEG XS", EncoderKind::Image, &["libsvtjpegxs"]),
        ("HDR (Radiance RGBE)", EncoderKind::Image, &["hdr"]),
        ("TIFF", EncoderKind::Image, &["tiff"]),
        ("DPX", EncoderKind::Image, &["dpx"]),
        ("OpenEXR", EncoderKind::Image, &["exr"]),
        ("QOI", EncoderKind::Image, &["qoi"]),
    ];

    #[test]
    fn video_db_has_expected_categories_and_encoders() {
        let categories = video_categories();
        assert_eq!(categories.len(), 30, "应有 14 视频 + 16 图片分类");
        assert_eq!(
            categories
                .iter()
                .filter(|c| c.kind == EncoderKind::Video)
                .count(),
            14
        );
        assert_eq!(
            categories
                .iter()
                .filter(|c| c.kind == EncoderKind::Image)
                .count(),
            16
        );

        for (index, (name, kind, members)) in EXPECTED_CATEGORIES.iter().enumerate() {
            let category = &categories[index];
            assert_eq!(category.name, *name, "第 {index} 个分类名称不符");
            assert_eq!(category.kind, *kind, "分类 {name} 类型不符");
            let expected: Vec<&str> = members.to_vec();
            let actual: Vec<&str> = category.encoder_names.iter().map(String::as_str).collect();
            assert_eq!(actual, expected, "分类 {name} 成员不符");
        }

        let encoders = video_encoders();
        assert_eq!(encoders.len(), 74, "视频 57 + 图片 17 共 74 项");
        assert_eq!(
            encoders
                .iter()
                .filter(|e| e.kind == EncoderKind::Video)
                .count(),
            57
        );
        assert_eq!(
            encoders
                .iter()
                .filter(|e| e.kind == EncoderKind::Image)
                .count(),
            17
        );
        // 分类成员与编码器表必须互相自洽；每个内置编码器的分类都能反查到。
        for encoder in encoders {
            assert!(
                find_video_category(&encoder.category).is_some(),
                "编码器 {} 的分类 {} 不在分类表",
                encoder.name,
                encoder.category
            );
        }
        for category in categories {
            for member in &category.encoder_names {
                let encoder = find_builtin_video_encoder(member)
                    .unwrap_or_else(|| panic!("分类 {} 的成员 {member} 不存在", category.name));
                assert_eq!(
                    encoder.category, category.name,
                    "编码器 {member} 的分类字段与分类成员表不一致"
                );
            }
        }
        assert_eq!(video_categories_of(EncoderKind::Image).len(), 16);
        assert_eq!(video_categories_of(EncoderKind::Video).len(), 14);
        assert_eq!(video_encoders_in_category("AV1").len(), 9);
        assert!(video_encoders_in_category("不存在的分类").is_empty());
        assert!(video_categories().iter().all(|c| !c.description.is_empty()));
    }

    #[test]
    fn find_video_encoder_maps_ffv1_names_and_custom() {
        // FFv1 的显示名带参数，命令行名必须显式映射为 ffv1（不能按空格拆）。
        let level3 = find_video_encoder("ffv1 -level 3");
        assert!(!level3.is_custom());
        assert_eq!(level3.command_name(), "ffv1");
        assert_eq!(level3.data().name, "ffv1 -level 3");
        assert_eq!(find_video_encoder("ffv1 -level 1").command_name(), "ffv1");
        assert_eq!(
            find_video_encoder("ffv1_vulkan").command_name(),
            "ffv1_vulkan"
        );

        // 查找大小写不敏感（VB 用 OrdinalIgnoreCase 索引）。
        assert_eq!(find_video_encoder("LIBX264").command_name(), "libx264");
        assert!(matches!(
            find_video_encoder("libx264"),
            ResolvedVideoEncoder::Builtin(_)
        ));
        assert_eq!(
            find_video_encoder("libx264")
                .builtin()
                .map(|e| e.name.as_str()),
            Some("libx264")
        );

        // 未知名称 → 自定义编码器数据，命令行名为空（3FUI 不写 `-c:v`）。
        let custom = find_video_encoder("h264_vaapi");
        assert!(custom.is_custom());
        assert_eq!(custom.command_name(), "");
        assert_eq!(custom.data().command_name, "");
        assert_eq!(custom.data().category, "自定义");
        assert_eq!(custom.data().kind, EncoderKind::Video);
        assert_eq!(
            custom.data().description,
            "用户自定义编码器，参数由用户维护。"
        );
        assert!(custom.data().preset.values.is_empty());
        assert!(!custom.data().is_copy && !custom.data().is_disabled);
        assert!(custom.builtin().is_none());

        // 空白名称：不 panic，命令行名为空（由命令生成层决定不写 -c:v）。
        let empty = find_video_encoder("   ");
        assert!(empty.is_custom());
        assert_eq!(empty.command_name(), "");
    }

    /// AV2 分类成员为 `avmenc`、`libsvtav2`；旧内置名 `av2` 移除后，
    /// 旧预设字符串按未知名称解析为自定义编码器（命令行名为空，不写 `-c:v`）。
    #[test]
    fn av2_category_matches_upstream_6_6_13() {
        // 分类成员与顺序（`avmenc` 在前）。
        assert_eq!(
            video_encoders_in_category("AV2")
                .iter()
                .map(|encoder| encoder.name.as_str())
                .collect::<Vec<_>>(),
            vec!["avmenc", "libsvtav2"]
        );

        // 两个内置条目均为 `基础(name, "", AV2, video)`：无预设/像素格式/特殊参数。
        for name in ["avmenc", "libsvtav2"] {
            let encoder = find_builtin_video_encoder(name)
                .unwrap_or_else(|| panic!("缺少 AV2 编码器 {name}"));
            assert_eq!(encoder.name, name);
            assert_eq!(encoder.command_name, name);
            assert_eq!(encoder.description, "");
            assert_eq!(encoder.category, "AV2");
            assert_eq!(encoder.kind, EncoderKind::Video);
            assert!(encoder.preset.is_empty());
            assert!(encoder.profile.is_empty());
            assert!(encoder.tune.is_empty());
            assert!(encoder.pixel_formats.is_empty());
            assert!(encoder.picture_quality.is_none());
            assert!(encoder.special.is_empty());
            assert!(encoder.required.is_empty());
            assert!(encoder.extra_default.is_empty());
            assert!(!encoder.is_copy && !encoder.is_disabled);
        }

        // 旧 `av2` 不再内置；旧预设解析为自定义编码器，命令行名为空（不写 `-c:v`）。
        assert!(find_builtin_video_encoder("av2").is_none());
        let legacy = find_video_encoder("av2");
        assert!(legacy.is_custom());
        assert!(legacy.builtin().is_none());
        assert_eq!(legacy.command_name(), "");
        assert_eq!(legacy.data().name, "av2");
        assert_eq!(legacy.data().command_name, "");
        assert_eq!(legacy.data().category, "自定义");
        assert_eq!(legacy.data().kind, EncoderKind::Video);

        // 新名称按内置解析，命令行名与显示名一致。
        let builtin = find_video_encoder("libsvtav2");
        assert!(!builtin.is_custom());
        assert_eq!(builtin.command_name(), "libsvtav2");
        assert_eq!(builtin.data().category, "AV2");
        assert_eq!(builtin.data().kind, EncoderKind::Video);
    }

    #[test]
    fn key_encoder_defaults_match_research() {
        let get = |name: &str| {
            find_builtin_video_encoder(name).unwrap_or_else(|| panic!("缺少编码器 {name}"))
        };

        // preset/profile/tune 参数名与默认值。
        for (name, expected) in [
            ("libx264", "slower"),
            ("libx264rgb", "slower"),
            ("libx265", "slow"),
            ("libsvtav1", "6"),
            ("libaom-av1", "5"),
            ("av1_nvenc", "p7"),
            ("hevc_nvenc", "p7"),
            ("h264_nvenc", "p7"),
            ("av1_qsv", "veryslow"),
            ("hevc_qsv", "veryslow"),
            ("h264_qsv", "veryslow"),
            ("vp9_qsv", "veryslow"),
            ("av1_amf", "high_quality"),
            ("hevc_amf", "quality"),
            ("h264_amf", "quality"),
            ("libjxl", "7"),
            ("libjxl_anim", "7"),
        ] {
            assert_eq!(get(name).preset.default, expected, "{name} 默认预设不符");
        }
        assert_eq!(get("libsvtav2").preset.default, "", "libsvtav2 无预设参数");
        assert_eq!(get("libaom-av1").preset.arg, "-cpu-used");
        assert_eq!(get("av1_amf").preset.arg, "-quality");
        assert_eq!(get("av1_nvenc").profile.arg, "");
        assert_eq!(get("av1_qsv").profile.arg, "-profile:v");

        // 像素格式候选为「空格分隔 → 值列表」，参数名固定 -pix_fmt。
        let x264 = get("libx264");
        assert_eq!(x264.pixel_formats.arg, "-pix_fmt");
        assert_eq!(
            x264.pixel_formats.values.first().map(String::as_str),
            Some("yuv420p")
        );
        assert!(x264.pixel_formats.values.iter().any(|v| v == "gray10le"));
        assert_eq!(
            get("libsvtav1").pixel_formats.values,
            vec!["yuv420p", "yuv420p10le"]
        );
        assert_eq!(get("copy").pixel_formats.values.len(), 0);

        // 图片质量参数（3FUI「图片质量」：参数名/范围说明/默认值）。
        let picture = |name: &str| get(name).picture_quality.clone().expect("应有图片质量参数");
        assert_eq!(picture("png").arg, "-compression_level");
        assert_eq!(picture("png").default, "6");
        assert_eq!(picture("apng").default, "6");
        assert_eq!(picture("mjpeg").arg, "-q:v");
        assert_eq!(picture("mjpeg").default, "2");
        assert_eq!(picture("libwebp").arg, "-quality");
        assert_eq!(picture("libwebp").default, "75");
        assert_eq!(picture("libwebp_anim").default, "75");
        assert_eq!(picture("libjxl").arg, "-distance");
        assert_eq!(picture("libjxl").default, "1");
        assert_eq!(picture("libopenjpeg").arg, "-q:v");
        assert_eq!(picture("libopenjpeg").default, "", "0.0~1.0 不预填默认值");
        // GIF `-loop` 图片质量参数（参数名无尾随空格、默认 0、范围 -1..65535）。
        let gif_picture = picture("gif");
        assert_eq!(gif_picture.arg, "-loop");
        assert_eq!(gif_picture.default, "0");
        assert_eq!(
            gif_picture.range_help,
            "循环次数：-1=不循环，0=无限（默认）；范围 -1~65535"
        );
        // 视频编码器没有图片质量参数。
        assert!(get("libx264").picture_quality.is_none());
        assert!(get("libsvtjpegxs").picture_quality.is_none());

        // 复制流 / 禁用哨兵。
        let copy = get("copy");
        assert!(copy.is_copy && !copy.is_disabled);
        assert_eq!(copy.command_name, "copy");
        let disabled = get("-vn");
        assert!(disabled.is_disabled && !disabled.is_copy);
        assert_eq!(disabled.command_name, "-vn");

        // 视频「默认附加参数」：FFv1 级别（含命令行值，修复 3FUI 只存不用）。
        let ffv1 = get("ffv1 -level 3");
        assert_eq!(ffv1.extra_default.len(), 1);
        assert_eq!(ffv1.extra_default[0].name, "-level");
        assert_eq!(ffv1.extra_default[0].value, "3");
        assert_eq!(ffv1.extra_default[0].command_text(), "-level 3");
        assert_eq!(ffv1.extra_default_args(), vec!["-level 3"]);
        assert_eq!(
            get("ffv1 -level 1").extra_default[0].command_text(),
            "-level 1"
        );

        // 必要参数（tooltip）只出现在 APNG/WEBP 动图/GIF。
        assert_eq!(get("apng").required.len(), 2);
        assert_eq!(get("libwebp_anim").required.len(), 1);
        assert_eq!(get("gif").required.len(), 8, "gif 含 -loop 与调色板说明");
        assert!(get("libx264").required.is_empty());

        // 特殊参数 name 按首个空白拆分（来自 VB 特殊() 的解析规则）。
        assert_eq!(x264.special[0].name, "-crf");
        assert!(x264.special[0].description.starts_with("恒定质量："));
        assert!(x264.special.iter().all(|p| !p.name.contains(' ')));
        assert!(x264.special_param_names().contains(&"-pix_fmt"));
    }

    /// 3FUI 6.6.x：编码器数据内容同步（纯跨平台参数，不含硬件 GPU 代际说明）。
    #[test]
    fn r5_666_video_encoder_data_sync() {
        let get = |name: &str| {
            find_builtin_video_encoder(name).unwrap_or_else(|| panic!("缺少编码器 {name}"))
        };

        // libaom 描述更新为“AOM 官方 AV1 标准实现，倾向单线程”（中性意译
        // 不照抄上游原文）；其余参数不变。
        assert_eq!(
            get("libaom-av1").description,
            "AOM 官方 AV1 标准实现，倾向单线程，压缩强但速度慢。"
        );
        assert_eq!(get("libaom-av1").preset.arg, "-cpu-used");

        // SVT-AV1 只支持 main profile（high/professional 会生成无效参数）。
        let svt = get("libsvtav1");
        assert_eq!(svt.profile.arg, "-profile:v");
        assert_eq!(svt.profile.range_help, "main");
        assert_eq!(svt.profile.values, vec!["main"]);

        // NVENC preset 严格 p7–p1：移除无效的 lossless/losslesshp；
        // HEVC profile 增加 mv（多视图）。
        for name in ["h264_nvenc", "hevc_nvenc"] {
            let encoder = get(name);
            assert_eq!(encoder.preset.arg, "-preset");
            assert_eq!(encoder.preset.range_help, "p7 最慢最好 ~ p1 最快");
            assert_eq!(
                encoder.preset.values,
                vec!["p7", "p6", "p5", "p4", "p3", "p2", "p1"],
                "{name} 的 preset 应只剩 p7~p1"
            );
            assert!(encoder.special_param_names().contains(&"-tune"));
            assert!(
                !encoder
                    .preset
                    .values
                    .iter()
                    .any(|value| value == "lossless"),
                "{name} 不应再有 lossless preset"
            );
        }
        let hevc_nvenc = get("hevc_nvenc");
        assert_eq!(
            hevc_nvenc.profile.values,
            vec!["main", "main10", "rext", "mv"]
        );
        // 无损说明改为 -tune lossless / -rc constqp -qp 0，不再引用 removed preset。
        for name in ["h264_nvenc", "hevc_nvenc"] {
            let note = &get(name).doc.lossless_note;
            assert!(note.contains("-tune lossless"), "{name} 无损说明");
            assert!(note.contains("-rc constqp -qp 0"), "{name} 无损说明");
            assert!(
                !note.contains("preset lossless"),
                "{name} 不应再提 preset lossless"
            );
        }

        // AMF：质量档增加 high_quality；AV1 usage 增加 webcam；
        // AV1 用 -aq_mode 且带 -preanalysis（不再用 -vbaq）。
        for name in ["h264_amf", "hevc_amf"] {
            let encoder = get(name);
            assert_eq!(
                encoder.preset.values,
                vec!["high_quality", "quality", "balanced", "speed"]
            );
            assert_eq!(
                encoder.preset.range_help,
                "high_quality/quality/balanced/speed"
            );
            assert!(encoder.special_param_names().contains(&"-vbaq"));
            assert!(encoder.special_param_names().contains(&"-preanalysis"));
        }
        let av1_amf = get("av1_amf");
        assert!(av1_amf.tune.values.contains(&"webcam".to_owned()));
        assert!(av1_amf.special_param_names().contains(&"-aq_mode"));
        assert!(av1_amf.special_param_names().contains(&"-preanalysis"));
        assert!(!av1_amf.special_param_names().contains(&"-vbaq"));

        // QSV VP9 只用 -global_quality，不再套用 QSV 通用质量参数。
        let vp9_qsv = get("vp9_qsv");
        assert_eq!(vp9_qsv.special.len(), 1);
        assert_eq!(vp9_qsv.special[0].name, "-global_quality");
        assert_eq!(
            vp9_qsv.special[0].description,
            "ICQ 质量：常用 1~51，越低越清晰"
        );
        // QSV 通用 helper：look_ahead_depth 补充 AV1/HEVC 需 -extbrc 的说明。
        let look_ahead = get("hevc_qsv")
            .special
            .iter()
            .find(|param| param.name == "-look_ahead_depth")
            .expect("QSV look_ahead_depth");
        assert!(look_ahead.description.contains("AV1/HEVC 需启用 -extbrc"));

        // FFV1 补齐 yuva*/gbrap*/yuv440p 与 9/10/12/14/16le 等像素格式。
        let ffv1_pixels = &get("ffv1 -level 3").pixel_formats.values;
        assert_eq!(ffv1_pixels.len(), 57);
        for expected in [
            "yuva444p12le",
            "yuva422p12le",
            "yuva444p10le",
            "yuva422p10le",
            "yuva420p10le",
            "yuva444p9le",
            "yuva422p9le",
            "yuva420p9le",
            "gbrap14le",
            "gbrap10le",
            "gbrap12le",
            "ya8",
            "gray9le",
            "yuv420p14le",
            "yuv440p10le",
            "yuv440p12le",
        ] {
            assert!(
                ffv1_pixels.iter().any(|value| value == expected),
                "FFV1 缺 {expected}"
            );
        }

        // SVT JPEG XS：补像素格式与 -b:v/-decomp_*/-quantization。
        let jpegxs = get("libsvtjpegxs");
        assert_eq!(
            jpegxs.description,
            "SVT JPEG XS 帧内编码，使用 -b:v 设置目标码率。"
        );
        assert_eq!(jpegxs.pixel_formats.values.len(), 12);
        assert_eq!(
            jpegxs.special_param_names(),
            vec![
                "-pix_fmt",
                "-b:v",
                "-decomp_v",
                "-decomp_h",
                "-quantization"
            ]
        );

        // 新增：DNxHD/DNxHR、MPEG-2、QOI。
        let dnxhd = get("dnxhd");
        assert_eq!(dnxhd.category, "DNxHD/DNxHR");
        assert_eq!(dnxhd.kind, EncoderKind::Video);
        assert_eq!(dnxhd.profile.arg, "-profile:v");
        assert_eq!(dnxhd.profile.default, "dnxhr_sq");
        assert_eq!(
            dnxhd.profile.values,
            vec![
                "dnxhd",
                "dnxhr_lb",
                "dnxhr_sq",
                "dnxhr_hq",
                "dnxhr_hqx",
                "dnxhr_444"
            ]
        );
        assert_eq!(
            dnxhd.pixel_formats.values,
            vec!["yuv422p", "yuv422p10le", "yuv444p10le", "gbrp10le"]
        );

        let mpeg2 = get("mpeg2video");
        assert_eq!(mpeg2.category, "老旧编码");
        assert_eq!(mpeg2.pixel_formats.values, vec!["yuv420p", "yuv422p"]);
        assert_eq!(
            mpeg2.special_param_names(),
            vec!["-pix_fmt", "-q:v", "-alternate_scan"]
        );

        let qoi = get("qoi");
        assert_eq!(qoi.category, "QOI");
        assert_eq!(qoi.kind, EncoderKind::Image);
        assert_eq!(qoi.pixel_formats.values, vec!["rgba", "rgb24"]);

        // 分类描述同上游同步（不含 Windows 硬件支持列表）。
        assert_eq!(
            find_video_category("DNxHD/DNxHR").map(|category| category.description.as_str()),
            Some("Avid 剪辑中间格式。")
        );
        assert_eq!(
            find_video_category("老旧编码").map(|category| category.description.as_str()),
            Some("用于旧设备、光盘和广播兼容。")
        );
        assert_eq!(
            find_video_category("QOI").map(|category| category.description.as_str()),
            Some("支持 RGB/RGBA 的快速无损静图。")
        );
    }

    #[test]
    fn special_param_normalization_and_doc_defaults() {
        // VB 规范化：`；`→`，`、`~` 两侧去空格、折叠空白、去尾部标点。
        let parsed = SpecialParam::parse("-crf 恒定质量：-1=自动，常用 0~51；越低越清晰");
        assert_eq!(parsed.name, "-crf");
        assert_eq!(
            parsed.description,
            "恒定质量：-1=自动，常用 0~51，越低越清晰"
        );
        assert_eq!(parsed.value, "");
        assert_eq!(parsed.command_text(), "-crf");
        assert_eq!(SpecialParam::parse(""), SpecialParam::default());
        assert_eq!(SpecialParam::parse("   "), SpecialParam::default());
        // 无空白的说明整体作为参数名（VB 提取特殊参数名规则）。
        assert_eq!(
            SpecialParam::parse("传统调色板滤镜：palettegen/paletteuse，已不推荐").name,
            "传统调色板滤镜：palettegen/paletteuse，已不推荐"
        );

        // 内置数据已全部规范化：无全角分号、无「，，」、无尾部「，」。
        for encoder in video_encoders() {
            for param in encoder
                .special
                .iter()
                .chain(encoder.required.iter())
                .chain(encoder.extra_default.iter())
            {
                assert!(
                    !param.description.contains('；'),
                    "{} 含未规范化分号",
                    encoder.name
                );
                assert!(
                    !param.description.contains("，，"),
                    "{} 含连续逗号",
                    encoder.name
                );
                assert!(
                    !param.description.ends_with('，'),
                    "{} 描述以逗号结尾",
                    encoder.name
                );
            }
        }

        // 文档层默认值（VB 获取默认视觉体积均衡点 / 获取默认无损模式说明）。
        let get = |name: &str| find_builtin_video_encoder(name).unwrap();
        assert_eq!(
            get("prores_ks").doc.balance_note,
            "不适用，ProRes 是剪辑中间格式。"
        );
        assert_eq!(
            get("ffv1 -level 3").doc.balance_note,
            "不适用，FFv1 是无损存档编码。"
        );
        assert_eq!(get("libx264").doc.balance_note, "");
        assert_eq!(
            get("ffv1 -level 3").doc.lossless_note,
            "本身无损；常用 -c:v ffv1 -level 3。"
        );
        assert_eq!(
            get("prores_ks").doc.lossless_note,
            "不支持严格数学无损；ProRes 是高码率中间格式。"
        );
        assert_eq!(get("libx264").doc.lossless_note, "使用 -qp 0 或 -crf 0。");
        assert_eq!(get("libsvtav1").doc.lossless_note, "不支持。");
        assert_eq!(
            get("libxavs").doc.lossless_note,
            "不支持；最低量化可用 -qp 0。"
        );
        assert_eq!(get("png").doc.lossless_note, "格式本身为无损或未压缩。");
        assert_eq!(get("mjpeg").doc.lossless_note, "JPEG/JPG 为有损格式。");
        assert_eq!(
            get("gif").doc.lossless_note,
            "仅能无损保存量化后的 256 色调色板画面。"
        );
        assert_eq!(get("libsvtjpegxs").doc.lossless_note, "");
        assert_eq!(get("copy").doc.lossless_note, "");
        assert_eq!(get("copy").doc.balance_note, "");
        assert!(get("libx264").doc.availability_note.is_empty());

        // 支持二次编码：仅 libvvenc/libaom-av1/libx265/libx264/libx264rgb（5 项）。
        let two_pass: Vec<&str> = video_encoders()
            .iter()
            .filter(|e| e.doc.supports_two_pass)
            .map(|e| e.name.as_str())
            .collect();
        assert_eq!(
            two_pass,
            vec!["libvvenc", "libaom-av1", "libx265", "libx264", "libx264rgb"]
        );
    }

    #[test]
    fn video_quality_and_kind_helpers() {
        assert_eq!(
            video_quality_arg_candidates(),
            vec!["", "-crf", "-cq", "-global_quality", "-qp"]
        );
        assert_eq!(EncoderKind::Video.label(), "视频");
        assert_eq!(EncoderKind::Image.label(), "图片");
        assert!(ParamList::default().is_empty());
        assert!(!ParamList::new("-preset", "范围", "slow", &["slow"]).is_empty());
        assert_eq!(
            find_video_category("jpeg\\jpg").map(|c| c.kind),
            Some(EncoderKind::Image)
        );
    }

    /// 由 VB `视频编码器数据库_v6.vb` 逐条解析出的数据形状：
    /// `(名称, 预设参数, 预设值数, 像素格式数, 图片质量参数, 特殊参数数, 必要参数数, 默认附加参数数)`。
    #[allow(clippy::type_complexity)]
    const EXPECTED_ENCODER_SHAPE: &[(&str, &str, usize, usize, &str, usize, usize, usize)] = &[
        ("copy", "", 0, 0, "", 0, 0, 0),
        ("-vn", "", 0, 0, "", 0, 0, 0),
        ("avmenc", "", 0, 0, "", 0, 0, 0),
        ("libsvtav2", "", 0, 0, "", 0, 0, 0),
        ("libvvenc", "-preset", 5, 1, "", 3, 0, 0),
        ("libaom-av1", "-cpu-used", 9, 15, "", 6, 0, 0),
        ("libsvtav1", "-preset", 15, 2, "", 3, 0, 0),
        ("av1_nvenc", "-preset", 7, 29, "", 12, 0, 0),
        ("av1_qsv", "-preset", 7, 3, "", 4, 0, 0),
        ("av1_amf", "-quality", 4, 13, "", 12, 0, 0),
        ("av1_d3d12va", "", 0, 1, "", 0, 0, 0),
        ("av1_mf", "", 0, 3, "", 4, 0, 0),
        ("librav1e", "-speed", 11, 12, "", 2, 0, 0),
        ("av1_vulkan", "-quality", 6, 1, "", 4, 0, 0),
        ("libx265", "-preset", 9, 20, "", 3, 0, 0),
        ("hevc_nvenc", "-preset", 7, 29, "", 13, 0, 0),
        ("hevc_qsv", "-preset", 7, 10, "", 4, 0, 0),
        ("hevc_amf", "-quality", 4, 13, "", 12, 0, 0),
        ("hevc_d3d12va", "", 0, 1, "", 2, 0, 0),
        ("hevc_mf", "", 0, 3, "", 4, 0, 0),
        ("hevc_vulkan", "-quality", 6, 1, "", 3, 0, 0),
        ("libkvazaar", "", 0, 1, "", 1, 0, 0),
        ("libsvt_hevc", "-preset", 13, 6, "", 4, 0, 0),
        ("libx264", "-preset", 9, 15, "", 6, 0, 0),
        ("libx264rgb", "-preset", 9, 3, "", 6, 0, 0),
        ("libopenh264", "", 0, 2, "", 1, 0, 0),
        ("h264_nvenc", "-preset", 7, 29, "", 12, 0, 0),
        ("h264_qsv", "-preset", 7, 2, "", 4, 0, 0),
        ("h264_amf", "-quality", 4, 13, "", 12, 0, 0),
        ("h264_d3d12va", "", 0, 1, "", 3, 0, 0),
        ("h264_mf", "", 0, 3, "", 4, 0, 0),
        ("h264_vulkan", "-quality", 6, 1, "", 3, 0, 0),
        ("prores_ks", "", 0, 3, "", 1, 0, 0),
        ("prores_aw", "", 0, 3, "", 0, 0, 0),
        ("prores_ks_vulkan", "", 0, 1, "", 4, 0, 0),
        ("libvpx-vp9", "-cpu-used", 9, 25, "", 8, 0, 0),
        ("libsvt_vp9", "-preset", 10, 1, "", 0, 0, 0),
        ("vp9_qsv", "-preset", 7, 5, "", 1, 0, 0),
        ("libvpx", "-cpu-used", 9, 2, "", 5, 0, 0),
        ("ffv1 -level 3", "", 0, 57, "", 2, 0, 1),
        ("ffv1 -level 1", "", 0, 9, "", 2, 0, 1),
        ("ffv1_vulkan", "", 0, 1, "", 4, 0, 0),
        ("libxeve", "-preset", 4, 2, "", 4, 0, 0),
        ("libxavs", "", 0, 1, "", 3, 0, 0),
        ("libxavs2", "-speed_level", 10, 1, "", 5, 0, 0),
        ("libuavs3e", "-speed", 7, 2, "", 3, 0, 0),
        ("liboapv", "-preset", 5, 7, "", 2, 0, 0),
        ("apv_vulkan", "", 0, 1, "", 6, 0, 0),
        ("pdv", "", 0, 1, "", 1, 0, 0),
        ("dnxhd", "", 0, 4, "", 0, 0, 0),
        ("mpeg2video", "", 0, 2, "", 2, 0, 0),
        ("mpeg4", "", 0, 1, "", 0, 0, 0),
        ("libxvid", "", 0, 1, "", 0, 0, 0),
        ("rv20", "", 0, 1, "", 0, 0, 0),
        ("rv10", "", 0, 1, "", 0, 0, 0),
        ("wmv2", "", 0, 1, "", 0, 0, 0),
        ("wmv1", "", 0, 1, "", 0, 0, 0),
        ("png", "", 0, 10, "-compression_level", 1, 0, 0),
        ("apng", "", 0, 9, "-compression_level", 0, 2, 0),
        ("mjpeg", "", 0, 6, "-q:v", 0, 0, 0),
        ("libwebp", "", 0, 3, "-quality", 2, 0, 0),
        ("libwebp_anim", "", 0, 3, "-quality", 1, 1, 0),
        ("gif", "", 0, 6, "-loop", 0, 8, 0),
        ("bmp", "", 0, 12, "", 0, 0, 0),
        ("libopenjpeg", "", 0, 51, "-q:v", 2, 0, 0),
        ("libjxl", "-effort", 9, 11, "-distance", 2, 0, 0),
        ("libjxl_anim", "-effort", 9, 11, "-distance", 2, 0, 0),
        ("jpegls", "", 0, 4, "", 1, 0, 0),
        ("libsvtjpegxs", "", 0, 12, "", 4, 0, 0),
        ("hdr", "", 0, 1, "", 0, 0, 0),
        ("tiff", "", 0, 17, "", 1, 0, 0),
        ("dpx", "", 0, 14, "", 0, 0, 0),
        ("exr", "", 0, 3, "", 2, 0, 0),
        ("qoi", "", 0, 2, "", 0, 0, 0),
    ];

    #[test]
    fn video_db_shape_matches_vb_source() {
        assert_eq!(EXPECTED_ENCODER_SHAPE.len(), video_encoders().len());
        for (index, expected) in EXPECTED_ENCODER_SHAPE.iter().enumerate() {
            let (
                name,
                preset_arg,
                preset_values,
                pixel_count,
                picture_arg,
                special_count,
                required_count,
                extra_count,
            ) = *expected;
            let encoder = &video_encoders()[index];
            assert_eq!(encoder.name, name, "第 {index} 项应为 {name}");
            assert_eq!(encoder.preset.arg, preset_arg, "{name} 预设参数名");
            assert_eq!(
                encoder.preset.values.len(),
                preset_values,
                "{name} 预设值数量"
            );
            assert_eq!(
                encoder.pixel_formats.values.len(),
                pixel_count,
                "{name} 像素格式数量"
            );
            assert_eq!(
                encoder
                    .picture_quality
                    .as_ref()
                    .map(|picture| picture.arg.as_str())
                    .unwrap_or(""),
                picture_arg,
                "{name} 图片质量参数"
            );
            assert_eq!(encoder.special.len(), special_count, "{name} 特殊参数数量");
            assert_eq!(
                encoder.required.len(),
                required_count,
                "{name} 必要参数数量"
            );
            assert_eq!(
                encoder.extra_default.len(),
                extra_count,
                "{name} 默认附加参数数量"
            );
            // 特殊参数名不允许含空白（VB 特殊() 按首个空白拆分）。
            assert!(
                encoder
                    .special
                    .iter()
                    .all(|param| !param.name.contains(' ')),
                "{name} 特殊参数名含空白"
            );
        }
    }

    /// 与 VB 数据库机械解析生成的 fixture 全量对照（除特殊参数 tooltip 文案外逐字段）。
    ///
    /// fixture：`crates/core/tests/fixtures/encoder_db_vb.json`（由
    /// `视频编码器数据库_v6.vb` 解析生成，MIT）；覆盖描述/分类/类型/命令行名/
    /// preset/profile/tune 参数与候选值/像素格式候选/图片质量/必要参数/默认附加参数。
    /// 已知 3FUI 数据自相矛盾的修正项记录在 [`FIXTURE_OVERRIDES`]。
    #[test]
    fn video_db_matches_vb_fixture() {
        /// 3FUI 数据自身不一致、Rust 主动修正的字段：`(编码器名, 字段名, VB 值, Rust 值)`。
        const FIXTURE_OVERRIDES: &[(&str, &str, &str, &str)] = &[
            // VB 分类表叫 "JPEG LS"，但 jpegls 编码器的分类字段写成 "JPEG-LS"（3FUI 内部
            // 两处不一致）；Rust 统一为分类表名称，保证分类反查自洽。
            ("jpegls", "category", "JPEG-LS", "JPEG LS"),
            // fixture 由旧版 VB 数据库生成；6.6.8 起 libaom 描述更新
            // （“AOM 官方 AV1 标准实现，倾向单线程”），Rust 采用中性意译。
            (
                "libaom-av1",
                "description",
                "AOM AV1 软件编码，压缩强、速度慢。",
                "AOM 官方 AV1 标准实现，倾向单线程，压缩强但速度慢。",
            ),
        ];

        /// 6.6.8 新增、fixture 尚未包含的图片质量参数：`(编码器名, 参数名, 范围说明, 默认值)`。
        ///
        /// GIF 在 6.6.8 增加 `-loop` 图片质量参数（上游参数名带尾随空格，属缺陷
        /// 我方规范化为 `-loop`）。
        const FIXTURE_PICTURE_QUALITY_ADDITIONS: &[(&str, &str, &str, &str)] = &[(
            "gif",
            "-loop",
            "循环次数：-1=不循环，0=无限（默认）；范围 -1~65535",
            "0",
        )];

        fn expected_field<'a>(
            item: &'a serde_json::Value,
            encoder_name: &str,
            field: &str,
        ) -> Option<&'a str> {
            let value = item[field].as_str()?;
            for (name, overridden_field, _vb, rust_value) in FIXTURE_OVERRIDES {
                if *name == encoder_name && *overridden_field == field {
                    return Some(rust_value);
                }
            }
            Some(value)
        }

        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../tests/fixtures/encoder_db_vb.json"))
                .expect("encoder_db_vb.json 应为合法 JSON");
        let expected = fixture["video"].as_array().expect("fixture.video 应为数组");
        assert_eq!(expected.len(), 74);

        let mut errors: Vec<String> = Vec::new();
        macro_rules! check_eq {
            ($left:expr_2021, $right:expr_2021, $($arg:tt)+) => {
                if $left != $right {
                    errors.push(format!("{}：left={:?} right={:?}", format_args!($($arg)+), $left, $right));
                }
            };
        }

        for (index, item) in expected.iter().enumerate() {
            let encoder = &video_encoders()[index];
            let name = item["name"].as_str().unwrap();
            check_eq!(encoder.name.as_str(), name, "第 {index} 项名称");
            check_eq!(
                encoder.description.as_str(),
                expected_field(item, name, "description").unwrap(),
                "{name} 描述"
            );
            check_eq!(
                encoder.category.as_str(),
                expected_field(item, name, "category").unwrap(),
                "{name} 分类"
            );
            let expected_kind = match item["kind"].as_str().unwrap() {
                "video" => EncoderKind::Video,
                "image" => EncoderKind::Image,
                other => panic!("{name} 未知类型 {other}"),
            };
            check_eq!(encoder.kind, expected_kind, "{name} 类型");
            check_eq!(
                encoder.command_name.as_str(),
                item["command_name"].as_str().unwrap(),
                "{name} 命令行名"
            );

            for (field, actual) in [
                ("preset", &encoder.preset),
                ("profile", &encoder.profile),
                ("tune", &encoder.tune),
            ] {
                match item[field].as_array() {
                    None => {
                        if !actual.is_empty() {
                            errors.push(format!("{name} {field} 应为空参数"));
                        }
                    }
                    Some(parts) => {
                        check_eq!(
                            actual.arg,
                            parts[0].as_str().unwrap(),
                            "{name} {field} 参数名"
                        );
                        check_eq!(
                            actual.range_help,
                            parts[1].as_str().unwrap(),
                            "{name} {field} 值范围说明"
                        );
                        check_eq!(
                            actual.default,
                            parts[2].as_str().unwrap(),
                            "{name} {field} 默认值"
                        );
                        let values: Vec<&str> = parts[3]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|value| value.as_str().unwrap())
                            .collect();
                        let actual_values: Vec<&str> =
                            actual.values.iter().map(String::as_str).collect();
                        check_eq!(actual_values, values, "{name} {field} 候选值");
                    }
                }
            }

            let expected_pixels: Vec<&str> = item["pixel_formats"]
                .as_array()
                .unwrap()
                .iter()
                .map(|value| value.as_str().unwrap())
                .collect();
            if !expected_pixels.is_empty() {
                check_eq!(
                    encoder.pixel_formats.arg.as_str(),
                    "-pix_fmt",
                    "{name} 像素格式参数名"
                );
            }
            let actual_pixels: Vec<&str> = encoder
                .pixel_formats
                .values
                .iter()
                .map(String::as_str)
                .collect();
            check_eq!(actual_pixels, expected_pixels, "{name} 像素格式候选");

            let picture_addition = FIXTURE_PICTURE_QUALITY_ADDITIONS
                .iter()
                .find(|(encoder_name, ..)| *encoder_name == name);
            match picture_addition {
                // 6.6.8 新增项：以 Rust 数据为准（fixture 由旧版生成）。
                Some((_, arg, range_help, default)) => match encoder.picture_quality.as_ref() {
                    None => errors.push(format!("{name} 应有图片质量参数（6.6.8 对齐）")),
                    Some(picture) => {
                        check_eq!(picture.arg, *arg, "{name} 图片质量参数名（6.6.8 对齐）");
                        check_eq!(
                            picture.range_help,
                            *range_help,
                            "{name} 图片质量范围说明（6.6.8 对齐）"
                        );
                        check_eq!(
                            picture.default,
                            *default,
                            "{name} 图片质量默认值（6.6.8 对齐）"
                        );
                    }
                },
                None => match item["picture_quality"].as_array() {
                    None => {
                        if encoder.picture_quality.is_some() {
                            errors.push(format!("{name} 不应有图片质量参数"));
                        }
                    }
                    Some(parts) => match encoder.picture_quality.as_ref() {
                        None => errors.push(format!("{name} 应有图片质量参数")),
                        Some(picture) => {
                            check_eq!(
                                picture.arg,
                                parts[0].as_str().unwrap(),
                                "{name} 图片质量参数名"
                            );
                            check_eq!(
                                picture.range_help,
                                parts[1].as_str().unwrap(),
                                "{name} 图片质量范围说明"
                            );
                            check_eq!(
                                picture.default,
                                parts[2].as_str().unwrap(),
                                "{name} 图片质量默认值"
                            );
                        }
                    },
                },
            }

            for (field, actual) in [
                ("required", &encoder.required),
                ("extra_default", &encoder.extra_default),
            ] {
                let raws: Vec<&str> = item[field]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|value| value.as_str().unwrap())
                    .collect();
                check_eq!(actual.len(), raws.len(), "{name} {field} 数量");
                for (param, raw) in actual.iter().zip(raws) {
                    let parsed = SpecialParam::parse(raw);
                    check_eq!(param.name, parsed.name, "{name} {field} 参数名");
                    check_eq!(
                        param.description,
                        parsed.description,
                        "{name} {field} 参数说明"
                    );
                }
            }
        }

        assert!(
            errors.is_empty(),
            "与 VB fixture 有 {} 处不一致：\n{}",
            errors.len(),
            errors.join("\n")
        );
    }
}
