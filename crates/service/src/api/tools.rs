//! 集成工具 API DTO（接口契约）。
//!
//! 请求字段镜像 `core::tools::*` 与桌面工具页参数（`ExtractTarget`、`MuxInput`、
//! `WhisperOptions`、`QualityMetric`、`BitrateView` 等），所有枚举为 snake_case 字符串，
//! 所有请求带 serde 默认值（缺省 = core 默认/工具页默认）。
//!
//! - `POST /tools/{tool}/plan` → [`ToolPlanDto`]（`commands[].program` ∈
//!   `ffmpeg`/`ffprobe`/`whisper`；`argv` 不含程序名；`display` 含程序名的完整命令）；
//! - `POST /tools/{tool}/run` → [`ToolRunResponse`]（`kind` 标签枚举：
//!   `{kind:"task", task_id}` 或 `{kind:"run", run_id}`）；
//! - `GET /tools/runs/{run_id}` → [`ToolRunDto`]；运行状态/输出仅内存保存（重启丢失）；
//!   比特率运行终态附带 `bitrate` 逐文件摘要结果（运行中省略；完成/取消但缺失由客户端报协议错误）；
//! - `GET /tools/runs/{run_id}/bitrate/files/{index}/points` → [`ToolBitratePointsPageDto`]
//!   （终态后按 offset/limit 分页读取完整采样点；运行中/非比特率/无分析/已清理为 409）；
//! - `GET/POST/DELETE /tools/vmaf-model-check` → [`VmafModelCheckEnvelope`]
//!   （additive；`check` 镜像 `VmafCheckSnapshot`，`check=null` 表示本进程未启动/
//!   重启丢失；`scan_error` 为最近一次 VMAF 扫描/滤镜查询错误；`vmaf_models` 为当前扫描列表）；
//! - 质量评测页面持久化（Web 质量页唯一写入者为服务端）：`GET /quality/page` →
//!   [`QualityPageViewDto`]（规范化 v4 文档 + `active_run_id`/`evaluation_run_id`/`blocked`）；
//!   `PUT /quality/page/config` 请求体为配置对象（v4 顶层配置字段，不含 `version`/
//!   `evaluation`）；`POST /quality/page/clear` → [`QualityPageClearRequest`]；
//!   `POST /quality/page/remove` → [`QualityPageRemoveRequest`]；质量 run 请求体可带
//!   兄弟字段 `page_config`（对象；运行前 best-effort 写入页面存储，不进入 core `QualityJob`）。
//! - 统一请求枚举 [`ToolRequestDto`] 以 `tool` 标签区分六工具，供 `ToolService::plan`
//!   与纯函数规划共用；Web 路由按 `/tools/{tool}/...` 路径选择对应请求结构体
//!   （[`ConcatRequest`] 等），不会把 `tool` 标签作为必填字段。

use serde::{Deserialize, Serialize};
use serde_json::Value;

use ffmpegfreeui_rs_core::probe::{MediaInfo, StreamInfo};
use ffmpegfreeui_rs_core::tools::bitrate::{BitrateAnalysis, BitratePoint};

/// 工具种类（`concat`/`mux`/`extract`/`quality`/`bitrate`/`whisper`，与路由 `{tool}` 一致）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    /// 合并。
    Concat,
    /// 混流。
    Mux,
    /// 抽流。
    Extract,
    /// 质量评测。
    Quality,
    /// 比特率可视化。
    Bitrate,
    /// Whisper 字幕。
    Whisper,
}

impl ToolKind {
    /// 全部工具（顺序与桌面工具二级导航一致）。
    pub const ALL: [ToolKind; 6] = [
        ToolKind::Concat,
        ToolKind::Mux,
        ToolKind::Extract,
        ToolKind::Quality,
        ToolKind::Bitrate,
        ToolKind::Whisper,
    ];

    /// 路由/JSON 使用的稳定名称（与 serde snake_case 一致）。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ToolKind::Concat => "concat",
            ToolKind::Mux => "mux",
            ToolKind::Extract => "extract",
            ToolKind::Quality => "quality",
            ToolKind::Bitrate => "bitrate",
            ToolKind::Whisper => "whisper",
        }
    }
}

/// 工具命令的程序名（`program` ∈ `ffmpeg`/`ffprobe`/`whisper`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ToolProgramDto {
    /// ffmpeg。
    #[default]
    Ffmpeg,
    /// ffprobe。
    Ffprobe,
    /// whisper（保留值；当前 Whisper 命令经 FFmpeg whisper 滤镜执行时为 ffmpeg）。
    Whisper,
}

/// 规划出的一条工具命令（镜像 core `ToolCommand`；`argv` 不含程序名）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCommandDto {
    /// 程序名。
    pub program: ToolProgramDto,
    /// 参数列表（不含程序名）。
    #[serde(default)]
    pub argv: Vec<String>,
    /// 完整可复制命令行（含程序名）。
    pub display: String,
    /// 输出文件路径（如适用；省略 = 无输出文件）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output: Option<String>,
}

/// 工具计划（`POST /tools/{tool}/plan` 响应）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolPlanDto {
    /// 建议的任务名（3FUI 风格，如 `合并任务 HHmmss`）。
    #[serde(default)]
    pub name: String,
    /// 待执行命令（按顺序）。
    #[serde(default)]
    pub commands: Vec<ToolCommandDto>,
    /// 非阻断警告（简体中文）。
    #[serde(default)]
    pub warnings: Vec<String>,
    /// 阻断错误（简体中文；非空时请求校验失败或拒绝运行）。
    #[serde(default)]
    pub errors: Vec<String>,
}

/// `GET /tools/capabilities` 响应（Primary 或 `?feature=`；能力探测缓存）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCapabilitiesDto {
    /// 探测使用的 ffmpeg 路径。
    pub ffmpeg: String,
    /// ffmpeg 版本文本。
    pub version: String,
    /// 可用编码器名。
    #[serde(default)]
    pub encoders: Vec<String>,
    /// 可用滤镜名。
    #[serde(default)]
    pub filters: Vec<String>,
    /// 硬件加速方式。
    #[serde(default)]
    pub hwaccels: Vec<String>,
    /// 容器/格式名。
    #[serde(default)]
    pub formats: Vec<String>,
    /// 扫描到的 libvmaf 模型名。
    #[serde(default)]
    pub vmaf_models: Vec<String>,
    /// libvmaf 是否支持 HDR 模型（zimg）。
    pub vmaf_hdr: bool,
    /// 是否支持 `libvmaf_cuda`。
    pub vmaf_cuda: bool,
}

/// `POST /tools/probe` 请求：`{path, feature?}`。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolProbeRequest {
    /// 媒体文件路径（必须在媒体根内且为普通文件）。
    pub path: String,
    /// 使用的功能稳定 id（缺省 = `primary_encode`）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feature: Option<String>,
}

/// `POST /tools/probe/raw` 响应：ffprobe 原始 stdout 与执行元数据（additive）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeRawDto {
    /// 原始 ffprobe stdout（按行保留、不重排/不格式化/不追加说明；UTF-8 有损解码）。
    pub raw: String,
    /// 所选功能解析出的 ffprobe 显示路径。
    pub ffprobe: String,
    /// ffprobe 执行耗时（毫秒）。
    pub elapsed_ms: u64,
}

// ---------------------------------------------------------------------------
// 合并（concat）
// ---------------------------------------------------------------------------

/// 合并请求（对应 `core::tools::concat::build_concat_command` 的输入）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConcatRequest {
    /// 输入文件（按拼接顺序；至少一个）。
    #[serde(default)]
    pub files: Vec<String>,
    /// 输出文件路径。
    #[serde(default)]
    pub output: String,
}

// ---------------------------------------------------------------------------
// 混流（mux）
// ---------------------------------------------------------------------------

/// 混流流映射（镜像 core `MuxStreamRef`；`input: None` = 当前行的输入序号）。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MuxStreamRefDto {
    /// 源输入序号（`None` = 当前行的输入序号；省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input: Option<usize>,
    /// 同类型内序号（0 起）。
    pub index: usize,
}

/// 一个混流输入（镜像 core `MuxInput`：路径 + 可选媒体信息 + 三类流选择）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MuxInputDto {
    /// 输入文件路径。
    pub path: String,
    /// 媒体信息（可选；仅用于缺失流警告/规划，服务端可自行探测）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<MediaInfo>,
    /// 选中的视频流。
    #[serde(default)]
    pub video: Vec<MuxStreamRefDto>,
    /// 选中的音频流。
    #[serde(default)]
    pub audio: Vec<MuxStreamRefDto>,
    /// 选中的字幕流。
    #[serde(default)]
    pub subtitle: Vec<MuxStreamRefDto>,
}

/// 混流请求（镜像 core `MuxInput` 列表 + `MuxDefaults` + 输出/章节/元数据来源）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct MuxRequest {
    /// 输入文件与流选择（至少一个）。
    #[serde(default)]
    pub files: Vec<MuxInputDto>,
    /// 输出文件路径。
    #[serde(default)]
    pub output: String,
    /// 默认视频流输出序号（`None` = 不改动）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_video: Option<usize>,
    /// 默认音频流输出序号。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_audio: Option<usize>,
    /// 默认字幕流输出序号。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_subtitle: Option<usize>,
    /// 提供章节的输入行序号（`None` = 不保留章节）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub chapters_from: Option<usize>,
    /// 提供元数据的输入行序号（`None` = 不保留元数据）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata_from: Option<usize>,
}

// ---------------------------------------------------------------------------
// 抽流（extract）
// ---------------------------------------------------------------------------

/// 抽流目标（镜像 core `ExtractTarget`：流信息 + 同类型内序号）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExtractTargetDto {
    /// 流信息（来自 ffprobe `/tools/probe`）。
    pub stream: StreamInfo,
    /// 同类型内序号（0 起；用于 `-map 0:v:N` / `-dump_attachment:t:N`）。
    #[serde(default)]
    pub type_index: usize,
}

/// 抽流请求：源文件 + 输出目录 + 选中的抽流目标（每个目标生成一条命令）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ExtractRequest {
    /// 源文件路径。
    #[serde(default)]
    pub source: String,
    /// 输出目录（空 = 输出到源文件目录）。
    #[serde(default)]
    pub output_dir: String,
    /// 抽流目标列表（至少一个）。
    #[serde(default)]
    pub targets: Vec<ExtractTargetDto>,
}

// ---------------------------------------------------------------------------
// 质量评测（quality）
// ---------------------------------------------------------------------------

/// 质量指标（`psnr`/`ssim`/`vmaf`/`xpsnr`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityMetricDto {
    /// PSNR。
    Psnr,
    /// SSIM。
    Ssim,
    /// VMAF（需要 libvmaf）。
    Vmaf,
    /// XPSNR（xpsnr 滤镜）。
    Xpsnr,
}

impl QualityMetricDto {
    /// 全部指标（顺序与桌面表格列一致）。
    pub const ALL: [QualityMetricDto; 4] = [
        QualityMetricDto::Psnr,
        QualityMetricDto::Ssim,
        QualityMetricDto::Vmaf,
        QualityMetricDto::Xpsnr,
    ];
}

/// VMAF 汇总池化方式（`mean`/`harmonic_mean`/`min`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VmafPoolDto {
    /// 算术平均。
    #[default]
    Mean,
    /// 调和平均。
    HarmonicMean,
    /// 最小值。
    Min,
}

/// 质量评测对比文件（镜像 core `QualityCandidate`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct QualityCandidateRequest {
    /// 对比文件路径。
    pub path: String,
    /// 媒体信息（可选；服务端可自行探测）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media: Option<MediaInfo>,
}

/// 缺省抽样指标：SSIM / VMAF / XPSNR（PSNR 默认关闭，与桌面页默认一致）。
fn default_quality_metrics() -> Vec<QualityMetricDto> {
    vec![
        QualityMetricDto::Ssim,
        QualityMetricDto::Vmaf,
        QualityMetricDto::Xpsnr,
    ]
}

fn default_true() -> bool {
    true
}

/// 各指标独立的 2SE 上限（`0` 表示该项逐帧全量；缺省与桌面页一致）。
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct QualityThresholdsDto {
    /// PSNR 2SE 上限（缺省 0.1）。
    pub psnr: f64,
    /// SSIM 2SE 上限（缺省 0.001）。
    pub ssim: f64,
    /// VMAF 2SE 上限（缺省 0.1）。
    pub vmaf: f64,
    /// XPSNR 2SE 上限（缺省 0.1）。
    pub xpsnr: f64,
}

impl Default for QualityThresholdsDto {
    fn default() -> Self {
        Self {
            psnr: 0.1,
            ssim: 0.001,
            vmaf: 0.1,
            xpsnr: 0.1,
        }
    }
}

/// 质量评测请求（镜像 core `QualityJob` 的可输入字段）。
///
/// 缺省 = 桌面工具页默认（与上游统一）：自适应抽样开启、抽样指标 SSIM / VMAF / XPSNR、
/// PSNR 关闭；各指标 2SE 上限 PSNR 0.1 / SSIM 0.001 / VMAF 0.1 / XPSNR 0.1；
/// SubSample=1、Pooling=mean、start=0、模型 AUTO（`model: None`）、不使用 CUDA、
/// 长片掐头去尾与去极值关闭。`sampling: false`（或某指标阈值填 0）回退逐帧全量。
/// VMAF 处于抽样时 Pooling 固定 mean、SubSample 固定 1。
/// `stats_dir` 由服务端临时目录生成，不在请求中。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QualityRequest {
    /// 参考视频路径。
    #[serde(default)]
    pub reference: String,
    /// 参考视频媒体信息（可选；服务端可自行探测）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reference_media: Option<MediaInfo>,
    /// 对比文件列表。
    #[serde(default)]
    pub candidates: Vec<QualityCandidateRequest>,
    /// 要跑的指标（缺省四项全选）。
    #[serde(default = "default_quality_metrics")]
    pub metrics: Vec<QualityMetricDto>,
    /// VMAF 模型（`None` = AUTO；`Some(label)` = 模型名或本地 JSON 路径）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// 帧子采样（`n_subsample`，>=1；缺省 1）。
    #[serde(default = "default_subsample")]
    pub subsample: u32,
    /// 汇总池化方式（缺省 mean）。
    #[serde(default)]
    pub pool: VmafPoolDto,
    /// 起始时间（秒；缺省 0）。
    #[serde(default)]
    pub start: f64,
    /// 评测时长（秒；`None` = 参考视频全长）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    /// VMAF 线程数（`None` = 自动）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub threads: Option<u32>,
    /// 是否使用 `libvmaf_cuda`（缺省 false）。
    #[serde(default)]
    pub vmaf_cuda: bool,
    /// 是否启用自适应分层抽样 + 2SE（缺省 true；false = 所选指标全部逐帧全量）。
    #[serde(default = "default_true")]
    pub sampling: bool,
    /// 各指标独立的 2SE 上限（`0` = 该项逐帧全量；缺省见 [`QualityThresholdsDto`]）。
    #[serde(default)]
    pub thresholds: QualityThresholdsDto,
    /// 长片掐头去尾（原视频 ≥ 30 分钟才生效；缺省 false）。
    #[serde(default)]
    pub trim: bool,
    /// 手动片头时间（秒；优先于自动切点）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<f64>,
    /// 手动片尾时间（秒；优先于自动切点）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tail: Option<f64>,
    /// 剔除最高、最低各 5% 的帧权重（原视频 ≥ 10 分钟且非图片才生效；只影响统计；缺省 false）。
    #[serde(default)]
    pub outliers: bool,
    /// 随机种子（`None` = 运行时随机；显式用于复现/测试）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seed: Option<u32>,
    /// 是否保留已有成绩（「不覆盖」；缺省 false；plan 忽略，run 使用）。
    ///
    /// 运行开始时由页面 sink 传入共享运行状态机：已有 `Done` 单元保留，其余重置。
    #[serde(default)]
    pub preserve_existing: bool,
}

fn default_subsample() -> u32 {
    1
}

impl Default for QualityRequest {
    fn default() -> Self {
        Self {
            reference: String::new(),
            reference_media: None,
            candidates: Vec::new(),
            metrics: default_quality_metrics(),
            model: None,
            subsample: default_subsample(),
            pool: VmafPoolDto::Mean,
            start: 0.0,
            duration: None,
            threads: None,
            vmaf_cuda: false,
            sampling: true,
            thresholds: QualityThresholdsDto::default(),
            trim: false,
            head: None,
            tail: None,
            outliers: false,
            seed: None,
            preserve_existing: false,
        }
    }
}

// ---------------------------------------------------------------------------
// 质量评测页面持久化（quality page）
// ---------------------------------------------------------------------------

/// 质量评测页面文件 blocked 原因（`GET /quality/page` 的 `blocked.reason`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityPageBlockedReason {
    /// JSON 无法解析或顶层不是对象。
    Corrupt,
    /// 版本字段无效或 `evaluation` 不是对象。
    Invalid,
    /// 文件版本高于当前支持的 v4（旧服务端保留原文件并暂停写）。
    VersionNewer,
}

impl QualityPageBlockedReason {
    /// 由 core `QualityPageDocumentError::reason()` 文本转换（未知回退 `Invalid`）。
    #[must_use]
    pub fn from_core_reason(reason: &str) -> Self {
        match reason {
            "corrupt" => Self::Corrupt,
            "version_newer" => Self::VersionNewer,
            _ => Self::Invalid,
        }
    }

    /// 稳定文本（与 serde snake_case 表示一致）。
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Corrupt => "corrupt",
            Self::Invalid => "invalid",
            Self::VersionNewer => "version_newer",
        }
    }
}

/// 质量评测页面 blocked 状态（损坏/字段非法/版本 >4 时给出原因与中文消息）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualityPageBlockedDto {
    /// blocked 原因。
    pub reason: QualityPageBlockedReason,
    /// 面向用户的简体中文提示（沿用桌面加载文案）。
    pub message: String,
}

/// `GET /api/v1/quality/page` 响应：规范化页面视图 + 内存运行元数据 + blocked。
///
/// `document` 为共享还原规则生成的 v4 文档（不是原始文件字节保证）：旧 v1–v3 配置迁移到
/// v4；无活动运行时历史 `running` 归一为 `cancelled`；候选/结果文件仅在媒体根内做存在性
/// 过滤（根外保留、不探测）；读取不写盘。缺失文件是正常空态（`document=null`）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QualityPageViewDto {
    /// 规范化 v4 文档（缺失/blocked 时为 `None` → JSON `null`）。
    pub document: Option<Value>,
    /// 当前活动中质量运行 id（服务端内存；无则 `None`）。
    pub active_run_id: Option<String>,
    /// 产生当前 evaluation 的最近 Web 运行 id（服务端内存；重启后 `None`）。
    pub evaluation_run_id: Option<String>,
    /// 页面文件 blocked 状态（正常/缺失为 `None`）。
    pub blocked: Option<QualityPageBlockedDto>,
}

/// `POST /api/v1/quality/page/clear` 请求：`path` 省略或 `null` = 清除全部记录。
///
/// 反序列化严格要求顶层为 JSON 对象（数组/标量/null 均拒绝），仅允许 `path` 字段：
/// 字符串或 `null`（省略/null = 清除全部记录）；未知字段拒绝。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct QualityPageClearRequest {
    /// 目标文件路径；`None` 清除全部记录（保留候选列表/配置）。
    pub path: Option<String>,
}

impl<'de> Deserialize<'de> for QualityPageClearRequest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let Some(object) = value.as_object() else {
            return Err(serde::de::Error::custom("请求体必须是 JSON 对象"));
        };
        if let Some(unknown) = object.keys().find(|key| key.as_str() != "path") {
            return Err(serde::de::Error::custom(format!("未知字段：{unknown}")));
        }
        let path = match object.get("path") {
            None | Some(Value::Null) => None,
            Some(Value::String(path)) => Some(path.clone()),
            Some(_) => return Err(serde::de::Error::custom("path 必须是字符串或 null")),
        };
        Ok(Self { path })
    }
}

/// `POST /api/v1/quality/page/remove` 请求：`all:true` 忽略 `paths` 移除全部候选与文件；
/// 否则按 `paths` 精确字符串删除（去重；`all=false` 时必须提供 `paths`）。
///
/// 反序列化严格要求顶层为 JSON 对象：`all` 缺省 false（必须为布尔值）；`paths` 出现时
/// 必须为字符串数组（`all=false` 时由路由/存储再校验必须提供）；未知字段拒绝。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct QualityPageRemoveRequest {
    /// 是否移除全部候选与文件。
    pub all: bool,
    /// 要移除的文件路径（`all=false` 时必须提供，允许空数组表示 no-op）。
    pub paths: Option<Vec<String>>,
}

impl<'de> Deserialize<'de> for QualityPageRemoveRequest {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = Value::deserialize(deserializer)?;
        let Some(object) = value.as_object() else {
            return Err(serde::de::Error::custom("请求体必须是 JSON 对象"));
        };
        if let Some(unknown) = object
            .keys()
            .find(|key| !matches!(key.as_str(), "all" | "paths"))
        {
            return Err(serde::de::Error::custom(format!("未知字段：{unknown}")));
        }
        let all = match object.get("all") {
            None => false,
            Some(Value::Bool(all)) => *all,
            Some(_) => return Err(serde::de::Error::custom("all 必须是布尔值")),
        };
        let paths = match object.get("paths") {
            None => None,
            Some(Value::Array(items)) => {
                let mut paths = Vec::with_capacity(items.len());
                for item in items {
                    let Some(path) = item.as_str() else {
                        return Err(serde::de::Error::custom("paths 必须是字符串数组"));
                    };
                    paths.push(path.to_owned());
                }
                Some(paths)
            }
            Some(_) => return Err(serde::de::Error::custom("paths 必须是字符串数组")),
        };
        Ok(Self { all, paths })
    }
}

// ---------------------------------------------------------------------------
// 比特率可视化（bitrate）
// ---------------------------------------------------------------------------

/// 比特率聚合精度（`per_second`/`per_frame`/`per_keyframe`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BitratePrecisionDto {
    /// 每秒一个点。
    #[default]
    PerSecond,
    /// 每帧一个点。
    PerFrame,
    /// 每个关键帧一个点。
    PerKeyframe,
}

/// 比特率查看类型（`both`/`video_only`/`audio_only`；仅音频只能配每秒精度）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BitrateViewDto {
    /// 视频和音频。
    #[default]
    Both,
    /// 仅视频。
    VideoOnly,
    /// 仅音频。
    AudioOnly,
}

/// 一个比特率分析输入（镜像 UI `BitrateRequestFile`）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BitrateRequestFile {
    /// 文件路径。
    pub path: String,
    /// 选择符文本（如 `v:0, a:0`；空 = 默认第一条视频+音频）。
    #[serde(default)]
    pub selection: String,
}

/// 比特率分析请求（镜像 UI `BitratePageState` 的请求字段）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BitrateRequest {
    /// 待分析文件列表。
    #[serde(default)]
    pub files: Vec<BitrateRequestFile>,
    /// 聚合精度（缺省每秒）。
    #[serde(default)]
    pub precision: BitratePrecisionDto,
    /// 查看类型（缺省视频和音频）。
    #[serde(default)]
    pub view: BitrateViewDto,
}

// ---------------------------------------------------------------------------
// Whisper 字幕
// ---------------------------------------------------------------------------

/// Whisper 语言（对应 core `WhisperLanguage`；12 种 + 自动检测）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WhisperLanguageDto {
    /// 自动检测。
    #[default]
    Auto,
    /// 中文。
    Zh,
    /// 英语。
    En,
    /// 日语。
    Ja,
    /// 韩语。
    Ko,
    /// 法语。
    Fr,
    /// 德语。
    De,
    /// 西班牙语。
    Es,
    /// 俄语。
    Ru,
    /// 意大利语。
    It,
    /// 葡萄牙语。
    Pt,
    /// 越南语。
    Vi,
}

/// Whisper 输出格式（`srt`/`text`/`json`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WhisperFormatDto {
    /// SubRip（`.srt`）。
    #[default]
    Srt,
    /// 纯文本（`.txt`）。
    Text,
    /// JSON（`.json`）。
    Json,
}

/// Whisper GPU 策略（对应 core `WhisperGpu`：`"auto"` / `"disabled"` / `{"enabled":{"device":0}}`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WhisperGpuDto {
    /// 自动（不写 `use_gpu`）。
    #[default]
    Auto,
    /// 强制启用并指定设备。
    Enabled {
        /// GPU 设备号。
        device: u32,
    },
    /// 强制禁用。
    Disabled,
}

/// Whisper 字幕请求（镜像 core `WhisperOptions`；缺省 = `WhisperOptions::new` 默认值）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct WhisperRequest {
    /// 输入视频/音频文件。
    pub input: String,
    /// 音频流在本类型内的序号（`None` = 不显式 `-map`）。
    pub audio_stream: Option<usize>,
    /// whisper.cpp ggml 模型路径。
    pub model: String,
    /// 语言（缺省 auto）。
    pub language: WhisperLanguageDto,
    /// 是否翻译成英语。
    pub translate: bool,
    /// 并行队列长度（1–60，超范围截断；缺省 20）。
    pub queue: u32,
    /// GPU 策略（缺省 auto）。
    pub gpu: WhisperGpuDto,
    /// 输出文件路径（不能与输入相同）。
    pub destination: String,
    /// 输出格式（缺省 srt）。
    pub format: WhisperFormatDto,
    /// 单行最大长度（0–100，0 = 不限；缺省 42）。
    pub max_len: u32,
    /// VAD 模型路径（可选）。
    pub vad_model: Option<String>,
    /// VAD 阈值（0–1；缺省 0.5；仅 VAD 模型存在时生效）。
    pub vad_threshold: Option<f64>,
    /// VAD 最短语音持续时间（秒；缺省 0.1）。
    pub vad_min_speech_duration: Option<f64>,
    /// VAD 最短静音持续时间（秒；缺省 0.5）。
    pub vad_min_silence_duration: Option<f64>,
}

impl Default for WhisperRequest {
    fn default() -> Self {
        Self {
            input: String::new(),
            audio_stream: None,
            model: String::new(),
            language: WhisperLanguageDto::Auto,
            translate: false,
            queue: 20,
            gpu: WhisperGpuDto::Auto,
            destination: String::new(),
            format: WhisperFormatDto::Srt,
            max_len: 42,
            vad_model: None,
            vad_threshold: Some(0.5),
            vad_min_speech_duration: Some(0.1),
            vad_min_silence_duration: Some(0.5),
        }
    }
}

// ---------------------------------------------------------------------------
// 统一请求 / 运行响应
// ---------------------------------------------------------------------------

/// 六工具统一请求（以 `tool` 标签区分；供 `ToolService::plan(tool, request)` 使用）。
///
/// 质量评测请求携带抽样阈值/长片选项后略大于其它变体；保持与公开 JSON schema 一致的
/// 非装箱结构（API 兼容优先），因此显式允许该枚举的尺寸差。
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "tool", rename_all = "snake_case")]
pub enum ToolRequestDto {
    /// 合并。
    Concat(ConcatRequest),
    /// 混流。
    Mux(MuxRequest),
    /// 抽流。
    Extract(ExtractRequest),
    /// 质量评测。
    Quality(QualityRequest),
    /// 比特率可视化。
    Bitrate(BitrateRequest),
    /// Whisper 字幕。
    Whisper(WhisperRequest),
}

impl ToolRequestDto {
    /// 该请求所属工具。
    #[must_use]
    pub fn tool(&self) -> ToolKind {
        match self {
            ToolRequestDto::Concat(_) => ToolKind::Concat,
            ToolRequestDto::Mux(_) => ToolKind::Mux,
            ToolRequestDto::Extract(_) => ToolKind::Extract,
            ToolRequestDto::Quality(_) => ToolKind::Quality,
            ToolRequestDto::Bitrate(_) => ToolKind::Bitrate,
            ToolRequestDto::Whisper(_) => ToolKind::Whisper,
        }
    }
}

/// 工具运行 id（`/tools/runs/{run_id}`）。
pub type ToolRunId = String;

/// 工具运行状态（`running`/`completed`/`failed`/`cancelled`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolRunState {
    /// 运行中。
    Running,
    /// 已完成。
    Completed,
    /// 失败。
    Failed,
    /// 已取消。
    Cancelled,
}

/// 工具运行进度（`progress:{percent?, message?}`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolRunProgressDto {
    /// 百分比（0.0..=100.0，不可用时省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub percent: Option<f64>,
    /// 进度说明（简体中文，不可用时省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// `POST /tools/{tool}/run` 响应：`kind` 标签枚举。
///
/// - `{kind:"task", task_id}`：经 `AddCommandLineTask` 入队（concat/mux/whisper）；
/// - `{kind:"run", run_id}`：后台运行（extract/bitrate/quality，经 `/tools/runs/{id}` 查询）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ToolRunResponse {
    /// 已加入编码队列。
    Task {
        /// 队列任务 id。
        task_id: String,
    },
    /// 已启动后台运行。
    Run {
        /// 运行 id。
        run_id: ToolRunId,
    },
}

/// 比特率单文件结果的错误/停止类别（与桌面 `BitrateErrorKind` 对应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolBitrateFileErrorKind {
    /// 文件分析失败。
    Failed,
    /// 用户停止。
    Stopped,
}

/// 比特率分析摘要（终态 DTO；不含采样点，含总点数 [`Self::point_count`]）。
///
/// 终态 `ToolRunDto.bitrate.files[].analysis` 使用本 DTO；完整采样点通过分页端点
/// （[`ToolBitratePointsPageDto`]）读取，`point_count` 与分页响应 `total` 相等。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolBitrateAnalysisSummary {
    /// 平均码率（kbit/s）。
    #[serde(default)]
    pub avg_kbps: f64,
    /// 最低码率（kbit/s）。
    #[serde(default)]
    pub min_kbps: f64,
    /// 最高码率（kbit/s）。
    #[serde(default)]
    pub max_kbps: f64,
    /// 分析用的总时长（秒）。
    #[serde(default)]
    pub duration: f64,
    /// 媒体是否包含视频流。
    #[serde(default)]
    pub has_video: bool,
    /// 媒体是否包含音频流。
    #[serde(default)]
    pub has_audio: bool,
    /// 完整采样点总数（points 被清理后仍保留）。
    #[serde(default)]
    pub point_count: usize,
}

impl ToolBitrateAnalysisSummary {
    /// 由完整分析派生摘要（`point_count = points.len()`）。
    #[must_use]
    pub fn from_analysis(analysis: &BitrateAnalysis) -> Self {
        Self {
            avg_kbps: analysis.avg_kbps,
            min_kbps: analysis.min_kbps,
            max_kbps: analysis.max_kbps,
            duration: analysis.duration,
            has_video: analysis.has_video,
            has_audio: analysis.has_audio,
            point_count: analysis.points.len(),
        }
    }
}

/// 比特率采样点分页默认页大小。
pub const BITRATE_POINTS_PAGE_SIZE: usize = 8_192;

/// 比特率采样点分页单页最大点数（客户端 `limit` 上限）。
pub const BITRATE_POINTS_PAGE_LIMIT_MAX: usize = 8_192;

/// 比特率采样点分页响应（`GET /tools/runs/{run_id}/bitrate/files/{index}/points`）。
///
/// `offset` 默认 0；`limit` 默认/上限见 [`BITRATE_POINTS_PAGE_SIZE`]/
/// [`BITRATE_POINTS_PAGE_LIMIT_MAX`]；`total` 与终态摘要 `point_count` 相等。
/// `offset == total` 返回空 `points`；`offset > total` 为 422。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolBitratePointsPageDto {
    /// 本页起始偏移（点数）。
    #[serde(default)]
    pub offset: usize,
    /// 每页最大点数（回显请求生效的 limit）。
    #[serde(default)]
    pub limit: usize,
    /// 该文件完整采样点总数。
    #[serde(default)]
    pub total: usize,
    /// 本页采样点（按时间升序）。
    #[serde(default)]
    pub points: Vec<BitratePoint>,
}

/// 比特率运行的一个文件结果（`ToolRunDto.bitrate.files[]`）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolBitrateFileDto {
    /// 请求内文件序号（0 起）。
    #[serde(default)]
    pub index: usize,
    /// 实际参与分析的流选择符（读取流后提供）。
    #[serde(default)]
    pub selected: String,
    /// 文件内全部可选流（读取流后提供）。
    #[serde(default)]
    pub available: String,
    /// 媒体时长（秒）。
    #[serde(default)]
    pub duration: f64,
    /// 逐文件分析摘要（成功时提供；完整采样点走分页端点）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub analysis: Option<ToolBitrateAnalysisSummary>,
    /// 单文件错误/停止原因（失败或停止时提供）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// 单文件错误/停止类别。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error_kind: Option<ToolBitrateFileErrorKind>,
}

/// 比特率逐文件摘要集合（终态随 `ToolRunDto.bitrate` 返回；运行中省略）。
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ToolBitrateResultDto {
    /// 与请求文件顺序一致的逐文件结果。
    #[serde(default)]
    pub files: Vec<ToolBitrateFileDto>,
}

/// `GET /tools/runs/{run_id}` 响应：`{id, tool, state, progress, outputs, error?, bitrate?}`。
///
/// `bitrate` 仅比特率运行在终态（completed/cancelled/failed）返回逐文件摘要
/// （`analysis` 不含 points）；运行中及其他工具省略，避免轮询放大。完成（completed）/
/// 取消（cancelled）但缺少该字段由 Web 客户端视为协议错误；不承诺与旧服务端的版本偏斜兼容。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolRunDto {
    /// 运行 id。
    pub id: ToolRunId,
    /// 工具种类。
    pub tool: ToolKind,
    /// 状态。
    pub state: ToolRunState,
    /// 进度（恒为对象；无进度时两个字段都省略 → `{}`）。
    #[serde(default)]
    pub progress: ToolRunProgressDto,
    /// 已产生/输出的文件路径。
    #[serde(default)]
    pub outputs: Vec<String>,
    /// 失败原因（仅失败时提供，简体中文）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// 比特率逐文件摘要（仅比特率运行终态且已记录时提供；完整采样点走分页端点）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate: Option<ToolBitrateResultDto>,
}

/// VMAF 逐模型检查快照（镜像 service `VmafCheckSnapshot`；`check=None` 见信封）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmafModelCheckDto {
    /// 是否正在后台检查。
    #[serde(default)]
    pub running: bool,
    /// 是否已完成（成功或失败）。
    #[serde(default)]
    pub finished: bool,
    /// 是否已取消。
    #[serde(default)]
    pub cancelled: bool,
    /// 候选模型总数。
    #[serde(default)]
    pub total: usize,
    /// 已检查数量。
    #[serde(default)]
    pub checked: usize,
    /// 当前正在验证的模型名（或错误文案）。
    #[serde(default)]
    pub current_model: String,
    /// 验证成功、需按原名追加的模型。
    #[serde(default)]
    pub other_models: Vec<String>,
    /// 本轮扫描时 libvmaf_cuda 是否可用。
    #[serde(default)]
    pub cuda_available: bool,
    /// 扫描/启动级错误（单模型验证失败只跳过，不算错误）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// `GET/POST/DELETE /tools/vmaf-model-check` 响应信封（additive）。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmafModelCheckEnvelope {
    /// 当前/最近一轮检查快照；`None` = 本进程尚未启动/服务重启后丢失（序列化为 `null`）。
    #[serde(default)]
    pub check: Option<VmafModelCheckDto>,
    /// 最近一次 VMAF 扫描/滤镜查询错误（无则省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scan_error: Option<String>,
    /// 当前扫描到的内置 VMAF 模型名（检查完成后即最新列表）。
    #[serde(default)]
    pub vmaf_models: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn vmaf_model_check_envelope_contract() {
        // 未启动：check 显式为 null（不以缺省混淆）；scan_error 缺省省略；vmaf_models 恒为数组。
        let empty = serde_json::to_value(VmafModelCheckEnvelope::default()).expect("序列化信封");
        assert_eq!(
            empty["check"],
            Value::Null,
            "check=null 表示未启动/重启丢失"
        );
        assert!(empty.get("scan_error").is_none(), "无错误时省略 scan_error");
        assert_eq!(empty["vmaf_models"], json!([]));

        // 完整信封反序列化（字段名/可选 error 保持 snake_case 缺省语义）。
        let parsed: VmafModelCheckEnvelope = serde_json::from_value(json!({
            "check": {
                "running": true,
                "finished": false,
                "cancelled": false,
                "total": 2,
                "checked": 1,
                "current_model": "vmaf_v0.6.1",
                "other_models": ["vmaf_v0.6.1"],
                "cuda_available": true
            },
            "scan_error": "当前 FFmpeg 不支持 libvmaf 滤镜",
            "vmaf_models": ["vmaf_v0.6.1", "vmaf_v1.0.16_3d0h"]
        }))
        .expect("反序列化信封");
        let check = parsed.check.as_ref().expect("check 存在");
        assert!(check.running && !check.finished && !check.cancelled);
        assert_eq!((check.total, check.checked), (2, 1));
        assert_eq!(check.current_model, "vmaf_v0.6.1");
        assert_eq!(check.other_models, vec!["vmaf_v0.6.1".to_owned()]);
        assert!(check.cuda_available);
        assert_eq!(check.error, None);
        assert_eq!(
            parsed.scan_error.as_deref(),
            Some("当前 FFmpeg 不支持 libvmaf 滤镜")
        );
        assert_eq!(parsed.vmaf_models.len(), 2);

        // 错误/取消快照也按约定字段名序列化。
        let failed = VmafModelCheckDto {
            finished: true,
            error: Some("当前 FFmpeg 不支持 libvmaf 滤镜".to_owned()),
            ..VmafModelCheckDto::default()
        };
        let value = serde_json::to_value(&failed).expect("序列化快照");
        assert_eq!(value["finished"], true);
        assert_eq!(value["error"], "当前 FFmpeg 不支持 libvmaf 滤镜");
        assert_eq!(value["running"], false);
    }

    #[test]
    fn probe_raw_dto_serialize_snake_case() {
        let dto = ProbeRawDto {
            raw: "{\n  \"format\": {}\n}\n".to_owned(),
            ffprobe: "/opt/ffprobe".to_owned(),
            elapsed_ms: 12,
        };
        let value = serde_json::to_value(&dto).expect("序列化 ProbeRawDto");
        assert_eq!(
            value,
            json!({
                "raw": "{\n  \"format\": {}\n}\n",
                "ffprobe": "/opt/ffprobe",
                "elapsed_ms": 12
            })
        );
        let object = value.as_object().expect("对象");
        assert_eq!(object.len(), 3);
        assert!(object.contains_key("raw"));
        assert!(object.contains_key("ffprobe"));
        assert!(object.contains_key("elapsed_ms"));
        let parsed: ProbeRawDto = serde_json::from_value(value).expect("反序列化 ProbeRawDto");
        assert_eq!(parsed, dto);
    }
}
