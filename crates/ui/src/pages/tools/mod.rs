//! 集成工具页面：混流、合并、抽流、质量评测、比特率可视化、Whisper 字幕。
//!
//! 架构：
//! - 每个工具页定义自己的 `XxxPageState`（页面局部状态）与
//!   `pub fn render(app: &AppState, ui: &mut egui::Ui, page: &mut XxxPageState)`；
//! - 本文件负责二级导航 + 路由 + 页面状态存取（egui 临时数据，不改 `AppState`）；
//! - 数据/执行通过 [`ToolsHost`] 注入（app 侧实现）；未接线时页面仍可编辑参数，
//!   执行按钮置灰并提示「等待接线」。
//! - 执行语义逐工具对齐 3FUI：混流/合并/Whisper 只加入编码队列，抽流只直接执行
//!   （带进度/取消），比特率只分析，质量评测后台执行；不再有通用的「立即执行/加入队列」
//!   双模式或强制的「生成命令预览」门槛。
//! - 拖放：各工具页支持从文件管理器拖入文件/目录（目录展开为顶层文件）。Wayland 下
//!   部分合成器不提供跨应用拖放，此时仍可用路径框/文件选择器。

pub mod bitrate;
pub mod concat;
pub mod extract;
pub mod mux;
pub mod quality;
pub mod whisper;

use std::path::{Path, PathBuf};
use std::sync::mpsc::Sender;
use std::sync::{Arc, Mutex, OnceLock};

use eframe::egui;
use ffmpegfreeui_rs_core::ffmpeg::{FeatureProgramsTable, FfmpegFeature};
use ffmpegfreeui_rs_core::probe::MediaInfo;
use ffmpegfreeui_rs_core::settings::DataPaths;
use ffmpegfreeui_rs_core::tools::ToolCommand;
use ffmpegfreeui_rs_core::tools::bitrate::{BitratePrecision, BitrateView};
use ffmpegfreeui_rs_core::tools::extract::ExtractTarget;
use ffmpegfreeui_rs_core::tools::mux::{MuxDefaults, MuxInput};
use ffmpegfreeui_rs_core::tools::quality::page::{QualityPageConfig, QualityRunSnapshot};
use ffmpegfreeui_rs_core::tools::quality::{QualityCommand, QualityJob};
use ffmpegfreeui_rs_core::tools::whisper::WhisperOptions;
use ffmpegfreeui_rs_platform::ffmpeg::FfmpegCapabilities;

use crate::events::UiCommand;
use crate::pages::{sub_nav, sub_nav_panel};
use crate::state::{AppState, TOOLS_NAV, ToolsPage};
use crate::theme::{self, Theme};
use crate::widgets;

// ---------------------------------------------------------------------------
// 工具宿主桥（app 侧实现；未接线时执行按钮不可用）
// ---------------------------------------------------------------------------

/// 工具页通知等级。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolNotifyLevel {
    /// 信息。
    Info,
    /// 成功。
    Success,
    /// 警告。
    Warning,
    /// 错误。
    Error,
}

/// 需要宿主预写的辅助文件（如 concat 清单）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExtraFile {
    /// 文件路径。
    pub path: PathBuf,
    /// 文本内容(UTF-8)。
    pub contents: String,
}

/// 工具页运行时临时目录根：`<data>/tmp/tools`。
///
/// 便携版约定：运行期产生的中间文件（合并清单、质量评测 stats 等）一律落在数据目录的
/// 运行时临时区（[`DataPaths::tmp_dir`]）下，不写系统 `%TEMP%`；该目录可随
/// `<data>/tmp` 的过期清理一并回收（见 `core::portable_temp`）。
pub(crate) fn tmp_dir(data: &DataPaths) -> PathBuf {
    data.tmp_dir.join("tools")
}

/// 一次「加入编码队列」请求（3FUI 工具入队：任务名 + 输入/输出 + 命令 + 辅助文件）。
#[derive(Debug, Clone, PartialEq)]
pub struct ToolRunRequest {
    /// 队列任务使用的 FFmpeg 功能（合并=Concat、混流=Mux、Whisper=Primary）。
    pub feature: FfmpegFeature,
    /// 队列任务名（3FUI 如 `混流任务 HHmmss`）。
    pub task_name: String,
    /// 队列任务输入文件（混流/合并为第一个输入，Whisper 为输入媒体）。
    pub input: Option<PathBuf>,
    /// 待执行命令（3FUI 每个工具入队一条）。
    pub commands: Vec<ToolCommand>,
    /// 入队前需要写入的辅助文件（concat 清单）。
    pub extra_files: Vec<ExtraFile>,
    /// 是否允许参与自动调度（3FUI：混流/合并 False，Whisper 默认 True；
    /// 引擎仍会再与全局自动开始设置取与）。
    pub allow_auto_start: bool,
    /// Web 适配：结构化工具请求（服务端 `/tools/{tool}/plan|run` 需要完整参数；
    /// 原生宿主忽略该字段，继续使用上面的命令/辅助文件路径）。
    pub server: Option<ServerToolRequest>,
}

/// Web 端工具请求的结构化参数（映射为 `/tools/{tool}/run` 的 DTO 请求体）。
///
/// 服务端 `/tools/{tool}/run` 按工具接收完整参数（文件列表/流选择/输出/模型等），
/// 而原生 `ToolRunRequest` 只带本地构建好的命令；浏览器不能本地构建/校验命令，
/// 因此以核心类型携带结构化参数，由 `ui-web` 的宿主映射为 JSON 请求。
#[derive(Debug, Clone, PartialEq)]
pub enum ServerToolRequest {
    /// 合并（`/tools/concat/run`）。
    Concat {
        /// 输入文件（按拼接顺序）。
        files: Vec<std::path::PathBuf>,
        /// 输出文件。
        output: std::path::PathBuf,
    },
    /// 混流（`/tools/mux/run`）。
    Mux {
        /// 输入文件与流选择。
        files: Vec<MuxInput>,
        /// 输出文件。
        output: std::path::PathBuf,
        /// 默认流设置。
        defaults: MuxDefaults,
        /// 章节来源行。
        chapters_from: Option<usize>,
        /// 元数据来源行。
        metadata_from: Option<usize>,
    },
    /// 抽流（`/tools/extract/run`）。
    Extract {
        /// 源文件。
        source: std::path::PathBuf,
        /// 输出目录（空 = 源文件目录）。
        output_dir: String,
        /// 抽流目标。
        targets: Vec<ExtractTarget>,
    },
    /// 质量评测（`/tools/quality/run`）。
    Quality {
        /// 评测任务。
        job: Box<QualityJob>,
        /// 本地规划的命令（预失败项/展示用）。
        commands: Vec<QualityCommand>,
        /// AUTO/手动模型说明。
        note: String,
        /// 是否保留已有成绩（只跑缺失项）。
        preserve_existing: bool,
        /// 当前页面配置（Web 持久化：随质量 run 请求携带 `page_config`，路由级写入
        /// 页面存储；桌面宿主忽略，仍走本地文件桥）。
        page_config: Option<Box<QualityPageConfig>>,
    },
    /// 比特率分析（`/tools/bitrate/run`）。
    Bitrate {
        /// 待分析文件。
        files: Vec<bitrate::BitrateRequestFile>,
        /// 聚合精度。
        precision: BitratePrecision,
        /// 查看类型。
        view: BitrateView,
    },
    /// Whisper 字幕（`/tools/whisper/run`）。
    Whisper {
        /// Whisper 参数。
        options: Box<WhisperOptions>,
    },
}

impl ServerToolRequest {
    /// 该请求使用的 FFmpeg 功能（3FUI：合并/混流/Whisper 主功能/…）。
    #[must_use]
    pub fn feature(&self) -> FfmpegFeature {
        match self {
            Self::Concat { .. } => FfmpegFeature::Concat,
            Self::Mux { .. } => FfmpegFeature::Mux,
            Self::Extract { .. } => FfmpegFeature::Extract,
            Self::Quality { .. } => FfmpegFeature::Quality,
            Self::Bitrate { .. } => FfmpegFeature::Bitrate,
            Self::Whisper { .. } => FfmpegFeature::PrimaryEncode,
        }
    }

    /// 稳定工具名（与 `/tools/{tool}` 路由一致）。
    #[must_use]
    pub fn tool_id(&self) -> &'static str {
        match self {
            Self::Concat { .. } => "concat",
            Self::Mux { .. } => "mux",
            Self::Extract { .. } => "extract",
            Self::Quality { .. } => "quality",
            Self::Bitrate { .. } => "bitrate",
            Self::Whisper { .. } => "whisper",
        }
    }
}

/// Web 端同步探测缓存未命中时宿主返回的固定中文提示（见 `ui-web::core::tools`）。
pub const PROBE_PENDING_MESSAGE: &str = "正在读取媒体信息…";

/// 同步探测错误是否为「异步探测进行中」的固定提示。
#[must_use]
pub fn is_probe_pending(error: &str) -> bool {
    error == PROBE_PENDING_MESSAGE
}

/// Web 端操作按钮的禁用原因（原生恒为 `None`，保持原有行为）。
#[must_use]
pub fn action_disabled_reason(app: &AppState) -> Option<String> {
    #[cfg(target_arch = "wasm32")]
    {
        app.capabilities_disabled_reason()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = app;
        None
    }
}

/// Web 端 Whisper 滤镜缺失时的禁用原因（原生保持原行为：仅禁用按钮不显示原因）。
#[must_use]
pub fn whisper_filter_disabled_reason(available: Option<bool>) -> Option<&'static str> {
    #[cfg(target_arch = "wasm32")]
    {
        (available == Some(false))
            .then_some("当前 FFmpeg 缺少 whisper 滤镜，无法添加 Whisper 字幕任务")
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let _ = available;
        None
    }
}

// ---------------------------------------------------------------------------
// 质量评测页持久化宿主（Web 宿主提供；桌面不提供 → 继续本地 `QualityPage.json` 文件桥）
// ---------------------------------------------------------------------------

/// 服务端质量页 blocked 原因 + 中文消息（页面文件损坏/字段非法/版本较新）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualityPageBlockedView {
    /// `corrupt` / `invalid` / `version_newer`。
    pub reason: String,
    /// 面向用户的简体中文提示（服务端返回，沿用桌面加载文案）。
    pub message: String,
}

/// 质量页 GET 视图（`GET /api/v1/quality/page` 的客户端映射）。
#[derive(Debug, Clone, Default)]
pub struct QualityPageHostView {
    /// 规范化 v4 文档（缺失/blocked 时为 `None`）。
    pub document: Option<serde_json::Value>,
    /// 当前活动中质量运行 id（刷新后据此附着轮询）。
    pub active_run_id: Option<String>,
    /// 产生当前 evaluation 的最近 Web 运行 id（终态回读校验用）。
    pub evaluation_run_id: Option<String>,
    /// blocked 状态（正常/缺失为 `None`）。
    pub blocked: Option<QualityPageBlockedView>,
    /// 宿主按 core 共享还原逻辑恢复的运行快照（含 frames；blocked 时为 `None`）。
    ///
    /// 共享页面在应用 Ready 视图时把该快照写回 [`quality::QualityRunState`]（若当前
    /// 未运行），用于刷新/首次进入恢复表格与图表曲线；活动运行由宿主重建跟踪并轮询。
    pub snapshot: Option<QualityRunSnapshot>,
}

/// 质量页宿主加载状态。
#[derive(Debug, Clone)]
pub enum QualityPageHostLoad {
    /// 已发起 GET，等待结果（首次加载门控开始评测/配置写）。
    Loading,
    /// 已取得服务端视图（含空页面/blocked）。
    Ready(Box<QualityPageHostView>),
    /// 读取失败（404/405/网络/500 等；不静默回退本地文件路径）。
    Failed(String),
}

/// 质量页持久化宿主共享状态快照（页面每帧读取）。
#[derive(Debug, Clone, Default)]
pub struct QualityPageHostSnapshot {
    /// 当前加载状态（`None` = 尚未请求）。
    pub load: Option<QualityPageHostLoad>,
    /// 每次加载状态变化自增（页面据此应用一次配置/错误）。
    pub load_revision: u64,
    /// 最近一次待展示的宿主错误（读取/保存/动作），`error_revision` 自增表示新事件。
    pub error: Option<String>,
    /// 错误事件序号。
    pub error_revision: u64,
    /// 是否有配置保存在途。
    pub saving: bool,
    /// 是否有待保存/重试的配置（运行中冻结或失败积压）。
    pub save_pending: bool,
    /// 会话代次：登出/401/重置时自增，页面据此清理本地持久化状态并重新 GET。
    pub epoch: u64,
}

/// 质量页持久化宿主共享状态（ui-web 异步更新；共享页面每帧读取）。
#[derive(Debug, Default)]
pub struct QualityPageHostState {
    inner: Mutex<QualityPageHostSnapshot>,
}

impl QualityPageHostState {
    /// 新建空状态。
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, QualityPageHostSnapshot> {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// 当前快照。
    #[must_use]
    pub fn snapshot(&self) -> QualityPageHostSnapshot {
        self.lock().clone()
    }

    /// 首次请求开始：仅当尚未有加载结果时进入 `Loading`。
    pub fn begin_load(&self) {
        let mut snapshot = self.lock();
        if snapshot.load.is_none() {
            snapshot.load = Some(QualityPageHostLoad::Loading);
            snapshot.load_revision = snapshot.load_revision.wrapping_add(1);
        }
    }

    /// 应用成功读取的服务端视图。
    pub fn apply_load(&self, view: QualityPageHostView) {
        let mut snapshot = self.lock();
        snapshot.load = Some(QualityPageHostLoad::Ready(Box::new(view)));
        snapshot.load_revision = snapshot.load_revision.wrapping_add(1);
        if snapshot.error.take().is_some() {
            snapshot.error_revision = snapshot.error_revision.wrapping_add(1);
        }
    }

    /// 应用首次读取失败（明确报错；不进入无持久化回退路径）。
    pub fn apply_load_error(&self, message: String) {
        let mut snapshot = self.lock();
        snapshot.load = Some(QualityPageHostLoad::Failed(message.clone()));
        snapshot.load_revision = snapshot.load_revision.wrapping_add(1);
        snapshot.error = Some(message);
        snapshot.error_revision = snapshot.error_revision.wrapping_add(1);
    }

    /// 记录一条宿主错误（保存/动作/终态回读失败）。
    pub fn set_error(&self, message: String) {
        let mut snapshot = self.lock();
        snapshot.error = Some(message);
        snapshot.error_revision = snapshot.error_revision.wrapping_add(1);
    }

    /// 清除当前宿主错误。
    pub fn clear_error(&self) {
        let mut snapshot = self.lock();
        if snapshot.error.take().is_some() {
            snapshot.error_revision = snapshot.error_revision.wrapping_add(1);
        }
    }

    /// 更新配置保存单飞/积压状态。
    pub fn set_saving(&self, saving: bool, save_pending: bool) {
        let mut snapshot = self.lock();
        snapshot.saving = saving;
        snapshot.save_pending = save_pending;
    }

    /// 更新 Ready 视图中的活动/评估运行 id（运行开始/终态；不触发配置重放）。
    pub fn update_run_ids(&self, active_run_id: Option<String>, evaluation_run_id: Option<String>) {
        let mut snapshot = self.lock();
        if let Some(QualityPageHostLoad::Ready(view)) = snapshot.load.as_mut() {
            view.active_run_id = active_run_id;
            view.evaluation_run_id = evaluation_run_id;
        }
    }

    /// 会话结束/重置：清空加载、错误与待保存状态并自增代次。
    pub fn reset_session(&self) {
        let mut snapshot = self.lock();
        snapshot.epoch = snapshot.epoch.wrapping_add(1);
        snapshot.load = None;
        snapshot.load_revision = snapshot.load_revision.wrapping_add(1);
        snapshot.error = None;
        snapshot.error_revision = snapshot.error_revision.wrapping_add(1);
        snapshot.saving = false;
        snapshot.save_pending = false;
    }
}

/// 质量页持久化宿主能力（Web/`HttpToolsHost` 实现；桌面宿主不提供）。
pub trait QualityPagePersistence: Send + Sync {
    /// 当前共享状态快照（UI 每帧轮询）。
    fn snapshot(&self) -> QualityPageHostSnapshot;
    /// 启动/重试首次页面读取（幂等；宿主负责单飞、失败退避与会话判断）。
    fn ensure_loaded(&self);
    /// 以服务端为准重新读取页面（动作/保存失败后对齐；可选实现）。
    fn reload(&self) {}
    /// 保存当前页面配置（宿主负责单飞/合并/失败重试；运行中冻结）。
    fn save_config(&self, _config: QualityPageConfig);
    /// 清除记录（`path=None` 清除全部）；本地 UI 语义已先行。
    fn clear_records(&self, _path: Option<String>);
    /// 移除文件（`all=true` 移除全部候选与记录）；本地 UI 语义已先行。
    ///
    /// `config` 为本地移除后的当前页面配置：宿主据此在 remove 成功后对齐保存基线、
    /// 串行化/失效移除前的在途配置保存，并补发与 UI 一致的最新配置。
    fn remove_files(&self, _paths: Vec<String>, _all: bool, _config: QualityPageConfig);
}

/// 工具页数据/执行宿主（app 侧实现）。
pub trait ToolsHost: Send + Sync {
    /// 下发 8 功能当前解析路径表（宿主按路径变化失效能力/VMAF 缓存）。
    fn apply_feature_paths(&self, _table: FeatureProgramsTable) {}
    /// 显示用 ffmpeg 路径（按功能）。
    fn ffmpeg_display(&self, feature: FfmpegFeature) -> String;
    /// 显示用 ffprobe 路径（按功能）。
    fn ffprobe_display(&self, feature: FfmpegFeature) -> String;
    /// 本机 ffmpeg 能力（未探测时 `None`）。
    fn capabilities(&self) -> Option<FfmpegCapabilities>;
    /// `ffmpeg -h filter=libvmaf` 输出（VMAF 默认模型探测用；不可用时 `None`）。
    fn vmaf_filter_help(&self) -> Option<String>;
    /// 从 ffmpeg 二进制/运行库扫描到的内置 VMAF 模型名（用于列出 V0.6/V1/HDR 模型）。
    ///
    /// 默认返回空（宿主未实现时退回 `core` 的旧内置候选列表）。
    fn vmaf_model_names(&self) -> Vec<String> {
        Vec::new()
    }
    /// 用对应功能的 ffprobe 探测媒体信息（同步；宿主可内部缓存）。
    fn probe_media(&self, feature: FfmpegFeature, path: &Path) -> Result<MediaInfo, String>;
    /// 启动媒体流选择器的后台探测（3FUI `ffprobe -hide_banner <file>`，30s 超时/可取消）。
    ///
    /// 返回共享状态供 UI 每帧轮询；宿主未实现返回 `None`（UI 提示不可用）。
    fn start_stream_probe(
        &self,
        _feature: FfmpegFeature,
        _path: PathBuf,
    ) -> Option<Arc<crate::pages::preset_panel::stream_selector::StreamProbeState>> {
        None
    }
    /// 请求取消当前媒体流选择器探测（关闭窗口/宿主退出）。
    fn cancel_stream_probe(&self) {}
    /// 把工具命令加入编码队列（混流/合并/Whisper 唯一执行方式）。
    fn submit_queue(&self, request: ToolRunRequest);
    /// 推一条通知。
    fn notify(&self, level: ToolNotifyLevel, text: String);

    /// 抽流共享状态（宿主实现后 UI 每帧轮询；未实现 = 不支持直接执行）。
    fn extract_run_state(&self) -> Option<Arc<extract::ExtractRunState>> {
        None
    }

    /// 直接执行抽流命令（带进度/取消）；`duration` 为源文件总时长（秒）。
    fn start_extract(
        &self,
        _source: PathBuf,
        _commands: Vec<ToolCommand>,
        _duration: f64,
    ) -> Result<(), String> {
        Err("当前工具运行器不支持抽流".to_owned())
    }

    /// 请求取消当前抽流。
    fn cancel_extract(&self) -> bool {
        false
    }

    /// 比特率分析共享状态（宿主实现后 UI 每帧轮询）。
    fn bitrate_run_state(&self) -> Option<Arc<bitrate::BitrateRunState>> {
        None
    }

    /// 启动多文件比特率分析（后台）。
    fn start_bitrate_run(
        &self,
        _requests: Vec<bitrate::BitrateRequestFile>,
        _precision: ffmpegfreeui_rs_core::tools::bitrate::BitratePrecision,
        _view: ffmpegfreeui_rs_core::tools::bitrate::BitrateView,
    ) -> Result<(), String> {
        Err("当前工具运行器不支持比特率分析".to_owned())
    }

    /// 请求停止比特率分析。
    fn cancel_bitrate_run(&self) -> bool {
        false
    }

    /// 当前 ffmpeg 的 libvmaf 是否支持 HDR 模型(zimg)。
    fn vmaf_hdr_available(&self) -> bool {
        true
    }

    /// 本机是否支持 `libvmaf_cuda`。
    fn vmaf_cuda_available(&self) -> bool {
        self.capabilities()
            .is_some_and(|capabilities| capabilities.filters.contains("libvmaf_cuda"))
    }

    /// 重新扫描 VMAF 模型列表（默认无操作；宿主可后台重扫）。
    fn refresh_vmaf_models(&self) {}

    /// 检查其他 VMAF 模型：后台刷新扫描 → 对未列出候选逐个验证（3FUI 10s/个、串行）。
    ///
    /// 返回共享状态供 UI 每帧轮询；宿主未实现返回 `None`（UI 提示不支持）。
    fn start_vmaf_model_check(&self) -> Option<Arc<quality::VmafModelCheckState>> {
        None
    }

    /// 当前「检查其他 VMAF 模型」共享状态（未开始/已清理时为 `None`）。
    fn vmaf_model_check_state(&self) -> Option<Arc<quality::VmafModelCheckState>> {
        None
    }

    /// 请求取消「检查其他 VMAF 模型」。
    fn cancel_vmaf_model_check(&self) {}

    /// 最近一次 VMAF 模型扫描/滤镜查询错误（3FUI 查询失败提示；`None` = 正常）。
    fn vmaf_model_scan_error(&self) -> Option<String> {
        None
    }

    /// 质量评测共享状态（宿主实现后 UI 每帧轮询）。
    fn quality_run_state(&self) -> Option<std::sync::Arc<quality::QualityRunState>> {
        None
    }

    /// 请求取消当前质量评测（默认无操作）。
    fn cancel_quality_run(&self) -> bool {
        false
    }

    /// 提交一轮质量评测（宿主后台按顺序执行命令并更新共享状态）。
    fn submit_quality_run(
        &self,
        _job: ffmpegfreeui_rs_core::tools::quality::QualityJob,
        _commands: Vec<ffmpegfreeui_rs_core::tools::quality::QualityCommand>,
        _note: String,
        _preserve_existing: bool,
    ) -> Result<(), String> {
        Err("当前工具运行器不支持质量评测".to_owned())
    }

    /// 提交一轮质量评测并附带当前页面配置（Web 持久化：随 run 请求发送 `page_config`）。
    ///
    /// 桌面宿主未实现质量页持久化，默认忽略 `page_config` 并转发到
    /// [`ToolsHost::submit_quality_run`]，保持既有本地文件桥行为不变。
    fn submit_quality_run_with_page_config(
        &self,
        job: ffmpegfreeui_rs_core::tools::quality::QualityJob,
        commands: Vec<ffmpegfreeui_rs_core::tools::quality::QualityCommand>,
        note: String,
        preserve_existing: bool,
        _page_config: Option<QualityPageConfig>,
    ) -> Result<(), String> {
        self.submit_quality_run(job, commands, note, preserve_existing)
    }

    /// 质量页持久化宿主（默认 `None` = 桌面本地 `QualityPage.json` 文件桥）。
    fn quality_page_persistence(&self) -> Option<Arc<dyn QualityPagePersistence>> {
        None
    }
}

static HOST: OnceLock<Arc<dyn ToolsHost>> = OnceLock::new();

/// 安装工具宿主（app 启动时调用一次）。
pub fn install_host(host: Arc<dyn ToolsHost>) -> Result<(), Arc<dyn ToolsHost>> {
    HOST.set(host)
}

/// 当前宿主（未接线时为 `None`）。
pub fn host() -> Option<Arc<dyn ToolsHost>> {
    HOST.get().cloned()
}

/// 是否已接线。
pub fn host_installed() -> bool {
    HOST.get().is_some()
}

// ---------------------------------------------------------------------------
// 共用 UI 辅助
// ---------------------------------------------------------------------------

/// 集成工具容器：二级导航 + 20px 内边距的工具页内容（页面状态存 egui 临时数据）。
pub fn show(state: &mut AppState, ui: &mut egui::Ui, _cmd_tx: &Sender<UiCommand>) {
    let theme = state.theme;
    sub_nav_panel("tools-subnav", theme.subnav_width, &theme).show(ui, |ui| {
        ui.spacing_mut().item_spacing.y = 0.0;
        let filter = state.nav_filter.clone();
        if let Some(page) = sub_nav(
            ui,
            "tools-subnav-scroll",
            TOOLS_NAV,
            state.tools_page,
            &filter,
            ToolsPage::title,
        ) {
            state.tools_page = page;
        }
    });

    let page = state.tools_page;
    // 检查其他 VMAF 模型仅在质量评测页可见；切到其他工具页即中止后台验证（串行进程）。
    if page != ToolsPage::Quality
        && let Some(host) = host()
    {
        host.cancel_vmaf_model_check();
    }
    let ctx = ui.ctx().clone();
    egui::Frame::NONE
        .inner_margin(egui::Margin::same(theme.page_padding as i8))
        .show(ui, |ui| {
            // 工具内容使用统一的页/card 内边距后的全部可用宽度：右侧与左侧同留
            // `theme.page_padding`，不再用固定 848px 上限在宽窗留下额外空白。
            let content_width = ui.available_width();
            ui.set_max_width(content_width);
            let tool_page_rect = ui.available_rect_before_wrap();
            if !host_installed() {
                render_host_banner(ui, theme);
            }
            render_web_capability_banner(ui, state, theme);
            // 工具页按原版 1200×700 的紧凑首屏排版；列表自己消耗剩余高度并滚动。
            // 不再无条件套整页 ScrollArea，否则可用高度为无穷，Dock Fill 列表与底栏无法对齐，
            // 还会让本来应完整可见的按钮/参数掉到首屏之外。
            let _ = page;
            match page {
                ToolsPage::Concat => with_page_state(&ctx, "tools-concat", |page_state| {
                    concat::render(state, ui, page_state);
                }),
                ToolsPage::Mux => with_page_state(&ctx, "tools-mux", |page_state| {
                    mux::render(state, ui, page_state);
                }),
                ToolsPage::Extract => with_page_state(&ctx, "tools-extract", |page_state| {
                    extract::render(state, ui, page_state);
                }),
                ToolsPage::Quality => with_page_state(&ctx, "tools-quality", |page_state| {
                    quality::render(state, ui, page_state);
                }),
                ToolsPage::Bitrate => with_page_state(&ctx, "tools-bitrate", |page_state| {
                    bitrate::render(state, ui, page_state);
                }),
                ToolsPage::Whisper => with_page_state(&ctx, "tools-whisper", |page_state| {
                    whisper::render(state, ui, page_state);
                }),
            }
            // 工具页内容区登记为 Page 目标（严格原版）：图表等页面内滚轮消费者
            // 跟随所在 Page（系统 0 下仍按 40 设备像素缩放），内部 Rows/Page 滚动区优先。
            crate::wheel::record_scroll_target_rect(
                ui,
                tool_page_rect,
                crate::wheel::TargetKind::Page,
                0.0,
                tool_page_rect.height(),
            );
        });
}

/// 取页面状态 → 渲染 → 写回（页面状态用 egui 临时数据保存）。
fn with_page_state<T: Default + Clone + Send + Sync + 'static>(
    ctx: &egui::Context,
    key: &'static str,
    render: impl FnOnce(&mut T),
) {
    let id = egui::Id::unique(key);
    let mut page_state = ctx.data(|data| data.get_temp::<T>(id)).unwrap_or_default();
    render(&mut page_state);
    ctx.data_mut(|data| data.insert_temp(id, page_state));
}

/// 3FUI 平铺分组（共享设置/工具/监控布局原语）。
pub(crate) use crate::components::settings::flat_group;

// ---------------------------------------------------------------------------
// 3FUI 集成工具布局原语（对齐 6.6.8 `Form_v6_集成工具_*` 的 Panel 行）
// ---------------------------------------------------------------------------

/// 3FUI 行内常驻短标签（`HtmlColorLabel` 文案，小号弱化色）。
pub(crate) fn inline_label(ui: &mut egui::Ui, text: impl Into<String>) -> egui::Response {
    let theme = theme::current(ui.ctx());
    ui.label(
        egui::RichText::new(text.into())
            .size(theme.font_small)
            .color(theme.text_secondary),
    )
}

/// 行内说明（弱化小字；与 3FUI `HtmlColorLabel` 说明同义）。
pub(crate) fn inline_note(ui: &mut egui::Ui, text: impl Into<String>) -> egui::Response {
    let theme = theme::current(ui.ctx());
    ui.label(
        egui::RichText::new(text.into())
            .size(theme.font_small)
            .color(theme.text_weak),
    )
}

/// 3FUI 行容器：固定行高 + 行内间距 10（`JustEmptyControl` 10 宽）。
pub(crate) fn tool_row_sized(
    ui: &mut egui::Ui,
    height: f32,
    add_contents: impl FnOnce(&mut egui::Ui),
) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        ui.set_min_height(height);
        add_contents(ui);
    });
}

/// 3FUI 42px 参数行（控件行）。
pub(crate) fn tool_row(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) {
    tool_row_sized(ui, 42.0, add_contents);
}

/// 固定宽高的行内单元格（`set_min_width` 保证列宽不被内容收缩）。
pub(crate) fn cell(
    ui: &mut egui::Ui,
    width: f32,
    height: f32,
    add_contents: impl FnOnce(&mut egui::Ui),
) {
    ui.allocate_ui_with_layout(
        egui::vec2(width, height),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_width(width);
            add_contents(ui);
        },
    );
}

/// 3FUI 语义色工具按钮（Green/Blue/Red/Orange 仅改变文字色，灰底/圆角由公共原语统一）。
pub(crate) fn tone_button(
    ui: &mut egui::Ui,
    text: &str,
    tone: widgets::ButtonTone,
    width: f32,
) -> egui::Response {
    widgets::semantic_button(ui, text, tone, width)
}

/// 工具页标题与说明同一行，宽窗不换行；保留响应供附加信息图标 tooltip 使用。
pub(crate) fn page_title(ui: &mut egui::Ui, title: &str, description: &str) -> egui::Response {
    widgets::inline_title_description(ui, title, description)
}

/// 宿主未接线提示条。
fn render_host_banner(ui: &mut egui::Ui, theme: Theme) {
    egui::Frame::NONE
        .fill(egui::Color32::from_rgba_unmultiplied(
            theme.warning.r(),
            theme.warning.g(),
            theme.warning.b(),
            30,
        ))
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                widgets::chip(ui, "工具运行器不可用", theme.warning);
                widgets::wrapped_label(
                    ui,
                    "仍可编辑参数并复制命令行；入队/执行/ffprobe 探测需要可用的 ffmpeg 路径。",
                    theme.text_secondary,
                    theme.font_small,
                );
            });
        });
    ui.add_space(6.0);
}

/// 路径输入行（默认使用系统「打开文件」选择器）。
pub fn path_row(
    ui: &mut egui::Ui,
    label: &str,
    tooltip: &str,
    value: &mut String,
    placeholder: &str,
) -> bool {
    path_row_with_picker(
        ui,
        label,
        tooltip,
        value,
        placeholder,
        widgets::PathPickMode::File,
    )
}

/// 带系统文件选择器的路径行（`mode` 决定文件/保存文件/文件夹）。
pub fn path_row_with_picker(
    ui: &mut egui::Ui,
    label: &str,
    tooltip: &str,
    value: &mut String,
    placeholder: &str,
    mode: widgets::PathPickMode,
) -> bool {
    let mut changed = false;
    widgets::labeled_row(ui, widgets::RowLabel::new(label).tooltip(tooltip), |ui| {
        changed = widgets::path_field(
            ui,
            ("tools-path", label),
            value,
            placeholder,
            520.0,
            mode,
            label,
        )
        .changed();
    });
    changed
}

/// 可编辑路径列表（字符串），带添加/上移/下移/删除。
///
/// 列表占满可用宽度并**单独成行**（列表 + 按钮上下排列），避免超宽标签行把卡片撑出页面。
pub fn editable_paths(
    ui: &mut egui::Ui,
    id: &'static str,
    label: &str,
    items: &mut Vec<String>,
    max_height: f32,
) -> bool {
    let theme = theme::current(ui.ctx());
    ui.label(
        egui::RichText::new(label)
            .size(theme.font_small)
            .color(theme.text_secondary),
    );
    let width = ui.available_width();
    let list_height = (max_height + 6.0).min(ui.available_height().max(40.0));
    let outcome = ui
        .allocate_ui_with_layout(
            egui::vec2(width, list_height),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.set_width(width);
                let mut selected = None;
                let outcome = widgets::editable_list(ui, id, items, &mut selected, max_height);
                (outcome, selected)
            },
        )
        .inner;
    let (outcome, _selected) = outcome;
    let mut changed = outcome.changed;
    let browse_files = widgets::secondary_button(ui, "添加文件…")
        .on_hover_text("使用系统文件选择器添加一个或多个文件")
        .clicked();
    if let Some(paths) = crate::native_picker::pick_paths(
        ui.ctx(),
        egui::Id::unique(("tools-editable-paths", id)),
        crate::native_picker::FallbackPickKind::Files,
        label,
        &[
            (
                "媒体文件",
                &[
                    "mp4", "mkv", "webm", "mov", "avi", "ts", "m2ts", "flv", "mp3", "wav", "flac",
                    "m4a", "aac",
                ],
            ),
            ("所有文件", &["*"]),
        ],
        None,
        None,
        browse_files,
    ) {
        for path in paths {
            let text = path.to_string_lossy().into_owned();
            if !items.contains(&text) {
                items.push(text);
            }
        }
        changed = true;
    }
    if let Some(action) = outcome.action {
        match action {
            widgets::ListAction::Remove(index) if index < items.len() => {
                items.remove(index);
                changed = true;
            }
            widgets::ListAction::MoveUp(index) if index > 0 => {
                items.swap(index - 1, index);
                changed = true;
            }
            widgets::ListAction::MoveDown(index) if index + 1 < items.len() => {
                items.swap(index, index + 1);
                changed = true;
            }
            _ => {}
        }
    }
    ui.horizontal(|ui| {
        if widgets::secondary_button(ui, "添加文件").clicked() {
            items.push(String::new());
            changed = true;
        }
        widgets::wrapped_label(
            ui,
            "每行一个文件路径；↑/↓ 调整顺序，点右侧按钮删除。",
            theme.text_weak,
            theme.font_small,
        );
    });
    changed
}

/// 提交入队请求（未接线返回 `false`）。
pub fn submit_queue(
    feature: FfmpegFeature,
    task_name: &str,
    input: Option<PathBuf>,
    commands: Vec<ToolCommand>,
) -> bool {
    submit_queue_with_files(feature, task_name, input, commands, Vec::new(), false)
}

/// 提交允许参与自动调度的入队请求(3FUI Whisper)。
pub fn submit_queue_scheduled(
    feature: FfmpegFeature,
    task_name: &str,
    input: Option<PathBuf>,
    commands: Vec<ToolCommand>,
) -> bool {
    submit_queue_with_files(feature, task_name, input, commands, Vec::new(), true)
}

/// 提交带辅助文件的入队请求（如 concat 清单）。
pub fn submit_queue_with_files(
    feature: FfmpegFeature,
    task_name: &str,
    input: Option<PathBuf>,
    commands: Vec<ToolCommand>,
    extra_files: Vec<ExtraFile>,
    allow_auto_start: bool,
) -> bool {
    let Some(host) = host() else {
        return false;
    };
    host.submit_queue(ToolRunRequest {
        feature,
        task_name: task_name.to_owned(),
        input,
        commands,
        extra_files,
        allow_auto_start,
        server: None,
    });
    true
}

/// Web 端：提交结构化工具请求（经宿主 `/tools/{tool}/plan|run`）。
///
/// 原生页面不使用该入口（继续本地构建命令后走 `submit_queue*`）。
pub fn submit_server_tool(server: ServerToolRequest) -> bool {
    let Some(host) = host() else {
        return false;
    };
    host.submit_queue(ToolRunRequest {
        feature: server.feature(),
        task_name: String::new(),
        input: None,
        commands: Vec::new(),
        extra_files: Vec::new(),
        allow_auto_start: false,
        server: Some(server),
    });
    true
}

/// Web 端：远程文件选择器打开（使用 `FilePicker`，浏览服务端媒体根）。
#[cfg(target_arch = "wasm32")]
pub fn open_remote_picker(
    picker: &mut Option<crate::file_picker::FilePicker>,
    mode: crate::file_picker::FilePickerMode,
) {
    if picker.is_none() {
        *picker = Some(crate::file_picker::FilePicker::new(
            mode,
            crate::file_picker::FilePicker::default_start_dir(),
        ));
    }
}

/// Web 端：每帧驱动远程文件选择器，返回确认结果。
#[cfg(target_arch = "wasm32")]
pub fn show_remote_picker(
    picker: &mut Option<crate::file_picker::FilePicker>,
    ctx: &egui::Context,
    theme: &Theme,
) -> Option<crate::file_picker::FilePickerOutcome> {
    let mut current = picker.take()?;
    match current.show(ctx, theme) {
        crate::file_picker::FilePickerAction::Open => {
            *picker = Some(current);
            None
        }
        crate::file_picker::FilePickerAction::Cancelled => None,
        crate::file_picker::FilePickerAction::Confirmed(outcome) => Some(outcome),
    }
}

/// Web 端：能力不可用横幅（原生 `action_disabled_reason` 恒为 `None`，不渲染）。
fn render_web_capability_banner(ui: &mut egui::Ui, state: &AppState, theme: Theme) {
    let Some(reason) = action_disabled_reason(state) else {
        return;
    };
    egui::Frame::NONE
        .fill(egui::Color32::from_rgba_unmultiplied(
            theme.error.r(),
            theme.error.g(),
            theme.error.b(),
            24,
        ))
        .inner_margin(egui::Margin::symmetric(10, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                widgets::chip(ui, "FFmpeg 能力不可用", theme.error);
                widgets::wrapped_label(
                    ui,
                    format!("{reason}（工具的探测/计划/运行按钮已禁用）"),
                    theme.text_secondary,
                    theme.font_small,
                );
            });
        });
    ui.add_space(6.0);
}

/// E2E 测试锚点（仅 `e2e` feature；生产构建不含该模块调用）。
pub fn record_anchor(rect: egui::Rect, name: &str) {
    #[cfg(feature = "e2e")]
    {
        crate::e2e::record_control(name, rect);
    }
    #[cfg(not(feature = "e2e"))]
    {
        let _ = (rect, name);
    }
}

/// 主操作按钮（开始/打开/入队等）的 e2e 锚点：可用时记录原名，禁用时记录
/// `<name>_disabled`，供“无 FFmpeg 时操作被禁用”的真实断言（仅 e2e feature）。
pub fn record_action_anchor(rect: egui::Rect, name: &str, enabled: bool) {
    if enabled {
        record_anchor(rect, name);
    } else {
        record_anchor(rect, &format!("{name}_disabled"));
    }
}

/// 读取本帧拖放的文件/目录并展开（目录取顶层文件，按名称不区分大小写排序）。
///
/// Wayland 下部分合成器不提供跨应用拖放，此时用户仍可用路径框/文件选择器。
pub fn take_dropped_paths(ui: &egui::Ui) -> Vec<PathBuf> {
    let dropped: Vec<PathBuf> = ui.ctx().input(|input| {
        input
            .raw
            .dropped_files
            .iter()
            .map(|file| file.path().to_path_buf())
            .collect()
    });
    expand_dropped_paths(dropped)
}

/// 展开拖入路径：目录只取顶层文件(3FUI `SearchOption.TopDirectoryOnly`)。
///
/// 浏览器端不实现拖放（无上传/拖放/建目录），恒返回空列表；路径选择经 FileSource。
pub fn expand_dropped_paths(paths: impl IntoIterator<Item = PathBuf>) -> Vec<PathBuf> {
    #[cfg(target_arch = "wasm32")]
    {
        let _ = paths;
        Vec::new()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        let mut result = Vec::new();
        for path in paths {
            if path.is_dir() {
                let Ok(entries) = std::fs::read_dir(&path) else {
                    continue;
                };
                let mut files: Vec<PathBuf> = entries
                    .filter_map(|entry| entry.ok().map(|entry| entry.path()))
                    .filter(|path| path.is_file())
                    .collect();
                files.sort_by_key(|path| {
                    path.file_name()
                        .map(|name| name.to_string_lossy().to_lowercase())
                        .unwrap_or_default()
                });
                result.extend(files);
            } else if path.is_file() {
                result.push(path);
            }
        }
        result
    }
}

/// 页面内状态文字。
pub fn status_line(ui: &mut egui::Ui, theme: Theme, status: &str) {
    if !status.is_empty() {
        widgets::wrapped_label(
            ui,
            status.to_owned(),
            theme.text_secondary,
            theme.font_small,
        );
    }
}

/// 组合下拉（枚举 → 标签）辅助：返回是否变化。
pub fn enum_combo<T: Copy + PartialEq>(
    ui: &mut egui::Ui,
    id: &'static str,
    current: &mut T,
    options: &[(T, &'static str)],
    width: f32,
) -> bool {
    widgets::combo_enum_field(ui, id, current, options, width, None).changed()
}

/// 把 `ToolCommand` 列表转成可显示文本（测试/导出用）。
pub fn commands_text(commands: &[ToolCommand]) -> String {
    commands
        .iter()
        .map(ToolCommand::display)
        .collect::<Vec<_>>()
        .join("\n")
}

/// 两个浮点范围美化（折线图坐标轴用；空/相等时给默认范围）。
pub fn nice_bounds(min: f64, max: f64) -> (f64, f64) {
    if !min.is_finite() || !max.is_finite() {
        return (0.0, 1.0);
    }
    if (max - min).abs() < f64::EPSILON {
        return (min - 0.5, max + 0.5);
    }
    (min, max)
}

/// 折线图（自绘）：`points` 为 (x, y)，按顺序连线；`y_bounds` 为 y 轴范围。
pub fn line_chart(
    ui: &mut egui::Ui,
    id: &'static str,
    points: &[(f64, f64)],
    color: egui::Color32,
    y_bounds: (f64, f64),
    height: f32,
    axis_label: &str,
) {
    let theme = theme::current(ui.ctx());
    let width = ui.available_width().max(120.0);
    let (rect, _response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::hover());
    ui.push_id(id, |ui| {
        let painter = ui.painter_at(rect);
        painter.rect_filled(rect, theme.corner_md(), theme.input_bg);
        if points.len() < 2 {
            painter.text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                "暂无数据",
                egui::FontId::proportional(theme.font_small),
                theme.text_weak,
            );
            return;
        }
        let (x_min, x_max) = {
            let first = points.first().map(|point| point.0).unwrap_or(0.0);
            let last = points.last().map(|point| point.0).unwrap_or(1.0);
            if (last - first).abs() < f64::EPSILON {
                (first, first + 1.0)
            } else {
                (first, last)
            }
        };
        let (y_min, y_max) = nice_bounds(y_bounds.0, y_bounds.1);
        let y_span = (y_max - y_min).abs().max(f64::EPSILON);
        let x_span = (x_max - x_min).abs().max(f64::EPSILON);
        let to_pos = |x: f64, y: f64| {
            egui::pos2(
                rect.left() + ((x - x_min) / x_span) as f32 * rect.width(),
                rect.bottom() - ((y - y_min) / y_span) as f32 * rect.height(),
            )
        };
        let mut line: Vec<egui::Pos2> = Vec::with_capacity(points.len());
        for (x, y) in points {
            line.push(to_pos(*x, *y));
        }
        painter.add(egui::Shape::line(line, egui::Stroke::new(1.5, color)));
        painter.text(
            rect.left_top() + egui::vec2(6.0, 4.0),
            egui::Align2::LEFT_TOP,
            axis_label,
            egui::FontId::proportional(theme.font_small),
            theme.text_weak,
        );
    });
}

/// 测试用真实样本探测：优先 `FFMPEGFREEUI_RS_TEST_SAMPLE`，其次项目根 `test-media/sample.mkv`；
/// 缺失 ffprobe 或样本时返回 `None`（测试跳过），不引入硬依赖。
#[cfg(test)]
pub(crate) fn test_sample_media()
-> Option<(std::path::PathBuf, ffmpegfreeui_rs_core::probe::MediaInfo)> {
    use std::process::Command;

    let manifest = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let candidates = [
        std::env::var_os("FFMPEGFREEUI_RS_TEST_SAMPLE").map(std::path::PathBuf::from),
        Some(manifest.join("../../test-media/sample.mkv")),
        Some(manifest.join("../../test-media/sample.mkv")),
    ];
    let sample = candidates
        .into_iter()
        .flatten()
        .find(|path| path.is_file())?;
    let ffprobe =
        std::env::var("FFMPEGFREEUI_RS_TEST_FFPROBE").unwrap_or_else(|_| "ffprobe".to_owned());
    let output = Command::new(ffprobe)
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_streams",
            "-show_format",
        ])
        .arg(&sample)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let media = ffmpegfreeui_rs_core::probe::parse_media_info_json(&text).ok()?;
    Some((sample, media))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_core::tools::ToolProgram;

    #[test]
    fn nice_bounds_handles_empty_and_equal_values() {
        assert_eq!(nice_bounds(f64::NAN, 1.0), (0.0, 1.0));
        assert_eq!(nice_bounds(5.0, 5.0), (4.5, 5.5));
        assert_eq!(nice_bounds(1.0, 9.0), (1.0, 9.0));
    }

    #[test]
    fn tools_tmp_dir_is_under_data_root() {
        let data = DataPaths::from_root("/data");
        let dir = tmp_dir(&data);
        assert_eq!(dir, data.tmp_dir.join("tools"));
        assert!(dir.starts_with(&data.tmp_dir));
        assert_eq!(dir.file_name(), Some(std::ffi::OsStr::new("tools")));
    }

    #[test]
    fn all_tool_pages_render_headless_without_panic() {
        use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
        let state = AppState::new(
            DataPaths::from_root("/tmp/ffmpegfreeui-rs-tools-render-test"),
            Settings::default(),
        );
        let ctx = egui::Context::default();
        let run = |render: &mut dyn FnMut(&mut egui::Ui)| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 800.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| render(ui));
            output.textures_delta.clear();
        };
        let mut mux_state = mux::MuxPageState::default();
        run(&mut |ui| mux::render(&state, ui, &mut mux_state));
        let mut concat_state = concat::ConcatPageState::default();
        run(&mut |ui| concat::render(&state, ui, &mut concat_state));
        let mut extract_state = extract::ExtractPageState::default();
        run(&mut |ui| extract::render(&state, ui, &mut extract_state));
        let mut bitrate_state = bitrate::BitratePageState::default();
        run(&mut |ui| bitrate::render(&state, ui, &mut bitrate_state));
        let mut whisper_state = whisper::WhisperPageState::default();
        run(&mut |ui| whisper::render(&state, ui, &mut whisper_state));
        let mut quality_state = quality::QualityPageState::default();
        run(&mut |ui| quality::render(&state, ui, &mut quality_state));
        assert!(concat_state.output.is_empty(), "合并输出不应预填");
        assert!(mux_state.output.is_empty(), "混流输出不应预填");
    }

    #[test]
    fn tools_subnav_is_flush_left_and_content_keeps_20px_gap() {
        use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
        fn text_x(output: &egui::FullOutput, label: &str) -> Option<f32> {
            fn walk(shape: &egui::Shape, label: &str, out: &mut Option<f32>) {
                match shape {
                    egui::Shape::Text(text) if text.galley.text() == label => {
                        *out = Some(text.pos.x);
                    }
                    egui::Shape::Vec(shapes) => {
                        for shape in shapes {
                            walk(shape, label, out);
                        }
                    }
                    _ => {}
                }
            }
            let mut found = None;
            for shape in &output.shapes {
                walk(&shape.shape, label, &mut found);
            }
            found
        }

        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-tools-layout-{}",
            std::process::id()
        ));
        let mut state = AppState::new(DataPaths::from_root(root), Settings::default());
        state.tools_page = ToolsPage::Quality;
        let ctx = egui::Context::default();
        let (cmd_tx, _cmd_rx) = crate::events::ui_command_channel();
        let mut positions = (0.0, 0.0);
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1184.0, 661.0),
                )),
                ..egui::RawInput::default()
            };
            let output = ctx.run_ui(input, |ui| {
                // 模拟主窗口一级导航 200px：二级导航应紧贴其后，内容再留 20px。
                egui::Panel::left("tools-layout-test-sidebar")
                    .exact_size(200.0)
                    .show(ui, |_ui| {});
                show(&mut state, ui, &cmd_tx);
            });
            let nav = text_x(&output, "质量评测").expect("工具二级导航应有「质量评测」");
            let content = text_x(&output, "对比文件列表").expect("质量评测页应有内容标题");
            positions = (nav, content);
            output.drop_without_applying_deltas();
        }
        let (nav, content) = positions;
        assert!(
            (nav - 220.0).abs() < 2.0,
            "二级导航应贴窗口左缘（仅自身面板内边距），实际 x={nav}"
        );
        assert!(
            (content - 430.0).abs() < 2.0,
            "内容应距二级导航 20px（200 侧栏 + 210 导航 + 20），实际 x={content}"
        );
    }

    #[test]
    fn expand_dropped_paths_expands_top_level_directory_files_sorted() {
        let dir =
            std::env::temp_dir().join(format!("ffmpegfreeui-rs-tools-drop-{}", std::process::id()));
        let sub = dir.join("nested");
        std::fs::create_dir_all(&sub).expect("创建目录");
        std::fs::write(dir.join("b.mkv"), b"x").expect("写文件");
        std::fs::write(dir.join("a.mkv"), b"x").expect("写文件");
        std::fs::write(sub.join("c.mkv"), b"x").expect("写嵌套文件");
        let expanded = expand_dropped_paths(vec![dir.clone()]);
        let names: Vec<String> = expanded
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["a.mkv", "b.mkv"], "只展开顶层文件并排序");
        let single = dir.join("a.mkv");
        assert_eq!(
            expand_dropped_paths(vec![single.clone()]),
            vec![single.clone()]
        );
        assert!(expand_dropped_paths(vec![dir.join("missing")]).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn commands_text_joins_one_per_line() {
        let command = ToolCommand::new(
            ToolProgram::Ffmpeg,
            vec!["-i".to_owned(), "in.mp4".to_owned()],
            "测试",
            None,
        );
        assert_eq!(commands_text(&[command]), "ffmpeg -i in.mp4");
        assert_eq!(commands_text(&[]), "");
    }

    fn render_in_tool_box(
        label: &str,
        mut draw: impl FnMut(&mut egui::Ui),
    ) -> Vec<(String, egui::Rect)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Text(text) => out.push((
                    text.galley.text().to_owned(),
                    egui::Rect::from_min_size(text.pos, text.galley.size()),
                )),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 700.0),
            )),
            ..egui::RawInput::default()
        };
        let mut rects = Vec::new();
        for _ in 0..2 {
            let mut output = ctx.run_ui(input.clone(), |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(750.0, 618.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_min_size(egui::vec2(750.0, 618.0));
                        draw(ui);
                    },
                );
            });
            rects.clear();
            for clipped in &output.shapes {
                walk(&clipped.shape, &mut rects);
            }
            output.textures_delta.clear();
        }
        let _ = label;
        rects
    }

    #[test]
    fn nonempty_status_and_error_messages_stay_inside_700p_tool_pages() {
        use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
        let app = AppState::new(
            DataPaths::from_root(std::env::temp_dir().join("ffmpegfreeui-rs-tools-msg-layout")),
            Settings::default(),
        );
        let bottom_limit = 618.5;

        // 合并：底部状态在 Fill 列表收缩后仍完整位于页内。
        let mut concat_page = concat::ConcatPageState {
            files: vec!["/videos/a.mp4".into(), "/videos/b.mp4".into()],
            status: "已添加到编码队列".into(),
            ..concat::ConcatPageState::default()
        };
        let rects = render_in_tool_box("concat", |ui| concat::render(&app, ui, &mut concat_page));
        for needle in ["已添加到编码队列", "启动合并", "选择位置"] {
            let (_, rect) = rects
                .iter()
                .find(|(text, _)| text == needle)
                .unwrap_or_else(|| panic!("合并页缺少文本「{needle}」"));
            assert!(
                rect.bottom() <= bottom_limit,
                "合并页「{needle}」越出下沿: {rect:?}"
            );
        }

        // 混流：底栏后的非空 status + errors 同时保留可见，表格自动让出消息区。
        let mut mux_page = mux::MuxPageState {
            status: "已添加到编码队列".into(),
            errors: vec!["测试错误：输出目录不存在".into()],
            ..mux::MuxPageState::default()
        };
        let rects = render_in_tool_box("mux", |ui| mux::render(&app, ui, &mut mux_page));
        for needle in [
            "已添加到编码队列",
            "错误：测试错误：输出目录不存在",
            "启动混流",
        ] {
            let (_, rect) = rects
                .iter()
                .find(|(text, _)| text == needle)
                .unwrap_or_else(|| panic!("混流页缺少文本「{needle}」"));
            assert!(
                rect.bottom() <= bottom_limit,
                "混流页「{needle}」越出下沿: {rect:?}"
            );
        }

        // 抽流：状态和警告在灰壳列表下方，而非被 Fill 列表推到视口外。
        let mut extract_page = extract::ExtractPageState {
            status: "已提取 2 个流".into(),
            warnings: vec!["测试警告：跳过了一个不支持的流".into()],
            ..extract::ExtractPageState::default()
        };
        let rects =
            render_in_tool_box("extract", |ui| extract::render(&app, ui, &mut extract_page));
        for needle in ["已提取 2 个流", "测试警告：跳过了一个不支持的流"] {
            let (_, rect) = rects
                .iter()
                .find(|(text, _)| text == needle)
                .unwrap_or_else(|| panic!("抽流页缺少文本「{needle}」"));
            assert!(
                rect.bottom() <= bottom_limit,
                "抽流页「{needle}」越出下沿: {rect:?}"
            );
        }
        assert!(extract::message_area_height("", &[]) == 0.0);
        assert!(extract::message_area_height("已提取 2 个流", &["警告".into()]) >= 40.0);
    }
}
