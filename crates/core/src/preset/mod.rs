//! 3FUI 兼容的预设数据模型（191 个根属性 + 26 枚举 + 6 嵌套类）、规范化与存储。
//!
//! 字段与 serde 规则：
//! - 根结构 [`PresetV6`] 逐字段 `#[serde(rename = "中文")]`，Rust 字段为英文 snake_case；
//! - 所有字段都带默认值（与 VB 初始化器一致，例如自动命名 = `附加_递增时间戳`、
//!   颜色 A = 255、`预设文件版本` = 6），缺失字段用默认值、未知字段保留在 [`PresetV6::extra`]；
//! - 引用类型字段（集合/嵌套对象）显式写出 `null` 时归一为默认值，不拒绝整份预设；
//! - 两个运行时字段（`额外保存输出位置`、`运行时使用输出位置`）不持久化（与 3FUI 的
//!   `JsonIgnore` 一致），仅作为进程内 UI 状态；
//! - 26 个枚举见 [`enums`]，旧格式迁移与内置滤镜同步见 [`normalize`]，存储见 [`io`]，
//!   11 个内置预设见 [`builtin`]。
//!
//! 字段数量核对：`PRESET_FIELD_KEYS` 按 VB 声明顺序列出全部 191 个根属性，
//! `default_serializes_189_persisted_keys` 测试保证序列化结果恰好包含其中 189 个
//! （2 个运行时字段除外），防止新增/遗漏字段。

pub mod builtin;
pub mod enums;
pub mod io;
pub mod normalize;
pub mod overview;

pub use enums::{
    AttachmentOption, AttachmentType, AutoNamingOption, ChapterOption, ChapterSource, CommandStage,
    DebandMethod, DenoiseMethod, EditMethod, FilmGrainMethod, FilterIdentifier, FilterStreamType,
    FlipMirror, FlipRotation, MetadataOption, OutputFileParamUsage, QualityControlMode, ScanMethod,
    SharpenMethod, SubtitleAlignment, SubtitleBorderStyle, SubtitleBurnFilter, SubtitleFormat,
    SubtitleOperation, SubtitleSource, VideoEncoderType,
};

/// 3FUI `预设数据_v6` 的全部 191 个根属性（JSON 键，按 VB 声明顺序）。
///
/// 其中 `额外保存输出位置`、`运行时使用输出位置` 是 `JsonIgnore` 运行时字段，不写 JSON。
pub const PRESET_FIELD_KEYS: [&str; 191] = [
    "预设备注",
    "预设文件版本",
    "额外保存输出位置",
    "输出容器",
    "输出_输出文件参数使用方法",
    "输出_MP4索引前置",
    "输出目录",
    "输出_自动命名选项",
    "输出命名_开头文本",
    "输出命名_替代文本",
    "输出命名_结尾文本",
    "输出命名_保留创建时间",
    "输出命名_保留修改时间",
    "输出命名_保留访问时间",
    "解码参数_解码器",
    "解码参数_CPU解码线程数",
    "解码参数_解码数据格式",
    "解码参数_指定硬件的参数名",
    "解码参数_指定硬件的参数",
    "视频参数_分段分钟",
    "视频参数_分段最低分钟",
    "视频参数_编码器_类型",
    "视频参数_编码器_分类名称",
    "视频参数_编码器_具体编码",
    "视频参数_编码器_图片编码器质量值",
    "视频参数_编码器_编码预设",
    "视频参数_编码器_配置文件",
    "视频参数_编码器_场景优化",
    "视频参数_编码器_gpu",
    "视频参数_编码器_threads",
    "视频参数_分辨率",
    "视频参数_分辨率自动计算_宽度",
    "视频参数_分辨率自动计算_高度",
    "视频参数_分辨率自动计算_缩放滤镜",
    "视频参数_分辨率自动计算_缩放算法",
    "视频参数_分辨率_裁剪滤镜参数",
    "视频参数_帧速率",
    "视频参数_帧速率模式",
    "视频参数_抽帧_max",
    "视频参数_抽帧_keep",
    "视频参数_抽帧_hi",
    "视频参数_抽帧_lo",
    "视频参数_抽帧_frac",
    "视频参数_插帧_目标帧率",
    "视频参数_插帧_插帧模式",
    "视频参数_插帧_运动估计模式",
    "视频参数_插帧_运动估计算法",
    "视频参数_插帧_运动补偿模式",
    "视频参数_插帧_可变块大小的运动补偿",
    "视频参数_插帧_块大小",
    "视频参数_插帧_搜索范围",
    "视频参数_插帧_场景变化检测强度",
    "视频参数_NV_FRUC_目标帧率",
    "视频参数_NV_FRUC_质量和速度",
    "视频参数_NV_FRUC_网格大小",
    "视频参数_动态模糊_连续混合帧数",
    "视频参数_动态模糊_每帧权重",
    "视频参数_动态模糊_输出缩放系数",
    "视频参数_动态模糊_处理颜色平面",
    "视频参数_超分_直接面板",
    "视频参数_超分_滤镜叠加策略组",
    "视频参数_降噪_方式",
    "视频参数_降噪_参数1",
    "视频参数_降噪_参数2",
    "视频参数_降噪_参数3",
    "视频参数_降噪_参数4",
    "视频参数_锐化_方式",
    "视频参数_锐化_参数1",
    "视频参数_锐化_参数2",
    "视频参数_锐化_参数3",
    "视频参数_胶片颗粒_方式",
    "视频参数_胶片颗粒_参数1",
    "视频参数_胶片颗粒_参数2",
    "视频参数_胶片颗粒_参数3",
    "视频参数_胶片颗粒_参数4",
    "视频参数_平滑断层_方式",
    "视频参数_平滑断层_参数1",
    "视频参数_平滑断层_参数2",
    "视频参数_平滑断层_参数3",
    "视频参数_平滑断层_参数4",
    "视频参数_处理扫描方式",
    "视频参数_画面翻转_角度翻转",
    "视频参数_画面翻转_镜像翻转",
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
    "视频参数_比特率_控制方式",
    "视频参数_质量控制_参数名",
    "视频参数_质量控制_值",
    "视频参数_比特率_基础",
    "视频参数_比特率_最低值",
    "视频参数_比特率_最高值",
    "视频参数_比特率_缓冲区",
    "视频参数_质量控制_进阶参数集",
    "视频参数_色彩管理_像素格式",
    "视频参数_色彩管理_像素格式预先转换",
    "视频参数_色彩管理_滤镜选择",
    "视频参数_色彩管理_矩阵系数",
    "视频参数_色彩管理_色域",
    "视频参数_色彩管理_传输特性",
    "视频参数_色彩管理_范围",
    "视频参数_色彩管理_色调映射算法",
    "视频参数_色彩管理_处理方式",
    "视频参数_色彩管理_启用调整亮度",
    "视频参数_色彩管理_亮度",
    "视频参数_色彩管理_启用调整对比度",
    "视频参数_色彩管理_对比度",
    "视频参数_色彩管理_启用调整饱和度",
    "视频参数_色彩管理_饱和度",
    "视频参数_色彩管理_启用调整伽马",
    "视频参数_色彩管理_伽马",
    "视频参数_视频帧服务器_使用AviSynth",
    "视频参数_视频帧服务器_avs脚本文件",
    "视频参数_视频帧服务器_使用VapourSynth",
    "视频参数_视频帧服务器_vpy脚本文件",
    "音频参数_编码器_代号",
    "音频参数_比特率",
    "音频参数_质量参数名",
    "音频参数_质量值",
    "音频参数_质量参数名2",
    "音频参数_质量值2",
    "音频参数_声道数",
    "音频参数_位深度",
    "音频参数_采样率",
    "音频参数_响度标准化_启用调整目标响度",
    "音频参数_响度标准化_目标响度",
    "音频参数_响度标准化_启用调整动态范围",
    "音频参数_响度标准化_动态范围",
    "音频参数_响度标准化_启用调整峰值电平",
    "音频参数_响度标准化_峰值电平",
    "滤镜排序系统",
    "自定义参数_视频滤镜",
    "自定义参数_音频滤镜",
    "自定义参数_视频参数",
    "自定义参数_音频参数",
    "自定义参数_开头参数",
    "自定义参数_之前参数",
    "自定义参数_之后参数",
    "自定义参数_最后参数",
    "自定义参数_完全自己写",
    "剪辑区间_方法",
    "剪辑区间_入点",
    "剪辑区间_出点",
    "剪辑区间_向前解码多久秒",
    "流控制_启用保留其他视频流",
    "流控制_将视频参数应用于指定流",
    "流控制_启用保留其他音频流",
    "流控制_将音频参数应用于指定流",
    "流控制_将字幕参数应用于指定流",
    "流控制_如何操作指定的字幕",
    "流控制_启用保留其他字幕流",
    "流控制_自动混流SRT",
    "流控制_自动混流ASS",
    "流控制_自动混流SSA",
    "流控制_自动混流的字幕转为MOVTEXT",
    "流控制_元数据选项",
    "流控制_章节选项",
    "流控制_附件选项",
    "元数据_要写入的信息",
    "章节_来源",
    "章节_文件路径",
    "附件_要写入的附件",
    "计算机名称",
    "输出位置",
    "输出位置_保留子文件夹结构起始点",
    "运行时使用输出位置",
];

/// 反序列化时把 3FUI 可能写出的 `null` 归一为字段默认值（字符串 → 空串、集合 → 空集合、
/// 嵌套对象 → 空对象），保证脏数据不会让整份预设读取失败。
fn deserialize_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// 3FUI `预设文件版本` 初始化器默认值（VB `= 6`）。
fn default_preset_file_version() -> i32 {
    6
}

/// 缺失或 `null` 的 `预设文件版本` 归一为 6（显式数值保持原样）。
fn deserialize_preset_file_version<'de, D>(deserializer: D) -> Result<i32, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Ok(Option::<i32>::deserialize(deserializer)?.unwrap_or_else(default_preset_file_version))
}

/// 生成 32 位小写十六进制实例 ID（等价 3FUI 的 `Guid.NewGuid().ToString("N")`）。
///
/// 不引入 uuid 依赖：用系统时间、进程号、原子计数与 `RandomState` 哈希拼出 128 位随机性。
pub fn new_instance_id() -> String {
    use crate::time::{SystemTime, UNIX_EPOCH};
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos() as u64)
        .unwrap_or(0);
    let pid = u64::from(crate::runtime::process_id());

    let seeds = [
        nanos ^ pid,
        counter.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ nanos.rotate_left(17),
    ];
    let mut id = String::with_capacity(32);
    for seed in seeds {
        let mut hasher = RandomState::new().build_hasher();
        hasher.write_u64(seed);
        id.push_str(&format!("{:016x}", hasher.finish()));
    }
    id
}

use serde::{Deserialize, Serialize};

// ---- 嵌套类（3FUI 6 个可序列化嵌套类中的 5 个 + 命令行生成 DTO） ----

/// 3FUI `超分数据单片结构`：超分直接面板或策略组中的一组超分参数。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SrPanel {
    /// 目标宽度。
    #[serde(
        rename = "目标宽度",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub target_width: String,
    /// 目标高度。
    #[serde(
        rename = "目标高度",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub target_height: String,
    /// 上采样算法。
    #[serde(
        rename = "上采样算法",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub upscale_algorithm: String,
    /// 下采样算法。
    #[serde(
        rename = "下采样算法",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub downscale_algorithm: String,
    /// 抗振铃强度。
    #[serde(
        rename = "抗振铃强度",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub antiringing_strength: String,
    /// 自定义着色器文件路径。
    #[serde(
        rename = "着色器文件路径",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub shader_path: String,
}

/// 3FUI `烧字幕专用颜色类型`：ASS 颜色（A=255、R/G/B=0 默认）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubtitleColor {
    /// 是否设置过颜色（未设置时使用默认样式）。
    #[serde(
        rename = "已设置",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub is_set: bool,
    /// Alpha（0..=255，默认 255 不透明）。
    #[serde(rename = "A", default, deserialize_with = "deserialize_null_default")]
    pub a: i32,
    /// 红色通道。
    #[serde(rename = "R", default, deserialize_with = "deserialize_null_default")]
    pub r: i32,
    /// 绿色通道。
    #[serde(rename = "G", default, deserialize_with = "deserialize_null_default")]
    pub g: i32,
    /// 蓝色通道。
    #[serde(rename = "B", default, deserialize_with = "deserialize_null_default")]
    pub b: i32,
}

impl Default for SubtitleColor {
    fn default() -> Self {
        Self {
            is_set: false,
            a: 255,
            r: 0,
            g: 0,
            b: 0,
        }
    }
}

/// 3FUI `滤镜排序单片结构`：滤镜排序系统中的一项。
///
/// 内置滤镜项的 `custom_filter_content` 是派生缓存（命令生成时按 `filter_identifier`
/// 重新构造），只有自定义滤镜项的内容才是唯一真相。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FilterOrderItem {
    /// 实例 ID（3FUI 用 Guid "N" 格式，32 位十六进制；缺失时自动生成）。
    #[serde(
        rename = "实例ID",
        default = "new_instance_id",
        deserialize_with = "deserialize_null_default"
    )]
    pub instance_id: String,
    /// 显示名称。
    #[serde(
        rename = "显示名称",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub display_name: String,
    /// 是否自定义滤镜。
    #[serde(
        rename = "是自定义滤镜",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub is_custom: bool,
    /// 是否允许在排序页直接编辑。
    #[serde(
        rename = "允许在排序页直接编辑",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub allow_edit: bool,
    /// 滤镜标识符。
    #[serde(
        rename = "滤镜标识符",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub filter_identifier: FilterIdentifier,
    /// 滤镜目标流类型。
    #[serde(
        rename = "滤镜目标流类型",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub target_stream_type: FilterStreamType,
    /// 自定义滤镜内容（自定义滤镜唯一真相；内置滤镜为派生缓存）。
    #[serde(
        rename = "自定义滤镜内容",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub custom_filter_content: String,
}

impl Default for FilterOrderItem {
    fn default() -> Self {
        Self {
            instance_id: new_instance_id(),
            display_name: String::new(),
            is_custom: false,
            allow_edit: false,
            filter_identifier: FilterIdentifier::Unset,
            target_stream_type: FilterStreamType::Unset,
            custom_filter_content: String::new(),
        }
    }
}

/// 3FUI `元数据单片结构`：要写入输出文件的一条元数据。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct MetadataItem {
    /// 字段名。
    #[serde(
        rename = "字段",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub field_name: String,
    /// 字段值。
    #[serde(rename = "值", default, deserialize_with = "deserialize_null_default")]
    pub value: String,
}

/// 3FUI `附件单片结构`：要附加到输出容器的附件（字体/封面/文本等）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct AttachmentItem {
    /// 附件类型。
    #[serde(
        rename = "类型",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub attachment_type: AttachmentType,
    /// 附件文件路径。
    #[serde(
        rename = "文件路径",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub file_path: String,
}

/// 3FUI `命令行生成结果`：命令生成器 DTO（不进入预设 JSON，队列缓存可复用）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct GeneratedStage {
    /// 阶段。
    #[serde(
        rename = "阶段",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub stage: CommandStage,
    /// 命令行显示文本（3FUI 逐字符兼容）。
    #[serde(
        rename = "命令行",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub command_line: String,
    /// 滤镜图（filter_complex 内容）。
    #[serde(
        rename = "滤镜图",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub filter_graph: String,
    /// 映射参数。
    #[serde(
        rename = "映射参数",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub mapping_params: String,
    /// 输出滤镜参数（-vf/-af）。
    #[serde(
        rename = "输出滤镜参数",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub output_filter_params: String,
    /// 是否需要媒体总时长（剪辑/二压用）。
    #[serde(
        rename = "需要媒体总时长",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub needs_media_duration: bool,
    /// 阶段说明（UI 展示用）。
    #[serde(
        rename = "说明",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub description: String,
}

// ---- 根结构：191 个根属性 ----

/// 3FUI `预设数据_v6` 的 Rust 映射（191 个根属性，字段名英文 snake_case）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PresetV6 {
    #[serde(
        rename = "预设备注",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub preset_note: String,

    #[serde(
        rename = "预设文件版本",
        default = "default_preset_file_version",
        deserialize_with = "deserialize_preset_file_version"
    )]
    pub preset_file_version: i32,

    /// 运行时 UI 状态（3FUI `JsonIgnore`，不持久化）。
    #[serde(skip)]
    pub extra_save_output_location: bool,

    #[serde(
        rename = "输出容器",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub output_container: String,

    #[serde(
        rename = "输出_输出文件参数使用方法",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub output_file_param_usage: OutputFileParamUsage,

    #[serde(
        rename = "输出_MP4索引前置",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub output_mp4_faststart: bool,

    #[serde(
        rename = "输出目录",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub output_dir: String,

    #[serde(
        rename = "输出_自动命名选项",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub auto_naming_option: AutoNamingOption,

    #[serde(
        rename = "输出命名_开头文本",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub naming_prefix_text: String,

    #[serde(
        rename = "输出命名_替代文本",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub naming_replacement_text: String,

    #[serde(
        rename = "输出命名_结尾文本",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub naming_suffix_text: String,

    #[serde(
        rename = "输出命名_保留创建时间",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub naming_keep_creation_time: bool,

    #[serde(
        rename = "输出命名_保留修改时间",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub naming_keep_modification_time: bool,

    #[serde(
        rename = "输出命名_保留访问时间",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub naming_keep_access_time: bool,

    #[serde(
        rename = "解码参数_解码器",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub decode_decoder: String,

    #[serde(
        rename = "解码参数_CPU解码线程数",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub decode_cpu_threads: String,

    #[serde(
        rename = "解码参数_解码数据格式",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub decode_data_format: String,

    #[serde(
        rename = "解码参数_指定硬件的参数名",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub decode_hw_param_name: String,

    #[serde(
        rename = "解码参数_指定硬件的参数",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub decode_hw_param_value: String,

    /// 分段编码时长（分钟；0 = 关闭；合法选项见 `segment::MINUTE_OPTIONS`）。
    #[serde(
        rename = "视频参数_分段分钟",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_segment_minutes: i32,

    /// 分段输入最低时长要求（分钟；0 = 任何长度；合法选项见 `segment::MIN_INPUT_OPTIONS`）。
    #[serde(
        rename = "视频参数_分段最低分钟",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_segment_min_minutes: i32,

    #[serde(
        rename = "视频参数_编码器_类型",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_encoder_type: VideoEncoderType,

    #[serde(
        rename = "视频参数_编码器_分类名称",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_encoder_category: String,

    #[serde(
        rename = "视频参数_编码器_具体编码",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_encoder_codec: String,

    #[serde(
        rename = "视频参数_编码器_图片编码器质量值",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_encoder_image_quality: String,

    #[serde(
        rename = "视频参数_编码器_编码预设",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_encoder_preset: String,

    #[serde(
        rename = "视频参数_编码器_配置文件",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_encoder_profile: String,

    #[serde(
        rename = "视频参数_编码器_场景优化",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_encoder_tune: String,

    #[serde(
        rename = "视频参数_编码器_gpu",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_encoder_gpu: String,

    #[serde(
        rename = "视频参数_编码器_threads",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_encoder_threads: String,

    #[serde(
        rename = "视频参数_分辨率",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_resolution: String,

    #[serde(
        rename = "视频参数_分辨率自动计算_宽度",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_resolution_auto_width: String,

    #[serde(
        rename = "视频参数_分辨率自动计算_高度",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_resolution_auto_height: String,

    #[serde(
        rename = "视频参数_分辨率自动计算_缩放滤镜",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_resolution_auto_scale_filter: String,

    #[serde(
        rename = "视频参数_分辨率自动计算_缩放算法",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_resolution_auto_scale_algorithm: String,

    #[serde(
        rename = "视频参数_分辨率_裁剪滤镜参数",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_resolution_crop_params: String,

    #[serde(
        rename = "视频参数_帧速率",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_frame_rate: String,

    #[serde(
        rename = "视频参数_帧速率模式",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_frame_rate_mode: String,

    #[serde(
        rename = "视频参数_抽帧_max",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_mpdecimate_max: String,

    #[serde(
        rename = "视频参数_抽帧_keep",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_mpdecimate_keep: String,

    #[serde(
        rename = "视频参数_抽帧_hi",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_mpdecimate_hi: String,

    #[serde(
        rename = "视频参数_抽帧_lo",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_mpdecimate_lo: String,

    #[serde(
        rename = "视频参数_抽帧_frac",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_mpdecimate_frac: String,

    #[serde(
        rename = "视频参数_插帧_目标帧率",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_interp_target_fps: String,

    #[serde(
        rename = "视频参数_插帧_插帧模式",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_interp_mode: String,

    #[serde(
        rename = "视频参数_插帧_运动估计模式",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_interp_me_mode: String,

    #[serde(
        rename = "视频参数_插帧_运动估计算法",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_interp_me_algorithm: String,

    #[serde(
        rename = "视频参数_插帧_运动补偿模式",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_interp_mc_mode: String,

    #[serde(
        rename = "视频参数_插帧_可变块大小的运动补偿",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_interp_variable_block: bool,

    #[serde(
        rename = "视频参数_插帧_块大小",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_interp_block_size: String,

    #[serde(
        rename = "视频参数_插帧_搜索范围",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_interp_search_range: String,

    #[serde(
        rename = "视频参数_插帧_场景变化检测强度",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_interp_scene_change_strength: String,

    #[serde(
        rename = "视频参数_NV_FRUC_目标帧率",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_nv_fruc_target_fps: String,

    #[serde(
        rename = "视频参数_NV_FRUC_质量和速度",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_nv_fruc_quality_speed: String,

    #[serde(
        rename = "视频参数_NV_FRUC_网格大小",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_nv_fruc_grid_size: String,

    #[serde(
        rename = "视频参数_动态模糊_连续混合帧数",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_tmix_frames: String,

    #[serde(
        rename = "视频参数_动态模糊_每帧权重",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_tmix_weights: String,

    #[serde(
        rename = "视频参数_动态模糊_输出缩放系数",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_tmix_scale: String,

    #[serde(
        rename = "视频参数_动态模糊_处理颜色平面",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_tmix_planes: String,

    #[serde(
        rename = "视频参数_超分_直接面板",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_sr_direct_panel: SrPanel,

    #[serde(
        rename = "视频参数_超分_滤镜叠加策略组",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_sr_strategy_group: Vec<SrPanel>,

    #[serde(
        rename = "视频参数_降噪_方式",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_denoise_method: DenoiseMethod,

    #[serde(
        rename = "视频参数_降噪_参数1",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_denoise_param1: String,

    #[serde(
        rename = "视频参数_降噪_参数2",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_denoise_param2: String,

    #[serde(
        rename = "视频参数_降噪_参数3",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_denoise_param3: String,

    #[serde(
        rename = "视频参数_降噪_参数4",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_denoise_param4: String,

    #[serde(
        rename = "视频参数_锐化_方式",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_sharpen_method: SharpenMethod,

    #[serde(
        rename = "视频参数_锐化_参数1",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_sharpen_param1: String,

    #[serde(
        rename = "视频参数_锐化_参数2",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_sharpen_param2: String,

    #[serde(
        rename = "视频参数_锐化_参数3",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_sharpen_param3: String,

    #[serde(
        rename = "视频参数_胶片颗粒_方式",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_film_grain_method: FilmGrainMethod,

    #[serde(
        rename = "视频参数_胶片颗粒_参数1",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_film_grain_param1: String,

    #[serde(
        rename = "视频参数_胶片颗粒_参数2",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_film_grain_param2: String,

    #[serde(
        rename = "视频参数_胶片颗粒_参数3",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_film_grain_param3: String,

    #[serde(
        rename = "视频参数_胶片颗粒_参数4",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_film_grain_param4: String,

    #[serde(
        rename = "视频参数_平滑断层_方式",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_deband_method: DebandMethod,

    #[serde(
        rename = "视频参数_平滑断层_参数1",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_deband_param1: String,

    #[serde(
        rename = "视频参数_平滑断层_参数2",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_deband_param2: String,

    #[serde(
        rename = "视频参数_平滑断层_参数3",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_deband_param3: String,

    #[serde(
        rename = "视频参数_平滑断层_参数4",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_deband_param4: String,

    #[serde(
        rename = "视频参数_处理扫描方式",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_scan_method: ScanMethod,

    #[serde(
        rename = "视频参数_画面翻转_角度翻转",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_flip_rotation: FlipRotation,

    #[serde(
        rename = "视频参数_画面翻转_镜像翻转",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_flip_mirror: FlipMirror,

    #[serde(
        rename = "视频参数_烧录字幕_滤镜选择",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_burn_filter: SubtitleBurnFilter,

    #[serde(
        rename = "视频参数_烧录字幕_字幕来源是外部文件",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_source: SubtitleSource,

    #[serde(
        rename = "视频参数_烧录字幕_字幕格式优先级",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_format_priority: Vec<SubtitleFormat>,

    #[serde(
        rename = "视频参数_烧录字幕_外部字幕文件名",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_external_file_name: String,

    #[serde(
        rename = "视频参数_烧录字幕_外部字幕文件夹位置",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_external_folder: String,

    #[serde(
        rename = "视频参数_烧录字幕_指定内嵌的流",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_embedded_stream: String,

    #[serde(
        rename = "视频参数_烧录字幕_基本样式_名称",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_style_name: String,

    #[serde(
        rename = "视频参数_烧录字幕_基本样式_大小",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_style_size: f64,

    #[serde(
        rename = "视频参数_烧录字幕_基本样式_粗体",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_style_bold: bool,

    #[serde(
        rename = "视频参数_烧录字幕_基本样式_斜体",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_style_italic: bool,

    #[serde(
        rename = "视频参数_烧录字幕_基本样式_下划线",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_style_underline: bool,

    #[serde(
        rename = "视频参数_烧录字幕_基本样式_删除线",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_style_strikeout: bool,

    #[serde(
        rename = "视频参数_烧录字幕_边框样式",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_border_style: SubtitleBorderStyle,

    #[serde(
        rename = "视频参数_烧录字幕_描边宽度",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_outline_width: String,

    #[serde(
        rename = "视频参数_烧录字幕_阴影距离",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_shadow_distance: String,

    #[serde(
        rename = "视频参数_烧录字幕_主要颜色",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_primary_color: SubtitleColor,

    #[serde(
        rename = "视频参数_烧录字幕_次要颜色",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_secondary_color: SubtitleColor,

    #[serde(
        rename = "视频参数_烧录字幕_描边颜色",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_outline_color: SubtitleColor,

    #[serde(
        rename = "视频参数_烧录字幕_背景颜色",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_background_color: SubtitleColor,

    #[serde(
        rename = "视频参数_烧录字幕_字体文件夹",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_fonts_dir: String,

    #[serde(
        rename = "视频参数_烧录字幕_对齐方位",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_alignment: SubtitleAlignment,

    #[serde(
        rename = "视频参数_烧录字幕_垂直边距",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_margin_vertical: String,

    #[serde(
        rename = "视频参数_烧录字幕_左边距",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_margin_left: String,

    #[serde(
        rename = "视频参数_烧录字幕_右边距",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_margin_right: String,

    #[serde(
        rename = "视频参数_烧录字幕_字距",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_spacing: String,

    #[serde(
        rename = "视频参数_烧录字幕_行距",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_line_spacing: String,

    #[serde(
        rename = "视频参数_烧录字幕_补充样式",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_extra_style: String,

    #[serde(
        rename = "视频参数_烧录字幕_自己写滤镜取代所有设置",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub subtitle_custom_filter: String,

    #[serde(
        rename = "视频参数_比特率_控制方式",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_quality_control_mode: QualityControlMode,

    #[serde(
        rename = "视频参数_质量控制_参数名",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_quality_param_name: String,

    #[serde(
        rename = "视频参数_质量控制_值",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_quality_value: String,

    #[serde(
        rename = "视频参数_比特率_基础",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_bitrate_base: String,

    #[serde(
        rename = "视频参数_比特率_最低值",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_bitrate_min: String,

    #[serde(
        rename = "视频参数_比特率_最高值",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_bitrate_max: String,

    #[serde(
        rename = "视频参数_比特率_缓冲区",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_bitrate_buffer: String,

    #[serde(
        rename = "视频参数_质量控制_进阶参数集",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub video_quality_advanced_params: String,

    #[serde(
        rename = "视频参数_色彩管理_像素格式",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub color_pixel_format: String,

    #[serde(
        rename = "视频参数_色彩管理_像素格式预先转换",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub color_pixel_format_preconvert: String,

    #[serde(
        rename = "视频参数_色彩管理_滤镜选择",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub color_filter_choice: String,

    #[serde(
        rename = "视频参数_色彩管理_矩阵系数",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub color_matrix: String,

    #[serde(
        rename = "视频参数_色彩管理_色域",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub color_primaries: String,

    #[serde(
        rename = "视频参数_色彩管理_传输特性",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub color_transfer: String,

    #[serde(
        rename = "视频参数_色彩管理_范围",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub color_range: String,

    #[serde(
        rename = "视频参数_色彩管理_色调映射算法",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub color_tonemap_algorithm: String,

    #[serde(
        rename = "视频参数_色彩管理_处理方式",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub color_process_mode: String,

    #[serde(
        rename = "视频参数_色彩管理_启用调整亮度",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub color_adjust_brightness_enabled: bool,

    #[serde(
        rename = "视频参数_色彩管理_亮度",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub color_brightness: String,

    #[serde(
        rename = "视频参数_色彩管理_启用调整对比度",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub color_adjust_contrast_enabled: bool,

    #[serde(
        rename = "视频参数_色彩管理_对比度",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub color_contrast: String,

    #[serde(
        rename = "视频参数_色彩管理_启用调整饱和度",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub color_adjust_saturation_enabled: bool,

    #[serde(
        rename = "视频参数_色彩管理_饱和度",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub color_saturation: String,

    #[serde(
        rename = "视频参数_色彩管理_启用调整伽马",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub color_adjust_gamma_enabled: bool,

    #[serde(
        rename = "视频参数_色彩管理_伽马",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub color_gamma: String,

    #[serde(
        rename = "视频参数_视频帧服务器_使用AviSynth",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub frameserver_use_avisynth: bool,

    #[serde(
        rename = "视频参数_视频帧服务器_avs脚本文件",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub frameserver_avs_script: String,

    #[serde(
        rename = "视频参数_视频帧服务器_使用VapourSynth",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub frameserver_use_vapoursynth: bool,

    #[serde(
        rename = "视频参数_视频帧服务器_vpy脚本文件",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub frameserver_vpy_script: String,

    #[serde(
        rename = "音频参数_编码器_代号",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub audio_encoder_id: String,

    #[serde(
        rename = "音频参数_比特率",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub audio_bitrate: String,

    #[serde(
        rename = "音频参数_质量参数名",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub audio_quality_param_name: String,

    #[serde(
        rename = "音频参数_质量值",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub audio_quality_value: String,

    #[serde(
        rename = "音频参数_质量参数名2",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub audio_quality_param_name2: String,

    #[serde(
        rename = "音频参数_质量值2",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub audio_quality_value2: String,

    #[serde(
        rename = "音频参数_声道数",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub audio_channels: String,

    #[serde(
        rename = "音频参数_位深度",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub audio_bit_depth: String,

    #[serde(
        rename = "音频参数_采样率",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub audio_sample_rate: String,

    #[serde(
        rename = "音频参数_响度标准化_启用调整目标响度",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub loudnorm_target_enabled: bool,

    #[serde(
        rename = "音频参数_响度标准化_目标响度",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub loudnorm_target: String,

    #[serde(
        rename = "音频参数_响度标准化_启用调整动态范围",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub loudnorm_range_enabled: bool,

    #[serde(
        rename = "音频参数_响度标准化_动态范围",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub loudnorm_range: String,

    #[serde(
        rename = "音频参数_响度标准化_启用调整峰值电平",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub loudnorm_peak_enabled: bool,

    #[serde(
        rename = "音频参数_响度标准化_峰值电平",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub loudnorm_peak: String,

    #[serde(
        rename = "滤镜排序系统",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub filter_order: Vec<FilterOrderItem>,

    #[serde(
        rename = "自定义参数_视频滤镜",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub custom_video_filters: String,

    #[serde(
        rename = "自定义参数_音频滤镜",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub custom_audio_filters: String,

    #[serde(
        rename = "自定义参数_视频参数",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub custom_video_params: String,

    #[serde(
        rename = "自定义参数_音频参数",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub custom_audio_params: String,

    #[serde(
        rename = "自定义参数_开头参数",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub custom_leading_params: String,

    #[serde(
        rename = "自定义参数_之前参数",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub custom_before_input_params: String,

    #[serde(
        rename = "自定义参数_之后参数",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub custom_after_params: String,

    #[serde(
        rename = "自定义参数_最后参数",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub custom_trailing_params: String,

    #[serde(
        rename = "自定义参数_完全自己写",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub custom_full_command: String,

    #[serde(
        rename = "剪辑区间_方法",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub clip_method: EditMethod,

    #[serde(
        rename = "剪辑区间_入点",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub clip_start: String,

    #[serde(
        rename = "剪辑区间_出点",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub clip_end: String,

    #[serde(
        rename = "剪辑区间_向前解码多久秒",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub clip_decode_seconds: String,

    #[serde(
        rename = "流控制_启用保留其他视频流",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub stream_keep_other_video: bool,

    #[serde(
        rename = "流控制_将视频参数应用于指定流",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub stream_video_map: Vec<String>,

    #[serde(
        rename = "流控制_启用保留其他音频流",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub stream_keep_other_audio: bool,

    #[serde(
        rename = "流控制_将音频参数应用于指定流",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub stream_audio_map: Vec<String>,

    #[serde(
        rename = "流控制_将字幕参数应用于指定流",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub stream_subtitle_map: Vec<String>,

    #[serde(
        rename = "流控制_如何操作指定的字幕",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub stream_subtitle_operation: SubtitleOperation,

    #[serde(
        rename = "流控制_启用保留其他字幕流",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub stream_keep_other_subtitle: bool,

    #[serde(
        rename = "流控制_自动混流SRT",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub stream_auto_mux_srt: bool,

    #[serde(
        rename = "流控制_自动混流ASS",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub stream_auto_mux_ass: bool,

    #[serde(
        rename = "流控制_自动混流SSA",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub stream_auto_mux_ssa: bool,

    #[serde(
        rename = "流控制_自动混流的字幕转为MOVTEXT",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub stream_auto_mux_to_movtext: bool,

    #[serde(
        rename = "流控制_元数据选项",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub metadata_option: MetadataOption,

    #[serde(
        rename = "流控制_章节选项",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub chapter_option: ChapterOption,

    #[serde(
        rename = "流控制_附件选项",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub attachment_option: AttachmentOption,

    #[serde(
        rename = "元数据_要写入的信息",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub metadata_items: Vec<MetadataItem>,

    #[serde(
        rename = "章节_来源",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub chapter_source: ChapterSource,

    #[serde(
        rename = "章节_文件路径",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub chapter_file_path: String,

    #[serde(
        rename = "附件_要写入的附件",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub attachment_items: Vec<AttachmentItem>,

    #[serde(
        rename = "计算机名称",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub machine_name: String,

    #[serde(
        rename = "输出位置",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub output_location: String,

    #[serde(
        rename = "输出位置_保留子文件夹结构起始点",
        default,
        deserialize_with = "deserialize_null_default"
    )]
    pub output_location_structure_root: String,

    /// 运行时 UI 状态（3FUI `JsonIgnore`，不持久化）。
    #[serde(skip)]
    pub runtime_use_output_location: bool,

    /// 3FUI 中未知/未来新增的字段（3FUI .NET 会忽略；Rust 保留以便回写）。
    #[serde(flatten)]
    pub extra: std::collections::BTreeMap<String, serde_json::Value>,
}

impl Default for PresetV6 {
    fn default() -> Self {
        Self {
            preset_note: String::new(),
            preset_file_version: 6,
            extra_save_output_location: false,
            output_container: String::new(),
            output_file_param_usage: OutputFileParamUsage::Normal,
            output_mp4_faststart: false,
            output_dir: String::new(),
            auto_naming_option: AutoNamingOption::AppendIncrementTimestamp,
            naming_prefix_text: String::new(),
            naming_replacement_text: String::new(),
            naming_suffix_text: String::new(),
            naming_keep_creation_time: false,
            naming_keep_modification_time: false,
            naming_keep_access_time: false,
            decode_decoder: String::new(),
            decode_cpu_threads: String::new(),
            decode_data_format: String::new(),
            decode_hw_param_name: String::new(),
            decode_hw_param_value: String::new(),
            video_segment_minutes: 0,
            video_segment_min_minutes: 0,
            video_encoder_type: VideoEncoderType::NotSelected,
            video_encoder_category: String::new(),
            video_encoder_codec: String::new(),
            video_encoder_image_quality: String::new(),
            video_encoder_preset: String::new(),
            video_encoder_profile: String::new(),
            video_encoder_tune: String::new(),
            video_encoder_gpu: String::new(),
            video_encoder_threads: String::new(),
            video_resolution: String::new(),
            video_resolution_auto_width: String::new(),
            video_resolution_auto_height: String::new(),
            video_resolution_auto_scale_filter: String::new(),
            video_resolution_auto_scale_algorithm: String::new(),
            video_resolution_crop_params: String::new(),
            video_frame_rate: String::new(),
            video_frame_rate_mode: String::new(),
            video_mpdecimate_max: String::new(),
            video_mpdecimate_keep: String::new(),
            video_mpdecimate_hi: String::new(),
            video_mpdecimate_lo: String::new(),
            video_mpdecimate_frac: String::new(),
            video_interp_target_fps: String::new(),
            video_interp_mode: String::new(),
            video_interp_me_mode: String::new(),
            video_interp_me_algorithm: String::new(),
            video_interp_mc_mode: String::new(),
            video_interp_variable_block: false,
            video_interp_block_size: String::new(),
            video_interp_search_range: String::new(),
            video_interp_scene_change_strength: String::new(),
            video_nv_fruc_target_fps: String::new(),
            video_nv_fruc_quality_speed: String::new(),
            video_nv_fruc_grid_size: String::new(),
            video_tmix_frames: String::new(),
            video_tmix_weights: String::new(),
            video_tmix_scale: String::new(),
            video_tmix_planes: String::new(),
            video_sr_direct_panel: SrPanel::default(),
            video_sr_strategy_group: Vec::new(),
            video_denoise_method: DenoiseMethod::NotSelected,
            video_denoise_param1: String::new(),
            video_denoise_param2: String::new(),
            video_denoise_param3: String::new(),
            video_denoise_param4: String::new(),
            video_sharpen_method: SharpenMethod::NotSelected,
            video_sharpen_param1: String::new(),
            video_sharpen_param2: String::new(),
            video_sharpen_param3: String::new(),
            video_film_grain_method: FilmGrainMethod::NotSelected,
            video_film_grain_param1: String::new(),
            video_film_grain_param2: String::new(),
            video_film_grain_param3: String::new(),
            video_film_grain_param4: String::new(),
            video_deband_method: DebandMethod::NotSelected,
            video_deband_param1: String::new(),
            video_deband_param2: String::new(),
            video_deband_param3: String::new(),
            video_deband_param4: String::new(),
            video_scan_method: ScanMethod::NotSelected,
            video_flip_rotation: FlipRotation::NotSelected,
            video_flip_mirror: FlipMirror::NotSelected,
            subtitle_burn_filter: SubtitleBurnFilter::NotSelected,
            subtitle_source: SubtitleSource::NotSelected,
            subtitle_format_priority: Vec::new(),
            subtitle_external_file_name: String::new(),
            subtitle_external_folder: String::new(),
            subtitle_embedded_stream: String::new(),
            subtitle_style_name: String::new(),
            subtitle_style_size: 0.0,
            subtitle_style_bold: false,
            subtitle_style_italic: false,
            subtitle_style_underline: false,
            subtitle_style_strikeout: false,
            subtitle_border_style: SubtitleBorderStyle::NotSelected,
            subtitle_outline_width: String::new(),
            subtitle_shadow_distance: String::new(),
            subtitle_primary_color: SubtitleColor::default(),
            subtitle_secondary_color: SubtitleColor::default(),
            subtitle_outline_color: SubtitleColor::default(),
            subtitle_background_color: SubtitleColor::default(),
            subtitle_fonts_dir: String::new(),
            subtitle_alignment: SubtitleAlignment::NotSelected,
            subtitle_margin_vertical: String::new(),
            subtitle_margin_left: String::new(),
            subtitle_margin_right: String::new(),
            subtitle_spacing: String::new(),
            subtitle_line_spacing: String::new(),
            subtitle_extra_style: String::new(),
            subtitle_custom_filter: String::new(),
            video_quality_control_mode: QualityControlMode::NotSelected,
            video_quality_param_name: String::new(),
            video_quality_value: String::new(),
            video_bitrate_base: String::new(),
            video_bitrate_min: String::new(),
            video_bitrate_max: String::new(),
            video_bitrate_buffer: String::new(),
            video_quality_advanced_params: String::new(),
            color_pixel_format: String::new(),
            color_pixel_format_preconvert: String::new(),
            color_filter_choice: String::new(),
            color_matrix: String::new(),
            color_primaries: String::new(),
            color_transfer: String::new(),
            color_range: String::new(),
            color_tonemap_algorithm: String::new(),
            color_process_mode: String::new(),
            color_adjust_brightness_enabled: false,
            color_brightness: String::new(),
            color_adjust_contrast_enabled: false,
            color_contrast: String::new(),
            color_adjust_saturation_enabled: false,
            color_saturation: String::new(),
            color_adjust_gamma_enabled: false,
            color_gamma: String::new(),
            frameserver_use_avisynth: false,
            frameserver_avs_script: String::new(),
            frameserver_use_vapoursynth: false,
            frameserver_vpy_script: String::new(),
            audio_encoder_id: String::new(),
            audio_bitrate: String::new(),
            audio_quality_param_name: String::new(),
            audio_quality_value: String::new(),
            audio_quality_param_name2: String::new(),
            audio_quality_value2: String::new(),
            audio_channels: String::new(),
            audio_bit_depth: String::new(),
            audio_sample_rate: String::new(),
            loudnorm_target_enabled: false,
            loudnorm_target: String::new(),
            loudnorm_range_enabled: false,
            loudnorm_range: String::new(),
            loudnorm_peak_enabled: false,
            loudnorm_peak: String::new(),
            filter_order: Vec::new(),
            custom_video_filters: String::new(),
            custom_audio_filters: String::new(),
            custom_video_params: String::new(),
            custom_audio_params: String::new(),
            custom_leading_params: String::new(),
            custom_before_input_params: String::new(),
            custom_after_params: String::new(),
            custom_trailing_params: String::new(),
            custom_full_command: String::new(),
            clip_method: EditMethod::UnknownMethod,
            clip_start: String::new(),
            clip_end: String::new(),
            clip_decode_seconds: String::new(),
            stream_keep_other_video: false,
            stream_video_map: Vec::new(),
            stream_keep_other_audio: false,
            stream_audio_map: Vec::new(),
            stream_subtitle_map: Vec::new(),
            stream_subtitle_operation: SubtitleOperation::NotSelected,
            stream_keep_other_subtitle: false,
            stream_auto_mux_srt: false,
            stream_auto_mux_ass: false,
            stream_auto_mux_ssa: false,
            stream_auto_mux_to_movtext: false,
            metadata_option: MetadataOption::NotSelected,
            chapter_option: ChapterOption::NotSelected,
            attachment_option: AttachmentOption::NotSelected,
            metadata_items: Vec::new(),
            chapter_source: ChapterSource::NotSelected,
            chapter_file_path: String::new(),
            attachment_items: Vec::new(),
            machine_name: String::new(),
            output_location: String::new(),
            output_location_structure_root: String::new(),
            runtime_use_output_location: false,
            extra: std::collections::BTreeMap::new(),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 测试里逐个设置字段更直观

    use super::*;

    #[test]
    fn defaults_match_3fui() {
        let preset = PresetV6::default();
        // 自动命名默认「附加_递增时间戳」（VB 初始化器，不是枚举第一个值）
        assert_eq!(
            preset.auto_naming_option,
            AutoNamingOption::AppendIncrementTimestamp
        );
        assert_eq!(preset.auto_naming_option.as_i32(), 1);
        // 预设文件版本默认 6
        assert_eq!(preset.preset_file_version, 6);
        // 颜色默认 A=255、R/G/B=0、未设置
        for color in [
            &preset.subtitle_primary_color,
            &preset.subtitle_secondary_color,
            &preset.subtitle_outline_color,
            &preset.subtitle_background_color,
        ] {
            assert_eq!(color.a, 255);
            assert_eq!((color.r, color.g, color.b), (0, 0, 0));
            assert!(!color.is_set);
        }
        // 字符串空、数组空、布尔 false
        assert!(preset.preset_note.is_empty());
        assert!(preset.output_container.is_empty());
        assert!(preset.filter_order.is_empty());
        assert!(preset.metadata_items.is_empty());
        assert!(preset.attachment_items.is_empty());
        assert!(preset.stream_video_map.is_empty());
        assert!(preset.subtitle_format_priority.is_empty());
        assert!(preset.extra.is_empty());
        assert!(!preset.extra_save_output_location);
        assert!(!preset.runtime_use_output_location);
        // 分段编码默认关闭（两字段默认 0）。
        assert_eq!(preset.video_segment_minutes, 0);
        assert_eq!(preset.video_segment_min_minutes, 0);
        // 枚举默认值
        assert_eq!(preset.output_file_param_usage, OutputFileParamUsage::Normal);
        assert_eq!(preset.video_encoder_type, VideoEncoderType::NotSelected);
        assert_eq!(
            preset.video_quality_control_mode,
            QualityControlMode::NotSelected
        );
        assert_eq!(preset.clip_method, EditMethod::UnknownMethod);
        assert_eq!(preset.subtitle_alignment, SubtitleAlignment::NotSelected);
    }

    #[test]
    fn default_serializes_189_persisted_keys() {
        let value = serde_json::to_value(PresetV6::default()).expect("序列化默认预设");
        let object = value.as_object().expect("预设根应为 JSON 对象");
        assert_eq!(
            object.len(),
            189,
            "3FUI 有 189 个持久化根字段（191 个根属性 - 2 个 JsonIgnore）"
        );
        for key in PRESET_FIELD_KEYS {
            let persisted = key != "额外保存输出位置" && key != "运行时使用输出位置";
            assert_eq!(
                object.contains_key(key),
                persisted,
                "字段 {key} 的序列化状态不符合 3FUI（应有={persisted}）"
            );
        }
        // 所有字段都写出（含默认值），符合 3FUI WriteIndented + 默认写出的行为
        assert_eq!(object.get("预设文件版本"), Some(&serde_json::json!(6)));
        assert_eq!(
            object.get("输出_自动命名选项"),
            Some(&serde_json::json!("附加_递增时间戳"))
        );
    }

    #[test]
    fn unknown_fields_are_preserved_in_extra() {
        let json = r#"{
            "预设备注": "测试",
            "未来新增字段": {"嵌套": [1, 2, 3]},
            "另一个未知": "未知值"
        }"#;
        let preset: PresetV6 = serde_json::from_str(json).expect("容忍未知字段");
        assert_eq!(preset.preset_note, "测试");
        assert_eq!(preset.extra.len(), 2);
        assert_eq!(
            preset.extra.get("未来新增字段"),
            Some(&serde_json::json!({"嵌套": [1, 2, 3]}))
        );
        // 回写保留未知字段
        let value = serde_json::to_value(&preset).expect("序列化");
        assert_eq!(value.get("另一个未知"), Some(&serde_json::json!("未知值")));
        assert_eq!(value.as_object().expect("对象").len(), 189 + 2);
    }

    #[test]
    fn segment_fields_default_zero_and_serialize_before_encoder_type() {
        let preset = PresetV6::default();
        assert_eq!(preset.video_segment_minutes, 0);
        assert_eq!(preset.video_segment_min_minutes, 0);
        assert_eq!(preset.preset_file_version, 6);

        let text = serde_json::to_string(&preset).expect("序列化默认预设");
        let minutes = text
            .find("\"视频参数_分段分钟\"")
            .expect("序列化应始终写出分段分钟（含默认 0）");
        let min_minutes = text
            .find("\"视频参数_分段最低分钟\"")
            .expect("序列化应始终写出分段最低分钟（含默认 0）");
        let encoder_type = text
            .find("\"视频参数_编码器_类型\"")
            .expect("序列化应写出编码器类型");
        assert!(
            minutes < min_minutes && min_minutes < encoder_type,
            "两分段字段应位于视频编码器类型之前：{minutes} {min_minutes} {encoder_type}"
        );
        let value: serde_json::Value = serde_json::from_str(&text).expect("JSON");
        assert_eq!(value["视频参数_分段分钟"], 0);
        assert_eq!(value["视频参数_分段最低分钟"], 0);
    }

    #[test]
    fn legacy_json_without_segment_fields_defaults_to_zero() {
        let preset: PresetV6 =
            serde_json::from_str(r#"{"预设备注":"旧预设","视频参数_编码器_具体编码":"libx264"}"#)
                .expect("缺少分段字段的旧预设应可读取");
        assert_eq!(preset.video_segment_minutes, 0);
        assert_eq!(preset.video_segment_min_minutes, 0);
        let mut normalized = preset.clone();
        crate::preset::normalize::normalize(&mut normalized);
        assert_eq!(normalized.video_segment_minutes, 0);
        assert_eq!(normalized.video_segment_min_minutes, 0);
        let value = serde_json::to_value(&preset).expect("序列化");
        assert_eq!(value["视频参数_分段分钟"], 0);
        assert_eq!(value["视频参数_分段最低分钟"], 0);
        assert_eq!(
            preset.preset_file_version, 6,
            "缺失版本号的旧预设保持 3FUI 默认版本 6"
        );
    }

    #[test]
    fn preset_file_version_defaults_to_six_when_missing_or_null() {
        let missing: PresetV6 = serde_json::from_str("{}").expect("空对象");
        assert_eq!(missing.preset_file_version, 6);
        let null: PresetV6 = serde_json::from_str(r#"{"预设文件版本":null}"#).expect("null 版本");
        assert_eq!(null.preset_file_version, 6);
        let explicit: PresetV6 =
            serde_json::from_str(r#"{"预设文件版本":5}"#).expect("显式版本保留");
        assert_eq!(explicit.preset_file_version, 5);
    }

    #[test]
    fn segment_fields_null_defaults_to_zero_and_invalid_values_are_preserved() {
        let nulls: PresetV6 =
            serde_json::from_str(r#"{"视频参数_分段分钟":null,"视频参数_分段最低分钟":null}"#)
                .expect("null 归一为 0");
        assert_eq!(nulls.video_segment_minutes, 0);
        assert_eq!(nulls.video_segment_min_minutes, 0);

        let invalid: PresetV6 =
            serde_json::from_str(r#"{"视频参数_分段分钟":4,"视频参数_分段最低分钟":15}"#)
                .expect("非法选项值保留");
        assert_eq!(invalid.video_segment_minutes, 4);
        assert_eq!(invalid.video_segment_min_minutes, 15);

        let negative: PresetV6 =
            serde_json::from_str(r#"{"视频参数_分段分钟":-1,"视频参数_分段最低分钟":7}"#)
                .expect("非法负值保留");
        assert_eq!(negative.video_segment_minutes, -1);
        assert_eq!(negative.video_segment_min_minutes, 7);

        // normalize 不修改这两个值。
        for mut preset in [invalid.clone(), negative.clone()] {
            let before = (
                preset.video_segment_minutes,
                preset.video_segment_min_minutes,
            );
            crate::preset::normalize::normalize(&mut preset);
            assert_eq!(
                (
                    preset.video_segment_minutes,
                    preset.video_segment_min_minutes
                ),
                before,
                "normalize 不得修正非法分段字段"
            );
        }

        // round-trip 保留非法值。
        let exported = serde_json::to_string(&invalid).expect("序列化");
        let back: PresetV6 = serde_json::from_str(&exported).expect("再读取");
        assert_eq!(back.video_segment_minutes, 4);
        assert_eq!(back.video_segment_min_minutes, 15);
    }

    #[test]
    fn segment_fields_roundtrip_with_extra_unknown_fields() {
        let json = r#"{
            "视频参数_分段分钟": 10,
            "视频参数_分段最低分钟": 20,
            "未知分段相关字段": {"保留": true}
        }"#;
        let preset: PresetV6 = serde_json::from_str(json).expect("读取");
        assert_eq!(preset.extra.len(), 1);
        let exported = serde_json::to_string(&preset).expect("序列化");
        let value: serde_json::Value = serde_json::from_str(&exported).expect("JSON");
        assert_eq!(value["视频参数_分段分钟"], 10);
        assert_eq!(value["视频参数_分段最低分钟"], 20);
        assert_eq!(value["未知分段相关字段"], serde_json::json!({"保留": true}));
        let back: PresetV6 = serde_json::from_str(&exported).expect("再读取");
        assert_eq!(back.video_segment_minutes, 10);
        assert_eq!(back.video_segment_min_minutes, 20);
        assert_eq!(back.extra, preset.extra);
    }

    #[test]
    fn null_values_are_normalized_to_defaults() {
        let json = r#"{
            "预设备注": null,
            "视频参数_超分_直接面板": null,
            "视频参数_超分_滤镜叠加策略组": null,
            "滤镜排序系统": null,
            "元数据_要写入的信息": null,
            "附件_要写入的附件": null,
            "流控制_将视频参数应用于指定流": null,
            "视频参数_烧录字幕_字幕格式优先级": null,
            "视频参数_烧录字幕_主要颜色": null,
            "视频参数_烧录字幕_字幕来源是外部文件": null,
            "视频参数_比特率_控制方式": null
        }"#;
        let preset: PresetV6 = serde_json::from_str(json).expect("null 归一不失败");
        assert_eq!(preset.preset_note, "");
        assert_eq!(preset.video_sr_direct_panel, SrPanel::default());
        assert!(preset.video_sr_strategy_group.is_empty());
        assert!(preset.filter_order.is_empty());
        assert!(preset.metadata_items.is_empty());
        assert!(preset.attachment_items.is_empty());
        assert!(preset.stream_video_map.is_empty());
        assert!(preset.subtitle_format_priority.is_empty());
        assert_eq!(preset.subtitle_primary_color, SubtitleColor::default());
        assert_eq!(preset.subtitle_source, SubtitleSource::NotSelected);
        assert_eq!(
            preset.video_quality_control_mode,
            QualityControlMode::NotSelected
        );
    }

    #[test]
    fn nested_types_use_3fui_names() {
        let item = FilterOrderItem {
            display_name: "自定义视频滤镜".to_owned(),
            is_custom: true,
            filter_identifier: FilterIdentifier::CustomVideoFilter,
            target_stream_type: FilterStreamType::Video,
            custom_filter_content: "hflip".to_owned(),
            ..FilterOrderItem::default()
        };
        let value = serde_json::to_value(&item).expect("序列化排序项");
        let object = value.as_object().expect("对象");
        for key in [
            "实例ID",
            "显示名称",
            "是自定义滤镜",
            "允许在排序页直接编辑",
            "滤镜标识符",
            "滤镜目标流类型",
            "自定义滤镜内容",
        ] {
            assert!(object.contains_key(key), "缺少嵌套字段 {key}");
        }
        assert_eq!(
            object.get("滤镜标识符"),
            Some(&serde_json::json!("自定义视频滤镜"))
        );
        let back: FilterOrderItem = serde_json::from_value(value).expect("反序列化排序项");
        assert_eq!(back, item);

        // 缺失字段时自动生成 32 位十六进制实例 ID
        let no_id: FilterOrderItem =
            serde_json::from_str(r#"{"显示名称": "缩放"}"#).expect("缺实例ID");
        assert_eq!(no_id.instance_id.len(), 32);
        assert!(no_id.instance_id.chars().all(|c| c.is_ascii_hexdigit()));

        let stage = GeneratedStage {
            stage: CommandStage::ProbeDuration,
            command_line: "ffprobe -v error".to_owned(),
            needs_media_duration: true,
            ..GeneratedStage::default()
        };
        let stage_value = serde_json::to_value(&stage).expect("序列化 DTO");
        assert_eq!(
            stage_value.get("阶段"),
            Some(&serde_json::json!("FFprobe获取时长"))
        );
        assert_eq!(
            stage_value.get("需要媒体总时长"),
            Some(&serde_json::json!(true))
        );
    }

    #[test]
    fn instance_ids_are_unique_hex() {
        let mut ids = std::collections::HashSet::new();
        for _ in 0..1000 {
            let id = new_instance_id();
            assert_eq!(id.len(), 32, "实例 ID 应为 32 位十六进制");
            assert!(
                id.chars()
                    .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
            );
            assert!(ids.insert(id), "实例 ID 不应重复");
        }
    }

    #[test]
    fn roundtrip_preserves_representative_values() {
        let mut preset = PresetV6::default();
        preset.preset_note = "全量字段预设".to_owned();
        preset.output_container = ".mkv".to_owned();
        preset.video_encoder_codec = "libx264".to_owned();
        preset.video_encoder_type = VideoEncoderType::Video;
        preset.auto_naming_option = AutoNamingOption::AppendRandom8Alnum;
        preset.video_quality_control_mode = QualityControlMode::Crf;
        preset.video_quality_param_name = "crf".to_owned();
        preset.video_quality_value = "23".to_owned();
        preset.subtitle_style_size = 36.5;
        preset.subtitle_format_priority = vec![SubtitleFormat::Srt, SubtitleFormat::Ass];
        preset.subtitle_primary_color = SubtitleColor {
            is_set: true,
            a: 200,
            r: 10,
            g: 20,
            b: 30,
        };
        preset.video_sr_direct_panel = SrPanel {
            target_width: "3840".to_owned(),
            ..SrPanel::default()
        };
        preset.filter_order = vec![FilterOrderItem {
            display_name: "缩放".to_owned(),
            filter_identifier: FilterIdentifier::Scale,
            target_stream_type: FilterStreamType::Video,
            custom_filter_content: "scale=1920:-2".to_owned(),
            ..FilterOrderItem::default()
        }];
        preset.metadata_items = vec![MetadataItem {
            field_name: "title".to_owned(),
            value: "演示".to_owned(),
        }];
        preset.output_location = "/tmp/out".to_owned();

        let json = serde_json::to_string_pretty(&preset).expect("序列化");
        let back: PresetV6 = serde_json::from_str(&json).expect("反序列化");
        assert_eq!(back, preset);
    }
}
