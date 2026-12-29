//! 简易质量评测页（对齐 3FUI `Form_v6_集成工具_质量评测`）。
//!
//! 布局顺序对齐上游 6.6.17+ Designer 的 Dock Top 面板顺序（Location y）：
//! 标题 → 原视频行（Panel1：选择原视频 120 → 路径 Fill → 添加对比视频 120）→ 要评测的项目行
//! （Panel3：右对齐标签 130 + 四项三态勾选每列 100 + 信息图标 + 右侧「掐头去尾」）→ 2SE 上限行
//! （Panel7：右对齐标签 130 + 四个阈值输入 90 对齐各指标列 + 信息图标 + 右侧「剔除最高、最低各 5%」）
//! → 片头/片尾时间戳行（Panel2：标签 130 + 输入 190、标签 110 + 输入 190）
//! → VMAF 模型（Panel5 标签行 + Panel4 控件行：刷新 60 / 模型 Fill / SubSample 132 / Pooling 150）
//! → 对比文件列表（列 350/80×4，高 262）→ 开始/清除/移除/导出/图表按钮(100/100/100/100/100/117/100)。
//! 评测在 app 宿主后台执行，本页每帧读取 [`QualityRunState`] 快照展示实时状态。

use std::collections::BTreeSet;
#[cfg(not(target_arch = "wasm32"))]
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use eframe::egui;
use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::settings::DataPaths;
pub use ffmpegfreeui_rs_core::tools::quality::page::{
    DEFAULT_PSNR_THRESHOLD, DEFAULT_SSIM_THRESHOLD, DEFAULT_VMAF_THRESHOLD,
    DEFAULT_XPSNR_THRESHOLD, POOL_LABELS, POOL_OPTIONS, QUALITY_METRICS, QUALITY_PERSIST_VERSION,
    QualityCellSnapshot, QualityCellState, QualityFileSnapshot, QualityPageConfig,
    QualityPageModel, QualityRunModel, QualityRunSnapshot, SUBSAMPLE_OPTIONS, metric_index,
    metrics_from_flags, persisted_document_json, subsample_step_from_config,
};
#[cfg(test)]
use ffmpegfreeui_rs_core::tools::quality::page::{
    cell_persist_json, restore_cell, write_quality_json_atomic_with_rename,
};
#[cfg(not(target_arch = "wasm32"))]
use ffmpegfreeui_rs_core::tools::quality::page::{
    read_quality_page_text, restore_page_document, validate_quality_document_text,
    write_quality_json_atomic as core_write_quality_json_atomic,
};
use ffmpegfreeui_rs_core::tools::quality::{
    QualityCandidate, QualityCommand, QualityJob, QualityMetric, QualityResult, QualitySampling,
    QualityTrim, VmafModel, VmafModelItem, VmafPool, build_vmaf_model_items, format_score_text,
    is_hdr_transfer, metric_failure_text, normalize_threshold, parse_time_seconds,
    parse_vmaf_model_item, plan_jobs_with_vmaf_error, select_auto_vmaf_model,
};

use crate::pages::tools::{
    PROBE_PENDING_MESSAGE, QualityPageHostLoad, QualityPageHostSnapshot, QualityPagePersistence,
    action_disabled_reason, record_anchor, take_dropped_paths, tmp_dir,
};
use crate::state::AppState;
use crate::theme;
use crate::widgets;

#[cfg(test)]
thread_local! {
    static TEST_HOST: std::cell::RefCell<Option<Arc<dyn crate::pages::tools::ToolsHost>>> =
        std::cell::RefCell::new(None);
    static TEST_FAIL_NEXT_QUALITY_WRITE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// 当前工具宿主（测试可在本页模块内注入独立宿主，避免全局单例串扰）。
fn current_host() -> Option<Arc<dyn crate::pages::tools::ToolsHost>> {
    #[cfg(test)]
    if let Some(host) = TEST_HOST.with(|slot| slot.borrow().clone()) {
        return Some(host);
    }
    super::host()
}

/// 「检查其他 VMAF 模型」快照（UI 展示/追加用）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VmafModelCheckSnapshot {
    /// 是否正在后台检查。
    pub running: bool,
    /// 是否已完成（成功或失败）。
    pub finished: bool,
    /// 是否已取消。
    pub cancelled: bool,
    /// 候选模型总数。
    pub total: usize,
    /// 已检查数量。
    pub checked: usize,
    /// 当前正在验证的模型名（或错误文案）。
    pub current_model: String,
    /// 验证成功、需按原名追加的模型(3FUI `IsOtherModel=true`)。
    pub other_models: Vec<String>,
    /// 本轮扫描时 libvmaf_cuda 是否可用。
    pub cuda_available: bool,
    /// 扫描/启动级错误（单模型验证失败只跳过，不算错误）。
    pub error: Option<String>,
}

/// 「检查其他 VMAF 模型」共享状态（app 宿主后台线程写、UI 每帧轮询）。
#[derive(Debug, Default)]
pub struct VmafModelCheckState {
    inner: Mutex<VmafModelCheckSnapshot>,
    cancel: AtomicBool,
}

impl VmafModelCheckState {
    /// 新建状态。
    pub fn new() -> Self {
        Self::default()
    }

    /// 开始一轮检查（候选总数与 CUDA 能力；total=0 视为已完成）。
    pub fn begin(&self, total: usize, cuda_available: bool) {
        let mut snapshot = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        *snapshot = VmafModelCheckSnapshot {
            running: total > 0,
            finished: total == 0,
            total,
            cuda_available,
            ..VmafModelCheckSnapshot::default()
        };
    }

    /// 记录一个候选的验证结果。
    pub fn progress(&self, checked: usize, model: &str, valid: bool) {
        let mut snapshot = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        snapshot.checked = checked;
        snapshot.current_model = model.to_owned();
        if valid {
            snapshot.other_models.push(model.to_owned());
        }
    }

    /// 结束一轮检查（`error` 为扫描/命令级错误；单模型失败只跳过）。
    pub fn finish(&self, error: Option<String>) {
        let mut snapshot = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        snapshot.running = false;
        snapshot.finished = true;
        snapshot.error = error;
    }

    /// 请求取消。
    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        if let Ok(mut snapshot) = self.inner.lock() {
            snapshot.cancelled = true;
        }
    }

    /// 是否已请求取消。
    #[must_use]
    pub fn cancel_requested(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// 当前快照。
    #[must_use]
    pub fn snapshot(&self) -> VmafModelCheckSnapshot {
        self.inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .clone()
    }

    /// 应用宿主轮询到的服务端快照（Web 端 `HttpToolsHost` 经远端 API 读取；原生仍由
    /// app 宿主的 `VmafCheckSink` 调用 `begin/progress/finish` 写入）。
    ///
    /// 服务端快照是权威（`running/finished/cancelled/total/checked/current_model/
    /// other_models/cuda_available/error` 全量覆盖）；本地已 `request_cancel()` 时保留
    /// `cancelled=true`，避免取消点击到服务端确认之间界面回退。
    pub fn apply_snapshot(&self, snapshot: VmafModelCheckSnapshot) {
        let mut next = snapshot;
        if self.cancel.load(Ordering::SeqCst) {
            next.cancelled = true;
        }
        let mut current = self
            .inner
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        *current = next;
    }
}

/// app 宿主后台评测线程与 UI 之间的共享状态。
#[derive(Debug, Default)]
pub struct QualityRunState {
    model: QualityRunModel,
    persist: Mutex<QualityPersistBridge>,
}

/// 后台线程自动保存页面结果所需的上下文。
///
/// 页面最近一次渲染时把数据根目录与配置部分交给本桥；评测线程在完成/失败/取消等
/// 状态迁移后复用同一 `QualityPage.json` 文档结构原子落盘，不依赖页面是否仍在可见。
#[derive(Debug, Default)]
struct QualityPersistBridge {
    root: Option<PathBuf>,
    config: Option<serde_json::Value>,
    last_written: String,
    initialized: bool,
    dirty: bool,
    blocked: bool,
}

struct PersistResult {
    changed: bool,
    json: String,
}

impl QualityRunState {
    /// 新状态。
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// 读取快照。
    #[must_use]
    pub fn snapshot(&self) -> QualityRunSnapshot {
        self.model.snapshot()
    }

    /// 是否请求取消。
    #[must_use]
    pub fn cancel_requested(&self) -> bool {
        self.model.cancel_requested()
    }

    /// 请求取消。
    pub fn request_cancel(&self) {
        self.model.request_cancel();
    }

    /// 重置并开始一轮评测（清空旧成绩）。
    pub fn begin(
        &self,
        reference: &str,
        candidates: &[String],
        metrics: &[QualityMetric],
        note: &str,
    ) {
        let vmaf_step = self.attached_frame_step();
        if self
            .model
            .begin(reference, candidates, metrics, note, vmaf_step)
        {
            self.persist_current();
        }
    }

    /// 保留已有成绩开始一轮评测（「不覆盖」模式只跑缺失项）。
    pub fn begin_preserving(
        &self,
        reference: &str,
        candidates: &[String],
        metrics: &[QualityMetric],
        note: &str,
    ) {
        let vmaf_step = self.attached_frame_step();
        if self
            .model
            .begin_preserving(reference, candidates, metrics, note, vmaf_step)
        {
            self.persist_current();
        }
    }

    /// 开始评测并记录每个对比文件的帧率/起始时间（图表时间戳用）。
    #[allow(clippy::too_many_arguments)]
    pub fn begin_with_timing(
        &self,
        reference: &str,
        candidates: &[String],
        candidate_fps: &[f64],
        start_seconds: f64,
        metrics: &[QualityMetric],
        note: &str,
        preserve_existing: bool,
    ) {
        let vmaf_step = self.attached_frame_step();
        if self.model.begin_with_timing(
            reference,
            candidates,
            candidate_fps,
            start_seconds,
            metrics,
            note,
            preserve_existing,
            vmaf_step,
        ) {
            self.persist_current();
        }
    }

    /// 文件开始处理。
    pub fn begin_file(&self, path: &str) {
        if self.model.begin_file(path) {
            self.persist_current();
        }
    }

    /// 指标开始处理。
    pub fn begin_metric(&self, path: &str, metric: QualityMetric) {
        if self.model.begin_metric(path, metric) {
            self.persist_current();
        }
    }

    /// 更新已处理帧数。
    pub fn set_processed_frames(&self, path: &str, metric: QualityMetric, frames: u32) {
        self.model.set_processed_frames(path, metric, frames);
    }

    /// 追加运行中已经解析出的逐帧数据。
    ///
    /// 只更新当前仍为 `Running` 的单元格，保持 `summary = None`，不清空既有帧；
    /// 逐帧进度不触发自动保存，避免高频写盘。结束后仍由 [`Self::finish_metric`] 写入最终结果。
    pub fn append_live_frames(&self, path: &str, metric: QualityMetric, frames: &[(u32, f64)]) {
        self.model.append_live_frames(path, metric, frames);
    }

    /// 用已经解析出的完整逐帧集合替换运行中单元格的逐帧数据（VMAF 前缀 JSON 等）。
    pub fn replace_live_frames(&self, path: &str, metric: QualityMetric, frames: &[(u32, f64)]) {
        self.model.replace_live_frames(path, metric, frames);
    }

    /// 清空当前尝试的实时帧数据（新尝试或硬解失败回退前调用，避免混入旧尝试）。
    pub fn reset_live_metric(&self, path: &str, metric: QualityMetric) {
        self.model.reset_live_metric(path, metric);
    }

    /// 指标完成。
    pub fn finish_metric(&self, path: &str, metric: QualityMetric, result: &QualityResult) {
        if self.model.finish_metric(path, metric, result) {
            self.persist_current();
        }
    }

    /// 指标失败。
    pub fn fail_metric(&self, path: &str, metric: QualityMetric, error: &str) {
        if self.model.fail_metric(path, metric, error) {
            self.persist_current();
        }
    }

    /// 指标取消。
    pub fn cancel_metric(&self, path: &str, metric: QualityMetric) {
        if self.model.cancel_metric(path, metric) {
            self.persist_current();
        }
    }

    /// 文件完成。
    pub fn finish_file(&self, path: &str) {
        if self.model.finish_file(path) {
            self.persist_current();
        }
    }

    /// 结束整轮评测。
    pub fn finish(&self, cancelled: bool, error: Option<&str>) {
        if self.model.finish(cancelled, error) {
            self.persist_current();
        }
    }

    /// 追加一行记录。
    pub fn log(&self, line: impl Into<String>) {
        self.model.log(line);
    }

    /// 清除记录：`path=None` 清全部；否则只清该文件。
    pub fn clear_records(&self, path: Option<&str>) {
        if self.model.clear_records(path) {
            self.persist_current();
        }
    }

    /// 移除文件快照。
    pub fn remove_file(&self, path: &str) {
        if !self.model.remove_file(path) {
            return;
        }
        self.remove_candidate_from_attached_config(path);
        self.persist_current();
    }

    /// 清空全部文件快照。
    pub fn remove_all(&self) {
        if !self.model.remove_all() {
            return;
        }
        self.clear_candidates_from_attached_config();
        self.persist_current();
    }

    /// 恢复持久化的快照到共享状态（旧页面结果在重启后由 UI 重新读取）。
    ///
    /// 宿主正在运行时拒绝覆盖并返回 `false`，避免页面重建或首次加载吞掉实时评测。
    pub fn restore_snapshot(&self, snapshot: QualityRunSnapshot) -> bool {
        self.model.restore_snapshot(snapshot)
    }

    /// 会话结束/本地清理：清空运行快照与取消标记（服务端页面文件保留，新会话重新读取）。
    pub fn reset(&self) {
        let _ = self.model.finish(true, None);
        let _ = self.model.restore_snapshot(QualityRunSnapshot::default());
    }

    /// 绑定页面数据目录与当前配置，供后台状态变更时自动原子保存。
    fn attach_persistence(&self, root: &Path, config: serde_json::Value) {
        let mut bridge = self
            .persist
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if bridge.root.as_deref() != Some(root) {
            *bridge = QualityPersistBridge {
                root: Some(root.to_owned()),
                ..QualityPersistBridge::default()
            };
        }
        let snapshot = self.snapshot();
        if !bridge.initialized {
            bridge.initialized = true;
            bridge.config = Some(config);
            let empty = serde_json::Value::Null;
            bridge.last_written =
                persisted_document_json(bridge.config.as_ref().unwrap_or(&empty), &snapshot);
            bridge.dirty = false;
        } else if !(snapshot.running && bridge.config.is_some())
            && bridge.config.as_ref() != Some(&config)
        {
            bridge.config = Some(config);
            bridge.dirty = true;
        }
    }

    /// 状态迁移后自动保存（逐帧进度更新不会调用这里）。
    ///
    /// 浏览器端没有本机 `QualityPage.json`：评测结果由服务端页面 sink 落盘，页面在
    /// 终态/刷新后经宿主 GET 回读（不写本机文件）。
    fn persist_current(&self) {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = self;
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut bridge = self
                .persist
                .lock()
                .unwrap_or_else(|poison| poison.into_inner());
            if !bridge.initialized
                || bridge.blocked
                || bridge.root.is_none()
                || bridge.config.is_none()
            {
                return;
            }
            let snapshot = self.snapshot();
            let _ = persist_locked(&mut bridge, &snapshot);
        }
    }

    /// UI 帧末保存：与后台自动保存共用同一协调器锁，持锁读取实时快照与最新配置。
    #[cfg(not(target_arch = "wasm32"))]
    fn persist_page(&self, root: &Path, config: serde_json::Value) -> io::Result<PersistResult> {
        let mut bridge = self
            .persist
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        if bridge.root.as_deref() != Some(root) {
            *bridge = QualityPersistBridge {
                root: Some(root.to_owned()),
                ..QualityPersistBridge::default()
            };
        }
        let snapshot = self.snapshot();
        if !bridge.initialized {
            bridge.initialized = true;
            bridge.config = Some(config);
            bridge.last_written.clear();
            bridge.dirty = true;
        } else if !(snapshot.running && bridge.config.is_some())
            && bridge.config.as_ref() != Some(&config)
        {
            bridge.config = Some(config);
            bridge.dirty = true;
        }
        persist_locked(&mut bridge, &snapshot)
    }

    fn attached_frame_step(&self) -> u32 {
        let bridge = self
            .persist
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        subsample_step_from_config(bridge.config.as_ref())
    }

    fn remove_candidate_from_attached_config(&self, path: &str) {
        let mut bridge = self
            .persist
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(candidates) = bridge
            .config
            .as_mut()
            .and_then(|config| config.get_mut("candidates"))
            .and_then(serde_json::Value::as_array_mut)
        else {
            return;
        };
        let before = candidates.len();
        candidates.retain(|candidate| candidate.as_str() != Some(path));
        if candidates.len() != before {
            bridge.dirty = true;
        }
    }

    fn clear_candidates_from_attached_config(&self) {
        let mut bridge = self
            .persist
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let Some(candidates) = bridge
            .config
            .as_mut()
            .and_then(|config| config.get_mut("candidates"))
            .and_then(serde_json::Value::as_array_mut)
        else {
            return;
        };
        if !candidates.is_empty() {
            candidates.clear();
            bridge.dirty = true;
        }
    }
}

/// 对比文件列表项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QualityCandidateUi {
    /// 文件路径。
    pub path: String,
}

/// 待确认/待提交的一轮评测（覆盖成绩询问用）。
#[derive(Debug, Clone)]
pub struct PreparedQualityRun {
    /// 任务。
    pub job: QualityJob,
    /// 命令。
    pub commands: Vec<QualityCommand>,
    /// AUTO/手动模型说明。
    pub note: String,
    /// 已有成绩数量。
    pub existing: usize,
}

/// 质量评测页状态。
#[derive(Debug, Clone)]
pub struct QualityPageState {
    /// 原视频路径。
    pub reference: String,
    /// 对比文件。
    pub candidates: Vec<QualityCandidateUi>,
    /// 片头时间戳文本（空 = 从头评测 / 勾选掐头去尾时自动判断起点）。
    pub head: String,
    /// 片尾时间戳文本（空 = 评至共同终点 / 勾选掐头去尾时自动判断终点）。
    pub tail: String,
    /// 指标启用（抽样或全量）：[PSNR, SSIM, VMAF, XPSNR]。
    ///
    /// 默认与上游统一：PSNR 关闭，SSIM/VMAF/XPSNR 启用且处于自适应抽样。
    pub metric_flags: [bool; 4],
    /// 指标处于自适应抽样（仅启用项有意义）：三态 = 启用+未抽样 → 全量（对勾），
    /// 启用+抽样 → 抽样（横线），未启用 → 关闭。
    pub sampling_flags: [bool; 4],
    /// 各指标 2SE 上限文本（0 = 该项逐帧全量；仅抽样项可编辑）。
    pub thresholds: [String; 4],
    /// 长片掐头去尾（默认关闭）。
    pub trim_edges: bool,
    /// 剔除最高、最低各 5% 的帧权重（默认关闭）。
    pub trim_outliers: bool,
    /// Pooling 下拉下标（VMAF 抽样时界面锁定 mean，但保留此“上次选择”）。
    pub pool_index: usize,
    /// SubSample 下拉下标。
    pub subsample_index: usize,
    /// 模型下标(0 = AUTO)。
    pub model_index: usize,
    /// 当前模型候选。
    pub model_items: Vec<VmafModelItem>,
    /// 本地模型（追加到候选）。
    pub local_models: Vec<VmafModelItem>,
    /// 上次扫描到的模型名（检测模型列表变化）。
    pub model_names: Vec<String>,
    /// 模型提示/错误。
    pub model_note: String,
    /// 状态文本。
    pub status: String,
    /// 错误列表。
    pub errors: Vec<String>,
    /// 最近一次命令（导出/排查）。
    pub commands: Vec<QualityCommand>,
    /// 最近一次任务。
    pub job: Option<QualityJob>,
    /// 结果表选中行（多选）。
    pub selected_rows: BTreeSet<usize>,
    /// 拖拽排序的起始行。
    pub drag_from: Option<usize>,
    /// 页面状态是否已从磁盘加载。
    pub persist_loaded: bool,
    /// 上一次持久化内容（避免每帧写盘）。
    pub last_persisted: String,
    /// 状态文件损坏/不可读时阻止自动覆盖。
    pub persist_blocked: bool,
    /// 最近一次 blocked 提示文本（恢复为未 blocked 时从 `errors` 移除）。
    pub persist_blocked_message: Option<String>,
    /// 最近一次持久化错误（供诊断/测试）。
    pub persist_error: Option<String>,
    /// 最近一次宿主页面读取失败消息（恢复成功后从 `errors` 移除）。
    pub persist_load_error: Option<String>,
    /// 已应用到页面的宿主加载视图序号（每帧轮询宿主共享状态，只在变化时应用）。
    pub persist_host_revision: u64,
    /// 已展示的宿主错误事件序号。
    pub persist_host_error_revision: u64,
    /// 最近一次通过宿主错误事件写入 `errors` 的文本（清除/恢复时移除）。
    pub persist_host_error: Option<String>,
    /// 宿主会话代次（登出/401/重置后自增；页面据此清理本地持久化状态）。
    pub persist_epoch: u64,
    /// 从磁盘恢复、待模型列表就绪后应用的模型选择(label, cuda, local)。
    pub pending_model: Option<(String, bool, bool)>,
    /// 待提交的一轮评测（覆盖成绩询问）。
    pub pending_run: Option<PreparedQualityRun>,
    /// 是否显示图表窗口。
    pub show_chart: bool,
    /// 图表指标下标。
    pub chart_metric: usize,
    /// 图表缩放倍数（1=全貌）。
    pub chart_zoom: f32,
    /// 图表横向偏移比例（0=从 0 开始）。
    pub chart_offset: f32,
    /// 「检查其他 VMAF 模型」后台状态。
    pub model_check: Option<Arc<VmafModelCheckState>>,
    /// 是否正在检查其他 VMAF 模型（检查期间禁用刷新/评测）。
    pub model_checking: bool,
    /// 结果浮动提示（文案, 创建时间；3FUI 锚定 MCB_模型选择、3000ms）。
    pub model_check_tip: Option<(String, crate::time::Instant)>,
    /// 模型选择控件矩形（浮动提示锚点）。
    pub model_anchor: Option<egui::Rect>,
    /// 截图演示：已注入「检查其他模型」结果（仅 `FFMPEGFREEUI_RS_QUALITY_CHECK_DEMO=1`）。
    pub demo_check_injected: bool,
    /// Web 端远程文件选择器（`FilePicker`；原生不使用）。
    pub web_picker: Option<crate::file_picker::FilePicker>,
    /// Web 端选择器目标（原视频/对比视频/本地模型）。
    pub web_picker_target: Option<QualityPickerTarget>,
    /// Web 端开始评测正在等待异步探测缓存（下一帧自动重试）。
    pub web_pending_start: bool,
}

/// Web 端质量评测页文件选择器目标。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QualityPickerTarget {
    /// 选择原视频（媒体根单选）。
    Reference,
    /// 添加对比视频（媒体根多选）。
    Candidates,
    /// 浏览本地模型 JSON（只读素材路径）。
    LocalModel,
}

impl Default for QualityPageState {
    fn default() -> Self {
        Self {
            reference: String::new(),
            candidates: Vec::new(),
            head: String::new(),
            tail: String::new(),
            metric_flags: [false, true, true, true],
            sampling_flags: [false, true, true, true],
            thresholds: [
                DEFAULT_PSNR_THRESHOLD.to_owned(),
                DEFAULT_SSIM_THRESHOLD.to_owned(),
                DEFAULT_VMAF_THRESHOLD.to_owned(),
                DEFAULT_XPSNR_THRESHOLD.to_owned(),
            ],
            trim_edges: false,
            trim_outliers: false,
            pool_index: 0,
            subsample_index: 0,
            model_index: 0,
            model_items: vec![VmafModelItem::auto()],
            local_models: Vec::new(),
            model_names: Vec::new(),
            model_note: String::new(),
            status: String::new(),
            errors: Vec::new(),
            commands: Vec::new(),
            job: None,
            selected_rows: BTreeSet::new(),
            drag_from: None,
            persist_loaded: false,
            last_persisted: String::new(),
            persist_blocked: false,
            persist_blocked_message: None,
            persist_error: None,
            persist_load_error: None,
            persist_host_revision: 0,
            persist_host_error_revision: 0,
            persist_host_error: None,
            persist_epoch: 0,
            pending_model: None,
            pending_run: None,
            show_chart: false,
            chart_metric: 0,
            chart_zoom: 1.0,
            chart_offset: 0.0,
            model_check: None,
            model_checking: false,
            model_check_tip: None,
            model_anchor: None,
            demo_check_injected: false,
            web_picker: None,
            web_picker_target: None,
            web_pending_start: false,
        }
    }
}

impl QualityPageState {
    /// 首个选中行（用于从选中项开始评测/清除记录）。
    #[must_use]
    pub fn primary_selected(&self) -> Option<usize> {
        self.selected_rows.iter().next().copied()
    }

    /// 当前启用指标。
    #[must_use]
    pub fn selected_metrics(&self) -> Vec<QualityMetric> {
        metrics_from_flags(self.metric_flags)
    }

    /// 某指标的三态。
    #[must_use]
    pub fn metric_mode(&self, index: usize) -> QualityMetricMode {
        if !self.metric_flags.get(index).copied().unwrap_or(false) {
            QualityMetricMode::Off
        } else if self.sampling_flags.get(index).copied().unwrap_or(false) {
            QualityMetricMode::Sampled
        } else {
            QualityMetricMode::Full
        }
    }

    /// 切换某指标三态：关闭 → 抽样 → 全量 → 关闭。
    pub fn cycle_metric_mode(&mut self, index: usize) {
        if index >= QUALITY_METRICS.len() {
            return;
        }
        let next = match self.metric_mode(index) {
            QualityMetricMode::Off => QualityMetricMode::Sampled,
            QualityMetricMode::Sampled => QualityMetricMode::Full,
            QualityMetricMode::Full => QualityMetricMode::Off,
        };
        match next {
            QualityMetricMode::Off => {
                self.metric_flags[index] = false;
                self.sampling_flags[index] = false;
            }
            QualityMetricMode::Sampled => {
                self.metric_flags[index] = true;
                self.sampling_flags[index] = true;
            }
            QualityMetricMode::Full => {
                self.metric_flags[index] = true;
                self.sampling_flags[index] = false;
            }
        }
    }

    /// VMAF 是否处于抽样状态（此时 Pooling 锁定 mean、SubSample 锁定 1）。
    #[must_use]
    pub fn vmaf_sampled(&self) -> bool {
        self.metric_flags.get(2).copied().unwrap_or(false)
            && self.sampling_flags.get(2).copied().unwrap_or(false)
    }

    /// 实际生效的 VMAF Pooling（抽样锁定 mean）。
    #[must_use]
    pub fn effective_pool(&self) -> VmafPool {
        if self.vmaf_sampled() {
            VmafPool::Mean
        } else {
            POOL_OPTIONS[self.pool_index.min(POOL_OPTIONS.len() - 1)]
        }
    }

    /// 实际生效的 VMAF SubSample 步长（抽样锁定 1）。
    #[must_use]
    pub fn effective_subsample(&self) -> u32 {
        if self.vmaf_sampled() {
            1
        } else {
            SUBSAMPLE_OPTIONS[self.subsample_index.min(SUBSAMPLE_OPTIONS.len() - 1)]
                .parse()
                .unwrap_or(1)
        }
    }

    /// 解析并校验当前抽样设置（2SE 上限；0 = 该项逐帧全量）。
    ///
    /// # Errors
    /// 任一抽样项的阈值不是有限非负数时返回中文错误。
    pub fn sampling_config(&self) -> Result<QualitySampling, String> {
        let mut sampling = QualitySampling::full();
        for (index, metric) in QUALITY_METRICS.iter().enumerate() {
            if !self.metric_flags[index] || !self.sampling_flags[index] {
                continue;
            }
            let text = self.thresholds[index].trim();
            let raw = text.parse::<f64>().map_err(|_| {
                format!("{} 的 2SE 上限必须是非负数，0 表示逐帧评测", metric.label())
            })?;
            let value = normalize_threshold(raw).ok_or_else(|| {
                format!("{} 的 2SE 上限必须是非负数，0 表示逐帧评测", metric.label())
            })?;
            sampling.set(*metric, value);
        }
        Ok(sampling)
    }

    /// 阈值输入框是否可编辑：仅处于「自适应抽样」的指标可编辑（关闭/常规仅保留文本）。
    #[must_use]
    pub fn threshold_editable(&self, index: usize) -> bool {
        index < QUALITY_METRICS.len() && self.metric_mode(index) == QualityMetricMode::Sampled
    }

    /// 片头时间戳水印（随「掐头去尾」切换，与上游水印语义一致）。
    #[must_use]
    pub fn head_watermark(&self) -> &'static str {
        if self.trim_edges {
            "留空自动判断起点"
        } else {
            "留空则从头评测"
        }
    }

    /// 片尾时间戳水印（随「掐头去尾」切换）。
    #[must_use]
    pub fn tail_watermark(&self) -> &'static str {
        if self.trim_edges {
            "留空自动判断终点"
        } else {
            "留空则评至共同终点"
        }
    }

    /// 解析并校验片头/片尾时间戳（空 = 未指定；非法文本/片尾不晚于片头报错）。
    ///
    /// # Errors
    /// 时间文本格式无效，或片尾时间戳不晚于片头时间戳时返回中文错误。
    pub fn trim_bounds(&self) -> Result<(Option<f64>, Option<f64>), String> {
        let head = parse_timestamp_text(&self.head, "片头时间戳")?;
        let tail = parse_timestamp_text(&self.tail, "片尾时间戳")?;
        if let Some(tail) = tail
            && tail <= head.unwrap_or(0.0)
        {
            return Err("片尾时间戳必须晚于片头时间戳".to_owned());
        }
        Ok((head, tail))
    }
}

/// 解析可选的片头/片尾时间戳文本（空 = 未指定；秒数、分:秒 或 时:分:秒）。
fn parse_timestamp_text(text: &str, label: &str) -> Result<Option<f64>, String> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    parse_time_seconds(text)
        .map(Some)
        .ok_or_else(|| format!("{label}格式无效，可填写秒数、分:秒 或 时:分:秒"))
}

/// 分数格式：5 位有效数字（与上游 `成绩文本`/`取有效位` 一致）；∞ 保留。
///
/// 有 2SE 误差时用 [`format_score_with_error`] 显示 `分数 ± 误差`。
#[must_use]
pub fn format_score(_metric: QualityMetric, value: f64) -> String {
    if value.is_infinite() && value.is_sign_positive() {
        return "∞".to_owned();
    }
    if !value.is_finite() {
        return "失败".to_owned();
    }
    format_score_text(value, None)
}

/// 成绩文本：有 2SE 时 `分数 ± 误差`（误差约 2 位有效数字，分数末位对齐误差）。
#[must_use]
pub fn format_score_with_error(value: f64, error: Option<f64>) -> String {
    if value.is_infinite() && value.is_sign_positive() {
        return "∞".to_owned();
    }
    if !value.is_finite() {
        return "失败".to_owned();
    }
    format_score_text(value, error)
}

/// 3FUI 汇总值 → 表格颜色：最高黄绿、最低红、中间渐变；只有一个成绩时黄绿。
#[must_use]
pub fn score_color(values: &[f64], value: f64, theme: theme::Theme) -> egui::Color32 {
    let finite: Vec<f64> = values
        .iter()
        .copied()
        .filter(|value| value.is_finite())
        .collect();
    if finite.len() <= 1 {
        return theme.running;
    }
    let min = finite.iter().copied().fold(f64::INFINITY, f64::min);
    let max = finite.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    if (value - max).abs() < f64::EPSILON {
        return theme.running;
    }
    if (value - min).abs() < f64::EPSILON {
        return theme.error;
    }
    if max <= min {
        return theme.text;
    }
    let ratio = ((value - min) / (max - min)).clamp(0.0, 1.0);
    // 低分端必须用 token（深 danger #CD5C5C / 浅 #B45050），不再写死 (205,92,92)。
    let low = theme.danger;
    let r = (low.r() as f64 + (theme.running.r() as f64 - low.r() as f64) * ratio) as u8;
    let g = (low.g() as f64 + (theme.running.g() as f64 - low.g() as f64) * ratio) as u8;
    let b = (low.b() as f64 + (theme.running.b() as f64 - low.b() as f64) * ratio) as u8;
    egui::Color32::from_rgb(r, g, b)
}

/// 指标三态：关闭 → 自适应抽样（横线）→ 常规全量（对勾）→ 关闭。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QualityMetricMode {
    /// 关闭（不评测该项）。
    Off,
    /// 自适应分层抽样 + 2SE（阈值可编辑）。
    Sampled,
    /// 常规逐帧/SubSample 全量评测（阈值禁用）。
    Full,
}

impl QualityMetricMode {
    /// 提示文案（3FUI `显示指标说明` 语义）。
    #[must_use]
    pub fn tooltip(self, metric: QualityMetric, frame_step: u32) -> String {
        match self {
            Self::Sampled => format!(
                "{}：自适应抽样。2SE 上限填 0 则逐帧计分。点击切换为常规评测。",
                metric.label()
            ),
            Self::Full => {
                let stride = if metric == QualityMetric::Vmaf {
                    frame_step.max(1)
                } else {
                    1
                };
                if stride > 1 {
                    format!("{}：每 {stride} 帧计 1 帧。点击关闭。", metric.label())
                } else {
                    format!("{}：逐帧评测。点击关闭。", metric.label())
                }
            }
            Self::Off => format!("{}：已关闭。点击启用自适应抽样。", metric.label()),
        }
    }
}

/// 「要评测的项目」行右侧信息图标提示（3FUI `HCL_评测项目和掐头去尾说明` 语义重写）。
const OPTIONS_TOOLTIP: &str = concat!(
    "点击指标，在关闭（空框）、自适应抽样（横线）与常规评测（对勾）之间切换；常规评测逐帧计分，VMAF 可另设 SubSample。\n\n",
    "PSNR：按逐像素误差衡量失真（dB）。\nSSIM：比较亮度、对比度与结构，越接近 1 越相似。\nVMAF：用模型估计主观画质，分数受模型与观看条件影响。\nXPSNR：按纹理与运动对误差加权（dB）。\n\n",
    "掐头去尾：原视频满 30 分钟时，开头和结尾各跳过 5 分钟；切点所在关键帧组若短于 6 分钟，继续跳到相邻关键帧；手填时间戳优先，只自动处理留空的一端；所有文件使用共同评测区间。"
);

/// 「2SE 上限」行右侧信息图标提示（3FUI `HCL_极值说明` 语义重写）。
const EXTREMES_TOOLTIP: &str = concat!(
    "2SE 是估计分数的两倍标准误，与分数单位相同（例如 VMAF 95.2 ± 0.08 中的 0.08 是本轮 2SE，不是百分比，也不保证真实偏差一定小于它）。\n\n",
    "程序先在每个时间段随机抽取两帧（不足两帧则全部取用），再按需补样；各指标独立判断：有效 2SE 严格小于上限，或评完全部帧时停止；上限越小通常需要越多帧；填 0 表示逐帧计分。\n\n",
    "剔除最高、最低各 5%：原视频满 10 分钟时，每项指标单独排序，剔除两端各 5% 的帧权重后再汇总；只影响评分统计，不删除图表中的帧，也不改变码率。"
);

/// 各指标 2SE 上限的默认文本（阈值框水印与默认值；与上游 Designer 默认一致）。
fn threshold_default_text(index: usize) -> &'static str {
    match index {
        0 => DEFAULT_PSNR_THRESHOLD,
        1 => DEFAULT_SSIM_THRESHOLD,
        2 => DEFAULT_VMAF_THRESHOLD,
        _ => DEFAULT_XPSNR_THRESHOLD,
    }
}

/// 3FUI「要评测的项目」信息提示：四项指标经验参考全文（换行分隔），
/// 原版通过 `HtmlColorLabel4.ToolTipText` 挂在项目标签上。
const METRIC_REFERENCE: &str = concat!(
    "PSNR（峰值信噪比）：逐像素计算误差并以 dB 表示，数值越高越接近原视频，完全一致时为无穷大。经验参考：低于 30 dB 通常失真明显；30～35 dB 尚可；35～40 dB 良好；40～50 dB 优秀；高于 50 dB 接近无损。它对位移、亮度变化很敏感，也不能充分反映人眼感知，只有在分辨率、位深和色彩处理一致时才适合横向比较。\n\n",
    "SSIM（结构相似性）：从亮度、对比度和结构三方面比较画面，通常取值为 0～1，越接近 1 越好，1 表示完全一致。经验参考：低于 0.90 差异明显；0.90～0.95 尚可；0.95～0.98 良好；0.98～0.99 优秀；高于 0.99 接近无损。它比 PSNR 更贴近视觉感受，但仍可能忽略局部伪影，且不同分辨率或不同预处理结果不宜直接比较。\n\n",
    "VMAF（视频多方法评估融合）：通过模型融合多种画质特征来预测主观观感，通常为 0～100 分，越高越好。经验参考：低于 70 较差；70～80 一般；80～90 良好；90～95 高质量；95 分及以上通常接近视觉无损。分数会受模型、Pooling、抽样比例、内容类型和观看条件影响；比较多个文件时应使用相同模型与设置，100 分也不代表所有场景下绝对无差异。\n\n",
    "XPSNR（扩展感知峰值信噪比）：在 PSNR 基础上按局部纹理和人眼可见度对误差加权，以 dB 表示，数值越高越好，完全一致时为无穷大。经验参考：低于 30 dB 通常较差；30～35 dB 尚可；35～40 dB 良好；40～50 dB 优秀；高于 50 dB 接近无损。它通常比普通 PSNR 更符合感知质量，但没有跨内容通用的绝对门槛，应主要用于同一原片、相同处理条件下的方案对比。",
);

/// VMAF 术语说明（3FUI 原文）。
const VMAF_TERMS: &str = "\n\n术语解释：HFR = 高帧率，用于约 50/60 fps、约为常见 24/30 fps 两倍的内容。H = 观看距离，测量方法是画面高度的倍数，会随着实际设备的画面在真实世界的物理高度而变化，数字越大距离越远。";

/// 模型下拉 tooltip（3FUI 6.6.6 `7c6c99f` 简化后的 `HtmlColorLabel9.ToolTipText`，逐字）。
pub const VMAF_MODEL_TOOLTIP: &str =
    "模型按V1/V0、分辨率、观看距离、HFR、HDR、CUDA分类显示。非必要选择AUTO即可，自动选择最佳模型。";

/// 3FUI VMAF 模型简介。
fn model_description(item: &VmafModelItem) -> String {
    if item.is_auto {
        return "按原视频 PQ/HLG 标记优先选择运行库已检测到的 HDR 模型，缺少时回退 SDR 并警告；按分辨率选择 V1，≥48 fps 优先 HFR，同档没有 V1 时回退 V0 NEG。".to_owned();
    }
    if item.is_local {
        return String::new();
    }
    if item.version_major == 0 {
        return "旧模型，不推荐".to_owned();
    }
    if item.version_major != 1 {
        return String::new();
    }
    if item.is_hdr {
        return format!("支持 HDR{}", VMAF_TERMS);
    }
    let lower = item.model.label.to_ascii_lowercase();
    let description = if lower.contains("_3d0h") {
        if lower.contains("_2160") {
            "4K 分辨率 + 3H 消费级观看距离"
        } else if item.is_hfr {
            "高帧率 + 3H 观看距离"
        } else {
            "标准 3H 观看距离，默认场景"
        }
    } else if lower.contains("_5d0h") {
        if item.is_hfr {
            "高帧率 + 5H 观看距离，适用于移动端场景"
        } else {
            "较远 5H 观看距离，适用于移动端场景"
        }
    } else if lower.contains("_1d5h_2160") {
        if item.is_hfr {
            "4K 分辨率 + 高帧率 + 1.5H 盯帧级观看距离"
        } else {
            "4K 分辨率 + 1.5H 盯帧级观看距离"
        }
    } else {
        ""
    };
    if description.is_empty() {
        String::new()
    } else {
        format!("{description}{VMAF_TERMS}")
    }
}

/// 根据宿主检测结果重建模型候选（保留当前选择/待恢复选择）。
fn rebuild_models(page: &mut QualityPageState) {
    let Some(host) = current_host() else {
        return;
    };
    let names = host.vmaf_model_names();
    let cuda = host.vmaf_cuda_available();
    let hdr_available = host.vmaf_hdr_available();
    if names == page.model_names && page.pending_model.is_none() {
        return;
    }
    let current = page
        .model_items
        .get(page.model_index)
        .cloned()
        .unwrap_or_else(VmafModelItem::auto);
    page.model_names = names.clone();
    let _ = hdr_available;
    // 3FUI 不隐藏 HDR 目录项（始终显示）；不可用模型在开始评测前按 `检查Vmaf模型可用性` 提示。
    let mut items = build_vmaf_model_items(&names, cuda);
    items.extend(page.local_models.iter().cloned());
    // 3FUI 查询失败（libvmaf 缺失/ffmpeg -filters 失败）必须显式提示，而不是静默“未检测到”。
    if names.is_empty()
        && let Some(error) = host.vmaf_model_scan_error()
    {
        page.model_note = format!("VMAF 模型列表查询失败：{error}");
    }
    page.model_items = items;
    let target = page
        .pending_model
        .clone()
        .map_or(current, |(label, cuda, local)| {
            let mut item = if local {
                VmafModelItem::local(&label)
            } else {
                parse_vmaf_model_item(&label).unwrap_or_else(VmafModelItem::auto)
            };
            item.use_cuda = cuda;
            item
        });
    if target.is_local
        && !page
            .model_items
            .iter()
            .any(|item| item.is_local && item.model.label == target.model.label)
    {
        page.local_models.push(target.clone());
        page.model_items.push(target.clone());
    }
    page.model_index = page
        .model_items
        .iter()
        .position(|item| {
            item.is_auto == target.is_auto
                && item.use_cuda == target.use_cuda
                && item.is_local == target.is_local
                && item.model.label.eq_ignore_ascii_case(&target.model.label)
        })
        .unwrap_or_else(|| {
            page.model_items
                .iter()
                .position(|item| item.is_auto)
                .unwrap_or(0)
        });
    page.pending_model = None;
}

/// 页面状态文件路径（数据目录根；仅桌面持久化）。
#[cfg(not(target_arch = "wasm32"))]
fn persist_path(app: &AppState) -> PathBuf {
    ffmpegfreeui_rs_core::tools::quality::page::quality_page_path(&app.data.root)
}

/// 页面编辑状态 → 共享持久化配置（v4 顶层字段；保留桌面既有构建语义）。
fn page_config(page: &QualityPageState) -> QualityPageConfig {
    let model = if let Some((label, cuda, local)) = page.pending_model.as_ref() {
        if label.eq_ignore_ascii_case("AUTO") {
            QualityPageModel {
                label: "AUTO".to_owned(),
                cuda: false,
                local: false,
            }
        } else {
            QualityPageModel {
                label: label.clone(),
                cuda: *cuda,
                local: *local,
            }
        }
    } else if let Some(item) = page.model_items.get(page.model_index) {
        QualityPageModel {
            label: if item.is_auto {
                "AUTO".to_owned()
            } else {
                item.model.label.clone()
            },
            cuda: item.use_cuda,
            local: item.is_local,
        }
    } else {
        QualityPageModel::default()
    };
    QualityPageConfig {
        reference: page.reference.clone(),
        candidates: page
            .candidates
            .iter()
            .map(|candidate| candidate.path.clone())
            .collect(),
        head: page.head.clone(),
        tail: page.tail.clone(),
        metric_flags: page.metric_flags,
        sampling_flags: page.sampling_flags,
        thresholds: page.thresholds.clone(),
        trim_edges: page.trim_edges,
        trim_outliers: page.trim_outliers,
        pool_index: page.pool_index,
        subsample_index: page.subsample_index,
        model,
        local_models: page
            .local_models
            .iter()
            .map(|item| item.model.label.clone())
            .collect(),
        chart_metric: page.chart_metric,
    }
}

/// 页面配置部分（保留旧版所有顶层字段）。
fn persisted_config_value(page: &QualityPageState) -> serde_json::Value {
    page_config(page).to_json_value()
}

/// 协调器持锁写入：只有成功落盘后才更新指纹；瞬时失败置脏供下一次 render/状态迁移重试。
#[cfg(not(target_arch = "wasm32"))]
fn persist_locked(
    bridge: &mut QualityPersistBridge,
    snapshot: &QualityRunSnapshot,
) -> io::Result<PersistResult> {
    if bridge.blocked {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "QualityPage.json 已损坏或版本不兼容，自动保存已暂停",
        ));
    }
    let (Some(root), Some(config)) = (bridge.root.clone(), bridge.config.as_ref()) else {
        return Ok(PersistResult {
            changed: false,
            json: bridge.last_written.clone(),
        });
    };
    let json = persisted_document_json(config, snapshot);
    if !bridge.dirty && json == bridge.last_written {
        return Ok(PersistResult {
            changed: false,
            json,
        });
    }
    let path = root.join("QualityPage.json");
    match write_quality_json_atomic(&path, &json) {
        Ok(()) => {
            bridge.last_written = json.clone();
            bridge.dirty = false;
            Ok(PersistResult {
                changed: true,
                json,
            })
        }
        Err(error) => {
            if error.kind() == io::ErrorKind::InvalidData {
                bridge.blocked = true;
                bridge.last_written.clear();
                bridge.dirty = false;
            } else {
                bridge.dirty = true;
            }
            Err(error)
        }
    }
}

fn mark_persisted_page_blocked(page: &mut QualityPageState, message: String) {
    page.persist_blocked = true;
    page.persist_blocked_message = Some(message.clone());
    page.persist_error = Some(message.clone());
    if !page.errors.contains(&message) {
        page.errors.push(message);
    }
}

/// 原子写页面状态（委托 core 原生 helper；测试注入瞬时写失败）。
#[cfg(not(target_arch = "wasm32"))]
fn write_quality_json_atomic(path: &Path, text: &str) -> io::Result<()> {
    #[cfg(test)]
    if TEST_FAIL_NEXT_QUALITY_WRITE.with(|flag| flag.replace(false)) {
        return Err(io::Error::other("simulated transient write failure"));
    }
    core_write_quality_json_atomic(path, text)
}

/// 把共享恢复配置应用到页面编辑状态（桌面首次加载 / Web 宿主 GET 视图）。
fn apply_restored_config(
    page: &mut QualityPageState,
    config: &QualityPageConfig,
    model_field_present: bool,
) {
    page.reference = config.reference.clone();
    page.candidates = config
        .candidates
        .iter()
        .map(|path| QualityCandidateUi { path: path.clone() })
        .collect();
    page.head = config.head.clone();
    page.tail = config.tail.clone();
    page.metric_flags = config.metric_flags;
    page.sampling_flags = config.sampling_flags;
    page.thresholds = config.thresholds.clone();
    page.trim_edges = config.trim_edges;
    page.trim_outliers = config.trim_outliers;
    page.pool_index = config.pool_index.min(POOL_OPTIONS.len() - 1);
    page.subsample_index = config.subsample_index.min(SUBSAMPLE_OPTIONS.len() - 1);
    page.pending_model = None;
    if model_field_present {
        page.pending_model = Some(if config.model.is_auto() {
            ("AUTO".to_owned(), false, false)
        } else {
            (
                config.model.label.clone(),
                config.model.cuda,
                config.model.local,
            )
        });
    }
    page.local_models.clear();
    for path in &config.local_models {
        page.local_models.push(VmafModelItem::local(path));
    }
    page.chart_metric = config.chart_metric;
}

/// 从磁盘恢复页面配置与整轮评测结果（新版返回恢复快照；旧版无结果返回 `None`）。
///
/// 仅桌面本地文件桥使用；浏览器端由宿主 GET 服务端页面（见
/// [`apply_quality_page_host_snapshot`]）。
#[cfg(not(target_arch = "wasm32"))]
fn load_persisted_page(app: &AppState, page: &mut QualityPageState) -> Option<QualityRunSnapshot> {
    let path = persist_path(app);
    let text = match read_quality_page_text(&path) {
        Ok(Some(text)) => text,
        Ok(None) => {
            let config = persisted_config_value(page);
            page.last_persisted = persisted_document_json(&config, &QualityRunSnapshot::default());
            return None;
        }
        Err(error) => {
            mark_persisted_page_blocked(
                page,
                format!("读取质量评测页面状态失败，已保留原文件并暂停自动保存：{error}"),
            );
            return None;
        }
    };
    let value = match validate_quality_document_text(&text) {
        Ok(value) => value,
        Err(problem) => {
            mark_persisted_page_blocked(page, problem.load_message());
            return None;
        }
    };
    let restored = restore_page_document(&value, &|candidate| Path::new(candidate).is_file());
    apply_restored_config(page, &restored.config, restored.model_field_present);
    let snapshot = restored.snapshot;
    if let Some(snapshot) = &snapshot {
        if !snapshot.note.is_empty() {
            page.model_note = snapshot.note.clone();
        }
        page.last_persisted = persisted_document_json(&persisted_config_value(page), snapshot);
    } else {
        let config = persisted_config_value(page);
        page.last_persisted = persisted_document_json(&config, &QualityRunSnapshot::default());
    }
    snapshot
}

/// 桌面 UI 帧末保存入口：有宿主时统一交给实时协调器，持同一锁读取最新配置与快照。
#[cfg(not(target_arch = "wasm32"))]
fn save_persisted_page(
    app: &AppState,
    page: &mut QualityPageState,
    run_state: Option<&QualityRunState>,
) -> bool {
    if page.persist_blocked {
        return false;
    }
    let config = persisted_config_value(page);
    let result = if let Some(state) = run_state {
        state.persist_page(&app.data.root, config)
    } else {
        let json = persisted_document_json(&config, &QualityRunSnapshot::default());
        if json == page.last_persisted {
            Ok(PersistResult {
                changed: false,
                json,
            })
        } else {
            write_quality_json_atomic(&persist_path(app), &json).map(|()| PersistResult {
                changed: true,
                json,
            })
        }
    };
    match result {
        Ok(outcome) => {
            page.last_persisted = outcome.json;
            page.persist_error = None;
            outcome.changed
        }
        Err(error) => {
            if error.kind() == io::ErrorKind::InvalidData {
                mark_persisted_page_blocked(
                    page,
                    "质量评测页面状态文件损坏或版本不兼容，已保留原文件并暂停自动保存。".to_owned(),
                );
            } else {
                page.persist_error = Some(format!("保存质量评测页面状态失败：{error}"));
            }
            false
        }
    }
}

/// Web/宿主持久化首次加载中的临时状态提示（加载完成即清除，非永久文案/控件）。
const HOST_PAGE_LOADING_STATUS: &str = "正在读取质量评测页面状态…";

/// 应用宿主共享状态：会话代次重置、GET 视图应用（配置/blocked/错误/快照）与错误提示。
///
/// - Loading：加载完成前不置 `persist_loaded`（开始评测/配置编辑/写入全部门控）；
/// - Ready：应用服务端配置到 `QualityPageState`（core `QualityPageConfig`）、把宿主按
///   core 共享恢复逻辑得到的快照（含 frames/曲线）写回 `QualityRunState`；blocked 显示
///   消息并暂停写入；
/// - Failed：明确报错并保持未加载（不回退旧无持久化/本地文件路径）。
fn apply_quality_page_host_snapshot(
    page: &mut QualityPageState,
    snapshot: &QualityPageHostSnapshot,
    run_state: Option<&QualityRunState>,
) {
    if snapshot.epoch != page.persist_epoch {
        // 会话结束/重置：清理本地页面配置、结果、错误与待保存状态（服务端文件保留）。
        let epoch = snapshot.epoch;
        *page = QualityPageState::default();
        page.persist_epoch = epoch;
        if let Some(state) = run_state {
            state.reset();
        }
    }
    if snapshot.load_revision != page.persist_host_revision {
        page.persist_host_revision = snapshot.load_revision;
        match snapshot.load.as_ref() {
            Some(QualityPageHostLoad::Ready(view)) => {
                if let Some(load_error) = page.persist_load_error.take() {
                    page.errors.retain(|error| error != &load_error);
                }
                if let Some(blocked_message) = page.persist_blocked_message.take() {
                    page.errors.retain(|error| error != &blocked_message);
                }
                if let Some(blocked) = &view.blocked {
                    mark_persisted_page_blocked(page, blocked.message.clone());
                    page.persist_loaded = true;
                } else {
                    if let Some(document) = &view.document {
                        let config = QualityPageConfig::from_document(document);
                        let model_field_present = document
                            .get("model")
                            .and_then(serde_json::Value::as_object)
                            .is_some();
                        apply_restored_config(page, &config, model_field_present);
                    }
                    page.persist_blocked = false;
                    page.persist_error = None;
                    page.persist_loaded = true;
                }
                if page.status == HOST_PAGE_LOADING_STATUS {
                    page.status.clear();
                }
                if let Some(restored) = &view.snapshot
                    && let Some(state) = run_state
                    && !state.snapshot().running
                {
                    let _ = state.restore_snapshot(restored.clone());
                }
                page.last_persisted = persisted_config_value(page).to_string();
            }
            Some(QualityPageHostLoad::Failed(message)) => {
                page.persist_loaded = false;
                page.persist_error = Some(message.clone());
                page.persist_load_error = Some(message.clone());
                if !page.errors.contains(message) {
                    page.errors.push(message.clone());
                }
                if page.status == HOST_PAGE_LOADING_STATUS {
                    page.status.clear();
                }
            }
            Some(QualityPageHostLoad::Loading) | None => {
                if !page.persist_loaded && page.status.is_empty() {
                    page.status = HOST_PAGE_LOADING_STATUS.to_owned();
                }
            }
        }
    }
    if snapshot.error_revision != page.persist_host_error_revision {
        page.persist_host_error_revision = snapshot.error_revision;
        if let Some(error) = &snapshot.error {
            page.persist_error = Some(error.clone());
            page.persist_host_error = Some(error.clone());
            if !page.errors.contains(error) {
                page.errors.push(error.clone());
            }
        } else {
            if let Some(previous) = page.persist_host_error.take() {
                page.errors.retain(|error| error != &previous);
            }
            if !page.persist_blocked {
                page.persist_error = None;
            }
        }
    }
}

/// Web/宿主帧末配置保存：仅在已加载、未 blocked、未运行且配置指纹变化时提交宿主。
///
/// 宿主负责单飞/合并/失败重试；运行中冻结（不提交），终态后指纹差异会自动补存最新配置。
fn save_host_persisted_page(
    page: &mut QualityPageState,
    run_state: Option<&QualityRunState>,
    host: &Arc<dyn QualityPagePersistence>,
) -> bool {
    if !page.persist_loaded || page.persist_blocked {
        return false;
    }
    if run_state.is_some_and(|state| state.snapshot().running) {
        return false;
    }
    let config = page_config(page);
    let fingerprint = config.to_json_value().to_string();
    if fingerprint == page.last_persisted {
        return false;
    }
    host.save_config(config);
    page.last_persisted = fingerprint;
    true
}

/// 开始评测按钮的可用条件（共享页面用；Web 需完成持久化页面加载后才启用）。
fn quality_start_enabled(
    host_installed: bool,
    running: bool,
    model_checking: bool,
    web_blocked: bool,
    persist_loaded: bool,
) -> bool {
    host_installed && (running || (!model_checking && persist_loaded)) && !web_blocked
}

/// 会话结束/重置：清除质量页面 egui 临时状态（配置/结果/待保存/错误）；服务端文件保留，
/// 新会话重新 GET。
pub fn reset_page_state(ctx: &egui::Context) {
    ctx.data_mut(|data| {
        data.remove_temp::<QualityPageState>(egui::Id::unique("tools-quality"));
    });
}

/// 键盘排序（Alt+↑/↓）后的候选新下标；越界返回 `None`。
fn keyboard_move_target(len: usize, from: usize, up: bool) -> Option<usize> {
    if len == 0 || from >= len {
        return None;
    }
    if up {
        from.checked_sub(1)
    } else {
        (from + 1 < len).then_some(from + 1)
    }
}

/// 仅当页面确实容纳不下时才启用整页纵向滚动（2.0 压缩窗等）；默认 100% 不出现
/// 整页滚动条。宽内容（默认 100% 正文约 734×579）上方不折行，完整首屏约需 577；
/// 窄内容（150% 正文 616×585）上方多一行换行，完整首屏约需 615，因此 150% 与
/// 2.0 压缩窗由 ScrollArea 在内容确实超出时提供滚动（底部按钮可达）。
const PAGE_SCROLL_NARROW_WIDTH: f32 = 700.0;
const PAGE_SCROLL_MIN_FIT_HEIGHT_WIDE: f32 = 577.0;
const PAGE_SCROLL_MIN_FIT_HEIGHT_NARROW: f32 = 615.0;

/// 3FUI Panel3/Panel7 列对齐行所需的最小内容宽度：标签 130 + 4 列 100 + 信息图标 30
/// + 右侧复选（「剔除最高、最低各 5%」约 152）。更窄时换行/压缩但保持层级与顺序。
const QUALITY_ROW_WIDE_WIDTH: f32 = 720.0;

/// 指标三态控件：关闭（空框）→ 抽样（横线）→ 常规全量（对勾）→ 关闭。
///
/// 视觉沿用主题复选框 token（16px 框体/圆角/OliveDrab 选中色/白勾），以原生 egui
/// 绘制对勾与横线；悬停提示由调用方附加。
fn metric_tristate(
    ui: &mut egui::Ui,
    label: &str,
    mode: QualityMetricMode,
    theme: &theme::Theme,
    enabled: bool,
) -> egui::Response {
    let text: egui::WidgetText = egui::RichText::new(label)
        .size(theme.font_small)
        .color(if enabled {
            theme.text
        } else {
            theme.text_disabled
        })
        .into();
    let galley = text.into_galley(
        ui,
        Some(egui::TextWrapMode::Extend),
        ui.available_width(),
        egui::TextStyle::Body,
    );
    let size = theme.checkbox_size;
    let gap = 8.0;
    let height = galley.size().y.max(theme.checkbox_control_height).max(size);
    let width = size + gap + galley.size().x;
    let (rect, response) = ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click());
    if enabled && response.hovered() {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
    }
    let box_rect = egui::Rect::from_min_size(
        egui::pos2(rect.left(), rect.center().y - size * 0.5),
        egui::vec2(size, size),
    );
    let dim = if enabled { 1.0 } else { 0.55 };
    let active = mode != QualityMetricMode::Off;
    let fill = if active {
        theme.checkbox_bg_checked
    } else {
        theme.checkbox_bg
    };
    let radius = egui::CornerRadius::same(theme.checkbox_radius);
    ui.painter()
        .rect_filled(box_rect, radius, fill.gamma_multiply(dim));
    if !active {
        ui.painter().rect_stroke(
            box_rect,
            radius,
            egui::Stroke::new(1.0, theme.checkbox_border.gamma_multiply(dim)),
            egui::StrokeKind::Inside,
        );
    }
    match mode {
        QualityMetricMode::Full => {
            let stroke = egui::Stroke::new(2.2, theme.checkbox_check.gamma_multiply(dim));
            ui.painter().line_segment(
                [
                    egui::pos2(
                        box_rect.left() + size * 0.20,
                        box_rect.center().y + size * 0.02,
                    ),
                    egui::pos2(
                        box_rect.left() + size * 0.43,
                        box_rect.bottom() - size * 0.22,
                    ),
                ],
                stroke,
            );
            ui.painter().line_segment(
                [
                    egui::pos2(
                        box_rect.left() + size * 0.43,
                        box_rect.bottom() - size * 0.22,
                    ),
                    egui::pos2(box_rect.right() - size * 0.20, box_rect.top() + size * 0.24),
                ],
                stroke,
            );
        }
        QualityMetricMode::Sampled => {
            ui.painter().line_segment(
                [
                    egui::pos2(box_rect.left() + size * 0.20, box_rect.center().y),
                    egui::pos2(box_rect.right() - size * 0.20, box_rect.center().y),
                ],
                egui::Stroke::new(2.2, theme.checkbox_check.gamma_multiply(dim)),
            );
        }
        QualityMetricMode::Off => {}
    }
    ui.painter().galley(
        egui::pos2(
            box_rect.right() + gap,
            rect.center().y - galley.size().y * 0.5,
        ),
        galley,
        if enabled {
            theme.text
        } else {
            theme.text_disabled
        },
    );
    response
}

/// 右对齐标签单元（3FUI `TextAlign=MiddleRight` + 右内边距 10；宽约 130）。
fn right_label_cell(
    ui: &mut egui::Ui,
    width: f32,
    text: &str,
    theme: &theme::Theme,
    hover: Option<&str>,
) {
    super::cell(ui, width, 32.0, |ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            ui.add_space(10.0);
            let response = ui.label(
                egui::RichText::new(text)
                    .size(theme.font_small)
                    .color(theme.text_secondary),
            );
            if let Some(tip) = hover {
                response.on_hover_text(tip);
            }
        });
    });
}

/// 单个指标的三态控件（关闭 → 抽样横线 → 全量对勾）；不含 2SE 输入框。
fn render_metric_toggle(
    ui: &mut egui::Ui,
    page: &mut QualityPageState,
    index: usize,
    label: &str,
    enabled: bool,
    theme: &theme::Theme,
) {
    let mode = page.metric_mode(index);
    ui.add_enabled_ui(enabled, |ui| {
        let clicked = metric_tristate(ui, label, mode, theme, enabled);
        let tooltip = mode.tooltip(QUALITY_METRICS[index], page.effective_subsample());
        let clicked = clicked.on_hover_text(tooltip);
        record_anchor(clicked.rect, &format!("tools.quality.metric_{index}"));
        if clicked.clicked() {
            page.cycle_metric_mode(index);
        }
    });
}

/// 单个指标的 2SE 上限输入框：仅自适应抽样项可编辑，其余禁用并保留文本。
fn render_threshold_field(
    ui: &mut egui::Ui,
    page: &mut QualityPageState,
    index: usize,
    enabled: bool,
    theme: &theme::Theme,
) {
    let editable = enabled && page.threshold_editable(index);
    let metric = QUALITY_METRICS[index];
    ui.add_enabled_ui(editable, |ui| {
        let field = widgets::text_field(
            ui,
            format!("quality-threshold-{index}"),
            &mut page.thresholds[index],
            threshold_default_text(index),
            90.0,
        );
        record_anchor(field.rect, &format!("tools.quality.threshold_{index}"));
        let _ = theme;
        field.on_hover_text(format!(
            "{} 的 2SE 上限（与分数同单位）：有效 2SE 严格小于该值时停止抽样；填 0 表示逐帧计分。",
            metric.label()
        ));
    });
}

/// 「掐头去尾」复选（要评测的项目行右侧；切换片头/片尾水印与自动 trim 语义）。
fn render_trim_edges_checkbox(
    ui: &mut egui::Ui,
    page: &mut QualityPageState,
    enabled: bool,
) -> egui::Response {
    ui.add_enabled_ui(enabled, |ui| {
        widgets::param_checkbox(ui, "掐头去尾", &mut page.trim_edges).on_hover_text(
            "原视频满 30 分钟时开头和结尾各跳过约 5 分钟；切点按关键帧对齐（关键帧组短于 6 分钟时跳到相邻关键帧）；手填时间戳优先，只自动处理留空的一端；所有文件使用共同评测区间。",
        )
    })
    .inner
}

/// 「剔除最高、最低各 5%」复选（2SE 上限行右侧）。
fn render_trim_outliers_checkbox(
    ui: &mut egui::Ui,
    page: &mut QualityPageState,
    enabled: bool,
) -> egui::Response {
    ui.add_enabled_ui(enabled, |ui| {
        widgets::param_checkbox(ui, "剔除最高、最低各 5%", &mut page.trim_outliers).on_hover_text(
            "原视频满 10 分钟且非图片时，每项指标单独排序并剔除最高、最低各 5% 的帧权重后再汇总；只影响评分统计，不删除图表帧，也不改变码率。",
        )
    })
    .inner
}

/// 渲染质量评测页。
pub fn render(app: &AppState, ui: &mut egui::Ui, page: &mut QualityPageState) {
    let viewport_height = ui.available_height();
    let viewport_width = ui.available_width();
    let min_fit_height = if viewport_width < PAGE_SCROLL_NARROW_WIDTH {
        PAGE_SCROLL_MIN_FIT_HEIGHT_NARROW
    } else {
        PAGE_SCROLL_MIN_FIT_HEIGHT_WIDE
    };
    if viewport_height.is_finite() && viewport_height < min_fit_height {
        widgets::page_scroll(ui, "tools-quality-page", |ui| {
            render_page(app, ui, page);
        });
    } else {
        render_page(app, ui, page);
    }
}

/// 质量评测页正文（布局与原 3FUI 对齐，见模块文档）。
fn render_page(app: &AppState, ui: &mut egui::Ui, page: &mut QualityPageState) {
    let theme = theme::current(ui.ctx());
    let web_block = action_disabled_reason(app);
    let web_blocked = web_block.is_some();
    let web_reason = web_block.clone().unwrap_or_default();

    let host = current_host();
    let run_state = host.as_ref().and_then(|host| host.quality_run_state());
    let page_host = host
        .as_ref()
        .and_then(|host| host.quality_page_persistence());
    if let Some(page_host) = &page_host {
        // Web/宿主：先应用共享状态（会话代次/已返回视图），未加载则请求首次 GET 并同帧
        // 反映 Loading；加载完成前不置 persist_loaded（开始评测/配置编辑/写入门控）。
        let mut host_snapshot = page_host.snapshot();
        apply_quality_page_host_snapshot(page, &host_snapshot, run_state.as_deref());
        if !page.persist_loaded {
            page_host.ensure_loaded();
            host_snapshot = page_host.snapshot();
            apply_quality_page_host_snapshot(page, &host_snapshot, run_state.as_deref());
        }
    } else if !page.persist_loaded {
        // 桌面：本地 QualityPage.json 文件桥（既有行为不变）。
        #[cfg(not(target_arch = "wasm32"))]
        {
            let restored = load_persisted_page(app, page);
            if let (Some(state), Some(snapshot)) = (&run_state, restored) {
                let _ = state.restore_snapshot(snapshot);
            }
            page.persist_loaded = true;
        }
    }
    rebuild_models(page);
    poll_model_check(app, page);
    // 截图/演示钩子：注入「检查其他 VMAF 模型」成功结果与锚定提示（不影响正常运行）。
    if !page.demo_check_injected {
        page.demo_check_injected = true;
        // 截图/演示环境变量仅桌面可读；浏览器端不注入演示状态。
        #[cfg(not(target_arch = "wasm32"))]
        {
            let demo_mode = std::env::var("FFMPEGFREEUI_RS_QUALITY_CHECK_DEMO").ok();
            if demo_mode.as_deref() == Some("checking") {
                page.model_checking = true;
                page.status = "正在检查其他 VMAF 模型 4/12：vmaf_v1.0.16_5d0h".to_owned();
            } else if demo_mode.as_deref() == Some("cancelled") {
                let text = "已取消检查其他 VMAF 模型";
                page.status = text.to_owned();
                page.model_check_tip = Some((text.to_owned(), crate::time::Instant::now()));
            } else if demo_mode.as_deref() == Some("1") || demo_mode.as_deref() == Some("success") {
                append_other_models(
                    &mut page.model_items,
                    &["vmaf_v0.6.1".to_owned(), "vmaf_4k_v0.6.1".to_owned()],
                );
                // 选中追加的「其他模型」以证明按原名显示(IsOtherModel)。
                if let Some(index) = page.model_items.iter().rposition(|item| item.is_other) {
                    page.model_index = index;
                    page.model_note = "其他模型（已通过 libvmaf 加载验证）".to_owned();
                }
                let text = model_check_result_text(2);
                page.status = text.clone();
                page.model_check_tip = Some((text, crate::time::Instant::now()));
            }
        }
    }

    let snapshot = run_state
        .as_ref()
        .map(|state| state.snapshot())
        .unwrap_or_default();
    // Web: starting an evaluation probes reference/candidates through the sync
    // probe cache; a cache miss returns the pending marker and retries here
    // once the async `/tools/probe` results arrive.
    if page.web_pending_start && !snapshot.running {
        page.web_pending_start = false;
        start_quality_run(app, page, &snapshot, &theme);
        finish_web_start_attempt(page);
    }
    if let Some(state) = &run_state
        && !page.persist_blocked
    {
        state.attach_persistence(&app.data.root, persisted_config_value(page));
    }
    let running = snapshot.running;
    // 拖入文件/目录：与原视频路径为空时作为原视频，否则追加为对比文件
    //（目录展开为顶层文件；Wayland 部分合成器不提供跨应用拖放）。
    let dropped: Vec<String> = take_dropped_paths(ui)
        .into_iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    if !running && !dropped.is_empty() {
        if page.reference.trim().is_empty() {
            page.reference = dropped[0].clone();
            for path in dropped.iter().skip(1) {
                if !page
                    .candidates
                    .iter()
                    .any(|candidate| &candidate.path == path)
                {
                    page.candidates
                        .push(QualityCandidateUi { path: path.clone() });
                }
            }
        } else {
            for path in dropped {
                if !page
                    .candidates
                    .iter()
                    .any(|candidate| candidate.path == path)
                {
                    page.candidates.push(QualityCandidateUi { path });
                }
            }
        }
    }
    if snapshot.running && page.status.starts_with("评测失败：") {
        // 新一轮已开始，清掉上一轮留下的整体失败提示。
        page.status.clear();
    }
    if snapshot.finished {
        let pending_caption = page.status == "开始评测…" || page.status == "正在取消评测…";
        if snapshot.cancelled {
            if pending_caption {
                page.status.clear();
            }
        } else if !snapshot.error.is_empty() {
            let failure = format!("评测失败：{}", snapshot.error);
            if pending_caption || page.status.is_empty() || page.status == failure {
                page.status = failure;
            }
        } else if pending_caption {
            page.status = "评测完成".to_owned();
        }
    }

    // 标题与说明同一行（3FUI HtmlColorLabel）。
    super::page_title(
        ui,
        "简易质量评测",
        "任何一种评测标准都不是万能的，请以人眼视觉感受为准。",
    );
    ui.add_space(6.0);
    // ---- 原视频（3FUI `Panel1`：选择原视频 120 → 路径 Fill → 添加对比视频 120）----
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 10.0;
        ui.set_min_height(42.0);
        let row_width = ui.available_width();
        let path_width = (row_width - 120.0 - 120.0 - 20.0).max(120.0);
        let enabled = !running && !page.model_checking;
        ui.add_enabled_ui(enabled, |ui| {
            let reference_button =
                super::tone_button(ui, "选择原视频", widgets::ButtonTone::Neutral, 120.0);
            record_anchor(reference_button.rect, "tools.quality.reference_pick");
            let clicked = reference_button.clicked();
            #[cfg(target_arch = "wasm32")]
            if clicked {
                page.web_picker_target = Some(QualityPickerTarget::Reference);
                crate::pages::tools::open_remote_picker(
                    &mut page.web_picker,
                    crate::file_picker::FilePickerMode::OpenFiles,
                );
            }
            if let Some(paths) = crate::native_picker::pick_paths(
                ui.ctx(),
                egui::Id::unique("tools-quality-reference"),
                crate::native_picker::FallbackPickKind::File,
                "选择原视频",
                &[
                    (
                        "视频文件",
                        &["mp4", "mkv", "webm", "mov", "avi", "ts", "m2ts", "flv"],
                    ),
                    ("所有文件", &["*"]),
                ],
                None,
                None,
                clicked,
            ) && let Some(path) = paths.into_iter().next()
            {
                page.reference = path.to_string_lossy().into_owned();
                page.errors.clear();
            }
        });
        ui.add_enabled_ui(enabled, |ui| {
            let reference_field = widgets::text_field(
                ui,
                "quality-reference",
                &mut page.reference,
                "原视频文件路径",
                path_width,
            );
            record_anchor(reference_field.rect, "tools.quality.reference");
            reference_field.on_hover_text("原视频（高质量参考）");
        });
        ui.add_enabled_ui(!running, |ui| {
            let candidates_button =
                super::tone_button(ui, "添加对比视频", widgets::ButtonTone::Neutral, 120.0);
            record_anchor(candidates_button.rect, "tools.quality.candidates_pick");
            let clicked = candidates_button.clicked();
            #[cfg(target_arch = "wasm32")]
            if clicked {
                page.web_picker_target = Some(QualityPickerTarget::Candidates);
                crate::pages::tools::open_remote_picker(
                    &mut page.web_picker,
                    crate::file_picker::FilePickerMode::OpenFiles,
                );
            }
            if let Some(paths) = crate::native_picker::pick_paths(
                ui.ctx(),
                egui::Id::unique("tools-quality-candidates"),
                crate::native_picker::FallbackPickKind::Files,
                "添加对比视频",
                &[
                    (
                        "视频文件",
                        &["mp4", "mkv", "webm", "mov", "avi", "ts", "m2ts", "flv"],
                    ),
                    ("所有文件", &["*"]),
                ],
                None,
                None,
                clicked,
            ) {
                for path in paths {
                    let path = path.to_string_lossy().into_owned();
                    if !page.candidates.iter().any(|item| item.path == path) {
                        page.candidates.push(QualityCandidateUi { path });
                    }
                }
                page.errors.clear();
            }
        });
    });
    // ---- 评测参数（上游 Dock Top 顺序：Panel3 要评测的项目 → Panel7 2SE 上限 → Panel2 片头/片尾）----
    super::flat_group(ui, |ui| {
        // 5 行（Panel3 项目 / Panel7 2SE / Panel2 片头片尾 / Panel5 VMAF 标签 / Panel4 VMAF 控件）
        // 在 100% 首屏高度内对齐上游，行间用紧凑垂直间距（仍保留分组与层级）。
        ui.spacing_mut().item_spacing.y = 2.0;
        let enabled = !running;
        let labels = ["PSNR", "SSIM", "VMAF", "XPSNR"];
        let wide_rows = ui.available_width() >= QUALITY_ROW_WIDE_WIDTH;
        let head_watermark = page.head_watermark();
        let tail_watermark = page.tail_watermark();

        // ---- ① 要评测的项目（3FUI Panel3）：标签 130 | 四列 100 | 信息图标 | 掐头去尾 ----
        if wide_rows {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.set_min_height(32.0);
                right_label_cell(ui, 130.0, "要评测的项目", &theme, Some(METRIC_REFERENCE));
                for (index, label) in labels.iter().enumerate() {
                    super::cell(ui, 100.0, 32.0, |ui| {
                        render_metric_toggle(ui, page, index, label, enabled, &theme);
                    });
                }
                super::cell(ui, 30.0, 32.0, |ui| {
                    let icon = widgets::info_icon(ui, OPTIONS_TOOLTIP);
                    record_anchor(icon.rect, "tools.quality.options_info");
                });
                let checkbox = render_trim_edges_checkbox(ui, page, enabled);
                record_anchor(checkbox.rect, "tools.quality.trim_edges");
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.set_min_height(32.0);
                right_label_cell(ui, 110.0, "要评测的项目", &theme, Some(METRIC_REFERENCE));
                for (index, label) in labels.iter().enumerate() {
                    render_metric_toggle(ui, page, index, label, enabled, &theme);
                }
            });
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.set_min_height(24.0);
                ui.add_space(110.0);
                let icon = widgets::info_icon(ui, OPTIONS_TOOLTIP);
                record_anchor(icon.rect, "tools.quality.options_info");
                let checkbox = render_trim_edges_checkbox(ui, page, enabled);
                record_anchor(checkbox.rect, "tools.quality.trim_edges");
            });
        }

        // ---- ② 2SE 上限（3FUI Panel7）：标签 130 | 四列输入 90（对齐指标列）| 信息图标 | 去极值 ----
        if wide_rows {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.set_min_height(32.0);
                right_label_cell(ui, 130.0, "2SE 上限", &theme, Some(EXTREMES_TOOLTIP));
                for index in 0..4 {
                    super::cell(ui, 100.0, 32.0, |ui| {
                        render_threshold_field(ui, page, index, enabled, &theme);
                    });
                }
                super::cell(ui, 30.0, 32.0, |ui| {
                    let icon = widgets::info_icon(ui, EXTREMES_TOOLTIP);
                    record_anchor(icon.rect, "tools.quality.extremes_info");
                });
                let checkbox = render_trim_outliers_checkbox(ui, page, enabled);
                record_anchor(checkbox.rect, "tools.quality.trim_outliers");
            });
        } else {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.set_min_height(32.0);
                right_label_cell(ui, 110.0, "2SE 上限", &theme, Some(EXTREMES_TOOLTIP));
                for index in 0..4 {
                    render_threshold_field(ui, page, index, enabled, &theme);
                }
            });
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                ui.set_min_height(24.0);
                ui.add_space(110.0);
                let icon = widgets::info_icon(ui, EXTREMES_TOOLTIP);
                record_anchor(icon.rect, "tools.quality.extremes_info");
                let checkbox = render_trim_outliers_checkbox(ui, page, enabled);
                record_anchor(checkbox.rect, "tools.quality.trim_outliers");
            });
        }

        // ---- ③ 片头/片尾时间戳（3FUI Panel2）：标签 130 + 输入 190，标签 110 + 输入 190 ----
        if wide_rows {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.set_min_height(32.0);
                right_label_cell(ui, 130.0, "片头时间戳", &theme, None);
                ui.add_enabled_ui(enabled, |ui| {
                    let field = widgets::text_field(
                        ui,
                        "quality-head",
                        &mut page.head,
                        head_watermark,
                        190.0,
                    );
                    record_anchor(field.rect, "tools.quality.head");
                    field.on_hover_text(
                        "片头时间戳：留空时由「掐头去尾」决定自动/从头；手填值优先于自动切点。",
                    );
                });
                right_label_cell(ui, 110.0, "片尾时间戳", &theme, None);
                ui.add_enabled_ui(enabled, |ui| {
                    let field = widgets::text_field(
                        ui,
                        "quality-tail",
                        &mut page.tail,
                        tail_watermark,
                        190.0,
                    );
                    record_anchor(field.rect, "tools.quality.tail");
                    field.on_hover_text(
                        "片尾时间戳：留空时评至共同终点或由「掐头去尾」自动判断终点；手填值优先。",
                    );
                });
            });
        } else {
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.set_min_height(32.0);
                right_label_cell(ui, 110.0, "片头时间戳", &theme, None);
                ui.add_enabled_ui(enabled, |ui| {
                    let field = widgets::text_field(
                        ui,
                        "quality-head",
                        &mut page.head,
                        head_watermark,
                        190.0,
                    );
                    record_anchor(field.rect, "tools.quality.head");
                });
            });
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                ui.set_min_height(32.0);
                right_label_cell(ui, 110.0, "片尾时间戳", &theme, None);
                ui.add_enabled_ui(enabled, |ui| {
                    let field = widgets::text_field(
                        ui,
                        "quality-tail",
                        &mut page.tail,
                        tail_watermark,
                        190.0,
                    );
                    record_anchor(field.rect, "tools.quality.tail");
                });
            });
        }

        // 四项指标经验参考与模型简介只保留在标签 ⓘ 的 tooltip 中，主界面不额外展开。
        render_model_selector(ui, page, &theme, enabled, &snapshot);
        show_model_check_tip(ui, page);
        ui.add_space(2.0);
        if !page.model_note.is_empty() {
            widgets::wrapped_label(
                ui,
                page.model_note.clone(),
                if page.model_note.contains("警告") {
                    theme.warning
                } else {
                    theme.text_secondary
                },
                theme.font_small,
            );
        }
    });
    ui.add_space(2.0);
    // ---- 对比文件列表 ----
    super::flat_group(ui, |ui| {
        widgets::inline_title_description(
            ui,
            "对比文件列表",
            "这里放编码之后的文件，原文件放最顶上那个文本框",
        );
        ui.add_space(4.0);
        let row_count = page.candidates.len();
        let row_height = theme.table_row_height;
        // 共享工具表格：所有列固定意图宽度；首列文件自动吃余量，末列 XPSNR 贴右，
        // 不再预留旧版滚动条空槽或把表头拆成彼此有缝的深色方块。
        let metric_width = 80.0;
        let file_width = 350.0;
        let columns = [
            widgets::TableColumn::fixed("文件", file_width),
            widgets::TableColumn::fixed("PSNR", metric_width),
            widgets::TableColumn::fixed("SSIM", metric_width),
            widgets::TableColumn::fixed("VMAF", metric_width),
            widgets::TableColumn::fixed("XPSNR", metric_width),
        ];
        // 每个指标已有成绩（用于相对颜色）。
        let mut metric_values: [Vec<f64>; 4] = Default::default();
        for file in &snapshot.files {
            for (index, cell) in file.cells.iter().enumerate() {
                if cell.state == QualityCellState::Done
                    && let Some(value) = cell.summary
                    && value.is_finite()
                {
                    metric_values[index].push(value);
                }
            }
        }
        let table_width = ui.available_width();
        let ctx = ui.ctx().clone();
        let mut drag_from = page.drag_from;
        let mut drop_to = None;

        // 默认 100% 首屏（734×579）下方 7 按钮可见；150%/200% 由整页滚动兜底。
        let table_height = if ui.available_height().is_finite() {
            (ui.available_height() - 48.0).clamp(180.0, 315.0)
        } else {
            262.0
        };
        #[cfg(test)]
        if crate::layout_probe::is_enabled()
            && let Ok(mut slot) = TEST_LIST_HEIGHT.lock()
        {
            *slot = Some(table_height);
        }
        let outcome = ui
            .allocate_ui_with_layout(
                egui::vec2(table_width, table_height),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(table_width);
                    widgets::dyn_table_multi(
                        ui,
                        "quality-table",
                        &columns,
                        row_count,
                        row_height,
                        &page.selected_rows,
                        |index, row| {
                            let candidate = match page.candidates.get(index) {
                                Some(candidate) => candidate,
                                None => return,
                            };
                            let file = snapshot
                                .files
                                .iter()
                                .find(|file| file.path == candidate.path);
                            row.col(|ui| {
                                let text = Path::new(&candidate.path)
                                    .file_name()
                                    .map(|name| name.to_string_lossy().into_owned())
                                    .unwrap_or_else(|| candidate.path.clone());
                                let response = ui
                                    .label(egui::RichText::new(text).size(theme.font_small))
                                    .on_hover_text(&candidate.path);
                                #[cfg(feature = "e2e")]
                                super::record_anchor(
                                    response.rect,
                                    &format!("tools.quality.row.{index}"),
                                );
                                #[cfg(not(feature = "e2e"))]
                                let _ = response;
                            });
                            for (metric_index, metric) in QUALITY_METRICS.iter().enumerate() {
                                row.col(|ui| {
                                    let (text, color) = match file {
                                        None => ("未评测".to_owned(), theme.text_weak),
                                        Some(file) => {
                                            let cell = &file.cells[metric_index];
                                            match cell.state {
                                                QualityCellState::Waiting => {
                                                    ("未评测".to_owned(), theme.text_weak)
                                                }
                                                QualityCellState::Running => (
                                                    if cell.processed_frames > 0 {
                                                        format!("帧 {}", cell.processed_frames)
                                                    } else {
                                                        "处理中".to_owned()
                                                    },
                                                    theme.text,
                                                ),
                                                QualityCellState::Done => match cell.summary {
                                                    Some(value) if !value.is_nan() => (
                                                        format_score_with_error(
                                                            value,
                                                            cell.error_2se,
                                                        ),
                                                        score_color(
                                                            &metric_values[metric_index],
                                                            value,
                                                            theme,
                                                        ),
                                                    ),
                                                    _ => ("失败".to_owned(), theme.error),
                                                },
                                                QualityCellState::Failed => (
                                                    // 3FUI：非 HDR →「非HDR」、奇数边 →「ERROR」。
                                                    metric_failure_text(
                                                        *metric,
                                                        &cell.error,
                                                        false,
                                                    )
                                                    .to_owned(),
                                                    theme.error,
                                                ),
                                                QualityCellState::Cancelled => {
                                                    ("已取消".to_owned(), theme.warning)
                                                }
                                            }
                                        }
                                    };
                                    let response = ui.label(
                                        egui::RichText::new(text)
                                            .size(theme.font_small)
                                            .color(color),
                                    );
                                    if let Some(file) = file {
                                        let cell = &file.cells[metric_index];
                                        let mut tips: Vec<String> = Vec::new();
                                        if !cell.error.is_empty() {
                                            tips.push(cell.error.clone());
                                        }
                                        if cell.state == QualityCellState::Done {
                                            if cell.sampled {
                                                tips.push(format!(
                                                    "抽样估计：已评 {}/{} 帧{}",
                                                    cell.processed_frames,
                                                    cell.total_frames,
                                                    cell.error_2se
                                                        .filter(|error| error.is_finite())
                                                        .map(|error| format!("，±2SE {error:.6}"))
                                                        .unwrap_or_default()
                                                ));
                                            } else if cell.frame_step > 1 {
                                                tips.push(format!(
                                                    "SubSample {}，已评 {} 帧",
                                                    cell.frame_step, cell.processed_frames
                                                ));
                                            }
                                            if cell.first_frame > 0 {
                                                tips.push(format!(
                                                    "有效区间首帧：{}（起始 {:.3}s）",
                                                    cell.first_frame, cell.start_seconds
                                                ));
                                            }
                                        }
                                        if !cell.model_note.is_empty() {
                                            tips.push(cell.model_note.clone());
                                        }
                                        if !tips.is_empty() {
                                            response.on_hover_text(tips.join("\n"));
                                        }
                                    }
                                });
                            }
                            // 行级拖动在全部列都加入后再取整行响应：点击/拖动任意指标列
                            // 都要能开始候选排序，不再只限首列文件区域。
                            let drag_response = row.response();
                            if drag_response.drag_started() {
                                drag_from = Some(index);
                            }
                            if drag_from.is_some()
                                && drag_response.hovered()
                                && ctx.input(|input| input.pointer.any_released())
                            {
                                drop_to = Some(index);
                            }
                        },
                    )
                },
            )
            .inner;
        // 表格键盘：↑/↓ 移动当前行并单选；Enter/Space 与单击同义（选中该行）。
        if let Some(moved) = outcome.keyboard_move.or(outcome.activated) {
            page.selected_rows.clear();
            page.selected_rows.insert(moved);
        }
        if let Some(clicked) = outcome.clicked {
            let modifiers = ui.ctx().input(|input| input.modifiers);
            if modifiers.command || modifiers.ctrl {
                if !page.selected_rows.remove(&clicked) {
                    page.selected_rows.insert(clicked);
                }
            } else if modifiers.shift {
                let anchor = page.primary_selected().unwrap_or(clicked);
                let (start, end) = if anchor <= clicked {
                    (anchor, clicked)
                } else {
                    (clicked, anchor)
                };
                page.selected_rows.extend(start..=end);
            } else {
                page.selected_rows.clear();
                page.selected_rows.insert(clicked);
            }
        }
        if outcome.background_clicked {
            page.selected_rows.clear();
        }
        if let (Some(from), Some(to)) = (drag_from, drop_to) {
            if from != to && from < page.candidates.len() && to < page.candidates.len() {
                let item = page.candidates.remove(from);
                page.candidates.insert(to, item);
                page.selected_rows.clear();
                page.selected_rows.insert(to);
            }
            page.drag_from = None;
        } else {
            page.drag_from = drag_from;
        }
        // 拖拽排序的键盘替代：Alt+↑/↓ 移动当前选中候选（同一顺序语义，选中跟随移动项）。
        if ui.ctx().input(|input| input.modifiers.alt) {
            let alt_up = ui
                .ctx()
                .input_mut(|input| input.consume_key(egui::Modifiers::ALT, egui::Key::ArrowUp));
            let alt_down = ui
                .ctx()
                .input_mut(|input| input.consume_key(egui::Modifiers::ALT, egui::Key::ArrowDown));
            if (alt_up || alt_down)
                && let Some(from) = page.primary_selected()
                && let Some(to) = keyboard_move_target(page.candidates.len(), from, alt_up)
            {
                let item = page.candidates.remove(from);
                page.candidates.insert(to, item);
                page.selected_rows.clear();
                page.selected_rows.insert(to);
            }
        }
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            let gap = 10.0;
            ui.spacing_mut().item_spacing.x = gap;
            // 2.0 压缩窗（960 逻辑宽）内容宽放不下 7 个 4 字按钮；按 4+3 两行排布并
            // 让按钮均分整行。150% 及更宽窗保持原 7 按钮单行、宽度均分。
            let available_width = ui.available_width();
            let label_width = ui
                .painter()
                .layout_no_wrap(
                    "开始评测".to_owned(),
                    egui::FontId::proportional(theme.font_button),
                    theme.text,
                )
                .size()
                .x;
            let min_button_width = label_width + ui.spacing().button_padding.x * 2.0;
            // 亚像素取整余量：150% 内容宽 616 恰好等于 7×按钮固有宽+6×间距，不能误判成两行。
            let two_rows = available_width + 0.5 < 7.0 * min_button_width + 6.0 * gap;
            let columns = if two_rows { 4.0 } else { 7.0 };
            let button_width = ((available_width - gap * (columns - 1.0)) / columns).max(70.0);
            let start_label = if running {
                "取消评测"
            } else {
                "开始评测"
            };
            let start_tone = if running {
                widgets::ButtonTone::Danger
            } else {
                widgets::ButtonTone::Positive
            };
            let start_enabled = quality_start_enabled(
                host.is_some(),
                running,
                page.model_checking,
                web_blocked,
                page.persist_loaded,
            );
            let start = ui.add_enabled_ui(start_enabled, |ui| {
                widgets::semantic_button(ui, start_label, start_tone, button_width)
            });
            record_anchor(
                start.inner.rect,
                if start_enabled {
                    "tools.quality.start"
                } else {
                    "tools.quality.start_disabled"
                },
            );
            let start = start.inner.on_disabled_hover_text(web_reason.as_str());
            if start.clicked() {
                if running {
                    if let Some(state) = &run_state {
                        state.request_cancel();
                    }
                    page.status.clear();
                } else if let Some(error) = selected_model_availability_error(page) {
                    page.errors.push(error);
                } else {
                    start_quality_run(app, page, &snapshot, &theme);
                    finish_web_start_attempt(page);
                }
            }
            let enabled = !running && page.persist_loaded;
            let clear_one = ui.add_enabled_ui(enabled, |ui| {
                widgets::semantic_button(ui, "清除记录", widgets::ButtonTone::Neutral, button_width)
            });
            record_anchor(clear_one.inner.rect, "tools.quality.clear");
            if clear_one.inner.clicked() {
                let path = page
                    .primary_selected()
                    .and_then(|index| page.candidates.get(index))
                    .map(|candidate| candidate.path.clone());
                if let Some(state) = &run_state {
                    state.clear_records(path.as_deref());
                }
                // 本地 UI 语义先更新，再发服务端（失败由宿主报错并以服务端为准刷新）。
                if let Some(host) = &page_host {
                    host.clear_records(path);
                }
            }
            let clear_all = ui.add_enabled_ui(enabled, |ui| {
                widgets::semantic_button(ui, "清除全部", widgets::ButtonTone::Neutral, button_width)
            });
            record_anchor(clear_all.inner.rect, "tools.quality.clear_all");
            if clear_all.inner.clicked() {
                if let Some(state) = &run_state {
                    state.clear_records(None);
                }
                if let Some(host) = &page_host {
                    host.clear_records(None);
                }
            }
            let remove_file = ui.add_enabled_ui(enabled, |ui| {
                widgets::semantic_button(ui, "移除文件", widgets::ButtonTone::Danger, button_width)
            });
            record_anchor(remove_file.inner.rect, "tools.quality.remove");
            if remove_file.inner.clicked() {
                let indexes: Vec<usize> = page.selected_rows.iter().copied().collect();
                let mut removed_paths = Vec::new();
                for index in indexes.into_iter().rev() {
                    if index < page.candidates.len() {
                        let removed = page.candidates.remove(index);
                        removed_paths.push(removed.path.clone());
                        if let Some(state) = &run_state {
                            state.remove_file(&removed.path);
                        }
                    }
                }
                removed_paths.reverse();
                page.selected_rows.clear();
                if let Some(host) = &page_host {
                    let config = page_config(page);
                    page.last_persisted = persisted_config_value(page).to_string();
                    if !removed_paths.is_empty() {
                        host.remove_files(removed_paths, false, config);
                    }
                }
            }
            if two_rows {
                ui.end_row();
            }
            let remove_all = ui.add_enabled_ui(enabled, |ui| {
                widgets::semantic_button(ui, "移除全部", widgets::ButtonTone::Danger, button_width)
            });
            record_anchor(remove_all.inner.rect, "tools.quality.remove_all");
            if remove_all.inner.clicked() {
                page.candidates.clear();
                page.selected_rows.clear();
                if let Some(state) = &run_state {
                    state.remove_all();
                }
                if let Some(host) = &page_host {
                    let config = page_config(page);
                    page.last_persisted = persisted_config_value(page).to_string();
                    host.remove_files(Vec::new(), true, config);
                }
            }
            let export = ui.add_enabled_ui(enabled, |ui| {
                widgets::semantic_button(ui, "导出记录", widgets::ButtonTone::Neutral, button_width)
            });
            let export_clicked = export.inner.clicked();
            export_record(page, &snapshot, ui.ctx(), export_clicked);
            let chart = widgets::semantic_button(
                ui,
                "图表窗口",
                widgets::ButtonTone::Neutral,
                button_width,
            )
            .on_hover_text("运行中可实时查看已生成的逐帧曲线");
            if chart.clicked() {
                page.show_chart = !page.show_chart;
            }
        });
        if !page.status.is_empty() {
            let status_response = widgets::wrapped_label(
                ui,
                page.status.clone(),
                theme.text_secondary,
                theme.font_small,
            );
            record_anchor(status_response.rect, "tools.quality.status");
        }
        if !page.errors.is_empty() {
            for error in &page.errors {
                widgets::wrapped_label(ui, error.clone(), theme.error, theme.font_small);
            }
        }
    });

    if page.show_chart {
        render_chart_window(ui.ctx(), page, &snapshot, theme);
    }
    render_overwrite_prompt(ui.ctx(), page, &snapshot);
    // Web: drive the remote file picker (FilePicker) and apply the outcome.
    #[cfg(target_arch = "wasm32")]
    if let Some(outcome) =
        crate::pages::tools::show_remote_picker(&mut page.web_picker, ui.ctx(), &theme)
    {
        match page.web_picker_target.take() {
            Some(QualityPickerTarget::Reference) => {
                if let Some(path) = outcome.paths.first() {
                    page.reference = path.to_string_lossy().into_owned();
                    page.errors.clear();
                }
            }
            Some(QualityPickerTarget::Candidates) => {
                for path in outcome.paths {
                    let path = path.to_string_lossy().into_owned();
                    if !page.candidates.iter().any(|item| item.path == path) {
                        page.candidates.push(QualityCandidateUi { path });
                    }
                }
                page.errors.clear();
            }
            Some(QualityPickerTarget::LocalModel) => {
                if let Some(path) = outcome.paths.first() {
                    let item = VmafModelItem::local(path.to_string_lossy().into_owned());
                    page.local_models.push(item.clone());
                    page.model_items.push(item);
                    page.model_index = page.model_items.len().saturating_sub(1);
                    page.model_note.clear();
                }
            }
            None => {}
        }
    }
    // 帧末保存不使用本帧开头的旧 snapshot；桌面协调器持锁读取实时状态与最新配置，
    // Web 宿主按配置指纹单飞/合并提交并冻结运行中写入（终态后补存积压的最新配置）。
    if let Some(host) = &page_host {
        let _ = save_host_persisted_page(page, run_state.as_deref(), host);
    } else {
        #[cfg(not(target_arch = "wasm32"))]
        {
            let _ = save_persisted_page(app, page, run_state.as_deref());
        }
    }
}

/// 模型胶囊颜色（V1/V0、4K、观看距离、HFR/HDR、CUDA）。
fn capsule_color(label: &str, theme: &theme::Theme) -> egui::Color32 {
    match label {
        "V1" => theme.accent,
        "V0" => theme.text_secondary,
        "4K" => theme.running,
        "HFR" | "HDR" => theme.paused,
        "CUDA" => theme.completed,
        label if label.ends_with('H') => theme.warning,
        _ => theme.text_weak,
    }
}

/// 在模型行内绘制一个胶囊标签，返回占用宽度。
fn paint_capsule(ui: &egui::Ui, x: &mut f32, y_center: f32, label: &str, theme: &theme::Theme) {
    if label.is_empty() {
        return;
    }
    let font = egui::FontId::proportional((theme.font_small - 1.0).max(10.0));
    let width = 10.0 + label.chars().count() as f32 * 6.6;
    let rect = egui::Rect::from_min_size(egui::pos2(*x, y_center - 9.0), egui::vec2(width, 18.0));
    let color = capsule_color(label, theme);
    ui.painter()
        .rect_filled(rect, 4.0, color.gamma_multiply(0.22));
    ui.painter().rect_stroke(
        rect,
        4.0,
        egui::Stroke::new(1.0, color),
        egui::StrokeKind::Inside,
    );
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        label,
        font,
        color,
    );
    *x += width + 5.0;
}

/// 模型的胶囊列表（用于按钮/列表行）。
fn model_capsules(item: &VmafModelItem) -> Vec<String> {
    // AUTO 不是具体模型版本，不显示版本胶囊，避免与占位模型名/胶囊混排。
    if item.is_auto {
        return Vec::new();
    }
    if item.is_local {
        return Vec::new();
    }
    let mut capsules = Vec::new();
    if !item.version_label.is_empty() {
        capsules.push(item.version_label.clone());
    }
    if item.is_4k {
        capsules.push("4K".to_owned());
    }
    if !item.viewing_distance.is_empty() {
        capsules.push(item.viewing_distance.clone());
    }
    if item.is_hfr {
        capsules.push("HFR".to_owned());
    }
    if item.is_hdr {
        capsules.push("HDR".to_owned());
    }
    if item.use_cuda {
        capsules.push("CUDA".to_owned());
    }
    capsules
}

/// 弹窗行顺序：先普通模型，再「浏览本地/检查其他模型」入口，最后其他模型（3FUI 检查入口之后）。
fn popup_model_indices(items: &[VmafModelItem]) -> (Vec<usize>, Vec<usize>) {
    let base = items
        .iter()
        .enumerate()
        .filter(|(_, item)| !item.is_other)
        .map(|(index, _)| index)
        .collect();
    let other = items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.is_other)
        .map(|(index, _)| index)
        .collect();
    (base, other)
}

/// 模型在按钮/列表行中的显示文本：AUTO 与本地模型用各自的展示文案，
/// 内置模型显示 ffmpeg 模型原名（不把 AUTO 的占位模型名显示出来）。
fn model_row_label(item: &VmafModelItem) -> String {
    if item.is_local || item.is_auto {
        item.display_text()
    } else {
        item.model.label.clone()
    }
}

/// 模型下拉按钮：显示当前选择的胶囊 + 名称 + 箭头。
fn model_selector_button(
    ui: &mut egui::Ui,
    page: &QualityPageState,
    width: f32,
    theme: &theme::Theme,
) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(
        egui::vec2(width, theme.control_height),
        egui::Sense::click(),
    );
    if ui.is_rect_visible(rect) {
        let hovered = response.hovered();
        ui.painter()
            .rect_filled(rect, theme.corner_lg(), theme.control_surface);
        if hovered {
            ui.painter()
                .rect_filled(rect, theme.corner_lg(), theme.control_surface_hover);
        }
        let item = page.model_items.get(page.model_index);
        let mut x = rect.left() + 8.0;
        let y = rect.center().y;
        if let Some(item) = item {
            for capsule in model_capsules(item) {
                paint_capsule(ui, &mut x, y, &capsule, theme);
            }
            let label = if item.is_local || item.is_auto || item.version_major < 0 {
                item.display_text()
            } else {
                item.model.label.clone()
            };
            let font = egui::FontId::proportional(theme.font_small);
            ui.painter().text(
                egui::pos2(x, y),
                egui::Align2::LEFT_CENTER,
                label,
                font,
                theme.text,
            );
        } else {
            ui.painter().text(
                egui::pos2(x, y),
                egui::Align2::LEFT_CENTER,
                "AUTO",
                egui::FontId::proportional(theme.font_small),
                theme.text,
            );
        }
        let center = egui::pos2(rect.right() - 14.0, rect.center().y);
        ui.painter().add(egui::Shape::convex_polygon(
            vec![
                egui::pos2(center.x - 4.5, center.y - 2.5),
                egui::pos2(center.x + 4.5, center.y - 2.5),
                egui::pos2(center.x, center.y + 2.5),
            ],
            theme.text,
            egui::Stroke::NONE,
        ));
    }
    response
}

/// 下拉列表中的一行：胶囊 + 模型名，返回是否点击。
fn model_popup_row(
    ui: &mut egui::Ui,
    item: &VmafModelItem,
    selected: bool,
    width: f32,
    theme: &theme::Theme,
) -> bool {
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(width - 8.0, 26.0), egui::Sense::click());
    record_anchor(
        rect,
        &format!("tools.quality.model_option.{}", model_row_label(item)),
    );
    if ui.is_rect_visible(rect) {
        if selected {
            ui.painter().rect_filled(rect, 4.0, theme.selected);
        } else if response.hovered() {
            ui.painter().rect_filled(rect, 4.0, theme.hover);
        }
        let mut x = rect.left() + 6.0;
        let y = rect.center().y;
        for capsule in model_capsules(item) {
            paint_capsule(ui, &mut x, y, &capsule, theme);
        }
        let label = model_row_label(item);
        ui.painter().text(
            egui::pos2(x, y),
            egui::Align2::LEFT_CENTER,
            label,
            egui::FontId::proportional(theme.font_small),
            if item.is_non_neg {
                theme.text_secondary
            } else {
                theme.text
            },
        );
    }
    let _ = selected;
    response.clicked()
}

/// 3FUI `检查Vmaf模型可用性`：选中官方目录补充项（运行库未检测到）时开始评测前提示。
fn selected_model_availability_error(page: &QualityPageState) -> Option<String> {
    let item = page.model_items.get(page.model_index)?;
    if item.is_auto || item.is_local || item.is_runtime_detected {
        return None;
    }
    if item.is_hdr {
        return Some(format!(
            "当前 FFmpeg 运行库未检测到模型 {}。此选项来自官方 HDR 模型目录，不代表当前引擎已经支持。请更新具备新 HDR 模型及完整颜色信息传递能力的 FFmpeg/libvmaf 后刷新，或浏览兼容的本地 JSON 模型。",
            item.model.label
        ));
    }
    Some(format!(
        "当前 FFmpeg 运行库未检测到模型 {}。请刷新模型列表或浏览兼容的本地 JSON 模型；目录可见不代表当前引擎已经支持。",
        item.model.label
    ))
}

/// 启动「检查其他 VMAF 模型」（3FUI `刷新Vmaf模型列表Async(True)`：先刷新扫描，再逐模型验证）。
fn start_model_check(page: &mut QualityPageState) {
    if page.model_checking {
        return;
    }
    let Some(host) = current_host() else {
        return;
    };
    match host.start_vmaf_model_check() {
        Some(state) => {
            page.model_check = Some(state);
            page.model_checking = true;
            page.errors.clear();
            page.status = "正在刷新 VMAF 模型列表…".to_owned();
        }
        None => {
            page.status = "当前运行环境不支持检查其他 VMAF 模型".to_owned();
        }
    }
}

/// 检查结果提示文案（3FUI 逐字）。
#[must_use]
fn model_check_result_text(other_count: usize) -> String {
    if other_count > 0 {
        format!("已找到 {other_count} 个其他 VMAF 模型，已添加到检查入口下方")
    } else {
        "未检测到可用的其他 VMAF 模型".to_owned()
    }
}

/// 按原名追加验证成功的「其他模型」（去重；HDR 前缀标记；3FUI `IsOtherModel=true` 按原名显示）。
fn append_other_models(items: &mut Vec<VmafModelItem>, names: &[String]) -> usize {
    let mut appended = 0usize;
    for name in names {
        // AUTO 的占位 model 值是默认模型名（3FUI AUTO 项的 ModelValue 为 "AUTO"），不参与去重。
        if items
            .iter()
            .filter(|item| !item.is_auto)
            .any(|item| item.model.label.eq_ignore_ascii_case(name))
        {
            continue;
        }
        let is_hdr = name.to_ascii_lowercase().starts_with("hdr_vmaf_");
        items.push(VmafModelItem {
            model: VmafModel::builtin(name.clone()),
            version_major: -1,
            version_label: String::new(),
            viewing_distance: String::new(),
            is_4k: false,
            is_hdr,
            is_hfr: false,
            is_non_neg: false,
            is_runtime_detected: true,
            use_cuda: false,
            is_local: false,
            is_auto: false,
            is_other: true,
        });
        appended += 1;
    }
    appended
}

/// 轮询「检查其他 VMAF 模型」：完成后重建候选（保留本地/当前选择）并按原名追加验证成功的模型。
fn poll_model_check(_app: &AppState, page: &mut QualityPageState) {
    let Some(state) = page.model_check.clone() else {
        return;
    };
    let snapshot = state.snapshot();
    if !snapshot.finished {
        if snapshot.running {
            page.status = format!(
                "正在检查其他 VMAF 模型 {}/{}：{}",
                snapshot.checked, snapshot.total, snapshot.current_model
            );
        }
        return;
    }
    page.model_check = None;
    page.model_checking = false;
    // 宿主检查线程已用最新扫描结果覆盖缓存；清空本地缓存强制重建候选。
    page.model_names.clear();
    rebuild_models(page);
    apply_model_check_snapshot(page, &snapshot);
}

/// 应用检查完成快照：取消/失败提示；成功则追加其他模型并保留原选择（便于单测）。
fn apply_model_check_snapshot(page: &mut QualityPageState, snapshot: &VmafModelCheckSnapshot) {
    if snapshot.cancelled {
        // 取消：不追加已通过的部分结果（3FUI 取消语义）。
        page.status = "已取消检查其他 VMAF 模型".to_owned();
        page.model_check_tip = Some((
            "已取消检查其他 VMAF 模型".to_owned(),
            crate::time::Instant::now(),
        ));
        return;
    }
    if let Some(error) = snapshot.error.clone() {
        let text = format!("检查其他 VMAF 模型失败：{error}");
        page.status = text.clone();
        page.model_check_tip = Some((text, crate::time::Instant::now()));
        return;
    }
    let previous = page.model_items.get(page.model_index).cloned();
    append_other_models(&mut page.model_items, &snapshot.other_models);
    // 3FUI `FindModelIndex(previousModel, previousCuda)`：按 label+CUDA 恢复原选择。
    if let Some(previous) = previous
        && let Some(index) = page.model_items.iter().position(|item| {
            item.is_local == previous.is_local
                && item.use_cuda == previous.use_cuda
                && item.model.label.eq_ignore_ascii_case(&previous.model.label)
        })
    {
        page.model_index = index;
    }
    let text = model_check_result_text(snapshot.other_models.len());
    page.status = text.clone();
    page.model_check_tip = Some((text, crate::time::Instant::now()));
}

/// 结果浮动提示：锚定模型选择控件、3000ms、最大宽度 520（3FUI `Vmaf检查结果提示最大宽度`）。
///
/// 外观复用 3FUI `ExFloatingTip` 的中性浮动提示 token（`floating_tip_bg/border/text`），
/// 边框为深灰/浅灰而不是强调色蓝框；`floating_tip_border` 与上游 `CardBorderColor`
/// 的深 (70,70,70) / 浅 (200,200,200) 对齐。
fn show_model_check_tip(ui: &egui::Ui, page: &mut QualityPageState) {
    let Some((text, created_at)) = page.model_check_tip.clone() else {
        return;
    };
    if created_at.elapsed() >= crate::time::Duration::from_millis(3000) {
        page.model_check_tip = None;
        return;
    }
    let theme = theme::current(ui.ctx());
    let anchor = page.model_anchor.unwrap_or_else(|| ui.max_rect());
    let width = 520.0_f32.min(ui.available_width().max(200.0));
    let position = egui::pos2(anchor.left(), anchor.bottom() + 6.0);
    egui::Area::new(egui::Id::unique("quality-model-check-tip"))
        .order(egui::Order::Foreground)
        .fixed_pos(position)
        .show(ui.ctx(), |ui| {
            ui.set_max_width(width);
            egui::Frame::NONE
                .fill(theme.floating_tip_bg)
                .stroke(egui::Stroke::new(
                    theme.tooltip_border_width,
                    theme.floating_tip_border,
                ))
                .corner_radius(theme.corner_md())
                .inner_margin(egui::Margin::same(10))
                .show(ui, |ui| {
                    ui.label(
                        egui::RichText::new(&text)
                            .size(theme.font_small)
                            .color(theme.floating_tip_text),
                    );
                });
        });
    ui.ctx()
        .request_repaint_after(crate::time::Duration::from_millis(100));
}

#[cfg(test)]
pub(crate) static TEST_LIST_HEIGHT: std::sync::Mutex<Option<f32>> = std::sync::Mutex::new(None);

/// VMAF 模型/子采样/Pooling 选择（3FUI `Panel5` 标签行 + `Panel4` 控件行）。
///
/// 标签行：选择 VMAF 模型（覆盖刷新 + [取消] + 模型）| SubSample 132 | Pooling 150；
/// 控件行：刷新 60 | [取消（检查中）] | 模型 Fill | SubSample 132 | Pooling 150。
fn render_model_selector(
    ui: &mut egui::Ui,
    page: &mut QualityPageState,
    theme: &theme::Theme,
    enabled: bool,
    _snapshot: &QualityRunSnapshot,
) {
    const GAP: f32 = 10.0;
    const REFRESH_WIDTH: f32 = 60.0;
    const CANCEL_WIDTH: f32 = REFRESH_WIDTH + 10.0;
    const SUBSAMPLE_WIDTH: f32 = 132.0;
    const POOLING_WIDTH: f32 = 150.0;
    // 检查中在「刷新」右侧插入「取消」按钮（占位 + 一个间距），模型下拉相应收缩；
    // 不占用行尾（窄窗口/Web 1440px 下会溢出可视区）。
    let cancel_slot = if page.model_checking {
        CANCEL_WIDTH + GAP
    } else {
        0.0
    };
    let model_width = (ui.available_width()
        - REFRESH_WIDTH
        - cancel_slot
        - SUBSAMPLE_WIDTH
        - POOLING_WIDTH
        - GAP * 3.0)
        .max(120.0);
    // 标签行（3FUI `HtmlColorLabel` 行，高 25/30）。
    let mut model_tooltip = VMAF_MODEL_TOOLTIP.to_owned();
    if let Some(item) = page.model_items.get(page.model_index) {
        let description = model_description(item);
        if !description.is_empty() {
            model_tooltip.push('\n');
            model_tooltip.push_str(&description);
        }
    }
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = GAP;
        ui.set_min_height(27.0);
        super::cell(
            ui,
            REFRESH_WIDTH + cancel_slot + model_width + GAP,
            27.0,
            |ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                ui.label(
                    egui::RichText::new("选择 VMAF 模型")
                        .size(theme.font_body)
                        .color(theme.text),
                )
                .on_hover_text(&model_tooltip);
                widgets::info_icon(ui, &model_tooltip);
            },
        );
        super::cell(ui, SUBSAMPLE_WIDTH, 27.0, |ui| {
            ui.label(
                egui::RichText::new("SubSample")
                    .size(theme.font_body)
                    .color(theme.text),
            );
        });
        super::cell(ui, POOLING_WIDTH, 27.0, |ui| {
            ui.label(
                egui::RichText::new("Pooling")
                    .size(theme.font_body)
                    .color(theme.text),
            );
        });
    });
    // 控件行(3FUI `Panel4`)。
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = GAP;
        ui.set_min_height(42.0);
        super::cell(ui, REFRESH_WIDTH, 32.0, |ui| {
            let refresh = ui.add_enabled_ui(enabled, |ui| {
                widgets::semantic_button(ui, "刷新", widgets::ButtonTone::Neutral, REFRESH_WIDTH)
            });
            record_anchor(refresh.inner.rect, "tools.quality.model_refresh");
            let refresh = refresh
                .inner
                .on_hover_text("刷新 VMAF 模型列表，并逐个检查运行库中未列出的其他模型");
            if refresh.clicked() {
                start_model_check(page);
            }
        });
        if page.model_checking {
            super::cell(ui, CANCEL_WIDTH, 32.0, |ui| {
                let cancel = widgets::plain_button_sized(
                    ui,
                    "取消",
                    egui::vec2(REFRESH_WIDTH, theme.control_height),
                )
                .on_hover_text("取消检查其他 VMAF 模型");
                record_anchor(cancel.rect, "tools.quality.model_cancel");
                if cancel.clicked()
                    && let Some(host) = current_host()
                {
                    host.cancel_vmaf_model_check();
                }
            });
        }
        let mut open_local = false;
        super::cell(ui, model_width, 32.0, |ui| {
            ui.add_enabled_ui(enabled, |ui| {
                let response = model_selector_button(ui, page, model_width, theme);
                record_anchor(response.rect, "tools.quality.model_selector");
                page.model_anchor = Some(response.rect);
                egui::Popup::menu(&response)
                    .id(ui.make_persistent_id("quality-model-popup"))
                    .width(model_width)
                    .show(|ui| {
                        ui.set_min_width(model_width);
                        let popup_row_height = 26.0 + ui.spacing().item_spacing.y;
                        let popup_scroll =
                            egui::ScrollArea::vertical()
                                .max_height(320.0)
                                .show(ui, |ui| {
                                    let (base_indices, other_indices) =
                                        popup_model_indices(&page.model_items);
                                    for index in base_indices {
                                        let item = &page.model_items[index];
                                        let selected = page.model_index == index;
                                        if model_popup_row(ui, item, selected, model_width, theme) {
                                            page.model_index = index;
                                            page.model_note.clear();
                                            ui.close();
                                        }
                                    }
                                    ui.separator();
                                    if ui.button("浏览本地模型文件 …").clicked() {
                                        open_local = true;
                                        ui.close();
                                    }
                                    let other = ui.button("本地 FFmpeg 的其他 VMAF 模型");
                                    record_anchor(other.rect, "tools.quality.model_check_other");
                                    if other.clicked() {
                                        start_model_check(page);
                                        ui.close();
                                    }
                                    // 3FUI：验证通过的其他模型插入「检查入口」之后（列表末尾），按原名显示。
                                    if !other_indices.is_empty() {
                                        ui.separator();
                                        for index in other_indices {
                                            let item = &page.model_items[index];
                                            let selected = page.model_index == index;
                                            if model_popup_row(
                                                ui,
                                                item,
                                                selected,
                                                model_width,
                                                theme,
                                            ) {
                                                page.model_index = index;
                                                page.model_note.clear();
                                                ui.close();
                                            }
                                        }
                                    }
                                });
                        crate::wheel::record_scroll_target(
                            ui,
                            &popup_scroll,
                            crate::wheel::TargetKind::Rows,
                            popup_row_height,
                        );
                    });
            });
        });
        // VMAF 抽样时锁定 Pooling=mean、SubSample=1（保留上次选择，切回常规自动恢复）。
        let vmaf_locked = page.vmaf_sampled();
        super::cell(ui, SUBSAMPLE_WIDTH, 32.0, |ui| {
            let mut subsample = page.subsample_index.min(SUBSAMPLE_OPTIONS.len() - 1);
            ui.add_enabled_ui(enabled && !vmaf_locked, |ui| {
                egui::ComboBox::from_id_salt("quality-subsample")
                    .width(SUBSAMPLE_WIDTH)
                    .selected_text(if vmaf_locked {
                        "1".to_owned()
                    } else {
                        SUBSAMPLE_OPTIONS[subsample].to_owned()
                    })
                    .show_ui(ui, |ui| {
                        widgets::apply_popup_item_visuals(ui, theme);
                        for (index, value) in SUBSAMPLE_OPTIONS.iter().enumerate() {
                            ui.selectable_value(&mut subsample, index, *value);
                        }
                    });
            });
            if !vmaf_locked {
                page.subsample_index = subsample;
            }
        });
        super::cell(ui, POOLING_WIDTH, 32.0, |ui| {
            let mut pool = page.pool_index.min(POOL_OPTIONS.len() - 1);
            ui.add_enabled_ui(enabled && !vmaf_locked, |ui| {
                egui::ComboBox::from_id_salt("quality-pool")
                    .width(POOLING_WIDTH)
                    .selected_text(if vmaf_locked {
                        "mean".to_owned()
                    } else {
                        POOL_LABELS[pool].to_owned()
                    })
                    .show_ui(ui, |ui| {
                        widgets::apply_popup_item_visuals(ui, theme);
                        for (index, label) in POOL_LABELS.iter().enumerate() {
                            ui.selectable_value(&mut pool, index, *label);
                        }
                    });
            });
            if !vmaf_locked {
                page.pool_index = pool;
            }
        });
        // 项目扩展：检查其他 VMAF 模型时的取消按钮（3FUI 无此按钮）。
        if let Some(paths) = crate::native_picker::pick_paths(
            ui.ctx(),
            egui::Id::unique("tools-quality-open-model"),
            crate::native_picker::FallbackPickKind::File,
            "选择 VMAF 模型 JSON 文件",
            &[("VMAF 模型 JSON 文件", &["json"]), ("所有文件", &["*"])],
            None,
            None,
            open_local,
        ) && let Some(path) = paths.into_iter().next()
        {
            let item = VmafModelItem::local(path);
            page.local_models.push(item.clone());
            page.model_items.push(item);
            page.model_index = page.model_items.len() - 1;
            page.model_note.clear();
        }
        // Web: no native file dialog; browse the server media roots instead.
        #[cfg(target_arch = "wasm32")]
        if open_local {
            page.web_picker_target = Some(QualityPickerTarget::LocalModel);
            crate::pages::tools::open_remote_picker(
                &mut page.web_picker,
                crate::file_picker::FilePickerMode::OpenFiles,
            );
        }
    });
}

/// 统计待评测文件/指标中已有成绩的数量（3FUI 覆盖成绩询问用）。
fn count_existing_results(
    snapshot: &QualityRunSnapshot,
    candidates: &[String],
    metrics: &[QualityMetric],
) -> usize {
    snapshot
        .files
        .iter()
        .filter(|file| candidates.contains(&file.path))
        .map(|file| {
            metrics
                .iter()
                .filter(|metric| file.cells[metric_index(**metric)].state == QualityCellState::Done)
                .count()
        })
        .sum()
}

/// 提交已准备好的评测（`preserve_existing` 对应「不覆盖」）。
fn submit_prepared_run(
    page: &mut QualityPageState,
    prepared: PreparedQualityRun,
    preserve_existing: bool,
) {
    let commands = if preserve_existing {
        let snapshot = current_host()
            .and_then(|host| host.quality_run_state())
            .map(|state| state.snapshot())
            .unwrap_or_default();
        prepared
            .commands
            .iter()
            .filter(|command| {
                let path = command.candidate.to_string_lossy().into_owned();
                let file = snapshot.files.iter().find(|file| file.path == path);
                let cell = file.map(|file| &file.cells[metric_index(command.metric)]);
                !matches!(cell.map(|cell| cell.state), Some(QualityCellState::Done))
            })
            .cloned()
            .collect::<Vec<_>>()
    } else {
        prepared.commands.clone()
    };
    if commands.is_empty() {
        page.status = "选中的项目都已有成绩，无需重复评测".to_owned();
        return;
    }
    // 当前页面配置随运行提交（Web 宿主写入 page_config；桌面宿主忽略并保持本地行为）。
    let current_config = page_config(page);
    let submitted = current_host()
        .map(|host| {
            host.submit_quality_run_with_page_config(
                prepared.job,
                commands,
                prepared.note,
                preserve_existing,
                Some(current_config),
            )
        })
        .unwrap_or_else(|| Err("工具运行器不可用".to_owned()));
    match submitted {
        Ok(()) => page.status.clear(),
        Err(error) => page.errors.push(error),
    }
}

/// 覆盖已有成绩询问窗口（3FUI：确认覆盖 / 不覆盖 / 取消）。
fn render_overwrite_prompt(
    ctx: &egui::Context,
    page: &mut QualityPageState,
    snapshot: &QualityRunSnapshot,
) {
    let Some(prepared) = page.pending_run.clone() else {
        return;
    };
    let mut action: Option<u8> = None;
    widgets::secondary_window(
        egui::Id::unique("ffmpegfreeui-rs-quality-overwrite-window"),
        "覆盖已有成绩",
    )
    .resizable(false)
    .anchor(egui::Align2::CENTER_CENTER, egui::vec2(0.0, 0.0))
    .show(ctx, |ui| {
        ui.label(format!(
            "检测到 {} 个已勾选项目已经有成绩，请选择是否覆盖已有对应成绩。",
            prepared.existing
        ));
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if widgets::primary_button(ui, "确认覆盖").clicked() {
                action = Some(0);
            }
            if ui.button("不覆盖（只跑缺失项）").clicked() {
                action = Some(1);
            }
            if ui.button("取消").clicked() {
                action = Some(2);
            }
        });
        let _ = snapshot;
    });
    match action {
        Some(0) => {
            page.pending_run = None;
            submit_prepared_run(page, prepared, false);
        }
        Some(1) => {
            page.pending_run = None;
            submit_prepared_run(page, prepared, true);
        }
        Some(2) => {
            page.pending_run = None;
            page.status = "已取消（保留已有成绩）".to_owned();
        }
        _ => {}
    }
}

/// VMAF 模型准备结果（3FUI `开始评测Async` 的 AUTO/手动模型分支）。
#[derive(Debug, Default)]
struct PreparedVmafModel {
    /// 选中的具体模型（准备失败时可能为 `None`）。
    model: Option<VmafModel>,
    /// 是否使用 `libvmaf_cuda`。
    vmaf_cuda: bool,
    /// AUTO/手动模型说明。
    note: String,
    /// 准备失败原因（3FUI `本轮Vmaf错误`，形如 `VMAF 模型准备失败：...`）。
    error: Option<String>,
}

/// 准备 VMAF 模型：AUTO 选型/本地模型校验失败时返回错误而不是中止整轮评测。
fn prepare_vmaf_model(
    page: &QualityPageState,
    width: u32,
    height: u32,
    fps: f64,
    is_hdr: bool,
) -> PreparedVmafModel {
    let Some(selected) = page.model_items.get(page.model_index).cloned() else {
        return PreparedVmafModel {
            error: Some("VMAF 模型准备失败：请选择 VMAF 模型。".to_owned()),
            ..PreparedVmafModel::default()
        };
    };
    if selected.is_local {
        let path = Path::new(&selected.model.label);
        // 浏览器不能探测本机模型文件；路径有效性由服务端校验（禁用/映射本地模型）。
        #[cfg(not(target_arch = "wasm32"))]
        let exists = path.is_file();
        #[cfg(target_arch = "wasm32")]
        let exists = true;
        if !exists
            || !path
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("json"))
        {
            return PreparedVmafModel {
                model: Some(selected.model),
                vmaf_cuda: selected.use_cuda,
                error: Some(
                    "VMAF 模型准备失败：本地 VMAF 模型文件不存在或不是 JSON 文件".to_owned(),
                ),
                ..PreparedVmafModel::default()
            };
        }
    }
    if selected.is_auto {
        return match select_auto_vmaf_model(&page.model_items, width, height, fps, is_hdr) {
            Ok((item, note)) => PreparedVmafModel {
                model: Some(item.model),
                vmaf_cuda: item.use_cuda,
                note,
                error: None,
            },
            Err(error) => PreparedVmafModel {
                error: Some(format!("VMAF 模型准备失败：{error}")),
                ..PreparedVmafModel::default()
            },
        };
    }
    let mut note = format!("手动模型：{}", selected.model.label);
    if selected.use_cuda {
        note.push_str(" · CUDA");
    }
    if fps > 60.0 && selected.version_major == 1 {
        note.push_str(
            "；HFR 比普通版更合理，但已超出其明确的约 50/60 fps 校准区间，结果仅供参考。",
        );
    }
    PreparedVmafModel {
        model: Some(selected.model),
        vmaf_cuda: selected.use_cuda,
        note,
        error: None,
    }
}

/// 质量评测中间产物（stats/JSON）目录：`<data>/tmp/tools/quality/run-<run_id>`。
///
/// 便携版：运行时临时文件统一落在数据目录的运行时临时区（[`DataPaths::tmp_dir`]），
/// 不写系统 `%TEMP%`。stats 是中间产物（core 解析后结果写入 `QualityPage.json`），
/// 目录可随 `<data>/tmp` 的过期清理一并回收。
fn quality_stats_dir(data: &DataPaths, run_id: u128) -> PathBuf {
    tmp_dir(data).join("quality").join(format!("run-{run_id}"))
}

/// 开始一轮评测：验证、探测媒体、AUTO 模型、规划命令、提交宿主。
///
/// Web：`start_quality_run` 通过同步探测缓存读取参考/对比媒体信息；缓存未命中时
/// 宿主返回固定 pending 文案，这里不把它当作失败展示，而是置「正在探测」并在下一帧
/// 自动重试（异步 `/tools/probe` 完成后即可继续）。
fn finish_web_start_attempt(page: &mut QualityPageState) {
    let pending = page
        .errors
        .iter()
        .any(|error| error.contains(PROBE_PENDING_MESSAGE));
    if pending {
        page.errors.clear();
        page.status = "正在读取媒体信息…".to_owned();
        page.web_pending_start = true;
    }
}

fn start_quality_run(
    app: &AppState,
    page: &mut QualityPageState,
    snapshot: &QualityRunSnapshot,
    _theme: &theme::Theme,
) {
    page.errors.clear();
    page.commands.clear();
    page.job = None;
    page.status.clear();
    let result = (|| -> Result<(QualityJob, Vec<QualityCommand>, String), String> {
        let reference = page.reference.trim().to_owned();
        if reference.is_empty() {
            return Err("请先选择原视频".to_owned());
        }
        #[cfg(not(target_arch = "wasm32"))]
        if !Path::new(&reference).is_file() {
            return Err("原视频文件不存在".to_owned());
        }
        if page.candidates.is_empty() {
            return Err("请先添加对比文件".to_owned());
        }
        let metrics = page.selected_metrics();
        if metrics.is_empty() {
            return Err("请至少选择一个评测项目".to_owned());
        }
        let sampling = page.sampling_config()?;
        let (head_seconds, tail_seconds) = page.trim_bounds()?;
        let host = current_host().ok_or_else(|| "工具运行器不可用".to_owned())?;
        let reference_media = host
            .probe_media(FfmpegFeature::Quality, Path::new(&reference))
            .map_err(|error| format!("读取原视频媒体信息失败：{error}"))?;
        let reference_video = reference_media
            .primary_video()
            .ok_or_else(|| "原视频没有视频流".to_owned())?;
        let width = reference_video.width.unwrap_or(0);
        let height = reference_video.height.unwrap_or(0);
        let fps = reference_video.frame_rate().unwrap_or(0.0);
        let is_hdr = is_hdr_transfer(reference_video.color_transfer.as_deref());

        // 3FUI：若列表中有选中项，从选中项开始评测（选中项及之后）。
        let start_index = page
            .primary_selected()
            .filter(|index| *index < page.candidates.len())
            .unwrap_or(0);
        let pending_candidates = &page.candidates[start_index..];
        let mut candidates = Vec::with_capacity(pending_candidates.len());
        for candidate in pending_candidates {
            let media = host
                .probe_media(FfmpegFeature::Quality, Path::new(&candidate.path))
                .map_err(|error| {
                    format!("读取对比文件媒体信息失败（{}）：{error}", candidate.path)
                })?;
            candidates.push(QualityCandidate::new(
                PathBuf::from(&candidate.path),
                Some(media),
            ));
        }
        // 3FUI 原版对两路各写自己的源帧率 -r；帧率不同时逐帧指标可能偏低。
        // 这里只做提示，不改变命令（与 3FUI 完全一致）。
        let mut frame_rate_note = None;
        for candidate in &candidates {
            let candidate_rate = candidate
                .media
                .as_ref()
                .and_then(|media| media.primary_video())
                .and_then(|video| video.frame_rate())
                .unwrap_or(0.0);
            if candidate_rate > 0.0 && fps > 0.0 && (candidate_rate - fps).abs() > 0.01 {
                frame_rate_note = Some(format!(
                    "；两路帧率不同（候选 {candidate_rate:.2} / 参考 {fps:.2}），按两路各自帧率逐帧对比，PSNR/SSIM 可能偏低"
                ));
                break;
            }
        }

        // 3FUI `2b7cbd5`：AUTO/模型准备失败只把 VMAF 项标失败，其他指标继续跑；
        // 只有真正构建命令失败（非 VMAF 特有）才中止整轮。
        let mut note = String::new();
        let mut model = None;
        let mut vmaf_cuda = false;
        let mut model_error = None;
        if metrics.contains(&QualityMetric::Vmaf) {
            let prepared = prepare_vmaf_model(page, width, height, fps, is_hdr);
            note = prepared.note;
            model = prepared.model;
            vmaf_cuda = prepared.vmaf_cuda;
            model_error = prepared.error;
            if let Some(error) = &model_error {
                note = error.clone();
            }
        }
        if let Some(extra) = frame_rate_note {
            note.push_str(&extra);
        }
        page.model_note = note.clone();
        let stats_dir = quality_stats_dir(&app.data, now_millis());
        // 浏览器没有本机临时目录；由服务端管理评测中间产物路径/目录。
        #[cfg(not(target_arch = "wasm32"))]
        std::fs::create_dir_all(&stats_dir)
            .map_err(|error| format!("无法创建质量评测临时目录：{error}"))?;
        let job = QualityJob {
            reference: PathBuf::from(&reference),
            reference_media: Some(reference_media),
            candidates,
            metrics,
            model,
            subsample: page.effective_subsample(),
            pool: page.effective_pool(),
            start: 0.0,
            duration: None,
            stats_dir,
            threads: None,
            vmaf_cuda,
            sampling,
            trim: QualityTrim {
                edges: page.trim_edges,
                head_seconds,
                tail_seconds,
                outliers: page.trim_outliers,
            },
            seed: None,
            unified: true,
        };
        let commands = plan_jobs_with_vmaf_error(&job, model_error.as_deref())
            .map_err(|error| error.to_string())?;
        Ok((job, commands, note))
    })();
    match result {
        Ok((job, commands, note)) => {
            let candidate_paths: Vec<String> = job
                .candidates
                .iter()
                .map(|candidate| candidate.path.to_string_lossy().into_owned())
                .collect();
            page.commands = commands.clone();
            page.job = Some(job.clone());
            let existing =
                count_existing_results(snapshot, &candidate_paths, &page.selected_metrics());
            let prepared = PreparedQualityRun {
                job,
                commands,
                note,
                existing,
            };
            if existing > 0 {
                page.pending_run = Some(prepared);
            } else {
                submit_prepared_run(page, prepared, false);
            }
        }
        Err(error) => page.errors.push(error),
    }
}

/// 当前毫秒时间戳（用于每轮评测的独立临时目录）。
fn now_millis() -> u128 {
    crate::time::SystemTime::now()
        .duration_since(crate::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0)
}

/// 导出 3FUI 风格的评测记录（格式/字段对齐 `生成当前列表导出记录`）。
///
/// 统一选择器入口：桌面默认系统保存对话框；无头/容器或系统不可用时回退内置保存选择器。
fn export_record(
    page: &QualityPageState,
    snapshot: &QualityRunSnapshot,
    ctx: &egui::Context,
    triggered: bool,
) {
    let key = egui::Id::unique("tools-quality-export");
    let now = crate::time::SystemTime::now();
    let file_name = format!(
        "quality_report_{}.txt",
        ffmpegfreeui_rs_core::tools::local_compact_datetime_text(now)
    );
    if let Some(paths) = crate::native_picker::pick_paths(
        ctx,
        key,
        crate::native_picker::FallbackPickKind::Save,
        "导出质量评测记录",
        &[("文本文档", &["txt"])],
        None,
        Some(&file_name),
        triggered,
    ) {
        let text = export_text(
            page,
            snapshot,
            &ffmpegfreeui_rs_core::tools::local_datetime_text(now),
        );
        if let Some(path) = paths.into_iter().next() {
            #[cfg(not(target_arch = "wasm32"))]
            {
                if std::fs::write(&path, &text).is_err() {
                    ctx.copy_text(text);
                }
            }
            #[cfg(target_arch = "wasm32")]
            {
                let _ = path;
                ctx.copy_text(text);
            }
        } else {
            ctx.copy_text(text);
        }
    } else if triggered && !crate::native_picker::has_pending_picker(ctx, key) {
        // 桌面系统对话框取消：保持原行为（复制导出文本）。
        let text = export_text(
            page,
            snapshot,
            &ffmpegfreeui_rs_core::tools::local_datetime_text(now),
        );
        ctx.copy_text(text);
    }
}

/// 3FUI `生成当前列表导出记录` 文本（导出时间由调用方给定，便于测试）。
fn export_text(
    page: &QualityPageState,
    snapshot: &QualityRunSnapshot,
    exported_at: &str,
) -> String {
    let mut text = String::new();
    text.push_str("ffmpegfreeui-rs 质量评测记录\n");
    text.push_str(&format!("导出时间：{exported_at}\n"));
    text.push_str(&format!("原视频：{}\n", page.reference.trim()));
    let sampling_items: Vec<String> = QUALITY_METRICS
        .iter()
        .enumerate()
        .filter(|(index, _)| page.metric_mode(*index) == QualityMetricMode::Sampled)
        .map(|(index, metric)| format!("{}={}", metric.label(), page.thresholds[index].trim()))
        .collect();
    text.push_str(&format!(
        "抽样项目与 2SE 上限：{}\n",
        if sampling_items.is_empty() {
            "无（逐帧全量）".to_owned()
        } else {
            sampling_items.join(" / ")
        }
    ));
    text.push_str(&format!(
        "掐头去尾：{}；剔除最高、最低各 5%：{}\n",
        if page.trim_edges { "是" } else { "否" },
        if page.trim_outliers { "是" } else { "否" }
    ));
    text.push_str(&format!(
        "片头时间戳：{}；片尾时间戳：{}\n",
        if page.head.trim().is_empty() {
            "（未填写）"
        } else {
            page.head.trim()
        },
        if page.tail.trim().is_empty() {
            "（未填写）"
        } else {
            page.tail.trim()
        }
    ));
    text.push_str("当前文件列表：\n");
    let actual_model = page
        .model_items
        .get(page.model_index)
        .map(|item| {
            if item.is_auto {
                String::new()
            } else {
                match &item.model.source {
                    ffmpegfreeui_rs_core::tools::quality::VmafModelSource::Builtin(version) => {
                        version.clone()
                    }
                    ffmpegfreeui_rs_core::tools::quality::VmafModelSource::File(path) => {
                        path.to_string_lossy().into_owned()
                    }
                }
            }
        })
        .unwrap_or_default();
    for candidate in &page.candidates {
        text.push_str(&format!("文件：{}\n", candidate.path));
        let file = snapshot
            .files
            .iter()
            .find(|file| file.path == candidate.path);
        text.push_str(&format!(
            "状态：{}\n",
            file.map(|file| export_status(file.state))
                .unwrap_or("未评测")
        ));
        if let Some(cell) = file.and_then(|file| {
            file.cells.iter().find(|cell| {
                cell.state == QualityCellState::Done
                    && (cell.first_frame > 0 || cell.start_seconds > 0.0)
            })
        }) {
            text.push_str(&format!(
                "有效区间：起始 {:.3}s（原始首帧 {}）\n",
                cell.start_seconds, cell.first_frame
            ));
        }
        for (index, metric) in QUALITY_METRICS.iter().enumerate() {
            let cell = file.and_then(|file| file.cells.get(index));
            let value = match cell {
                Some(cell) => export_metric_value(*metric, cell),
                None => "未评测".to_owned(),
            };
            text.push_str(&format!("  {}：{value}\n", metric.label()));
            if *metric == QualityMetric::Vmaf {
                if !actual_model.is_empty() {
                    text.push_str(&format!("  实际模型：{actual_model}\n"));
                }
                if !snapshot.note.trim().is_empty() {
                    text.push_str(&format!("  模型说明：{}\n", snapshot.note.trim()));
                }
            }
        }
        text.push('\n');
    }
    text
}

/// 文件状态文本（3FUI `文件数据.状态`）。
fn export_status(state: QualityCellState) -> &'static str {
    match state {
        QualityCellState::Waiting => "未评测",
        QualityCellState::Running => "处理中",
        QualityCellState::Done => "完成",
        QualityCellState::Failed => "失败",
        QualityCellState::Cancelled => "已取消",
    }
}

/// 单项指标导出文本（成功分数 / 失败原因 / 未评测）。
fn export_metric_value(metric: QualityMetric, cell: &QualityCellSnapshot) -> String {
    let _ = metric;
    match cell.state {
        QualityCellState::Done => {
            let mut text = cell
                .summary
                .map(|value| format_score_with_error(value, cell.error_2se))
                .unwrap_or_else(|| "失败".to_owned());
            if cell.sampled {
                text.push_str(&format!(
                    "（抽样 {}/{} 帧）",
                    cell.processed_frames, cell.total_frames
                ));
            } else if cell.frame_step > 1 {
                text.push_str(&format!(
                    "（SubSample {}，{} 帧）",
                    cell.frame_step, cell.processed_frames
                ));
            }
            text
        }
        QualityCellState::Failed => {
            let error = cell.error.trim();
            // 3FUI `格式化指标记录`：状态词 + 完整原因（非 HDR 显示「非HDR」，奇数边记为「失败」）。
            let label = metric_failure_text(metric, error, true);
            if error.is_empty() {
                label.to_owned()
            } else {
                format!("{label}，{error}")
            }
        }
        QualityCellState::Cancelled => "已取消".to_owned(),
        QualityCellState::Running => "处理中".to_owned(),
        QualityCellState::Waiting => "未评测".to_owned(),
    }
}

/// 质量评测图表窗口（对齐 3FUI「质量评测图表」）。
///
/// 窗口每帧使用页面最新快照绘制，运行中也会随已产生的逐帧数据增长；支持指标切换、
/// 缩放、平移与悬浮读数。PSNR/SSIM/XPSNR 的 stats 可按帧增量读取；FFmpeg 的 libvmaf
/// 滤镜只在进程结束时写出 JSON 日志，因此 VMAF 曲线在该项进程完成后出现。
fn render_chart_window(
    ctx: &egui::Context,
    page: &mut QualityPageState,
    snapshot: &QualityRunSnapshot,
    theme: theme::Theme,
) {
    let mut open = page.show_chart;
    widgets::secondary_window(
        egui::Id::unique("ffmpegfreeui-rs-quality-chart-window"),
        "质量评测图表",
    )
    .open(&mut open)
    .default_size(egui::vec2(960.0, 560.0))
    .min_size(egui::vec2(720.0, 420.0))
    .show(ctx, |ui| {
        ui.horizontal(|ui| {
            for (index, label) in ["PSNR", "SSIM", "VMAF", "XPSNR"].iter().enumerate() {
                ui.selectable_value(&mut page.chart_metric, index, *label);
            }
            ui.add_space(12.0);
            if ui.small_button("－").on_hover_text("缩小").clicked() {
                page.chart_zoom = (page.chart_zoom / 1.5).max(1.0);
                if page.chart_zoom <= 1.0 {
                    page.chart_offset = 0.0;
                }
            }
            if ui.small_button("＋").on_hover_text("放大").clicked() {
                page.chart_zoom = (page.chart_zoom * 1.5).min(50.0);
            }
            if ui.small_button("重置").clicked() {
                page.chart_zoom = 1.0;
                page.chart_offset = 0.0;
            }
            ui.label(
                egui::RichText::new(format!("{:.1}×（滚轮缩放 / 拖动平移）", page.chart_zoom))
                    .size(theme.font_small)
                    .color(theme.text_secondary),
            );
        });
        ui.add_space(4.0);
        let metric = QUALITY_METRICS[page.chart_metric.min(3)];
        let series: Vec<ChartSeries> = snapshot
            .files
            .iter()
            .filter_map(|file| {
                let cell = &file.cells[metric_index(metric)];
                if cell.frames.is_empty() {
                    return None;
                }
                let name = Path::new(&file.path)
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| file.path.clone());
                Some((
                    name,
                    cell.summary.unwrap_or(f64::NAN),
                    cell.frames.clone(),
                    file.fps,
                    file.start_seconds,
                    cell.state == QualityCellState::Running,
                ))
            })
            .collect();
        if metric == QualityMetric::Vmaf
            && snapshot.running
            && snapshot.files.iter().any(|file| {
                let cell = &file.cells[metric_index(QualityMetric::Vmaf)];
                cell.state == QualityCellState::Running && cell.frames.is_empty()
            })
        {
            widgets::wrapped_label(
                ui,
                "VMAF 曲线在进程完成后显示：FFmpeg 的 libvmaf 日志到进程结束才写出。运行中可先查看 PSNR / SSIM / XPSNR 与帧进度。",
                theme.text_secondary,
                theme.font_small,
            );
            ui.add_space(4.0);
        }
        if series.is_empty() {
            widgets::wrapped_label(ui, "暂无帧级数据", theme.text_weak, theme.font_small);
            return;
        }
        multi_line_chart(
            ui,
            &series,
            metric,
            theme,
            &mut page.chart_zoom,
            &mut page.chart_offset,
        );
    });
    page.show_chart = open;
}

/// 图表序列：文件名、汇总值、逐帧数据、帧率、起始秒数、是否仍在运行。
type ChartSeries = (String, f64, Vec<(u32, f64)>, f64, f64, bool);

/// 帧号 + 帧率/起始时间 → `HH:MM:SS.mmm`。
fn frame_timestamp(frame: u32, fps: f64, start_seconds: f64) -> String {
    if !fps.is_finite() || fps <= 0.0 || !start_seconds.is_finite() {
        return "未知".to_owned();
    }
    let seconds = start_seconds.max(0.0) + f64::from(frame) / fps;
    if !seconds.is_finite() || seconds >= 359_999.0 {
        return "未知".to_owned();
    }
    let total_ms = (seconds * 1000.0).round() as u64;
    let hours = total_ms / 3_600_000;
    let minutes = (total_ms / 60_000) % 60;
    let secs = (total_ms / 1000) % 60;
    let millis = total_ms % 1000;
    format!("{hours:02}:{minutes:02}:{secs:02}.{millis:03}")
}

/// 图表 x 轴帧上限：所有序列的最大帧号（至少为 1）。
///
/// 帧号取自逐帧数据本身（最后一个点），因此稀疏/跳帧序列也按真实帧号定位。
fn chart_last_frame(series: &[ChartSeries]) -> u32 {
    series
        .iter()
        .map(|(_, _, frames, _, _, _)| frames.last().map(|(frame, _)| *frame).unwrap_or(0))
        .max()
        .unwrap_or(1)
        .max(1)
}

/// 图表 x 轴总范围：帧号上限 + 1（右边界位于最后一帧之后）。
fn chart_total_frames(series: &[ChartSeries]) -> f64 {
    f64::from(chart_last_frame(series) + 1)
}

/// 当前缩放下的视野跨度（帧数）。
fn chart_span(total: f64, zoom: f32) -> f64 {
    total / f64::from(zoom.max(1.0))
}

/// 当前缩放/偏移下的可见帧范围 `[from, to)`。
///
/// 偏移量是 `0..=1` 的视野起点比例；越界会被夹到合法范围。
fn chart_view(total: f64, zoom: f32, offset: f32) -> (f64, f64) {
    let span = chart_span(total, zoom);
    let max_offset = (total - span).max(0.0);
    let from = (f64::from(offset) * max_offset).clamp(0.0, max_offset);
    (from, from + span)
}

/// y 轴分数范围：SSIM/VMAF 使用固定量程，PSNR/XPSNR 按有限数据 floor/ceil 自适应。
fn chart_y_range(series: &[ChartSeries], metric: QualityMetric) -> (f64, f64) {
    if metric == QualityMetric::Ssim {
        (0.0, 1.0)
    } else if metric == QualityMetric::Vmaf {
        (0.0, 100.0)
    } else {
        let values: Vec<f64> = series
            .iter()
            .flat_map(|(_, _, frames, _, _, _)| frames.iter().map(|(_, value)| *value))
            .filter(|value| value.is_finite())
            .collect();
        let min = values.iter().copied().fold(f64::INFINITY, f64::min);
        let max = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
        let min = if min.is_finite() {
            min.floor().max(0.0)
        } else {
            0.0
        };
        let max = if max.is_finite() {
            max.ceil().max(min + 1.0)
        } else {
            100.0
        };
        (min, max)
    }
}

/// 帧号 → 绘图区 x 坐标。
fn chart_x_of(chart: egui::Rect, from: f64, span: f64, frame: f64) -> f32 {
    chart.left() + ((frame - from) / span) as f32 * chart.width()
}

/// 分数 → 绘图区 y 坐标（越界值夹在绘图区内）。
fn chart_y_of(chart: egui::Rect, y_range: (f64, f64), value: f64) -> f32 {
    let ratio = ((value - y_range.0) / (y_range.1 - y_range.0)).clamp(0.0, 1.0);
    chart.bottom() - ratio as f32 * chart.height()
}

/// 多文件折线图（颜色顺序与 3FUI 图表一致；支持滚轮缩放/拖动/悬浮帧提示）。
fn multi_line_chart(
    ui: &mut egui::Ui,
    series: &[ChartSeries],
    metric: QualityMetric,
    theme: theme::Theme,
    zoom: &mut f32,
    offset: &mut f32,
) {
    let colors = theme.chart_series();
    ui.horizontal_wrapped(|ui| {
        for (index, (name, summary, frames, _, _, live)) in series.iter().enumerate() {
            let color = colors[index % colors.len()];
            ui.label(egui::RichText::new("■").color(color).size(theme.font_small));
            let text = if summary.is_finite() {
                format!("{name}（{}）", format_score(metric, *summary))
            } else if *live {
                format!("{name}（实时 {} 帧）", frames.len())
            } else {
                name.clone()
            };
            let _ = ui.label(
                egui::RichText::new(text)
                    .size(theme.font_small)
                    .color(theme.text_secondary),
            );
        }
    });
    ui.add_space(4.0);
    let width = ui.available_width().max(200.0);
    let height = 400.0;
    let (rect, response) =
        ui.allocate_exact_size(egui::vec2(width, height), egui::Sense::click_and_drag());
    let ctx = ui.ctx().clone();
    let max_frame = chart_last_frame(series);
    let total = chart_total_frames(series);
    // 缩放：以当前视野中心为锚点。
    let old_span = chart_span(total, *zoom);
    let old_from = f64::from(*offset) * (total - old_span).max(0.0);
    if response.hovered() {
        let scroll =
            ctx.input(|input| input.smooth_scroll_delta.y + input.zoom_delta() * 10.0 - 10.0);
        if scroll.abs() > 0.01 {
            let factor = if scroll > 0.0 { 1.15 } else { 1.0 / 1.15 };
            *zoom = (*zoom * factor).clamp(1.0, 50.0);
            let new_span = total / f64::from(*zoom);
            let center = old_from + old_span / 2.0;
            let new_from = (center - new_span / 2.0).clamp(0.0, (total - new_span).max(0.0));
            *offset = if total > new_span {
                (new_from / (total - new_span)) as f32
            } else {
                0.0
            };
        }
    }
    let span = chart_span(total, *zoom);
    let max_offset = (total - span).max(0.0);
    let (from, to) = chart_view(total, *zoom, *offset);
    if response.dragged() {
        let delta = ctx.input(|input| input.pointer.delta().x);
        if max_offset > 0.0 && delta.abs() > 0.0 {
            let moved = -f64::from(delta) / f64::from(rect.width()).max(1.0) * span;
            let new_from = (from + moved).clamp(0.0, max_offset);
            *offset = (new_from / max_offset) as f32;
        }
    }
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, theme.corner_md(), theme.chart_bg);
    let chart = rect.shrink2(egui::vec2(56.0, 24.0));
    let y_range = chart_y_range(series, metric);
    let x_of = |frame: f64| chart_x_of(chart, from, span, frame);
    let y_of = |value: f64| chart_y_of(chart, y_range, value);
    for step in 0..=4 {
        let value = y_range.0 + (y_range.1 - y_range.0) * step as f64 / 4.0;
        let y = y_of(value);
        painter.hline(chart.x_range(), y, egui::Stroke::new(1.0, theme.chart_grid));
        painter.text(
            egui::pos2(chart.left() - 6.0, y),
            egui::Align2::RIGHT_CENTER,
            if metric == QualityMetric::Ssim {
                format!("{value:.2}")
            } else {
                format!("{value:.0}")
            },
            egui::FontId::proportional(theme.font_small),
            theme.chart_axis_label,
        );
    }
    painter.hline(
        chart.x_range(),
        chart.bottom(),
        egui::Stroke::new(1.0, theme.chart_axis),
    );
    painter.text(
        egui::pos2(chart.left(), chart.bottom() + 4.0),
        egui::Align2::LEFT_TOP,
        format!("第 {} 帧", from.round() as u64),
        egui::FontId::proportional(theme.font_small),
        theme.text_weak,
    );
    painter.text(
        egui::pos2(chart.right(), chart.bottom() + 4.0),
        egui::Align2::RIGHT_TOP,
        format!("第 {} 帧", to.round() as u64),
        egui::FontId::proportional(theme.font_small),
        theme.text_weak,
    );
    for (index, (_, _, frames, _, _, _)) in series.iter().enumerate() {
        let color = colors[index % colors.len()];
        let points: Vec<egui::Pos2> = frames
            .iter()
            .filter(|(frame, value)| {
                value.is_finite() && f64::from(*frame) >= from && f64::from(*frame) <= to
            })
            .map(|(frame, value)| egui::pos2(x_of(f64::from(*frame)), y_of(*value)))
            .collect();
        if points.len() >= 2 {
            painter.add(egui::Shape::line(
                points,
                egui::Stroke::new(theme.chart_line_width, color),
            ));
        } else if let Some(point) = points.first() {
            painter.circle_filled(*point, 3.0, color);
        }
    }
    // 悬浮：白色/彩色圆点 + 帧号/时间戳/分数提示。
    if let Some(pointer) = ctx
        .pointer_hover_pos()
        .filter(|pointer| chart.contains(*pointer))
    {
        let frame = from + f64::from((pointer.x - chart.left()) / chart.width()) * span;
        let frame = frame.clamp(0.0, f64::from(max_frame)) as u32;
        painter.vline(
            pointer.x,
            chart.y_range(),
            egui::Stroke::new(1.0, theme.chart_crosshair),
        );
        let mut lines: Vec<(egui::Color32, String)> = Vec::new();
        for (index, (name, _, frames, fps, start, _)) in series.iter().enumerate() {
            let color = colors[index % colors.len()];
            let Some((point_frame, value)) = frames
                .iter()
                .filter(|(_, value)| value.is_finite())
                .min_by_key(|(point_frame, _)| (*point_frame as i64 - i64::from(frame)).abs())
            else {
                continue;
            };
            let point = egui::pos2(x_of(f64::from(*point_frame)), y_of(*value));
            painter.circle_filled(point, 3.5, color);
            lines.push((
                color,
                format!(
                    "{}：{}    第 {} 帧  {}",
                    name,
                    format_score(metric, *value),
                    point_frame + 1,
                    frame_timestamp(*point_frame, *fps, *start)
                ),
            ));
        }
        if !lines.is_empty() {
            let font = egui::FontId::proportional(theme.font_small);
            let line_height = 18.0;
            let box_width = 430.0_f32.min(rect.width() - 20.0);
            let box_height = line_height * lines.len() as f32 + 12.0;
            let mut box_pos = pointer + egui::vec2(16.0, 16.0);
            if box_pos.x + box_width > rect.right() {
                box_pos.x = rect.right() - box_width - 6.0;
            }
            if box_pos.y + box_height > rect.bottom() {
                box_pos.y = pointer.y - box_height - 12.0;
            }
            let box_rect = egui::Rect::from_min_size(box_pos, egui::vec2(box_width, box_height));
            painter.rect_filled(box_rect, 6.0, theme.chart_tooltip_bg);
            painter.rect_stroke(
                box_rect,
                6.0,
                egui::Stroke::new(1.0, theme.chart_tooltip_border),
                egui::StrokeKind::Inside,
            );
            for (row, (color, text)) in lines.iter().enumerate() {
                painter.text(
                    box_rect.left_top() + egui::vec2(8.0, 6.0 + row as f32 * line_height),
                    egui::Align2::LEFT_TOP,
                    text,
                    font.clone(),
                    *color,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 逐字段构造页面测试状态，可读性更好。

    use super::*;
    use std::fs;
    use std::sync::atomic::AtomicU64;

    use crate::pages::tools::{
        QualityPageBlockedView, QualityPageHostSnapshot, QualityPageHostState, QualityPageHostView,
        QualityPagePersistence, ToolNotifyLevel, ToolsHost,
    };
    use ffmpegfreeui_rs_core::probe::MediaInfo;
    use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
    use ffmpegfreeui_rs_platform::ffmpeg::FfmpegCapabilities;

    fn test_app() -> AppState {
        AppState::new(
            DataPaths::from_root(
                std::env::temp_dir().join(format!("ffmpegfreeui-rs-quality-tools-{}", line!())),
            ),
            Settings::default(),
        )
    }

    /// 便携版：质量评测 stats 目录在 `<data>/tmp/tools`，不写系统临时目录。
    #[test]
    fn quality_stats_dir_is_under_data_tmp_tools() {
        let data = DataPaths::from_root("/data");
        let dir = quality_stats_dir(&data, 42);
        assert!(
            dir.starts_with(data.tmp_dir.join("tools")),
            "stats 目录应在 <data>/tmp/tools 下：{}",
            dir.display()
        );
        assert_eq!(dir.file_name(), Some(std::ffi::OsStr::new("run-42")));
    }

    fn collect_texts(output: &egui::FullOutput) -> Vec<String> {
        fn walk(shape: &egui::Shape, out: &mut Vec<String>) {
            match shape {
                egui::Shape::Text(text) => out.push(text.galley.text().to_owned()),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts);
        }
        texts
    }

    fn collect_text_rects(output: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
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
        let mut texts = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut texts);
        }
        texts
    }

    fn render_quality_texts(
        ctx: &egui::Context,
        app: &AppState,
        page: &mut QualityPageState,
        width: f32,
        height: f32,
        events: Vec<egui::Event>,
    ) -> Vec<(String, egui::Rect)> {
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, height),
                )),
                events,
                ..egui::RawInput::default()
            },
            |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(width, height),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| render(app, ui, page),
                );
            },
        );
        output.textures_delta.clear();
        collect_text_rects(&output)
    }

    /// 默认 100%（734×579 正文）底部 7 按钮初始可见、单行且不出现整页滚动；
    /// 150%（616×585 正文）与 2.0 压缩窗（510×458 正文）初始放不下，整页滚动到底后
    /// 7 按钮全部可见且不超宽；150% 保持单行、2.0 按 4+3 折成两行。
    #[test]
    fn bottom_action_row_reachable_at_100_150_and_200_percent() {
        let app = test_app();
        let labels = [
            "开始评测",
            "清除记录",
            "清除全部",
            "移除文件",
            "移除全部",
            "导出记录",
            "图表窗口",
        ];
        for (width, height, need_scroll, two_rows) in [
            (734.0_f32, 579.0_f32, false, false),
            (616.0, 585.0, true, false),
            (510.0, 458.0, true, true),
        ] {
            let ctx = egui::Context::default();
            crate::theme::install_fonts(&ctx, "");
            let mut theme = theme::Theme::dark();
            theme.animations = false;
            theme.apply(&ctx, 1.0);
            let mut page = QualityPageState::default();
            let mut texts = Vec::new();
            for _ in 0..2 {
                texts = render_quality_texts(&ctx, &app, &mut page, width, height, Vec::new());
            }
            let find = |texts: &[(String, egui::Rect)], needle: &str| -> egui::Rect {
                texts
                    .iter()
                    .find(|(text, _)| text == needle)
                    .map(|(_, rect)| *rect)
                    .unwrap_or_else(|| panic!("{width}×{height} 缺少文本「{needle}」：{texts:#?}"))
            };
            let all_visible = |texts: &[(String, egui::Rect)]| -> bool {
                labels.iter().all(|label| {
                    texts
                        .iter()
                        .find(|(text, _)| text == label)
                        .is_some_and(|(_, rect)| {
                            rect.left() >= -0.5
                                && rect.right() <= width + 0.5
                                && rect.top() >= -0.5
                                && rect.bottom() <= height + 0.5
                        })
                })
            };
            if need_scroll {
                assert!(
                    !all_visible(&texts),
                    "{width}×{height} 初始应容纳不下底部按钮（需页面滚动）"
                );
                let wheel = vec![
                    egui::Event::PointerMoved(egui::pos2(width * 0.5, height * 0.5)),
                    egui::Event::MouseWheel {
                        unit: egui::MouseWheelUnit::Point,
                        delta: egui::vec2(0.0, -100_000.0),
                        phase: egui::TouchPhase::Move,
                        source: egui::MouseWheelSource::Unknown,
                        modifiers: egui::Modifiers::default(),
                    },
                ];
                for _ in 0..5 {
                    texts =
                        render_quality_texts(&ctx, &app, &mut page, width, height, wheel.clone());
                }
            }
            let mut rects = Vec::new();
            for label in labels {
                let rect = find(&texts, label);
                assert!(
                    rect.left() >= -0.5 && rect.right() <= width + 0.5,
                    "{width}×{height} 按钮「{label}」超出水平范围：{rect:?}"
                );
                assert!(
                    rect.top() >= -0.5 && rect.bottom() <= height + 0.5,
                    "{width}×{height} 按钮「{label}」不可见：{rect:?}"
                );
                rects.push(rect);
            }
            if two_rows {
                for pair in rects[..4].windows(2) {
                    assert!(
                        (pair[1].center().y - pair[0].center().y).abs() <= 2.0,
                        "2.0 下前 4 个按钮应同行：{rects:?}"
                    );
                }
                for pair in rects[4..].windows(2) {
                    assert!(
                        (pair[1].center().y - pair[0].center().y).abs() <= 2.0,
                        "2.0 下后 3 个按钮应同行：{rects:?}"
                    );
                }
                assert!(
                    rects[4].center().y > rects[0].center().y + 10.0,
                    "2.0 下底部按钮应折成两行：{rects:?}"
                );
            } else {
                for pair in rects.windows(2) {
                    assert!(
                        (pair[1].center().y - pair[0].center().y).abs() <= 2.0,
                        "{width}×{height} 下 7 个按钮应保持同行：{rects:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn quality_tools_layout_matches_3fui_6617() {
        // 3FUI 6.6.17+ Dock Top 面板顺序（Designer Location y）：
        // 标题 → Panel1 原视频行 → Panel3 要评测的项目（+掐头去尾/信息图标）→
        // Panel7 2SE 上限（+去极值/信息图标）→ Panel2 片头/片尾时间戳 →
        // Panel5/4 VMAF 模型（标签行 + 控件行）→ 对比列表 → 底部按钮。
        let _probe = crate::layout_probe::enable();
        let app = test_app();
        let mut page = QualityPageState::default();
        let ctx = egui::Context::default();
        let raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1400.0, 1600.0),
            )),
            ..egui::RawInput::default()
        };
        let mut texts = Vec::new();
        let mut geometries = Vec::new();
        let mut records = Vec::new();
        for _ in 0..2 {
            let mut output = ctx.run_ui(raw.clone(), |ui| render(&app, ui, &mut page));
            texts = collect_texts(&output);
            geometries = collect_text_geometries(&output);
            records = crate::layout_probe::take();
            output.textures_delta.clear();
        }
        let pos = |needle: &str| -> usize {
            texts
                .iter()
                .position(|text| text == needle)
                .unwrap_or_else(|| panic!("缺少文本「{needle}」：{texts:#?}"))
        };
        for pair in [
            ("简易质量评测", "选择原视频"),
            ("选择原视频", "添加对比视频"),
            ("添加对比视频", "要评测的项目"),
            ("要评测的项目", "PSNR"),
            ("PSNR", "SSIM"),
            ("SSIM", "VMAF"),
            ("VMAF", "XPSNR"),
            ("XPSNR", "掐头去尾"),
            ("掐头去尾", "2SE 上限"),
            ("2SE 上限", "剔除最高、最低各 5%"),
            ("剔除最高、最低各 5%", "片头时间戳"),
            ("片头时间戳", "片尾时间戳"),
            ("片尾时间戳", "选择 VMAF 模型"),
            ("选择 VMAF 模型", "SubSample"),
            ("SubSample", "Pooling"),
            ("Pooling", "刷新"),
            ("刷新", "对比文件列表"),
            ("对比文件列表", "开始评测"),
            ("开始评测", "清除记录"),
            ("清除记录", "清除全部"),
            ("清除全部", "移除文件"),
            ("移除文件", "移除全部"),
            ("移除全部", "导出记录"),
            ("导出记录", "图表窗口"),
        ] {
            assert!(
                pos(pair.0) < pos(pair.1),
                "顺序应为「{}」在「{}」之前",
                pair.0,
                pair.1
            );
        }
        // 旧版「评测长度/起始时间」主界面字段不再出现；新标签与信息图标存在。
        for removed in ["进行评测的长度：", "从指定时间开始评测："] {
            assert!(
                !texts.iter().any(|text| text == removed),
                "旧字段「{removed}」不应再出现在主界面：{texts:#?}"
            );
        }
        assert!(texts.iter().any(|text| text == "片头时间戳"));
        assert!(texts.iter().any(|text| text == "片尾时间戳"));
        assert!(texts.iter().any(|text| text == "2SE 上限"));
        let rect_of = |needle: &str| -> egui::Rect {
            geometries
                .iter()
                .find(|(text, _)| text == needle)
                .map(|(_, rect)| *rect)
                .unwrap_or_else(|| panic!("缺少文本「{needle}」：{texts:#?}"))
        };
        let field_width = |needle: &str| -> f32 {
            records
                .iter()
                .find(|record| {
                    record.kind == crate::layout_probe::KIND_TEXT_FIELD
                        && record.label.contains(needle)
                })
                .map(|record| record.rect.width())
                .unwrap_or_else(|| {
                    panic!(
                        "缺少输入框「{needle}」：{:?}",
                        records.iter().map(|r| &r.label).collect::<Vec<_>>()
                    )
                })
        };
        let field_rect = |needle: &str| -> egui::Rect {
            records
                .iter()
                .find(|record| {
                    record.kind == crate::layout_probe::KIND_TEXT_FIELD
                        && record.label.contains(needle)
                })
                .map(|record| record.rect)
                .unwrap_or_else(|| {
                    panic!(
                        "缺少输入框「{needle}」：{:?}",
                        records.iter().map(|r| &r.label).collect::<Vec<_>>()
                    )
                })
        };
        assert!(field_width("quality-reference") > 400.0);
        assert!((field_width("quality-head") - 190.0).abs() < 1.0);
        assert!((field_width("quality-tail") - 190.0).abs() < 1.0);
        for index in 0..4 {
            assert!(
                (field_width(&format!("quality-threshold-{index}")) - 90.0).abs() < 1.0,
                "2SE 上限输入框宽应为 90（上游 Panel7）"
            );
        }
        // 右对齐标签列：片头/要评测的项目/2SE 上限右缘对齐（标签宽 130，右内边距 10）。
        let project_right = rect_of("要评测的项目").right();
        let limit_right = rect_of("2SE 上限").right();
        let head_label_right = rect_of("片头时间戳").right();
        assert!(
            (project_right - limit_right).abs() < 1.5,
            "2SE 标签应与项目标签右对齐"
        );
        assert!(
            (project_right - head_label_right).abs() < 1.5,
            "片头标签应与项目标签右对齐"
        );
        // 阈值输入框按指标列对齐：每列 100 步进，且首列与片头输入同起点（x=130）。
        let head_field = field_rect("quality-head");
        let tail_field = field_rect("quality-tail");
        let threshold_lefts: Vec<f32> = (0..4)
            .map(|index| field_rect(&format!("quality-threshold-{index}")).left())
            .collect();
        assert!(
            (threshold_lefts[0] - head_field.left()).abs() < 1.5,
            "2SE 首列应与片头输入起点对齐：{:?} vs {}",
            threshold_lefts,
            head_field.left()
        );
        for pair in threshold_lefts.windows(2) {
            assert!(
                (pair[1] - pair[0] - 100.0).abs() < 1.5,
                "2SE 输入列应按 100 步进对齐指标列：{threshold_lefts:?}"
            );
        }
        assert!(
            (tail_field.left() - head_field.left() - 300.0).abs() < 1.5,
            "片尾输入应位于片头标签(130)+片头输入(190)+片尾标签(110)之后：{} vs {}",
            tail_field.left(),
            head_field.left()
        );
        let height = TEST_LIST_HEIGHT
            .lock()
            .ok()
            .and_then(|slot| *slot)
            .expect("应记录对比列表高度");
        assert!(
            (height - 315.0).abs() < 1.0,
            "对比列表在宽屏下应占原版 315 高灰壳，实际 {height}"
        );
        assert!(
            !texts.iter().any(|text| text.contains("建议参考")),
            "经验参考只留 tooltip"
        );
        assert!(
            !texts.iter().any(|text| text.contains("按原视频 PQ/HLG")),
            "AUTO 模型说明只留 tooltip，不占主界面"
        );
        assert!(
            !texts.iter().any(|text| text.contains("还没有对比文件")),
            "空态表格不额外显示提示语"
        );
    }

    #[test]
    fn quality_option_rows_stay_inside_at_100_150_and_200_percent() {
        // 新增的片头/片尾、要评测的项目、2SE 上限行在默认 100%（734×579）、150%（616×585）
        // 与 2.0 压缩窗（510×458）下均不得横向溢出；窄窗口保持标签/顺序/分组并允许换行。
        let app = test_app();
        for (width, height) in [(734.0_f32, 579.0_f32), (616.0, 585.0), (510.0, 458.0)] {
            let ctx = egui::Context::default();
            crate::theme::install_fonts(&ctx, "");
            let mut theme = theme::Theme::dark();
            theme.animations = false;
            theme.apply(&ctx, 1.0);
            let mut page = QualityPageState::default();
            let mut texts = Vec::new();
            for _ in 0..2 {
                texts = render_quality_texts(&ctx, &app, &mut page, width, height, Vec::new());
            }
            for needle in [
                "片头时间戳",
                "片尾时间戳",
                "要评测的项目",
                "2SE 上限",
                "掐头去尾",
                "剔除最高、最低各 5%",
                "PSNR",
                "SSIM",
                "VMAF",
                "XPSNR",
            ] {
                let rect = texts
                    .iter()
                    .find(|(text, _)| text == needle)
                    .map(|(_, rect)| *rect)
                    .unwrap_or_else(|| panic!("{width}×{height} 缺少文本「{needle}」"));
                assert!(
                    rect.left() >= -0.5 && rect.right() <= width + 0.5,
                    "{width}×{height} 文本「{needle}」横向溢出：{rect:?}"
                );
            }
            // 窄窗口保持相同顺序（按渲染 y 坐标）：要评测的项目 → 2SE 上限 → 片头时间戳 → 片尾时间戳 → VMAF。
            let rect_of_text = |needle: &str| -> egui::Rect {
                texts
                    .iter()
                    .find(|(text, _)| text == needle)
                    .map(|(_, rect)| *rect)
                    .unwrap_or_else(|| panic!("{width}×{height} 缺少文本「{needle}」"))
            };
            let order = [
                "要评测的项目",
                "2SE 上限",
                "片头时间戳",
                "片尾时间戳",
                "选择 VMAF 模型",
                "SubSample",
                "Pooling",
                "对比文件列表",
            ];
            for pair in order.windows(2) {
                let a = rect_of_text(pair[0]);
                let b = rect_of_text(pair[1]);
                // 同一行（宽屏片头/片尾同一行）按从左到右；跨行按从上到下。
                let before = if (a.top() - b.top()).abs() < 1.0 {
                    a.left() < b.left()
                } else {
                    a.top() < b.top()
                };
                assert!(
                    before,
                    "{width}×{height} 顺序应为「{}」在「{}」之前（{a:?} vs {b:?}）",
                    pair[0], pair[1]
                );
            }
            // 片头/片尾与四个阈值输入框在窄宽度下仍完整落在视口内（窄屏换行）。
            let ctx = egui::Context::default();
            crate::theme::install_fonts(&ctx, "");
            let mut theme = theme::Theme::dark();
            theme.animations = false;
            theme.apply(&ctx, 1.0);
            let _probe = crate::layout_probe::enable();
            let mut page = QualityPageState::default();
            let mut records = Vec::new();
            for _ in 0..2 {
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(width, height),
                        )),
                        ..egui::RawInput::default()
                    },
                    |ui| {
                        ui.allocate_ui_with_layout(
                            egui::vec2(width, height),
                            egui::Layout::top_down(egui::Align::Min),
                            |ui| render(&app, ui, &mut page),
                        );
                    },
                );
                records = crate::layout_probe::take();
                output.textures_delta.clear();
            }
            for needle in [
                "quality-head",
                "quality-tail",
                "quality-threshold-0",
                "quality-threshold-1",
                "quality-threshold-2",
                "quality-threshold-3",
            ] {
                let record = records
                    .iter()
                    .find(|record| {
                        record.kind == crate::layout_probe::KIND_TEXT_FIELD
                            && record.label.contains(needle)
                    })
                    .unwrap_or_else(|| panic!("{width}×{height} 缺少输入框「{needle}」"));
                assert!(
                    record.rect.left() >= -0.5 && record.rect.right() <= width + 0.5,
                    "{width}×{height} 输入框「{needle}」横向溢出：{:?}",
                    record.rect
                );
            }
        }
    }

    #[test]
    fn vmaf_model_check_state_progress_finish_cancel() {
        let state = VmafModelCheckState::new();
        assert!(!state.snapshot().finished);
        state.begin(2, false);
        assert!(state.snapshot().running);
        state.progress(1, "vmaf_v0.6.1", true);
        state.progress(2, "vmaf_4k_v0.6.1", false);
        let snapshot = state.snapshot();
        assert_eq!(snapshot.checked, 2);
        assert_eq!(snapshot.other_models, vec!["vmaf_v0.6.1".to_owned()]);
        assert!(!snapshot.cancelled);
        assert!(!state.cancel_requested());
        state.request_cancel();
        assert!(state.cancel_requested());
        assert!(state.snapshot().cancelled);
        state.finish(None);
        assert!(state.snapshot().finished);
        assert!(!state.snapshot().running);
    }

    #[test]
    fn append_other_models_dedupes_and_marks_other_and_hdr() {
        let mut items = build_vmaf_model_items(&["vmaf_v0.6.1neg".to_owned()], false);
        let appended = append_other_models(
            &mut items,
            &[
                "vmaf_v0.6.1".to_owned(),
                "VMAF_V0.6.1".to_owned(),
                "hdr_vmaf_v9.9.9_3d0h".to_owned(),
                "vmaf_v0.6.1neg".to_owned(),
            ],
        );
        assert_eq!(appended, 2, "重复项与已列出项应跳过");
        let other = items
            .iter()
            .find(|item| !item.is_auto && item.model.label == "vmaf_v0.6.1")
            .expect("应追加其他模型");
        assert!(other.is_other);
        assert!(!other.is_auto);
        assert_eq!(other.display_text(), "vmaf_v0.6.1");
        let hdr = items
            .iter()
            .find(|item| item.model.label == "hdr_vmaf_v9.9.9_3d0h" && item.is_other)
            .expect("HDR 其他模型应标记 is_hdr");
        assert!(hdr.is_hdr);
    }

    fn sample_check_page() -> QualityPageState {
        let mut page = QualityPageState::default();
        page.model_items = build_vmaf_model_items(&["vmaf_v1.0.16_3d0h".to_owned()], false);
        page.model_index = 1; // 选中的内置 V1 模型
        page
    }

    #[test]
    fn apply_check_snapshot_cancel_does_not_append_partial_results() {
        let mut page = sample_check_page();
        let before = page.model_items.len();
        let mut snapshot = VmafModelCheckSnapshot {
            finished: true,
            cancelled: true,
            other_models: vec!["vmaf_v0.6.1".to_owned()],
            ..VmafModelCheckSnapshot::default()
        };
        apply_model_check_snapshot(&mut page, &snapshot);
        assert_eq!(page.model_items.len(), before, "取消不得追加部分结果");
        assert!(!page.model_items.iter().any(|item| item.is_other));
        assert_eq!(page.status, "已取消检查其他 VMAF 模型");
        // 错误分支同样不追加。
        snapshot.cancelled = false;
        snapshot.error = Some("当前 FFmpeg 不支持 libvmaf 滤镜".to_owned());
        apply_model_check_snapshot(&mut page, &snapshot);
        assert_eq!(page.model_items.len(), before);
        assert!(page.status.starts_with("检查其他 VMAF 模型失败："));
    }

    #[test]
    fn apply_check_snapshot_appends_after_check_entry_and_keeps_selection() {
        let mut page = sample_check_page();
        let selected_label = page.model_items[page.model_index].model.label.clone();
        let snapshot = VmafModelCheckSnapshot {
            finished: true,
            other_models: vec!["vmaf_v0.6.1".to_owned(), "hdr_vmaf_v9.9.9_3d0h".to_owned()],
            ..VmafModelCheckSnapshot::default()
        };
        apply_model_check_snapshot(&mut page, &snapshot);
        assert_eq!(
            page.model_items[page.model_index].model.label, selected_label,
            "检查完成应保持原选择"
        );
        let (base, other) = popup_model_indices(&page.model_items);
        assert_eq!(other.len(), 2);
        assert!(base.iter().all(|index| !page.model_items[*index].is_other));
        assert!(other.iter().all(|index| page.model_items[*index].is_other));
        // 其他模型位于列表末尾（渲染在「检查入口」之后）。
        assert_eq!(*other.first().unwrap(), page.model_items.len() - 2);
        assert!(
            page.model_items
                .iter()
                .any(|item| item.is_other && item.is_hdr && item.model.label.starts_with("hdr_"))
        );
    }

    #[test]
    fn selected_model_availability_matches_3fui_messages() {
        let mut page = QualityPageState::default();
        assert!(
            selected_model_availability_error(&page).is_none(),
            "AUTO 不提示"
        );
        page.model_items = build_vmaf_model_items(&[], false);
        let missing = page
            .model_items
            .iter()
            .position(|item| item.is_hdr && !item.is_runtime_detected)
            .expect("应有官方 HDR 目录项");
        page.model_index = missing;
        let error = selected_model_availability_error(&page).expect("应提示不可用");
        assert!(error.contains("官方 HDR 模型目录"), "实际：{error}");
        assert!(error.contains(&page.model_items[missing].model.label));
        page.model_items[missing].is_hdr = false;
        let error = selected_model_availability_error(&page).expect("SDR 目录项也应提示");
        assert!(error.contains("当前 FFmpeg 运行库未检测到模型"));
        // 本地模型不提示。
        let mut local_page = QualityPageState::default();
        local_page
            .model_items
            .push(VmafModelItem::local("/models/x.json"));
        local_page.model_index = 0;
        assert!(selected_model_availability_error(&local_page).is_none());
    }

    #[test]
    fn model_check_result_text_matches_3fui() {
        assert_eq!(
            model_check_result_text(2),
            "已找到 2 个其他 VMAF 模型，已添加到检查入口下方"
        );
        assert_eq!(model_check_result_text(0), "未检测到可用的其他 VMAF 模型");
    }

    #[test]
    fn vmaf_model_check_state_zero_candidates_finishes_immediately() {
        let state = VmafModelCheckState::new();
        state.begin(0, true);
        let snapshot = state.snapshot();
        assert!(snapshot.finished);
        assert!(!snapshot.running);
        assert!(snapshot.other_models.is_empty());
    }

    #[test]
    fn vmaf_model_check_apply_snapshot_mirrors_server_and_keeps_cancel() {
        let state = VmafModelCheckState::new();
        // 运行中快照（Web 宿主轮询 GET /tools/vmaf-model-check 的结果）。
        state.apply_snapshot(VmafModelCheckSnapshot {
            running: true,
            total: 2,
            checked: 1,
            current_model: "vmaf_v0.6.1".to_owned(),
            cuda_available: true,
            ..VmafModelCheckSnapshot::default()
        });
        let snapshot = state.snapshot();
        assert!(snapshot.running && !snapshot.finished && !snapshot.cancelled);
        assert_eq!((snapshot.total, snapshot.checked), (2, 1));
        assert_eq!(snapshot.current_model, "vmaf_v0.6.1");
        assert!(snapshot.cuda_available);
        // 完成快照（other_models 追加、error 清空）。
        state.apply_snapshot(VmafModelCheckSnapshot {
            finished: true,
            total: 2,
            checked: 2,
            other_models: vec!["vmaf_v0.6.1".to_owned()],
            error: None,
            ..VmafModelCheckSnapshot::default()
        });
        let snapshot = state.snapshot();
        assert!(snapshot.finished && !snapshot.running);
        assert_eq!(snapshot.other_models, vec!["vmaf_v0.6.1".to_owned()]);
        // 错误快照：服务端扫描/滤镜失败原因直接可见。
        state.apply_snapshot(VmafModelCheckSnapshot {
            finished: true,
            error: Some("当前 FFmpeg 不支持 libvmaf 滤镜".to_owned()),
            ..VmafModelCheckSnapshot::default()
        });
        assert_eq!(
            state.snapshot().error.as_deref(),
            Some("当前 FFmpeg 不支持 libvmaf 滤镜")
        );
        // 本地已请求取消：后续服务端快照不得把 cancelled 回退为 false。
        let cancelling = VmafModelCheckState::new();
        cancelling.request_cancel();
        assert!(cancelling.snapshot().cancelled);
        cancelling.apply_snapshot(VmafModelCheckSnapshot {
            running: true,
            total: 1,
            cancelled: false,
            ..VmafModelCheckSnapshot::default()
        });
        assert!(cancelling.snapshot().cancelled, "取消标志应保留");
        cancelling.apply_snapshot(VmafModelCheckSnapshot {
            finished: true,
            cancelled: true,
            total: 1,
            checked: 1,
            ..VmafModelCheckSnapshot::default()
        });
        let snapshot = cancelling.snapshot();
        assert!(snapshot.finished && snapshot.cancelled);
        assert!(snapshot.other_models.is_empty());
        // 空候选：服务端 total=0 直接 finished（UI 显示「未检测到可用的其他 VMAF 模型」）。
        let empty = VmafModelCheckState::new();
        empty.apply_snapshot(VmafModelCheckSnapshot {
            finished: true,
            total: 0,
            ..VmafModelCheckSnapshot::default()
        });
        assert!(empty.snapshot().finished && empty.snapshot().other_models.is_empty());
        assert_eq!(
            model_check_result_text(empty.snapshot().other_models.len()),
            "未检测到可用的其他 VMAF 模型"
        );
    }

    #[test]
    fn metrics_from_flags_keeps_fixed_order() {
        assert_eq!(
            metrics_from_flags([true, false, true, false]),
            vec![QualityMetric::Psnr, QualityMetric::Vmaf]
        );
        assert_eq!(metrics_from_flags([false, true, false, true]).len(), 2);
    }

    #[test]
    fn export_record_matches_3fui_fields() {
        let mut page = QualityPageState {
            reference: "/videos/ref.mkv".to_owned(),
            candidates: vec![QualityCandidateUi {
                path: "/videos/dist.mkv".to_owned(),
            }],
            model_items: vec![VmafModelItem::auto()],
            model_index: 0,
            ..QualityPageState::default()
        };
        let mut snapshot = QualityRunSnapshot {
            reference: page.reference.clone(),
            note: "AUTO 选择：V1 · 3H".to_owned(),
            ..QualityRunSnapshot::default()
        };
        let mut file = QualityFileSnapshot {
            path: "/videos/dist.mkv".to_owned(),
            state: QualityCellState::Done,
            ..QualityFileSnapshot::default()
        };
        file.cells[0] = QualityCellSnapshot {
            state: QualityCellState::Done,
            summary: Some(42.123),
            ..QualityCellSnapshot::default()
        };
        file.cells[1] = QualityCellSnapshot {
            state: QualityCellState::Done,
            summary: Some(0.987_654_3),
            ..QualityCellSnapshot::default()
        };
        file.cells[2] = QualityCellSnapshot {
            state: QualityCellState::Failed,
            error: "libvmaf 失败".to_owned(),
            ..QualityCellSnapshot::default()
        };
        snapshot.files.push(file);
        let text = export_text(&page, &snapshot, "2026-11-21 16:30:05");
        assert!(text.starts_with("ffmpegfreeui-rs 质量评测记录\n"), "{text}");
        assert!(text.contains("导出时间：2026-11-21 16:30:05"));
        assert!(text.contains("原视频：/videos/ref.mkv"));
        assert!(text.contains("当前文件列表："));
        assert!(text.contains("文件：/videos/dist.mkv"));
        assert!(text.contains("状态：完成"));
        assert!(text.contains("  PSNR：42.123"));
        assert!(text.contains("  SSIM：0.98765"), "{text}");
        assert!(text.contains("  VMAF：失败，libvmaf 失败"));
        assert!(text.contains("  XPSNR：未评测"));
        assert!(text.contains("  模型说明：AUTO 选择：V1 · 3H"));
        assert!(!text.contains("实际模型："));

        // Q-04/Q-05：导出记录抽样项目/2SE 上限/掐头去尾/去极值，以及 ±2SE 与抽样帧数。
        let mut sampled_page = page.clone();
        sampled_page.thresholds = [
            "0.1".to_owned(),
            "0.001".to_owned(),
            "0.2".to_owned(),
            "0.1".to_owned(),
        ];
        sampled_page.trim_edges = true;
        sampled_page.trim_outliers = true;
        let mut sampled_snapshot = snapshot.clone();
        sampled_snapshot.files[0].cells[1] = QualityCellSnapshot {
            state: QualityCellState::Done,
            summary: Some(0.951_234),
            error_2se: Some(0.000_8),
            sampled: true,
            processed_frames: 600,
            total_frames: 900,
            first_frame: 25,
            frame_step: 1,
            ..QualityCellSnapshot::default()
        };
        let sampled_text = export_text(&sampled_page, &sampled_snapshot, "2026-11-21 16:30:05");
        assert!(
            sampled_text.contains("抽样项目与 2SE 上限：SSIM=0.001 / VMAF=0.2 / XPSNR=0.1"),
            "{sampled_text}"
        );
        assert!(
            sampled_text.contains("掐头去尾：是；剔除最高、最低各 5%：是"),
            "{sampled_text}"
        );
        assert!(
            sampled_text.contains("  SSIM：0.9512 ± 0.0008（抽样 600/900 帧）"),
            "{sampled_text}"
        );

        // 手动模型时写实际模型(3FUI ModelValue)，AUTO 时不写。
        page.model_items = vec![
            VmafModelItem::auto(),
            build_vmaf_model_items(&["vmaf_v1.0.16_3d0h".to_owned()], false)[1].clone(),
        ];
        page.model_index = 1;
        let text = export_text(&page, &snapshot, "2026-11-21 16:30:05");
        assert!(text.contains("  实际模型：vmaf_v1.0.16_3d0h"), "{text}");
    }

    #[test]
    fn export_metric_value_uses_3fui_failure_text() {
        let failed = |error: &str| QualityCellSnapshot {
            state: QualityCellState::Failed,
            error: error.to_owned(),
            ..QualityCellSnapshot::default()
        };
        // 非 HDR：状态词 + 完整原因（3FUI `格式化指标记录`）。
        assert_eq!(
            export_metric_value(
                QualityMetric::Vmaf,
                &failed(ffmpegfreeui_rs_core::tools::quality::VMAF_NON_HDR_ERROR)
            ),
            "非HDR，HDR模型但是是非HDR源"
        );
        // 奇数边在日志/导出里仍记为「失败」。
        assert_eq!(
            export_metric_value(
                QualityMetric::Vmaf,
                &failed(ffmpegfreeui_rs_core::tools::quality::VMAF_ODD_EDGE_ERROR)
            ),
            "失败，存在奇数边，且原视频宽、高不是所有对比视频对应宽、高的整数倍"
        );
        // 普通失败与其他指标保持原文案。
        assert_eq!(
            export_metric_value(QualityMetric::Psnr, &failed("ffmpeg 退出码 1")),
            "失败，ffmpeg 退出码 1"
        );
        assert_eq!(
            export_metric_value(QualityMetric::Vmaf, &failed("")),
            "失败"
        );
    }

    #[test]
    fn vmaf_model_tooltip_matches_3fui_6_6_6() {
        // 7c6c99f 把长 tooltip 简化为「非必要选择AUTO即可」。
        assert_eq!(
            VMAF_MODEL_TOOLTIP,
            "模型按V1/V0、分辨率、观看距离、HFR、HDR、CUDA分类显示。非必要选择AUTO即可，自动选择最佳模型。"
        );
        assert!(!VMAF_MODEL_TOOLTIP.contains("仅对兼容的 v0"));
    }

    #[test]
    fn prepare_vmaf_model_returns_error_instead_of_aborting_batch() {
        // AUTO 无可用运行库模型（只剩官方 HDR 目录项）→ 模型准备失败，由调用方只废 VMAF。
        let mut page = QualityPageState::default();
        page.model_items = build_vmaf_model_items(&[], false);
        let prepared = prepare_vmaf_model(&page, 1920, 1080, 25.0, false);
        let error = prepared.error.expect("AUTO 失败应返回准备错误");
        assert!(error.starts_with("VMAF 模型准备失败："), "{error}");
        assert!(prepared.model.is_none());

        // 尺寸缺失同样归入模型准备失败。
        let mut page = sample_check_page();
        page.model_items = build_vmaf_model_items(&["vmaf_v1.0.16_3d0h".to_owned()], false);
        page.model_index = page
            .model_items
            .iter()
            .position(|item| item.is_auto)
            .expect("应有 AUTO");
        let prepared = prepare_vmaf_model(&page, 0, 0, 25.0, false);
        assert!(prepared.error.is_some());

        // 本地模型文件不存在 → 准备失败。
        let mut page = QualityPageState::default();
        page.model_items
            .push(VmafModelItem::local("/models/nonexistent.json"));
        page.model_index = page.model_items.len() - 1;
        let prepared = prepare_vmaf_model(&page, 1920, 1080, 25.0, false);
        let error = prepared.error.expect("本地模型无效应返回准备错误");
        assert!(error.contains("本地 VMAF 模型文件"), "{error}");
        assert!(prepared.model.is_some(), "失败时仍保留原选择用于说明");
    }

    #[test]
    fn vmaf_model_tooltip_renders_without_panic() {
        use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
        let state = AppState::new(
            DataPaths::from_root("/tmp/ffmpegfreeui-rs-quality-tooltip-ui-test"),
            Settings::default(),
        );
        let mut page = QualityPageState::default();
        page.candidates.push(QualityCandidateUi {
            path: "/videos/a.mkv".to_owned(),
        });
        let ctx = egui::Context::default();
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 800.0),
            )),
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            render(&state, ui, &mut page);
        });
        output.textures_delta.clear();
    }

    /// VMAF 检查结果浮动提示使用 3FUI ExFloatingTip 的中性边框/背景/文字 token，
    /// 不再使用强调色蓝框（深/浅主题均覆盖）。
    #[test]
    fn vmaf_result_tip_uses_neutral_floating_tip_tokens_not_accent() {
        fn visit(
            shape: &egui::Shape,
            theme: &theme::Theme,
            accent_frames: &mut usize,
            neutral_frames: &mut usize,
        ) {
            match shape {
                egui::Shape::Rect(rect) => {
                    if rect.stroke.width > 0.0 && rect.stroke.color == theme.accent {
                        *accent_frames += 1;
                    }
                    if rect.stroke.width > 0.0 && rect.stroke.color == theme.floating_tip_border {
                        *neutral_frames += 1;
                    }
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        visit(shape, theme, accent_frames, neutral_frames);
                    }
                }
                _ => {}
            }
        }

        for theme_choice in [theme::Theme::dark(), theme::Theme::light()] {
            let ctx = egui::Context::default();
            let mut style_theme = theme_choice;
            style_theme.animations = false;
            style_theme.apply(&ctx, 1.0);
            let mut page = QualityPageState::default();
            page.model_check_tip = Some((
                "未检测到可用的其他 VMAF 模型".to_owned(),
                crate::time::Instant::now(),
            ));
            page.model_anchor = Some(egui::Rect::from_min_size(
                egui::pos2(20.0, 20.0),
                egui::vec2(200.0, 32.0),
            ));
            let mut first = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(900.0, 600.0),
                    )),
                    ..egui::RawInput::default()
                },
                |ui| {
                    show_model_check_tip(ui, &mut page);
                },
            );
            first.textures_delta.clear();
            // Area 首帧先做布局登记，稳定帧才产出完整绘制形状。
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(900.0, 600.0),
                    )),
                    ..egui::RawInput::default()
                },
                |ui| {
                    show_model_check_tip(ui, &mut page);
                },
            );
            output.textures_delta.clear();
            let mut accent_frames = 0;
            let mut neutral_frames = 0;
            for clipped in &output.shapes {
                visit(
                    &clipped.shape,
                    &theme_choice,
                    &mut accent_frames,
                    &mut neutral_frames,
                );
            }
            assert_eq!(
                accent_frames,
                0,
                "VMAF 结果提示不得使用强调色边框（主题 {}）",
                if theme_choice.is_light() {
                    "light"
                } else {
                    "dark"
                }
            );
            assert!(
                neutral_frames >= 1,
                "VMAF 结果提示应使用 floating_tip_border 中性边框（主题 {}）",
                if theme_choice.is_light() {
                    "light"
                } else {
                    "dark"
                }
            );
        }
    }

    #[test]
    fn format_score_matches_3fui_precision() {
        // Q-05：5 位有效数字（上游 取有效位/成绩文本）；有 2SE 时 `分数 ± 误差`。
        assert_eq!(format_score(QualityMetric::Ssim, 0.987_654_3), "0.98765");
        assert_eq!(format_score(QualityMetric::Psnr, 42.123_45), "42.123");
        assert_eq!(format_score(QualityMetric::Vmaf, 100.0), "100.00");
        assert_eq!(format_score(QualityMetric::Psnr, f64::INFINITY), "∞");
        assert_eq!(format_score(QualityMetric::Psnr, f64::NAN), "失败");
        assert_eq!(
            format_score_with_error(93.401_23, Some(0.12)),
            "93.40 ± 0.12"
        );
        assert_eq!(
            format_score_with_error(0.987_654_3, Some(0.000_083_6)),
            "0.98765 ± 0.00008"
        );
        assert_eq!(format_score_with_error(93.456_78, Some(0.000_12)), "93.457");
        assert_eq!(format_score_with_error(99.999_6, None), "100.00");
        assert_eq!(format_score_with_error(f64::INFINITY, Some(0.1)), "∞");
    }

    #[test]
    fn infinite_summary_roundtrips_as_infinity_text() {
        // 完全相同的画面 PSNR/XPSNR 可得 +∞：显示/导出为 ∞，持久化 v3 用字符串保存并在
        // 恢复后仍为已完成结果（不因 JSON 非有限数字导致写盘失败）。
        assert_eq!(format_score(QualityMetric::Psnr, f64::INFINITY), "∞");
        assert_eq!(format_score_with_error(f64::INFINITY, None), "∞");
        let cell = QualityCellSnapshot {
            state: QualityCellState::Done,
            summary: Some(f64::INFINITY),
            frames: vec![(0, 100.0), (1, 100.0)],
            processed_frames: 2,
            fps: 30.0,
            start_seconds: 0.0,
            frame_step: 1,
            ..QualityCellSnapshot::default()
        };
        let snapshot = QualityRunSnapshot::default();
        let saved = cell_persist_json(QualityMetric::Psnr, &cell, 30.0, 0.0, &snapshot, 1);
        assert_eq!(saved["success"], serde_json::json!(true));
        assert_eq!(saved["summary"], serde_json::json!("Infinity"));
        let (restored, was_running) = restore_cell(&saved, QualityMetric::Psnr, 1, 30.0, 0.0);
        assert!(!was_running);
        assert_eq!(restored.state, QualityCellState::Done);
        assert_eq!(restored.summary, Some(f64::INFINITY));
        assert_eq!(export_metric_value(QualityMetric::Psnr, &restored), "∞");
        // 有限值保持数字形式（v2 兼容）。
        let finite = QualityCellSnapshot {
            state: QualityCellState::Done,
            summary: Some(42.5),
            ..QualityCellSnapshot::default()
        };
        let saved = cell_persist_json(QualityMetric::Psnr, &finite, 30.0, 0.0, &snapshot, 1);
        assert_eq!(saved["summary"], serde_json::json!(42.5));
    }

    #[test]
    fn quality_trim_bounds_validation_and_job_mapping() {
        let mut page = QualityPageState::default();
        assert_eq!(page.trim_bounds().expect("空值合法"), (None, None));
        page.head = "1".to_owned();
        page.tail = "00:02:03".to_owned();
        assert_eq!(
            page.trim_bounds().expect("合法时间"),
            (Some(1.0), Some(123.0))
        );
        page.head = "abc".to_owned();
        assert_eq!(
            page.trim_bounds().unwrap_err(),
            "片头时间戳格式无效，可填写秒数、分:秒 或 时:分:秒"
        );
        page.head = "2".to_owned();
        page.tail = "2".to_owned();
        assert_eq!(
            page.trim_bounds().unwrap_err(),
            "片尾时间戳必须晚于片头时间戳"
        );
        page.head = String::new();
        page.tail = "0".to_owned();
        assert_eq!(
            page.trim_bounds().unwrap_err(),
            "片尾时间戳必须晚于片头时间戳"
        );
        page.tail = "abc".to_owned();
        assert_eq!(
            page.trim_bounds().unwrap_err(),
            "片尾时间戳格式无效，可填写秒数、分:秒 或 时:分:秒"
        );
        page.head = "10".to_owned();
        page.tail = String::new();
        assert_eq!(page.trim_bounds().expect("仅片头"), (Some(10.0), None));

        // 进入 QualityJob：片头/片尾写入 trim.head_seconds/tail_seconds（start/duration 不再由 UI 传入）。
        let root = quality_test_root("quality-head-tail-job");
        let app = persist_test_app(&root);
        let reference = dummy_file(&root, "ref.mp4");
        let candidate = dummy_file(&root, "cand.mp4");
        let guard = install_quality_media_test_host(&QualityRunState::new());
        let snapshot = QualityRunSnapshot::default();
        let theme = crate::theme::Theme::dark();
        let mut page = QualityPageState {
            reference,
            candidates: vec![QualityCandidateUi { path: candidate }],
            head: "1".to_owned(),
            tail: "2:30".to_owned(),
            trim_edges: true,
            trim_outliers: true,
            ..QualityPageState::default()
        };
        start_quality_run(&app, &mut page, &snapshot, &theme);
        assert!(page.errors.is_empty(), "{:?}", page.errors);
        let job = page.job.clone().expect("应生成任务");
        assert_eq!(job.start, 0.0);
        assert_eq!(job.duration, None);
        assert!(job.trim.edges);
        assert!(job.trim.outliers);
        assert_eq!(job.trim.head_seconds, Some(1.0));
        assert_eq!(job.trim.tail_seconds, Some(150.0));
        assert!(job.unified);
        // 非法时间戳：不生成任务，错误进入页面提示。
        let mut invalid = QualityPageState {
            reference: dummy_file(&root, "ref2.mp4"),
            candidates: vec![QualityCandidateUi {
                path: dummy_file(&root, "cand2.mp4"),
            }],
            head: "5".to_owned(),
            tail: "3".to_owned(),
            ..QualityPageState::default()
        };
        start_quality_run(&app, &mut invalid, &snapshot, &theme);
        assert!(invalid.job.is_none());
        assert!(
            invalid
                .errors
                .iter()
                .any(|error| error.contains("片尾时间戳必须晚于片头时间戳")),
            "{:?}",
            invalid.errors
        );
        // 非法 2SE 阈值同样阻止提交并提示。
        let mut bad_threshold = QualityPageState {
            reference: dummy_file(&root, "ref3.mp4"),
            candidates: vec![QualityCandidateUi {
                path: dummy_file(&root, "cand3.mp4"),
            }],
            thresholds: [
                "0.1".to_owned(),
                "-1".to_owned(),
                "0.1".to_owned(),
                "0.1".to_owned(),
            ],
            ..QualityPageState::default()
        };
        start_quality_run(&app, &mut bad_threshold, &snapshot, &theme);
        assert!(bad_threshold.job.is_none());
        assert!(
            bad_threshold
                .errors
                .iter()
                .any(|error| error.contains("2SE 上限必须是非负数")),
            "{:?}",
            bad_threshold.errors
        );
        drop(guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn quality_options_watermarks_placeholders_and_thresholds() {
        let root = quality_test_root("quality-options-ui");
        let app = persist_test_app(&root);
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        let theme = crate::theme::Theme::dark();
        theme.apply(&ctx, 1.0);
        let has = |texts: &[(String, egui::Rect)], needle: &str| {
            texts.iter().any(|(text, _)| text == needle)
        };
        let mut page = QualityPageState::default();
        let mut texts = Vec::new();
        for _ in 0..2 {
            texts = render_quality_texts(&ctx, &app, &mut page, 1400.0, 1600.0, Vec::new());
        }
        assert!(has(&texts, "留空则从头评测"), "{texts:#?}");
        assert!(has(&texts, "留空则评至共同终点"), "{texts:#?}");
        // 勾选「掐头去尾」后水印切换为自动判断起终点。
        page.trim_edges = true;
        for _ in 0..2 {
            texts = render_quality_texts(&ctx, &app, &mut page, 1400.0, 1600.0, Vec::new());
        }
        assert!(has(&texts, "留空自动判断起点"), "{texts:#?}");
        assert!(has(&texts, "留空自动判断终点"), "{texts:#?}");
        assert!(!has(&texts, "留空则从头评测"));
        // 阈值水印按指标分别使用默认值 0.1 / 0.001 / 0.1 / 0.1。
        let mut blank = QualityPageState {
            thresholds: [String::new(), String::new(), String::new(), String::new()],
            ..QualityPageState::default()
        };
        let mut blank_texts = Vec::new();
        for _ in 0..2 {
            blank_texts = render_quality_texts(&ctx, &app, &mut blank, 1400.0, 1600.0, Vec::new());
        }
        let count = |needle: &str| {
            blank_texts
                .iter()
                .filter(|(text, _)| text == needle)
                .count()
        };
        assert_eq!(
            count("0.001"),
            1,
            "SSIM 阈值水印应为 0.001：{blank_texts:#?}"
        );
        assert!(
            count("0.1") >= 3,
            "PSNR/VMAF/XPSNR 阈值水印应为 0.1：{blank_texts:#?}"
        );
        // 2SE 行信息图标 tooltip 语义（2SE 两倍标准误/各指标独立/0=逐帧/去极值）已挂在控件上。
        assert!(EXTREMES_TOOLTIP.contains("两倍标准误"));
        assert!(EXTREMES_TOOLTIP.contains("各指标独立判断"));
        assert!(EXTREMES_TOOLTIP.contains("填 0 表示逐帧计分"));
        assert!(EXTREMES_TOOLTIP.contains("剔除最高、最低各 5%"));
        assert!(OPTIONS_TOOLTIP.contains("关闭（空框）"));
        assert!(OPTIONS_TOOLTIP.contains("自适应抽样（横线）"));
        assert!(OPTIONS_TOOLTIP.contains("常规评测（对勾）"));

        // 阈值框仅抽样指标可编辑；关闭/常规禁用并保留文本；0 = 该项逐帧全量；非法值报错。
        let mut page = QualityPageState::default();
        assert!(!page.threshold_editable(0), "PSNR 默认关闭");
        assert!(
            page.threshold_editable(1) && page.threshold_editable(2) && page.threshold_editable(3)
        );
        page.thresholds[0] = "0.25".to_owned();
        page.cycle_metric_mode(0);
        assert_eq!(page.metric_mode(0), QualityMetricMode::Sampled);
        assert!(page.threshold_editable(0));
        page.cycle_metric_mode(0);
        assert_eq!(page.metric_mode(0), QualityMetricMode::Full);
        assert!(!page.threshold_editable(0));
        assert_eq!(page.thresholds[0], "0.25", "禁用状态保留文本");
        assert_eq!(page.sampling_config().expect("全量项不参与抽样").psnr, 0.0);
        page.cycle_metric_mode(0);
        assert_eq!(page.metric_mode(0), QualityMetricMode::Off);
        assert!(!page.threshold_editable(0));
        assert_eq!(page.thresholds[0], "0.25");
        let mut bad = QualityPageState::default();
        bad.thresholds[1] = "-1".to_owned();
        assert!(
            bad.sampling_config()
                .unwrap_err()
                .contains("2SE 上限必须是非负数，0 表示逐帧评测")
        );
        bad.thresholds[1] = "abc".to_owned();
        assert!(bad.sampling_config().is_err());
        bad.thresholds[1] = "inf".to_owned();
        assert!(bad.sampling_config().is_err());
        bad.thresholds[1] = "0".to_owned();
        assert_eq!(bad.sampling_config().expect("0 合法").ssim, 0.0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn head_tail_config_migrates_legacy_start_duration() {
        let cases: [(&str, &str, &str, &str); 4] = [
            ("01:00", "30", "01:00", "90"),
            ("2", "", "2", ""),
            ("", "15", "", "15"),
            ("2", "abc", "2", ""),
        ];
        for (start, duration, expected_head, expected_tail) in cases {
            let root = quality_test_root(&format!("migrate-{start}-{duration}"));
            fs::write(
                root.join("QualityPage.json"),
                serde_json::json!({
                    "version": 3,
                    "reference": "/old/ref.mkv",
                    "candidates": [],
                    "start": start,
                    "duration": duration,
                    "metric_flags": [false, true, true, true],
                    "sampling_flags": [false, true, true, true],
                })
                .to_string(),
            )
            .expect("写 v3 配置");
            let app = persist_test_app(&root);
            let mut page = QualityPageState::default();
            let _ = load_persisted_page(&app, &mut page);
            assert!(!page.persist_blocked, "旧配置应兼容迁移");
            assert_eq!(
                page.head, expected_head,
                "start={start} duration={duration}"
            );
            assert_eq!(
                page.tail, expected_tail,
                "start={start} duration={duration}"
            );
            let _ = fs::remove_dir_all(&root);
        }
        // v4 配置中的 head/tail 优先，即使同时存在遗留 start/duration。
        let root = quality_test_root("migrate-v4-precedence");
        fs::write(
            root.join("QualityPage.json"),
            serde_json::json!({
                "version": 4,
                "reference": "/new/ref.mkv",
                "candidates": [],
                "head": "5",
                "tail": "9",
                "start": "1",
                "duration": "2",
            })
            .to_string(),
        )
        .expect("写 v4 配置");
        let app = persist_test_app(&root);
        let mut page = QualityPageState::default();
        let _ = load_persisted_page(&app, &mut page);
        assert!(!page.persist_blocked);
        assert_eq!(page.head, "5");
        assert_eq!(page.tail, "9");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn metric_modes_default_to_upstream_sampling_policy() {
        let mut page = QualityPageState::default();
        assert_eq!(
            page.metric_flags,
            [false, true, true, true],
            "默认与上游统一：PSNR 关闭，SSIM/VMAF/XPSNR 启用"
        );
        assert_eq!(page.sampling_flags, [false, true, true, true]);
        assert_eq!(page.metric_mode(0), QualityMetricMode::Off);
        assert_eq!(page.metric_mode(1), QualityMetricMode::Sampled);
        assert_eq!(
            page.selected_metrics(),
            vec![
                QualityMetric::Ssim,
                QualityMetric::Vmaf,
                QualityMetric::Xpsnr
            ]
        );
        assert!(page.vmaf_sampled());
        assert_eq!(page.effective_pool(), VmafPool::Mean);
        assert_eq!(page.effective_subsample(), 1);
        let sampling = page.sampling_config().expect("默认阈值可解析");
        assert_eq!(sampling.ssim, 0.001);
        assert_eq!(sampling.vmaf, 0.1);
        assert_eq!(sampling.xpsnr, 0.1);
        assert_eq!(sampling.psnr, 0.0, "关闭项不参与抽样");
        // 三态循环：关闭 → 抽样 → 全量 → 关闭。
        page.cycle_metric_mode(0);
        assert_eq!(page.metric_mode(0), QualityMetricMode::Sampled);
        page.thresholds[0] = "0.25".to_owned();
        assert_eq!(page.sampling_config().expect("PSNR 抽样").psnr, 0.25);
        page.cycle_metric_mode(0);
        assert_eq!(page.metric_mode(0), QualityMetricMode::Full);
        assert_eq!(
            page.sampling_config().expect("PSNR 全量").psnr,
            0.0,
            "常规项阈值不生效（按全量）"
        );
        page.cycle_metric_mode(0);
        assert_eq!(page.metric_mode(0), QualityMetricMode::Off);
        // 阈值 0 = 该项逐帧全量；非法阈值明确报错。
        page.cycle_metric_mode(0);
        page.thresholds[0] = "0".to_owned();
        assert_eq!(page.sampling_config().expect("阈值 0 合法").psnr, 0.0);
        page.thresholds[0] = "-1".to_owned();
        assert!(page.sampling_config().is_err());
        page.thresholds[0] = "abc".to_owned();
        assert!(page.sampling_config().is_err());
        // VMAF 锁定 mean/1 但保留上次 Pooling/SubSample，切回常规恢复。
        let mut page = QualityPageState {
            pool_index: 2,
            subsample_index: 5,
            ..QualityPageState::default()
        };
        assert_eq!(page.effective_pool(), VmafPool::Mean);
        assert_eq!(page.effective_subsample(), 1);
        page.cycle_metric_mode(2); // VMAF 抽样 → 全量
        assert!(!page.vmaf_sampled());
        assert_eq!(page.effective_pool(), VmafPool::Min);
        assert_eq!(page.effective_subsample(), 15);
        page.cycle_metric_mode(2); // 全量 → 关闭
        page.cycle_metric_mode(2); // 关闭 → 抽样
        assert!(page.vmaf_sampled());
        page.cycle_metric_mode(2); // 抽样 → 全量（恢复上次值）
        assert_eq!(page.effective_pool(), VmafPool::Min);
        assert_eq!(page.effective_subsample(), 15);
    }

    #[test]
    fn score_color_low_end_uses_theme_danger_token() {
        let dark = theme::Theme::dark();
        let values = [0.0, 100.0];
        assert_eq!(score_color(&values, 0.0, dark), dark.error);
        assert_eq!(score_color(&values, 100.0, dark), dark.running);
        // 接近最低分时从 danger token 起步（深 #CD5C5C / 浅 #B45050），不再是硬编码 (205,92,92)。
        let near_low = score_color(&values, 0.001, dark);
        assert!(
            (i32::from(near_low.r()) - i32::from(dark.danger.r())).abs() <= 2,
            "低分渐变应使用 danger token：{near_low:?} vs {:?}",
            dark.danger
        );
        let light = theme::Theme::light();
        let light_near_low = score_color(&values, 0.001, light);
        assert!(
            (i32::from(light_near_low.g()) - i32::from(light.danger.g())).abs() <= 2,
            "浅色低分渐变应使用浅色 danger token：{light_near_low:?} vs {:?}",
            light.danger
        );
    }

    #[test]
    fn model_items_align_with_3fui_display() {
        // 非 NEG 旧模型不进入主列表；官方 HDR 目录(V1)参与排序成为首个内置模型。
        let names = vec!["vmaf_v0.6.1".to_owned()];
        let items = build_vmaf_model_items(&names, false);
        assert!(items[0].is_auto);
        assert!(
            !items
                .iter()
                .any(|item| !item.is_auto && item.model.label == "vmaf_v0.6.1")
        );
        assert_eq!(items[1].display_text(), "V1 · 3H · HDR");
        let v1 = build_vmaf_model_items(&["vmaf_v1.0.16_3d0h".to_owned()], false);
        assert_eq!(v1[1].display_text(), "V1 · 3H");
    }

    #[test]
    fn renders_candidate_rows_without_panic() {
        use ffmpegfreeui_rs_core::settings::{DataPaths, Settings};
        let state = AppState::new(
            DataPaths::from_root("/tmp/ffmpegfreeui-rs-quality-ui-test"),
            Settings::default(),
        );
        let mut page = QualityPageState::default();
        page.candidates.push(QualityCandidateUi {
            path: "/videos/a.mkv".to_owned(),
        });
        page.candidates.push(QualityCandidateUi {
            path: "/videos/b.mkv".to_owned(),
        });
        page.selected_rows.insert(0);
        let ctx = egui::Context::default();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 800.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                render(&state, ui, &mut page);
            });
            output.textures_delta.clear();
        }
        assert_eq!(page.candidates.len(), 2);
    }

    #[test]
    fn run_state_lifecycle() {
        let state = QualityRunState::new();
        state.begin(
            "ref.mkv",
            &["a.mkv".to_owned()],
            &[QualityMetric::Psnr],
            "note",
        );
        let snapshot = state.snapshot();
        assert!(snapshot.running);
        assert_eq!(snapshot.files.len(), 1);
        state.begin_metric("a.mkv", QualityMetric::Psnr);
        state.finish_metric(
            "a.mkv",
            QualityMetric::Psnr,
            &QualityResult {
                summary: Some(42.0),
                frames: vec![(0, 42.0)],
                model_note: None,
                ..Default::default()
            },
        );
        state.finish(false, None);
        let snapshot = state.snapshot();
        assert!(!snapshot.running);
        assert_eq!(snapshot.files[0].cells[0].state, QualityCellState::Done);
        assert_eq!(snapshot.files[0].cells[0].summary, Some(42.0));
    }

    #[test]
    fn auto_model_row_shows_auto_label_not_placeholder_model() {
        // AUTO 项内部用默认模型作为占位，但下拉/按钮不应显示占位模型名，也不叠加 AUTO 胶囊。
        let auto = VmafModelItem::auto();
        assert_eq!(model_row_label(&auto), "AUTO");
        assert!(model_capsules(&auto).is_empty(), "AUTO 行不应显示版本胶囊");

        // 内置模型仍显示 ffmpeg 模型原名。
        let items = build_vmaf_model_items(&["vmaf_v1.0.16_3d0h".to_owned()], false);
        let builtin = items
            .iter()
            .find(|item| !item.is_auto)
            .expect("应包含内置模型");
        assert_eq!(model_row_label(builtin), "vmaf_v1.0.16_3d0h");
    }

    #[test]
    fn secondary_windows_render_headless_without_panic() {
        let ctx = egui::Context::default();
        let theme = theme::Theme::dark();
        theme.apply(&ctx, 1.0);
        // 图表窗口需要至少 2 帧的逐帧数据才会画序列。
        let snapshot = QualityRunSnapshot {
            metrics: QUALITY_METRICS.to_vec(),
            files: vec![QualityFileSnapshot {
                path: "/tmp/dist.mkv".to_owned(),
                state: QualityCellState::Done,
                fps: 30.0,
                start_seconds: 0.0,
                cells: [
                    QualityCellSnapshot {
                        state: QualityCellState::Done,
                        summary: Some(40.0),
                        frames: vec![(0, 40.0), (1, 41.0), (2, 39.5)],
                        ..QualityCellSnapshot::default()
                    },
                    QualityCellSnapshot::default(),
                    QualityCellSnapshot::default(),
                    QualityCellSnapshot::default(),
                ],
                ..QualityFileSnapshot::default()
            }],
            ..QualityRunSnapshot::default()
        };
        let mut chart_page = QualityPageState {
            show_chart: true,
            ..QualityPageState::default()
        };
        let mut overwrite_page = QualityPageState {
            pending_run: Some(PreparedQualityRun {
                job: QualityJob {
                    reference: PathBuf::from("/tmp/ref.mkv"),
                    reference_media: None,
                    candidates: Vec::new(),
                    metrics: Vec::new(),
                    model: None,
                    subsample: 1,
                    pool: VmafPool::Mean,
                    start: 0.0,
                    duration: None,
                    stats_dir: PathBuf::from("/tmp"),
                    threads: None,
                    vmaf_cuda: false,
                    sampling: Default::default(),
                    trim: Default::default(),
                    seed: None,
                    unified: false,
                },
                commands: Vec::new(),
                note: "AUTO".to_owned(),
                existing: 1,
            }),
            ..QualityPageState::default()
        };
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1440.0, 900.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |_ui| {
                render_chart_window(&ctx, &mut chart_page, &snapshot, theme);
                render_overwrite_prompt(&ctx, &mut overwrite_page, &snapshot);
            });
            output.textures_delta.clear();
        }
        assert!(chart_page.show_chart, "无输入时图表窗口应保持打开");
        assert!(
            overwrite_page.pending_run.is_some(),
            "无输入时覆盖确认应保持待确认"
        );
    }

    #[test]
    fn keyboard_move_target_steps_candidates() {
        assert_eq!(keyboard_move_target(3, 1, true), Some(0));
        assert_eq!(keyboard_move_target(3, 1, false), Some(2));
        assert_eq!(keyboard_move_target(3, 0, true), None, "首项不能再上移");
        assert_eq!(keyboard_move_target(3, 2, false), None, "末项不能再下移");
        assert_eq!(keyboard_move_target(0, 0, true), None);
        assert_eq!(keyboard_move_target(3, 9, false), None);
    }

    static QUALITY_TEST_ROOT_SEQ: AtomicU64 = AtomicU64::new(0);

    fn quality_test_root(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-quality-{tag}-{}-{}",
            std::process::id(),
            QUALITY_TEST_ROOT_SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("创建独立临时目录");
        root
    }

    fn persist_test_app(root: &Path) -> AppState {
        AppState::new(
            DataPaths::from_root(root.to_path_buf()),
            Settings::default(),
        )
    }

    fn dummy_file(root: &Path, name: &str) -> String {
        let path = root.join(name);
        fs::write(&path, b"synthetic-quality-fixture").expect("写入合成占位文件");
        path.to_string_lossy().into_owned()
    }

    fn temp_entries(root: &Path) -> Vec<String> {
        fs::read_dir(root)
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.file_name().to_string_lossy().into_owned())
                    .filter(|name| name.contains(".tmp"))
                    .collect()
            })
            .unwrap_or_default()
    }

    fn run_quality_frame(
        ctx: &egui::Context,
        app: &AppState,
        page: &mut QualityPageState,
        size: egui::Vec2,
    ) -> egui::FullOutput {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            egui::Frame::NONE
                .inner_margin(egui::Margin::same(20))
                .show(ui, |ui| {
                    ui.set_max_width(ui.available_width().min(848.0));
                    render(app, ui, page);
                });
        });
        output.textures_delta.clear();
        output
    }

    fn run_quality_frame_with_events(
        ctx: &egui::Context,
        app: &AppState,
        page: &mut QualityPageState,
        size: egui::Vec2,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
            events,
            ..egui::RawInput::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            egui::Frame::NONE
                .inner_margin(egui::Margin::same(20))
                .show(ui, |ui| {
                    ui.set_max_width(ui.available_width().min(848.0));
                    render(app, ui, page);
                });
        });
        output.textures_delta.clear();
        output
    }

    fn click_page_text(
        ctx: &egui::Context,
        app: &AppState,
        page: &mut QualityPageState,
        size: egui::Vec2,
        label: &str,
    ) -> egui::FullOutput {
        let output = run_quality_frame(ctx, app, page, size);
        let pos = collect_text_geometries(&output)
            .into_iter()
            .find(|(text, _)| text == label)
            .map(|(_, rect)| rect.center())
            .unwrap_or_else(|| panic!("缺少可点击文本「{label}」"));
        run_quality_frame_with_events(ctx, app, page, size, vec![egui::Event::PointerMoved(pos)]);
        run_quality_frame_with_events(
            ctx,
            app,
            page,
            size,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::default(),
            }],
        );
        run_quality_frame_with_events(
            ctx,
            app,
            page,
            size,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            }],
        )
    }

    fn click_page_pos(
        ctx: &egui::Context,
        app: &AppState,
        page: &mut QualityPageState,
        size: egui::Vec2,
        pos: egui::Pos2,
    ) -> egui::FullOutput {
        run_quality_frame_with_events(ctx, app, page, size, vec![egui::Event::PointerMoved(pos)]);
        run_quality_frame_with_events(
            ctx,
            app,
            page,
            size,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::default(),
            }],
        );
        run_quality_frame_with_events(
            ctx,
            app,
            page,
            size,
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::default(),
            }],
        )
    }

    struct QualityTestHost {
        run: Arc<QualityRunState>,
        probed: Arc<std::sync::Mutex<Vec<FfmpegFeature>>>,
    }

    impl ToolsHost for QualityTestHost {
        fn ffmpeg_display(&self, _feature: FfmpegFeature) -> String {
            "ffmpeg".to_owned()
        }
        fn ffprobe_display(&self, _feature: FfmpegFeature) -> String {
            "ffprobe".to_owned()
        }
        fn capabilities(&self) -> Option<FfmpegCapabilities> {
            None
        }
        fn vmaf_filter_help(&self) -> Option<String> {
            None
        }
        fn probe_media(&self, feature: FfmpegFeature, _path: &Path) -> Result<MediaInfo, String> {
            self.probed.lock().expect("记录探测功能").push(feature);
            Err("测试宿主不探测媒体".to_owned())
        }
        fn submit_queue(&self, _request: crate::pages::tools::ToolRunRequest) {}
        fn notify(&self, _level: ToolNotifyLevel, _text: String) {}
        fn quality_run_state(&self) -> Option<Arc<QualityRunState>> {
            Some(Arc::clone(&self.run))
        }
        fn submit_quality_run(
            &self,
            _job: QualityJob,
            _commands: Vec<QualityCommand>,
            _note: String,
            _preserve_existing: bool,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    struct TestHostGuard;

    impl Drop for TestHostGuard {
        fn drop(&mut self) {
            TEST_HOST.with(|slot| *slot.borrow_mut() = None);
        }
    }

    fn install_quality_test_host_with_probe(
        run: &Arc<QualityRunState>,
    ) -> (TestHostGuard, Arc<std::sync::Mutex<Vec<FfmpegFeature>>>) {
        let probed = Arc::new(std::sync::Mutex::new(Vec::new()));
        let host: Arc<dyn ToolsHost> = Arc::new(QualityTestHost {
            run: Arc::clone(run),
            probed: Arc::clone(&probed),
        });
        TEST_HOST.with(|slot| *slot.borrow_mut() = Some(host));
        (TestHostGuard, probed)
    }

    fn install_quality_test_host(run: &Arc<QualityRunState>) -> TestHostGuard {
        install_quality_test_host_with_probe(run).0
    }

    /// 会返回合成媒体信息的测试宿主（用于验证片头/片尾进入 QualityJob）。
    struct QualityMediaTestHost {
        run: Arc<QualityRunState>,
        media: MediaInfo,
    }

    impl ToolsHost for QualityMediaTestHost {
        fn ffmpeg_display(&self, _feature: FfmpegFeature) -> String {
            "ffmpeg".to_owned()
        }
        fn ffprobe_display(&self, _feature: FfmpegFeature) -> String {
            "ffprobe".to_owned()
        }
        fn capabilities(&self) -> Option<FfmpegCapabilities> {
            None
        }
        fn vmaf_filter_help(&self) -> Option<String> {
            None
        }
        fn probe_media(&self, _feature: FfmpegFeature, _path: &Path) -> Result<MediaInfo, String> {
            Ok(self.media.clone())
        }
        fn submit_queue(&self, _request: crate::pages::tools::ToolRunRequest) {}
        fn notify(&self, _level: ToolNotifyLevel, _text: String) {}
        fn quality_run_state(&self) -> Option<Arc<QualityRunState>> {
            Some(Arc::clone(&self.run))
        }
        fn submit_quality_run(
            &self,
            _job: QualityJob,
            _commands: Vec<QualityCommand>,
            _note: String,
            _preserve_existing: bool,
        ) -> Result<(), String> {
            Ok(())
        }
    }

    fn install_quality_media_test_host(run: &Arc<QualityRunState>) -> TestHostGuard {
        let mut media = MediaInfo::default();
        let mut video = ffmpegfreeui_rs_core::probe::StreamInfo::default();
        video.codec_type = "video".to_owned();
        video.width = Some(1920);
        video.height = Some(1080);
        video.pix_fmt = Some("yuv420p".to_owned());
        video.r_frame_rate = Some("25/1".to_owned());
        video.avg_frame_rate = Some("25/1".to_owned());
        video.fps = Some(25.0);
        media.streams.push(video);
        media.format.duration = Some(60.0);
        let host: Arc<dyn ToolsHost> = Arc::new(QualityMediaTestHost {
            run: Arc::clone(run),
            media,
        });
        TEST_HOST.with(|slot| *slot.borrow_mut() = Some(host));
        TestHostGuard
    }

    #[test]
    fn quality_uses_quality_feature() {
        let root = quality_test_root("quality-feature");
        let app = persist_test_app(&root);
        let reference = dummy_file(&root, "ref.mp4");
        let candidate = dummy_file(&root, "cand.mp4");
        let (guard, probed) = install_quality_test_host_with_probe(&QualityRunState::new());
        let mut page = QualityPageState {
            reference,
            candidates: vec![QualityCandidateUi { path: candidate }],
            ..QualityPageState::default()
        };
        let snapshot = QualityRunSnapshot::default();
        let theme = crate::theme::Theme::dark();
        start_quality_run(&app, &mut page, &snapshot, &theme);
        let features = probed.lock().expect("读取探测功能").clone();
        assert!(
            !features.is_empty(),
            "质量评测应调用宿主探测媒体（测试宿主记录功能）"
        );
        assert!(
            features
                .iter()
                .all(|feature| *feature == FfmpegFeature::Quality),
            "质量评测的媒体探测必须使用「质量评测」功能：{features:?}"
        );
        drop(guard);
        let _ = fs::remove_dir_all(&root);
    }

    fn collect_text_geometries(output: &egui::FullOutput) -> Vec<(String, egui::Rect)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Text(text) => {
                    let rect = text.galley.rect.translate(text.pos.to_vec2());
                    out.push((text.galley.text().to_owned(), rect));
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut out);
        }
        out
    }

    fn collect_rect_geometries(output: &egui::FullOutput) -> Vec<(egui::Rect, egui::Color32)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(egui::Rect, egui::Color32)>) {
            match shape {
                egui::Shape::Rect(rect) => out.push((rect.rect, rect.fill)),
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut out);
        }
        out
    }

    #[test]
    fn persisted_results_roundtrip_includes_frames_failures_and_models() {
        let root = quality_test_root("roundtrip");
        let app = persist_test_app(&root);
        let reference = dummy_file(&root, "ref.mkv");
        let good_path = dummy_file(&root, "good.mkv");
        let fail_path = dummy_file(&root, "fail.mkv");
        let cancel_path = dummy_file(&root, "cancel.mkv");
        let mut page = QualityPageState {
            reference: reference.clone(),
            candidates: vec![
                QualityCandidateUi {
                    path: good_path.clone(),
                },
                QualityCandidateUi {
                    path: fail_path.clone(),
                },
                QualityCandidateUi {
                    path: cancel_path.clone(),
                },
            ],
            head: "2".to_owned(),
            tail: "00:01:32".to_owned(),
            metric_flags: [true, false, true, true],
            pool_index: 1,
            subsample_index: 3,
            model_items: build_vmaf_model_items(&["vmaf_v1.0.16_3d0h".to_owned()], false),
            model_index: 1,
            local_models: vec![VmafModelItem::local("/models/custom.json")],
            chart_metric: 2,
            ..QualityPageState::default()
        };
        let mut good_cells: [QualityCellSnapshot; 4] = Default::default();
        good_cells[0] = QualityCellSnapshot {
            state: QualityCellState::Done,
            summary: Some(42.125),
            frames: vec![(0, 42.0), (2, 43.0)],
            processed_frames: 3,
            fps: 30.0,
            start_seconds: 2.5,
            frame_step: 1,
            ..QualityCellSnapshot::default()
        };
        good_cells[2] = QualityCellSnapshot {
            state: QualityCellState::Done,
            summary: Some(94.5),
            frames: vec![(0, 93.25), (5, 94.75)],
            processed_frames: 10,
            model_note: "libvmaf 3.0.0".to_owned(),
            actual_model: "vmaf_v1.0.16_3d0h".to_owned(),
            fps: 30.0,
            start_seconds: 2.5,
            frame_step: 5,
            error_2se: Some(0.12),
            sampled: true,
            total_frames: 900,
            first_frame: 25,
            ..QualityCellSnapshot::default()
        };
        good_cells[3] = QualityCellSnapshot {
            state: QualityCellState::Failed,
            error: "xpsnr 解码失败".to_owned(),
            ..QualityCellSnapshot::default()
        };
        let mut fail_cells: [QualityCellSnapshot; 4] = Default::default();
        fail_cells[0] = QualityCellSnapshot {
            state: QualityCellState::Failed,
            error: "解码失败".to_owned(),
            ..QualityCellSnapshot::default()
        };
        fail_cells[2] = QualityCellSnapshot {
            state: QualityCellState::Failed,
            error: ffmpegfreeui_rs_core::tools::quality::VMAF_NON_HDR_ERROR.to_owned(),
            ..QualityCellSnapshot::default()
        };
        let mut cancel_cells: [QualityCellSnapshot; 4] = Default::default();
        cancel_cells[0] = QualityCellSnapshot {
            state: QualityCellState::Cancelled,
            ..QualityCellSnapshot::default()
        };
        let note = "AUTO → V1 · 3H（vmaf_v1.0.16_3d0h）";
        let snapshot = QualityRunSnapshot {
            running: false,
            finished: true,
            cancelled: false,
            reference: reference.clone(),
            note: note.to_owned(),
            actual_model: "vmaf_v1.0.16_3d0h".to_owned(),
            frame_step: 5,
            metrics: vec![
                QualityMetric::Psnr,
                QualityMetric::Vmaf,
                QualityMetric::Xpsnr,
            ],
            files: vec![
                QualityFileSnapshot {
                    path: good_path.clone(),
                    state: QualityCellState::Done,
                    recent_error: "xpsnr 解码失败".to_owned(),
                    fps: 30.0,
                    start_seconds: 2.5,
                    cells: good_cells,
                },
                QualityFileSnapshot {
                    path: fail_path.clone(),
                    state: QualityCellState::Failed,
                    recent_error: "解码失败".to_owned(),
                    fps: 24.0,
                    start_seconds: 1.0,
                    cells: fail_cells,
                },
                QualityFileSnapshot {
                    path: cancel_path.clone(),
                    state: QualityCellState::Cancelled,
                    fps: 25.0,
                    start_seconds: 0.5,
                    cells: cancel_cells,
                    ..QualityFileSnapshot::default()
                },
            ],
            log: vec![
                "评测项目：PSNR, VMAF, XPSNR".to_owned(),
                "评测已取消".to_owned(),
            ],
            error: String::new(),
        };
        let save_state = QualityRunState::new();
        assert!(save_state.restore_snapshot(snapshot.clone()));
        assert!(save_persisted_page(&app, &mut page, Some(&save_state)));
        let saved_text = fs::read_to_string(persist_path(&app)).expect("读取页面状态");
        assert_eq!(saved_text, page.last_persisted);
        let doc: serde_json::Value = serde_json::from_str(&saved_text).expect("解析页面状态");
        assert_eq!(doc["version"], serde_json::json!(4));
        assert_eq!(doc["head"], serde_json::json!("2"));
        assert_eq!(doc["tail"], serde_json::json!("00:01:32"));
        assert!(doc.get("start").is_none() && doc.get("duration").is_none());
        assert_eq!(
            doc["sampling_flags"],
            serde_json::json!([false, false, true, true]),
            "未启用项的抽样标记不写入配置"
        );
        assert_eq!(
            doc["thresholds"],
            serde_json::json!(["0.1", "0.001", "0.1", "0.1"])
        );
        assert_eq!(doc["trim_edges"], serde_json::json!(false));
        assert_eq!(doc["trim_outliers"], serde_json::json!(false));
        assert_eq!(doc["evaluation"]["note"], serde_json::json!(note));
        assert_eq!(
            doc["evaluation"]["actual_model"],
            serde_json::json!("vmaf_v1.0.16_3d0h")
        );
        assert_eq!(doc["evaluation"]["frame_step"], serde_json::json!(5));
        let saved_vmaf = &doc["evaluation"]["files"][0]["results"]["VMAF"];
        assert_eq!(saved_vmaf["status"], serde_json::json!("done"));
        assert_eq!(saved_vmaf["summary"], serde_json::json!(94.5));
        assert_eq!(saved_vmaf["frames"], serde_json::json!([93.25, 94.75]));
        assert_eq!(saved_vmaf["frame_numbers"], serde_json::json!([0, 5]));
        assert_eq!(saved_vmaf["frame_step"], serde_json::json!(5));
        assert_eq!(saved_vmaf["processed_frames"], serde_json::json!(10));
        assert_eq!(saved_vmaf["fps"], serde_json::json!(30.0));
        assert_eq!(saved_vmaf["start_seconds"], serde_json::json!(2.5));
        assert_eq!(saved_vmaf["model_note"], serde_json::json!("libvmaf 3.0.0"));
        assert_eq!(saved_vmaf["error_2se"], serde_json::json!(0.12));
        assert_eq!(saved_vmaf["sampled"], serde_json::json!(true));
        assert_eq!(saved_vmaf["total_frames"], serde_json::json!(900));
        assert_eq!(saved_vmaf["first_frame"], serde_json::json!(25));
        let saved_failed = &doc["evaluation"]["files"][1]["results"]["PSNR"];
        assert_eq!(saved_failed["status"], serde_json::json!("failed"));
        assert_eq!(saved_failed["success"], serde_json::json!(false));
        assert_eq!(saved_failed["summary"], serde_json::json!(0.0));
        assert_eq!(saved_failed["error"], serde_json::json!("解码失败"));

        let reload_app = persist_test_app(&root);
        let mut reload_page = QualityPageState::default();
        let restored = load_persisted_page(&reload_app, &mut reload_page).expect("应恢复新版结果");
        assert_eq!(reload_page.reference, reference);
        assert_eq!(reload_page.head, "2");
        assert_eq!(reload_page.tail, "00:01:32");
        assert_eq!(reload_page.metric_flags, [true, false, true, true]);
        assert_eq!(reload_page.sampling_flags, [false, false, true, true]);
        assert_eq!(
            reload_page.thresholds,
            [
                "0.1".to_owned(),
                "0.001".to_owned(),
                "0.1".to_owned(),
                "0.1".to_owned()
            ]
        );
        assert!(!reload_page.trim_edges);
        assert!(!reload_page.trim_outliers);
        assert_eq!(reload_page.pool_index, 1);
        assert_eq!(reload_page.subsample_index, 3);
        assert_eq!(reload_page.chart_metric, 2);
        assert_eq!(
            reload_page
                .candidates
                .iter()
                .map(|candidate| candidate.path.as_str())
                .collect::<Vec<_>>(),
            vec![good_path.as_str(), fail_path.as_str(), cancel_path.as_str()]
        );
        assert_eq!(
            reload_page.pending_model,
            Some(("vmaf_v1.0.16_3d0h".to_owned(), false, false))
        );
        assert_eq!(
            reload_page
                .local_models
                .iter()
                .map(|item| item.model.label.as_str())
                .collect::<Vec<_>>(),
            vec!["/models/custom.json"]
        );
        assert_eq!(reload_page.model_note, note);
        assert!(restored.finished);
        assert!(!restored.cancelled);
        assert!(!restored.running);
        assert_eq!(restored.note, note);
        assert_eq!(restored.actual_model, "vmaf_v1.0.16_3d0h");
        assert_eq!(restored.frame_step, 5);
        assert!(restored.error.is_empty());
        assert_eq!(restored.log.len(), 2);
        assert_eq!(restored.files.len(), 3);
        let good = &restored.files[0];
        assert_eq!(good.path, good_path);
        assert_eq!(good.state, QualityCellState::Done);
        assert_eq!(good.recent_error, "xpsnr 解码失败");
        assert_eq!(good.fps, 30.0);
        assert_eq!(good.start_seconds, 2.5);
        assert_eq!(good.cells[0].state, QualityCellState::Done);
        assert_eq!(good.cells[0].summary, Some(42.125));
        assert_eq!(good.cells[0].frames, vec![(0, 42.0), (2, 43.0)]);
        assert_eq!(good.cells[0].processed_frames, 3);
        assert_eq!(good.cells[1].state, QualityCellState::Waiting);
        assert_eq!(good.cells[2].summary, Some(94.5));
        assert_eq!(good.cells[2].frames, vec![(0, 93.25), (5, 94.75)]);
        assert_eq!(good.cells[2].frame_step, 5);
        assert_eq!(good.cells[2].actual_model, "vmaf_v1.0.16_3d0h");
        assert_eq!(good.cells[2].model_note, "libvmaf 3.0.0");
        assert_eq!(good.cells[2].processed_frames, 10);
        assert_eq!(good.cells[2].error_2se, Some(0.12));
        assert!(good.cells[2].sampled);
        assert_eq!(good.cells[2].total_frames, 900);
        assert_eq!(good.cells[2].first_frame, 25);
        assert_eq!(good.cells[3].state, QualityCellState::Failed);
        assert_eq!(good.cells[3].summary, None);
        assert_eq!(good.cells[3].error, "xpsnr 解码失败");
        let failed = &restored.files[1];
        assert_eq!(failed.state, QualityCellState::Failed);
        assert_eq!(failed.recent_error, "解码失败");
        assert_eq!(failed.cells[0].summary, None);
        assert_eq!(failed.cells[0].error, "解码失败");
        assert_eq!(
            failed.cells[2].error,
            ffmpegfreeui_rs_core::tools::quality::VMAF_NON_HDR_ERROR
        );
        let cancelled = &restored.files[2];
        assert_eq!(cancelled.state, QualityCellState::Cancelled);
        assert_eq!(cancelled.cells[0].state, QualityCellState::Cancelled);
        assert_eq!(cancelled.cells[0].summary, None);
        let new_run = QualityRunState::new();
        assert!(new_run.restore_snapshot(restored));
        let restored_snapshot = new_run.snapshot();
        assert_eq!(restored_snapshot.files[0].cells[0].summary, Some(42.125));
        assert_eq!(
            restored_snapshot.files[0].cells[2].frames,
            vec![(0, 93.25), (5, 94.75)]
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn old_config_only_json_keeps_config_and_starts_waiting() {
        let root = quality_test_root("old-config");
        fs::write(
            root.join("QualityPage.json"),
            serde_json::json!({
                "reference": "/old/ref.mkv",
                "candidates": ["/old/a.mkv"],
                "duration": "10",
                "start": "1",
                "metric_flags": [true, false, true, false],
                "pool_index": 2,
                "subsample_index": 4,
                "model": {"label": "AUTO", "cuda": false, "local": false},
                "local_models": [],
                "chart_metric": 1
            })
            .to_string(),
        )
        .expect("写旧版仅配置 JSON");
        let app = persist_test_app(&root);
        let mut page = QualityPageState::default();
        let restored = load_persisted_page(&app, &mut page);
        assert!(restored.is_none(), "旧版无 evaluation 应保持默认未评测");
        assert_eq!(page.reference, "/old/ref.mkv");
        assert_eq!(page.candidates[0].path, "/old/a.mkv");
        // v3 旧配置迁移：start=1、duration=10 → 片头="1"、片尾="11"。
        assert_eq!(page.head, "1");
        assert_eq!(page.tail, "11");
        let migrated = persisted_config_value(&page);
        assert_eq!(migrated["head"], serde_json::json!("1"));
        assert_eq!(migrated["tail"], serde_json::json!("11"));
        assert!(migrated.get("start").is_none() && migrated.get("duration").is_none());
        assert_eq!(page.metric_flags, [true, false, true, false]);
        assert_eq!(
            page.sampling_flags,
            [false, false, false, false],
            "旧版无抽样配置：启用项按常规全量恢复"
        );
        assert_eq!(page.pool_index, 2);
        assert_eq!(page.subsample_index, 4);
        assert_eq!(page.chart_metric, 1);
        assert_eq!(page.pending_model, Some(("AUTO".to_owned(), false, false)));
        assert!(!page.persist_blocked);
        let state = QualityRunState::new();
        let snapshot = state.snapshot();
        assert!(snapshot.files.is_empty());
        assert!(!snapshot.finished);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn running_state_left_on_disk_restores_as_cancelled() {
        let root = quality_test_root("stale-running");
        let app = persist_test_app(&root);
        let candidate = dummy_file(&root, "candidate.mkv");
        let page = QualityPageState {
            reference: dummy_file(&root, "ref.mkv"),
            candidates: vec![QualityCandidateUi {
                path: candidate.clone(),
            }],
            ..QualityPageState::default()
        };
        let state = QualityRunState::new();
        state.attach_persistence(&root, persisted_config_value(&page));
        state.begin(
            &page.reference,
            std::slice::from_ref(&candidate),
            &[QualityMetric::Psnr, QualityMetric::Vmaf],
            "手动模型：vmaf_v1.0.16_3d0h",
        );
        state.begin_file(&candidate);
        state.begin_metric(&candidate, QualityMetric::Psnr);
        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(persist_path(&app)).expect("读取自动保存"))
                .expect("解析自动保存");
        assert_eq!(saved["evaluation"]["running"], serde_json::json!(true));
        assert_eq!(
            saved["evaluation"]["files"][0]["results"]["PSNR"]["status"],
            serde_json::json!("running")
        );
        let reload_app = persist_test_app(&root);
        let mut reload_page = QualityPageState::default();
        let restored = load_persisted_page(&reload_app, &mut reload_page).expect("应恢复");
        assert!(restored.finished);
        assert!(restored.cancelled);
        assert!(!restored.running);
        assert_eq!(restored.files[0].state, QualityCellState::Cancelled);
        assert_eq!(
            restored.files[0].cells[0].state,
            QualityCellState::Cancelled
        );
        assert_eq!(restored.files[0].cells[0].summary, None);
        assert_eq!(restored.actual_model, "vmaf_v1.0.16_3d0h");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_files_are_skipped_and_candidate_order_is_preserved() {
        let root = quality_test_root("missing-reorder");
        let app = persist_test_app(&root);
        let path_a = dummy_file(&root, "a.mkv");
        let path_b = dummy_file(&root, "b.mkv");
        let path_c = dummy_file(&root, "c.mkv");
        let path_d = dummy_file(&root, "d.mkv");
        let mut page = QualityPageState {
            candidates: vec![
                QualityCandidateUi {
                    path: path_b.clone(),
                },
                QualityCandidateUi {
                    path: path_c.clone(),
                },
                QualityCandidateUi {
                    path: path_a.clone(),
                },
                QualityCandidateUi {
                    path: path_d.clone(),
                },
            ],
            ..QualityPageState::default()
        };
        let make_file = |path: &str, value: f64| {
            let mut cells: [QualityCellSnapshot; 4] = Default::default();
            cells[0] = QualityCellSnapshot {
                state: QualityCellState::Done,
                summary: Some(value),
                frames: vec![(0, value)],
                ..QualityCellSnapshot::default()
            };
            QualityFileSnapshot {
                path: path.to_owned(),
                state: QualityCellState::Done,
                cells,
                ..QualityFileSnapshot::default()
            }
        };
        let snapshot = QualityRunSnapshot {
            finished: true,
            metrics: vec![QualityMetric::Psnr],
            files: vec![make_file(&path_a, 11.0), make_file(&path_b, 22.0)],
            ..QualityRunSnapshot::default()
        };
        let save_state = QualityRunState::new();
        assert!(save_state.restore_snapshot(snapshot.clone()));
        assert!(save_persisted_page(&app, &mut page, Some(&save_state)));
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(persist_path(&app)).expect("读状态"))
                .expect("解析状态");
        assert_eq!(
            doc["evaluation"]["files"]
                .as_array()
                .expect("结果列表")
                .iter()
                .map(|file| file["path"].as_str().expect("路径"))
                .collect::<Vec<_>>(),
            vec![path_b.as_str(), path_a.as_str()],
            "结果应按当前候选顺序保存"
        );
        let reload_app = persist_test_app(&root);
        let mut reload_page = QualityPageState::default();
        let restored = load_persisted_page(&reload_app, &mut reload_page).expect("应恢复");
        assert_eq!(
            reload_page
                .candidates
                .iter()
                .map(|candidate| candidate.path.as_str())
                .collect::<Vec<_>>(),
            vec![
                path_b.as_str(),
                path_c.as_str(),
                path_a.as_str(),
                path_d.as_str()
            ]
        );
        assert_eq!(restored.files.len(), 2);
        assert_eq!(restored.files[0].path, path_b);
        assert_eq!(restored.files[0].cells[0].summary, Some(22.0));
        assert_eq!(restored.files[1].path, path_a);
        assert_eq!(restored.files[1].cells[0].summary, Some(11.0));

        fs::remove_file(&path_a).expect("删除合成临时文件 a");
        let mut second_page = QualityPageState::default();
        let second = load_persisted_page(&reload_app, &mut second_page).expect("再次恢复");
        assert_eq!(
            second_page
                .candidates
                .iter()
                .map(|candidate| candidate.path.as_str())
                .collect::<Vec<_>>(),
            vec![path_b.as_str(), path_c.as_str(), path_d.as_str()]
        );
        assert_eq!(second.files.len(), 1);
        assert_eq!(second.files[0].path, path_b);
        assert_eq!(second.files[0].cells[0].summary, Some(22.0));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn corrupt_quality_file_is_preserved_and_blocks_overwrite() {
        for (index, bytes) in [
            &b"{ broken json"[..],
            &b"[]"[..],
            &[0xff, 0xfe, 0xfd][..],
            &b"{\"version\":99}"[..],
            &b"{\"version\":2,\"evaluation\":[]}"[..],
        ]
        .into_iter()
        .enumerate()
        {
            let root = quality_test_root(&format!("corrupt-{index}"));
            let path = root.join("QualityPage.json");
            fs::write(&path, bytes).expect("写损坏文件");
            let app = persist_test_app(&root);
            let mut page = QualityPageState::default();
            assert!(load_persisted_page(&app, &mut page).is_none());
            assert!(page.persist_blocked);
            assert!(page.persist_error.is_some());
            assert!(!page.errors.is_empty());
            page.reference = "changed".to_owned();
            page.tail = "30".to_owned();
            assert!(!save_persisted_page(&app, &mut page, None));
            assert_eq!(fs::read(&path).expect("读原损坏文件"), bytes);
            assert!(temp_entries(&root).is_empty());
            let error = write_quality_json_atomic(&path, "{\"version\":2}")
                .expect_err("原子写自身也必须拒绝覆盖损坏文件");
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(fs::read(&path).expect("再次读原损坏文件"), bytes);
            assert!(temp_entries(&root).is_empty());
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn page_save_is_change_only_and_leaves_no_temp_files() {
        let root = quality_test_root("change-only");
        let app = persist_test_app(&root);
        let mut page = QualityPageState::default();
        assert!(load_persisted_page(&app, &mut page).is_none());
        let path = persist_path(&app);
        let state = QualityRunState::new();
        state.attach_persistence(&root, persisted_config_value(&page));
        assert!(!save_persisted_page(&app, &mut page, Some(&state)));
        assert!(!path.exists(), "默认配置未变化时不应创建写盘");
        page.candidates.push(QualityCandidateUi {
            path: dummy_file(&root, "candidate.mkv"),
        });
        assert!(save_persisted_page(&app, &mut page, Some(&state)));
        let first = fs::read(&path).expect("读取首次保存");
        assert!(temp_entries(&root).is_empty());
        assert!(!save_persisted_page(&app, &mut page, Some(&state)));
        assert_eq!(fs::read(&path).expect("读取再次保存"), first);
        page.head = "15".to_owned();
        assert!(save_persisted_page(&app, &mut page, Some(&state)));
        let second = fs::read(&path).expect("读取更改后保存");
        assert_ne!(first, second);
        assert!(temp_entries(&root).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn atomic_rename_failure_keeps_old_file_and_cleans_temp() {
        let root = quality_test_root("atomic-rename-failure");
        let path = root.join("QualityPage.json");
        let old = "{\"version\":2,\"reference\":\"old\"}";
        fs::write(&path, old).expect("写旧状态文件");
        let error = write_quality_json_atomic_with_rename(
            &path,
            "{\"version\":2,\"reference\":\"new\"}",
            |_temp, _target| Err(io::Error::other("simulated rename failure")),
        )
        .expect_err("改名失败应返回错误");
        assert_eq!(error.to_string(), "simulated rename failure");
        assert_eq!(
            fs::read_to_string(&path).expect("读取旧状态文件"),
            old,
            "改名失败时必须保留旧文件"
        );
        assert!(temp_entries(&root).is_empty(), "失败后不得残留临时文件");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn transient_write_failure_keeps_fingerprint_dirty_and_retries_full_document() {
        let root = quality_test_root("transient-write-failure");
        let app = persist_test_app(&root);
        let reference = dummy_file(&root, "ref.mkv");
        let candidate = dummy_file(&root, "candidate.mkv");
        let mut page = QualityPageState {
            reference: reference.clone(),
            candidates: vec![QualityCandidateUi {
                path: candidate.clone(),
            }],
            ..QualityPageState::default()
        };
        let state = QualityRunState::new();
        state.attach_persistence(&root, persisted_config_value(&page));
        state.begin(
            &reference,
            std::slice::from_ref(&candidate),
            &[QualityMetric::Psnr],
            "手动模型：vmaf_v1.0.16_3d0h",
        );
        state.begin_file(&candidate);
        state.begin_metric(&candidate, QualityMetric::Psnr);
        let path = persist_path(&app);
        let before_failure = fs::read(&path).expect("读取运行中旧文件");
        TEST_FAIL_NEXT_QUALITY_WRITE.with(|flag| flag.set(true));
        state.finish_metric(
            &candidate,
            QualityMetric::Psnr,
            &QualityResult {
                summary: Some(45.5),
                frames: vec![(0, 45.0), (1, 46.0)],
                model_note: None,
                ..Default::default()
            },
        );
        assert_eq!(
            fs::read(&path).expect("瞬时失败后旧文件"),
            before_failure,
            "瞬时失败不得破坏旧文件"
        );
        assert_eq!(state.snapshot().files[0].cells[0].summary, Some(45.5));
        assert!(save_persisted_page(&app, &mut page, Some(&state)));
        let recovered_text = fs::read_to_string(&path).expect("读取重试成功文档");
        let recovered: serde_json::Value =
            serde_json::from_str(&recovered_text).expect("解析重试成功文档");
        assert_eq!(
            recovered["evaluation"]["files"][0]["results"]["PSNR"]["status"],
            serde_json::json!("done")
        );
        assert_eq!(
            recovered["evaluation"]["files"][0]["results"]["PSNR"]["summary"],
            serde_json::json!(45.5)
        );
        assert_eq!(
            recovered["evaluation"]["files"][0]["results"]["PSNR"]["frames"],
            serde_json::json!([45.0, 46.0])
        );
        assert_eq!(
            recovered_text,
            persisted_document_json(&persisted_config_value(&page), &state.snapshot()),
            "恢复后的文档必须与实时状态完整一致"
        );

        state.finish(false, None);
        let previous_text = fs::read_to_string(&path).expect("读取结束后文件");
        page.head = "20".to_owned();
        let previous_fingerprint = page.last_persisted.clone();
        TEST_FAIL_NEXT_QUALITY_WRITE.with(|flag| flag.set(true));
        assert!(!save_persisted_page(&app, &mut page, Some(&state)));
        assert_eq!(
            fs::read_to_string(&path).expect("配置写入失败后旧文件"),
            previous_text
        );
        assert_eq!(
            page.last_persisted, previous_fingerprint,
            "失败时不得提前更新页面指纹"
        );
        assert!(page.persist_error.is_some());
        assert!(
            save_persisted_page(&app, &mut page, Some(&state)),
            "下一次 render 机会必须重试配置写入"
        );
        let recovered_config: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).expect("读取重试配置"))
                .expect("解析重试配置");
        assert_eq!(recovered_config["head"], serde_json::json!("20"));
        assert_eq!(page.last_persisted, recovered_config.to_string());
        assert!(page.persist_error.is_none());
        assert!(temp_entries(&root).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn live_coordinator_ignores_old_frame_snapshot_and_removed_candidate_stays_gone() {
        let root = quality_test_root("live-coordinator");
        let app = persist_test_app(&root);
        let reference = dummy_file(&root, "ref.mkv");
        let path_a = dummy_file(&root, "a.mkv");
        let path_b = dummy_file(&root, "b.mkv");
        let mut page = QualityPageState {
            reference: reference.clone(),
            candidates: vec![
                QualityCandidateUi {
                    path: path_a.clone(),
                },
                QualityCandidateUi {
                    path: path_b.clone(),
                },
            ],
            ..QualityPageState::default()
        };
        let state = QualityRunState::new();
        state.attach_persistence(&root, persisted_config_value(&page));
        state.begin(
            &reference,
            &[path_a.clone(), path_b.clone()],
            &[QualityMetric::Psnr, QualityMetric::Ssim],
            "手动模型：vmaf_v1.0.16_3d0h",
        );
        state.begin_file(&path_a);
        state.begin_metric(&path_a, QualityMetric::Psnr);
        state.finish_metric(
            &path_a,
            QualityMetric::Psnr,
            &QualityResult {
                summary: Some(40.0),
                frames: vec![(0, 40.0)],
                model_note: None,
                ..Default::default()
            },
        );
        state.begin_metric(&path_a, QualityMetric::Ssim);
        let old_frame_snapshot = state.snapshot();
        assert_eq!(
            old_frame_snapshot.files[0].cells[1].state,
            QualityCellState::Running
        );
        state.finish_metric(
            &path_a,
            QualityMetric::Ssim,
            &QualityResult {
                summary: Some(0.95),
                frames: vec![(0, 0.95)],
                model_note: None,
                ..Default::default()
            },
        );
        state.begin_file(&path_b);
        state.begin_metric(&path_b, QualityMetric::Psnr);
        state.finish_metric(
            &path_b,
            QualityMetric::Psnr,
            &QualityResult {
                summary: Some(30.0),
                frames: vec![(0, 30.0)],
                model_note: None,
                ..Default::default()
            },
        );
        state.finish(false, None);
        let _ = save_persisted_page(&app, &mut page, Some(&state));
        let document: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(persist_path(&app)).expect("读取保存"))
                .expect("解析保存");
        let files = document["evaluation"]["files"]
            .as_array()
            .expect("结果列表");
        assert_eq!(files.len(), 2);
        assert_eq!(files[0]["path"], serde_json::json!(path_a));
        assert_eq!(
            files[0]["results"]["SSIM"]["status"],
            serde_json::json!("done")
        );
        assert_eq!(
            files[0]["results"]["SSIM"]["summary"],
            serde_json::json!(0.95)
        );
        assert_eq!(files[1]["path"], serde_json::json!(path_b));
        assert_eq!(
            files[1]["results"]["PSNR"]["summary"],
            serde_json::json!(30.0)
        );
        assert_eq!(document["evaluation"]["finished"], serde_json::json!(true));

        page.candidates.retain(|candidate| candidate.path != path_b);
        state.remove_file(&path_b);
        let after_remove = fs::read_to_string(persist_path(&app)).expect("读取移除后自动保存");
        assert!(
            !after_remove.contains(&path_b),
            "状态迁移自动保存也不得让已移除候选回魂：{after_remove}"
        );
        let _ = save_persisted_page(&app, &mut page, Some(&state));
        let final_document: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(persist_path(&app)).expect("读取最终保存"))
                .expect("解析最终保存");
        assert_eq!(
            final_document["candidates"],
            serde_json::json!([path_a.clone()])
        );
        assert_eq!(
            final_document["evaluation"]["files"]
                .as_array()
                .expect("结果列表")
                .len(),
            1
        );
        assert_eq!(old_frame_snapshot.files.len(), 2);
        let mut reload_page = QualityPageState::default();
        let restored = load_persisted_page(&app, &mut reload_page).expect("重启恢复");
        assert_eq!(
            reload_page
                .candidates
                .iter()
                .map(|candidate| candidate.path.as_str())
                .collect::<Vec<_>>(),
            vec![path_a.as_str()]
        );
        assert_eq!(restored.files.len(), 1);
        assert_eq!(restored.files[0].path, path_a);

        // 即使旧版/异常文档在结果数组里多出一条已被移出候选列表的文件，也不能借恢复回魂。
        let mut stray = final_document;
        let mut stray_entry = stray["evaluation"]["files"][0].clone();
        stray_entry["path"] = serde_json::json!(path_b);
        stray["evaluation"]["files"]
            .as_array_mut()
            .expect("结果列表")
            .push(stray_entry);
        fs::write(persist_path(&app), stray.to_string()).expect("写入带旧结果的异常文档");
        let mut stray_page = QualityPageState::default();
        let stray_restored = load_persisted_page(&app, &mut stray_page).expect("恢复异常文档");
        assert_eq!(
            stray_page
                .candidates
                .iter()
                .map(|candidate| candidate.path.as_str())
                .collect::<Vec<_>>(),
            vec![path_a.as_str()]
        );
        assert_eq!(stray_restored.files.len(), 1);
        assert_eq!(stray_restored.files[0].path, path_a);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn concurrent_backend_and_ui_saves_converge_to_live_snapshot() {
        let root = quality_test_root("concurrent-saves");
        let app = persist_test_app(&root);
        let reference = dummy_file(&root, "ref.mkv");
        let path_a = dummy_file(&root, "a.mkv");
        let path_b = dummy_file(&root, "b.mkv");
        let mut page = QualityPageState {
            reference: reference.clone(),
            candidates: vec![
                QualityCandidateUi {
                    path: path_a.clone(),
                },
                QualityCandidateUi {
                    path: path_b.clone(),
                },
            ],
            ..QualityPageState::default()
        };
        let state = QualityRunState::new();
        state.attach_persistence(&root, persisted_config_value(&page));
        let barrier = Arc::new(std::sync::Barrier::new(2));
        let background_state = Arc::clone(&state);
        let background_barrier = Arc::clone(&barrier);
        let background_reference = reference.clone();
        let background_a = path_a.clone();
        let background_b = path_b.clone();
        std::thread::scope(|scope| {
            scope.spawn(move || {
                background_barrier.wait();
                for round in 0..8u32 {
                    background_state.begin(
                        &background_reference,
                        &[background_a.clone(), background_b.clone()],
                        &[QualityMetric::Psnr, QualityMetric::Ssim],
                        "手动模型：vmaf_v1.0.16_3d0h",
                    );
                    background_state.begin_file(&background_a);
                    background_state.begin_metric(&background_a, QualityMetric::Psnr);
                    background_state.finish_metric(
                        &background_a,
                        QualityMetric::Psnr,
                        &QualityResult {
                            summary: Some(40.0 + f64::from(round)),
                            frames: vec![(0, 40.0), (1, 41.0)],
                            model_note: None,
                            ..Default::default()
                        },
                    );
                    background_state.begin_metric(&background_a, QualityMetric::Ssim);
                    background_state.finish_metric(
                        &background_a,
                        QualityMetric::Ssim,
                        &QualityResult {
                            summary: Some(0.96),
                            frames: vec![(0, 0.96)],
                            model_note: None,
                            ..Default::default()
                        },
                    );
                    background_state.finish_file(&background_a);
                    background_state.begin_file(&background_b);
                    background_state.begin_metric(&background_b, QualityMetric::Psnr);
                    background_state.finish_metric(
                        &background_b,
                        QualityMetric::Psnr,
                        &QualityResult {
                            summary: Some(30.0 + f64::from(round)),
                            frames: vec![(0, 30.0)],
                            model_note: None,
                            ..Default::default()
                        },
                    );
                    background_state.finish_file(&background_b);
                    background_state.finish(false, None);
                }
            });
            barrier.wait();
            for _ in 0..160 {
                let _ = save_persisted_page(&app, &mut page, Some(&state));
                std::thread::yield_now();
            }
        });
        let live = state.snapshot();
        assert!(live.finished);
        assert!(!live.running);
        assert_eq!(live.files[0].cells[0].summary, Some(47.0));
        assert_eq!(live.files[1].cells[0].summary, Some(37.0));
        let disk = fs::read_to_string(persist_path(&app)).expect("读取并发后文件");
        assert_eq!(
            disk,
            persisted_document_json(&persisted_config_value(&page), &live),
            "并发保存结束后磁盘必须等于协调器内的最新实时状态"
        );
        let doc: serde_json::Value = serde_json::from_str(&disk).expect("解析并发后文件");
        assert_eq!(
            doc["evaluation"]["files"][0]["results"]["PSNR"]["summary"],
            serde_json::json!(47.0)
        );
        assert!(temp_entries(&root).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn restore_snapshot_refuses_running_state_during_first_page_load() {
        let root = quality_test_root("restore-running");
        let app = persist_test_app(&root);
        let reference = dummy_file(&root, "live-ref.mkv");
        let candidate = dummy_file(&root, "live.mkv");
        let page = QualityPageState {
            reference: reference.clone(),
            candidates: vec![QualityCandidateUi {
                path: candidate.clone(),
            }],
            ..QualityPageState::default()
        };
        let state = QualityRunState::new();
        state.attach_persistence(&root, persisted_config_value(&page));
        state.begin(
            &reference,
            std::slice::from_ref(&candidate),
            &[QualityMetric::Psnr],
            "手动模型：vmaf_v1.0.16_3d0h",
        );
        state.begin_file(&candidate);
        state.begin_metric(&candidate, QualityMetric::Psnr);
        state.finish_metric(
            &candidate,
            QualityMetric::Psnr,
            &QualityResult {
                summary: Some(55.0),
                frames: vec![(0, 54.0), (1, 55.0)],
                model_note: None,
                ..Default::default()
            },
        );
        let live_before = state.snapshot();
        assert!(live_before.running);
        assert!(!state.restore_snapshot(QualityRunSnapshot {
            finished: true,
            reference: "stale-ref.mkv".to_owned(),
            note: "stale".to_owned(),
            ..QualityRunSnapshot::default()
        }));
        let live_after_reject = state.snapshot();
        assert!(live_after_reject.running);
        assert_eq!(live_after_reject.reference, reference);
        assert_eq!(live_after_reject.files[0].cells[0].summary, Some(55.0));

        let before_render: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(persist_path(&app)).expect("读取运行中文件"))
                .expect("解析运行中文件");
        assert_eq!(
            before_render["evaluation"]["running"],
            serde_json::json!(true)
        );
        let _guard = install_quality_test_host(&state);
        let ctx = egui::Context::default();
        theme::Theme::dark().apply(&ctx, 1.0);
        let mut first_load_page = QualityPageState::default();
        let _ = run_quality_frame(&ctx, &app, &mut first_load_page, egui::vec2(1200.0, 700.0));
        let live_after_load = state.snapshot();
        assert!(
            live_after_load.running,
            "首次加载旧页面状态不得吞掉正在运行的宿主状态"
        );
        assert!(!live_after_load.cancelled);
        assert_eq!(live_after_load.reference, reference);
        assert_eq!(live_after_load.files.len(), 1);
        assert_eq!(live_after_load.files[0].cells[0].summary, Some(55.0));
        let after_render: serde_json::Value = serde_json::from_str(
            &fs::read_to_string(persist_path(&app)).expect("读取首次加载后文件"),
        )
        .expect("解析首次加载后文件");
        assert_eq!(
            after_render["evaluation"]["running"],
            serde_json::json!(true)
        );
        assert_eq!(
            after_render["evaluation"]["files"][0]["results"]["PSNR"]["summary"],
            serde_json::json!(55.0)
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn vmaf_single_frame_keeps_startup_subsample_step_after_config_change_and_restart() {
        let root = quality_test_root("vmaf-step");
        let app = persist_test_app(&root);
        let reference = dummy_file(&root, "ref.mkv");
        let candidate = dummy_file(&root, "single-frame.mkv");
        let mut page = QualityPageState {
            reference: reference.clone(),
            candidates: vec![QualityCandidateUi {
                path: candidate.clone(),
            }],
            subsample_index: 3, // SUBSAMPLE_OPTIONS[3] == "5"
            ..QualityPageState::default()
        };
        let state = QualityRunState::new();
        state.attach_persistence(&root, persisted_config_value(&page));
        state.begin(
            &reference,
            std::slice::from_ref(&candidate),
            &[QualityMetric::Vmaf],
            "AUTO → V1 · 3H（vmaf_v1.0.16_3d0h）",
        );
        let started = state.snapshot();
        assert_eq!(started.frame_step, 5);
        assert_eq!(
            started.files[0].cells[metric_index(QualityMetric::Vmaf)].frame_step,
            5
        );
        state.begin_file(&candidate);
        state.begin_metric(&candidate, QualityMetric::Vmaf);
        state.finish_metric(
            &candidate,
            QualityMetric::Vmaf,
            &QualityResult {
                summary: Some(96.0),
                frames: vec![(0, 96.0)],
                model_note: Some("libvmaf 3.0.0".to_owned()),
                ..Default::default()
            },
        );
        state.finish(false, None);
        assert_eq!(state.snapshot().frame_step, 5);
        page.subsample_index = 0; // 改为 "1" 后保存，历史结果仍须保留启动时的 5
        let _ = save_persisted_page(&app, &mut page, Some(&state));
        let doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(persist_path(&app)).expect("读取步长文档"))
                .expect("解析步长文档");
        assert_eq!(doc["subsample_index"], serde_json::json!(0));
        assert_eq!(doc["evaluation"]["frame_step"], serde_json::json!(5));
        let saved_vmaf = &doc["evaluation"]["files"][0]["results"]["VMAF"];
        assert_eq!(saved_vmaf["frame_step"], serde_json::json!(5));
        assert_eq!(saved_vmaf["frames"], serde_json::json!([96.0]));
        assert_eq!(saved_vmaf["frame_numbers"], serde_json::json!([0]));

        let mut reload_page = QualityPageState::default();
        let restored = load_persisted_page(&app, &mut reload_page).expect("重启恢复单帧 VMAF");
        assert_eq!(reload_page.subsample_index, 0);
        assert_eq!(restored.frame_step, 5);
        let cell = &restored.files[0].cells[metric_index(QualityMetric::Vmaf)];
        assert_eq!(cell.frame_step, 5);
        assert_eq!(cell.frames, vec![(0, 96.0)]);
        assert_eq!(cell.summary, Some(96.0));

        // 兼容旧版保存的 v2 文档：evaluation 无顶层 frame_step，但指标 cell 已有 frame_step。
        let mut legacy = doc;
        legacy["evaluation"]
            .as_object_mut()
            .expect("evaluation 对象")
            .remove("frame_step");
        fs::write(persist_path(&app), legacy.to_string()).expect("写兼容旧 v2 文档");
        let mut legacy_page = QualityPageState::default();
        let legacy_restored =
            load_persisted_page(&app, &mut legacy_page).expect("兼容旧 v2 文档恢复");
        assert_eq!(legacy_restored.frame_step, 5);
        assert_eq!(
            legacy_restored.files[0].cells[metric_index(QualityMetric::Vmaf)].frame_step,
            5
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn run_state_autosaves_on_completion_but_not_on_frame_progress() {
        let root = quality_test_root("autosave");
        let app = persist_test_app(&root);
        let candidate = dummy_file(&root, "candidate.mkv");
        let mut page = QualityPageState {
            reference: dummy_file(&root, "ref.mkv"),
            candidates: vec![QualityCandidateUi {
                path: candidate.clone(),
            }],
            ..QualityPageState::default()
        };
        assert!(load_persisted_page(&app, &mut page).is_none());
        let state = QualityRunState::new();
        state.attach_persistence(&root, persisted_config_value(&page));
        state.begin(
            &page.reference,
            std::slice::from_ref(&candidate),
            &[QualityMetric::Psnr],
            "手动模型：vmaf_v1.0.16_3d0h",
        );
        state.begin_file(&candidate);
        state.begin_metric(&candidate, QualityMetric::Psnr);
        let running_bytes = fs::read(persist_path(&app)).expect("读取运行中保存");
        for frame in 0..20 {
            state.set_processed_frames(&candidate, QualityMetric::Psnr, frame * 25);
        }
        assert_eq!(
            fs::read(persist_path(&app)).expect("读取进度更新后的保存"),
            running_bytes,
            "逐帧进度变化不应反复写盘"
        );
        state.finish_metric(
            &candidate,
            QualityMetric::Psnr,
            &QualityResult {
                summary: Some(40.5),
                frames: vec![(0, 40.0), (1, 41.0)],
                model_note: None,
                ..Default::default()
            },
        );
        let after_metric = fs::read(persist_path(&app)).expect("读取单项结果保存");
        assert_ne!(running_bytes, after_metric);
        let doc: serde_json::Value = serde_json::from_slice(&after_metric).expect("解析单项结果");
        assert_eq!(
            doc["evaluation"]["files"][0]["results"]["PSNR"]["frames"],
            serde_json::json!([40.0, 41.0])
        );
        assert_eq!(
            doc["evaluation"]["files"][0]["results"]["PSNR"]["summary"],
            serde_json::json!(40.5)
        );
        state.finish(false, None);
        let final_doc: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(persist_path(&app)).expect("读取结束保存"))
                .expect("解析结束保存");
        assert_eq!(final_doc["evaluation"]["finished"], serde_json::json!(true));
        assert_eq!(final_doc["evaluation"]["running"], serde_json::json!(false));
        assert_eq!(
            final_doc["evaluation"]["files"][0]["status"],
            serde_json::json!("done")
        );
        assert!(temp_entries(&root).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn restart_restores_table_chart_export_and_model_note() {
        let root = quality_test_root("restart-render");
        let app = persist_test_app(&root);
        let reference = dummy_file(&root, "ref.mkv");
        let good_path = dummy_file(&root, "good.mkv");
        let bad_path = dummy_file(&root, "bad.mkv");
        let mut page = QualityPageState {
            reference: reference.clone(),
            candidates: vec![
                QualityCandidateUi {
                    path: good_path.clone(),
                },
                QualityCandidateUi {
                    path: bad_path.clone(),
                },
            ],
            ..QualityPageState::default()
        };
        let note = "AUTO → V1 · 3H（vmaf_v1.0.16_3d0h）";
        let state = QualityRunState::new();
        state.begin_with_timing(
            &reference,
            &[good_path.clone(), bad_path.clone()],
            &[30.0, 24.0],
            1.25,
            &QUALITY_METRICS,
            note,
            false,
        );
        state.begin_file(&good_path);
        state.finish_metric(
            &good_path,
            QualityMetric::Psnr,
            &QualityResult {
                summary: Some(41.25),
                frames: vec![(0, 40.0), (1, 41.0), (4, 42.0)],
                model_note: None,
                ..Default::default()
            },
        );
        state.fail_metric(
            &good_path,
            QualityMetric::Vmaf,
            ffmpegfreeui_rs_core::tools::quality::VMAF_NON_HDR_ERROR,
        );
        state.finish_file(&good_path);
        state.begin_file(&bad_path);
        state.begin_metric(&bad_path, QualityMetric::Ssim);
        state.cancel_metric(&bad_path, QualityMetric::Ssim);
        state.finish_file(&bad_path);
        state.finish(true, None);
        assert!(save_persisted_page(&app, &mut page, Some(&state)));

        let restarted_app = persist_test_app(&root);
        let new_state = QualityRunState::new();
        let _guard = install_quality_test_host(&new_state);
        let mut new_page = QualityPageState {
            show_chart: true,
            ..QualityPageState::default()
        };
        let ctx = egui::Context::default();
        theme::Theme::dark().apply(&ctx, 1.0);
        let _ = run_quality_frame(
            &ctx,
            &restarted_app,
            &mut new_page,
            egui::vec2(1200.0, 700.0),
        );
        let output = run_quality_frame(
            &ctx,
            &restarted_app,
            &mut new_page,
            egui::vec2(1200.0, 700.0),
        );
        let texts = collect_texts(&output);
        let restored = new_state.snapshot();
        assert_eq!(restored.files.len(), 2);
        assert_eq!(restored.files[0].state, QualityCellState::Done);
        assert_eq!(restored.files[0].cells[0].summary, Some(41.25));
        assert_eq!(
            restored.files[0].cells[2].error,
            ffmpegfreeui_rs_core::tools::quality::VMAF_NON_HDR_ERROR
        );
        assert_eq!(
            restored.files[0].recent_error,
            ffmpegfreeui_rs_core::tools::quality::VMAF_NON_HDR_ERROR
        );
        assert_eq!(restored.files[1].state, QualityCellState::Cancelled);
        assert_eq!(restored.actual_model, "vmaf_v1.0.16_3d0h");
        assert_eq!(restored.note, note);
        assert_eq!(new_page.model_note, note);
        assert!(
            texts.iter().any(|text| text == "41.250"),
            "重启后的结果表应显示 Done 分数，实际文本：{texts:#?}"
        );
        assert!(
            texts.iter().any(|text| text == "非HDR"),
            "重启后的结果表应显示失败结果"
        );
        assert!(
            texts.iter().any(|text| text == "good.mkv（41.250）"),
            "重启后的图表应使用恢复的逐帧数据"
        );
        let exported = export_text(&new_page, &restored, "2026-12-17 13:00:00");
        assert!(exported.contains("PSNR：41.250"), "{exported}");
        assert!(
            exported.contains("VMAF：非HDR，HDR模型但是是非HDR源"),
            "{exported}"
        );
        assert!(
            exported.contains(&format!("模型说明：{note}")),
            "{exported}"
        );
        assert!(exported.contains("状态：已取消"), "{exported}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn quality_heading_and_selector_axes_align_in_dark_and_light_themes() {
        for theme in [theme::Theme::dark(), theme::Theme::light()] {
            let root = quality_test_root("layout-axes");
            let app = persist_test_app(&root);
            let state = QualityRunState::new();
            let _guard = install_quality_test_host(&state);
            let ctx = egui::Context::default();
            theme.apply(&ctx, 1.0);
            let mut page = QualityPageState {
                persist_loaded: true,
                persist_blocked: true,
                ..QualityPageState::default()
            };
            let output = run_quality_frame(&ctx, &app, &mut page, egui::vec2(1200.0, 700.0));
            let texts = collect_text_geometries(&output);
            let rects = collect_rect_geometries(&output);
            let text_rect = |needle: &str| {
                texts
                    .iter()
                    .find(|(text, _)| text == needle)
                    .map(|(_, rect)| *rect)
                    .unwrap_or_else(|| {
                        panic!("缺少文本「{needle}」：{texts:#?}");
                    })
            };
            let title = text_rect("对比文件列表");
            let description = text_rect("这里放编码之后的文件，原文件放最顶上那个文本框");
            assert!(
                (title.center().y - description.center().y).abs() <= 0.5,
                "列表标题与说明应同中心轴线：{title:?} vs {description:?}"
            );
            assert!(
                (description.left() - title.right() - 10.0).abs() <= 0.75,
                "列表标题与说明应按 inline_title 间距衔接：{title:?} vs {description:?}"
            );
            let subsample_label = text_rect("SubSample");
            let pooling_label = text_rect("Pooling");
            let combo_rect = |width: f32, label: egui::Rect| -> egui::Rect {
                rects
                    .iter()
                    .map(|(rect, _)| *rect)
                    .find(|rect| {
                        (rect.width() - width).abs() <= 0.5
                            && (rect.height() - 32.0).abs() <= 0.5
                            && rect.top() > label.bottom()
                            && rect.top() < label.bottom() + 54.0
                    })
                    .unwrap_or_else(|| {
                        panic!("未找到宽 {width} 的下拉框矩形（label={label:?}）：{rects:#?}")
                    })
            };
            let subsample_combo = combo_rect(132.0, subsample_label);
            let pooling_combo = combo_rect(150.0, pooling_label);
            assert!(
                (subsample_label.left() - subsample_combo.left()).abs() <= 0.5,
                "SubSample 标签应与对应下拉共列左轴：{subsample_label:?} vs {subsample_combo:?}"
            );
            assert!(
                (pooling_label.left() - pooling_combo.left()).abs() <= 0.5,
                "Pooling 标签应与对应下拉共列左轴：{pooling_label:?} vs {pooling_combo:?}"
            );
            let selected_text = |needle: &str, combo: egui::Rect| -> egui::Rect {
                texts
                    .iter()
                    .filter(|(text, rect)| {
                        text == needle
                            && combo.left() <= rect.left()
                            && rect.right() <= combo.right()
                            && combo.top() <= rect.top()
                            && rect.bottom() <= combo.bottom()
                    })
                    .map(|(_, rect)| *rect)
                    .next()
                    .unwrap_or_else(|| panic!("未找到下拉框 {combo:?} 内的文本「{needle}」"))
            };
            let subsample_value = selected_text("1", subsample_combo);
            let pooling_value = selected_text("mean", pooling_combo);
            assert!(
                (subsample_value.center().y - subsample_combo.center().y).abs() <= 0.75,
                "SubSample 选项文字应在下拉矩形垂直中心"
            );
            assert!(
                (pooling_value.center().y - pooling_combo.center().y).abs() <= 0.75,
                "Pooling 选项文字应在下拉矩形垂直中心"
            );
            let _ = fs::remove_dir_all(&root);
        }
    }

    #[test]
    fn live_frames_keep_running_and_survive_cancel_or_failure() {
        let state = QualityRunState::new();
        state.begin(
            "ref.mkv",
            &["a.mkv".to_owned()],
            &[QualityMetric::Psnr, QualityMetric::Vmaf],
            "AUTO",
        );
        state.begin_file("a.mkv");
        state.begin_metric("a.mkv", QualityMetric::Psnr);
        state.append_live_frames("a.mkv", QualityMetric::Psnr, &[(0, 40.0), (1, 41.0)]);
        let snapshot = state.snapshot();
        assert!(snapshot.running);
        let cell = &snapshot.files[0].cells[0];
        assert_eq!(cell.state, QualityCellState::Running);
        assert_eq!(cell.summary, None);
        assert_eq!(cell.frames, vec![(0, 40.0), (1, 41.0)]);
        assert_eq!(cell.processed_frames, 2);

        state.append_live_frames("a.mkv", QualityMetric::Psnr, &[(2, 42.0)]);
        state.append_live_frames("a.mkv", QualityMetric::Psnr, &[(1, 41.25)]);
        let snapshot = state.snapshot();
        let cell = &snapshot.files[0].cells[0];
        assert_eq!(cell.frames, vec![(0, 40.0), (1, 41.25), (2, 42.0)]);
        assert_eq!(cell.processed_frames, 3);
        assert_eq!(cell.summary, None);

        state.reset_live_metric("a.mkv", QualityMetric::Psnr);
        let snapshot = state.snapshot();
        let cell = &snapshot.files[0].cells[0];
        assert_eq!(cell.state, QualityCellState::Running);
        assert!(cell.frames.is_empty());
        assert_eq!(cell.processed_frames, 0);

        state.append_live_frames("a.mkv", QualityMetric::Psnr, &[(0, 38.0), (1, 39.0)]);
        state.request_cancel();
        state.finish(true, None);
        let snapshot = state.snapshot();
        assert!(snapshot.cancelled);
        assert!(snapshot.finished);
        let cell = &snapshot.files[0].cells[0];
        assert_eq!(cell.state, QualityCellState::Cancelled);
        assert_eq!(cell.summary, None);
        assert_eq!(cell.frames, vec![(0, 38.0), (1, 39.0)]);
        state.append_live_frames("a.mkv", QualityMetric::Psnr, &[(2, 99.0)]);
        assert_eq!(
            state.snapshot().files[0].cells[0].frames,
            vec![(0, 38.0), (1, 39.0)],
            "结束后迟到的实时更新不得再增长"
        );

        let failed = QualityRunState::new();
        failed.begin(
            "ref.mkv",
            &["a.mkv".to_owned()],
            &[QualityMetric::Ssim],
            "AUTO",
        );
        failed.begin_file("a.mkv");
        failed.begin_metric("a.mkv", QualityMetric::Ssim);
        failed.replace_live_frames(
            "a.mkv",
            QualityMetric::Ssim,
            &[(0, 0.91), (1, 0.92), (2, 0.93)],
        );
        let mid = failed.snapshot();
        assert_eq!(mid.files[0].cells[1].frames.len(), 3);
        assert_eq!(mid.files[0].cells[1].summary, None);
        failed.reset_live_metric("a.mkv", QualityMetric::Ssim);
        failed.replace_live_frames("a.mkv", QualityMetric::Ssim, &[(0, 0.95), (1, 0.96)]);
        failed.fail_metric("a.mkv", QualityMetric::Ssim, "解码失败");
        failed.finish(false, None);
        let snapshot = failed.snapshot();
        let cell = &snapshot.files[0].cells[1];
        assert_eq!(cell.state, QualityCellState::Failed);
        assert_eq!(cell.summary, None);
        assert_eq!(
            cell.frames,
            vec![(0, 0.95), (1, 0.96)],
            "失败项只保留本轮重试已读到的帧，不带入旧尝试数据"
        );
    }

    #[test]
    fn preserve_existing_resets_non_done_cells_and_prefailed_vmaf_has_no_old_curve() {
        let state = QualityRunState::new();
        state.begin(
            "ref.mkv",
            &["dist.mkv".to_owned()],
            &[QualityMetric::Psnr, QualityMetric::Vmaf],
            "AUTO",
        );
        state.begin_file("dist.mkv");
        state.begin_metric("dist.mkv", QualityMetric::Psnr);
        state.finish_metric(
            "dist.mkv",
            QualityMetric::Psnr,
            &QualityResult {
                summary: Some(42.0),
                frames: vec![(0, 42.0), (1, 43.0)],
                model_note: None,
                ..Default::default()
            },
        );
        state.begin_metric("dist.mkv", QualityMetric::Vmaf);
        state.replace_live_frames("dist.mkv", QualityMetric::Vmaf, &[(0, 12.5), (1, 13.5)]);
        state.fail_metric("dist.mkv", QualityMetric::Vmaf, "旧尝试失败");
        state.finish(false, None);

        let ctx = egui::Context::default();
        let theme = theme::Theme::dark();
        theme.apply(&ctx, 1.0);
        let render_chart_texts = |snapshot: &QualityRunSnapshot, chart_metric: usize| {
            let mut page = QualityPageState {
                show_chart: true,
                chart_metric,
                ..QualityPageState::default()
            };
            let mut texts = Vec::new();
            for _ in 0..2 {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1440.0, 900.0),
                    )),
                    ..egui::RawInput::default()
                };
                let mut output = ctx.run_ui(input, |_ui| {
                    render_chart_window(&ctx, &mut page, snapshot, theme);
                });
                texts = collect_texts(&output);
                output.textures_delta.clear();
            }
            texts
        };
        let old = state.snapshot();
        let old_vmaf_texts = render_chart_texts(&old, 2);
        assert!(old_vmaf_texts.iter().any(|text| text == "dist.mkv"));
        assert!(
            !old_vmaf_texts.iter().any(|text| text == "暂无帧级数据"),
            "旧 Failed VMAF 帧在修复前会被图表当作曲线画出"
        );

        state.begin_with_timing(
            "ref.mkv",
            &["dist.mkv".to_owned()],
            &[30.0],
            0.0,
            &[QualityMetric::Psnr, QualityMetric::Vmaf],
            "AUTO",
            true,
        );
        let snapshot = state.snapshot();
        let psnr = &snapshot.files[0].cells[0];
        assert_eq!(psnr.state, QualityCellState::Done, "Done 成绩必须保留");
        assert_eq!(psnr.summary, Some(42.0));
        assert_eq!(psnr.frames, vec![(0, 42.0), (1, 43.0)]);
        let vmaf = &snapshot.files[0].cells[2];
        assert_eq!(vmaf.state, QualityCellState::Waiting);
        assert_eq!(vmaf.summary, None);
        assert!(vmaf.frames.is_empty(), "不覆盖重跑开始时应清空非 Done 旧帧");
        assert_eq!(vmaf.processed_frames, 0);
        assert!(vmaf.error.is_empty());
        assert!(vmaf.model_note.is_empty());
        assert!(vmaf.actual_model.is_empty());
        let waiting_vmaf_texts = render_chart_texts(&snapshot, 2);
        assert!(
            waiting_vmaf_texts.iter().any(|text| text == "暂无帧级数据"),
            "清空后图表不应再画旧 VMAF 曲线：{waiting_vmaf_texts:#?}"
        );
        assert!(!waiting_vmaf_texts.iter().any(|text| text == "dist.mkv"));
        let kept_vmaf_texts = render_chart_texts(&snapshot, 0);
        assert!(
            kept_vmaf_texts
                .iter()
                .any(|text| text == "dist.mkv（42.000）"),
            "Done 的 PSNR 曲线仍应显示"
        );

        // 模拟不覆盖重跑中命中 VMAF 预失败：旧帧在 begin_metric/预失败 reset 后不得复活。
        state.begin_file("dist.mkv");
        state.begin_metric("dist.mkv", QualityMetric::Vmaf);
        state.reset_live_metric("dist.mkv", QualityMetric::Vmaf);
        state.fail_metric("dist.mkv", QualityMetric::Vmaf, "VMAF 预失败原因");
        state.finish_file("dist.mkv");
        state.finish(false, None);
        let snapshot = state.snapshot();
        let vmaf = &snapshot.files[0].cells[2];
        assert_eq!(vmaf.state, QualityCellState::Failed);
        assert_eq!(vmaf.summary, None);
        assert!(vmaf.frames.is_empty(), "预失败 VMAF 不应残留旧帧");
        assert_eq!(vmaf.processed_frames, 0);
        assert_eq!(vmaf.error, "VMAF 预失败原因");
        assert_eq!(snapshot.files[0].cells[0].state, QualityCellState::Done);
        assert_eq!(snapshot.files[0].cells[0].summary, Some(42.0));
        let prefailed_vmaf_texts = render_chart_texts(&snapshot, 2);
        assert!(
            prefailed_vmaf_texts
                .iter()
                .any(|text| text == "暂无帧级数据")
        );
        assert!(!prefailed_vmaf_texts.iter().any(|text| text == "dist.mkv"));
    }

    #[test]
    fn quality_submission_does_not_show_starting_caption() {
        let state = QualityRunState::new();
        let _guard = install_quality_test_host(&state);
        let mut page = QualityPageState {
            persist_loaded: true,
            persist_blocked: true,
            ..QualityPageState::default()
        };
        let prepared = PreparedQualityRun {
            job: QualityJob {
                reference: PathBuf::from("/tmp/ref.mkv"),
                reference_media: None,
                candidates: Vec::new(),
                metrics: vec![QualityMetric::Psnr],
                model: None,
                subsample: 1,
                pool: VmafPool::Mean,
                start: 0.0,
                duration: None,
                stats_dir: PathBuf::from("/tmp"),
                threads: None,
                vmaf_cuda: false,
                sampling: Default::default(),
                trim: Default::default(),
                seed: None,
                unified: false,
            },
            commands: vec![QualityCommand::prefailed(
                QualityMetric::Psnr,
                "/tmp/dist.mkv",
                "fixture",
            )],
            note: "AUTO".to_owned(),
            existing: 0,
        };
        submit_prepared_run(&mut page, prepared, false);
        assert!(
            page.status.is_empty(),
            "提交后按钮下不应出现「开始评测…」：{}",
            page.status
        );
    }

    #[test]
    fn quality_status_hides_cancelled_caption_but_keeps_failure_and_model_check() {
        let root = quality_test_root("status-copy");
        let app = persist_test_app(&root);
        let reference = dummy_file(&root, "ref.mkv");
        let candidate = dummy_file(&root, "dist.mkv");
        let state = QualityRunState::new();
        let _guard = install_quality_test_host(&state);
        let mut page = QualityPageState {
            reference: reference.clone(),
            candidates: vec![QualityCandidateUi {
                path: candidate.clone(),
            }],
            persist_loaded: true,
            persist_blocked: true,
            ..QualityPageState::default()
        };
        let ctx = egui::Context::default();
        theme::Theme::dark().apply(&ctx, 1.0);

        state.begin(
            &reference,
            std::slice::from_ref(&candidate),
            &[QualityMetric::Psnr],
            "AUTO",
        );
        state.begin_file(&candidate);
        state.begin_metric(&candidate, QualityMetric::Psnr);
        page.status = "正在取消评测…".to_owned();
        state.finish(true, None);
        let output = run_quality_frame(&ctx, &app, &mut page, egui::vec2(1200.0, 800.0));
        let texts = collect_texts(&output);
        assert!(
            page.status.is_empty(),
            "取消完成后状态应清空：{}",
            page.status
        );
        assert!(
            !texts
                .iter()
                .any(|text| text == "评测已取消" || text == "开始评测…"),
            "按钮下不应显示已删除的状态文案：{texts:#?}"
        );
        assert!(
            state.snapshot().log.iter().any(|line| line == "评测已取消"),
            "日志/导出语义仍保留取消记录"
        );

        page.status = "检查其他 VMAF 模型失败：示例错误".to_owned();
        let output = run_quality_frame(&ctx, &app, &mut page, egui::vec2(1200.0, 800.0));
        let texts = collect_texts(&output);
        assert_eq!(page.status, "检查其他 VMAF 模型失败：示例错误");
        assert!(
            texts
                .iter()
                .any(|text| text == "检查其他 VMAF 模型失败：示例错误")
        );

        state.begin(
            &reference,
            std::slice::from_ref(&candidate),
            &[QualityMetric::Psnr],
            "AUTO",
        );
        state.begin_file(&candidate);
        state.begin_metric(&candidate, QualityMetric::Psnr);
        page.status.clear();
        state.finish(false, Some("评分结果无法解析"));
        let output = run_quality_frame(&ctx, &app, &mut page, egui::vec2(1200.0, 800.0));
        let texts = collect_texts(&output);
        assert_eq!(page.status, "评测失败：评分结果无法解析");
        assert!(
            texts
                .iter()
                .any(|text| text == "评测失败：评分结果无法解析")
        );
        assert!(!texts.iter().any(|text| text == "开始评测…"));

        state.begin(
            &reference,
            std::slice::from_ref(&candidate),
            &[QualityMetric::Psnr],
            "AUTO",
        );
        state.begin_file(&candidate);
        state.begin_metric(&candidate, QualityMetric::Psnr);
        let output = run_quality_frame(&ctx, &app, &mut page, egui::vec2(1200.0, 800.0));
        let texts = collect_texts(&output);
        assert!(page.status.is_empty(), "新一轮运行中应清掉上一轮失败提示");
        assert!(
            !texts
                .iter()
                .any(|text| text == "评测失败：评分结果无法解析")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cancel_click_keeps_status_empty_from_click_frame_through_finish() {
        let root = quality_test_root("cancel-copy");
        let app = persist_test_app(&root);
        let reference = dummy_file(&root, "ref.mkv");
        let candidate = dummy_file(&root, "dist.mkv");
        let state = QualityRunState::new();
        let _guard = install_quality_test_host(&state);
        state.begin_with_timing(
            &reference,
            std::slice::from_ref(&candidate),
            &[30.0],
            0.0,
            &[QualityMetric::Psnr],
            "AUTO",
            false,
        );
        state.begin_file(&candidate);
        state.begin_metric(&candidate, QualityMetric::Psnr);
        state.append_live_frames(&candidate, QualityMetric::Psnr, &[(0, 40.0), (1, 41.0)]);
        let mut page = QualityPageState {
            reference,
            candidates: vec![QualityCandidateUi { path: candidate }],
            persist_loaded: true,
            persist_blocked: true,
            ..QualityPageState::default()
        };
        let ctx = egui::Context::default();
        theme::Theme::dark().apply(&ctx, 1.0);
        let size = egui::vec2(1200.0, 900.0);

        let clicked = click_page_text(&ctx, &app, &mut page, size, "取消评测");
        assert!(state.cancel_requested(), "点击应发出取消请求");
        assert!(
            page.status.is_empty(),
            "点击取消当帧按钮下不应写取消状态：{}",
            page.status
        );
        let texts = collect_texts(&clicked);
        assert!(
            !texts
                .iter()
                .any(|text| text == "正在取消评测…" || text == "评测已取消"),
            "点击取消当帧不应显示取消文案：{texts:#?}"
        );
        let next = run_quality_frame(&ctx, &app, &mut page, size);
        let next_texts = collect_texts(&next);
        assert!(page.status.is_empty());
        assert!(
            !next_texts
                .iter()
                .any(|text| text == "正在取消评测…" || text == "评测已取消")
        );
        state.finish(true, None);
        let finished = run_quality_frame(&ctx, &app, &mut page, size);
        let finished_texts = collect_texts(&finished);
        assert!(page.status.is_empty(), "取消完成后按钮下也应保持空");
        assert!(
            !finished_texts
                .iter()
                .any(|text| text == "正在取消评测…" || text == "评测已取消")
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn running_chart_button_opens_and_window_follows_live_snapshot() {
        let root = quality_test_root("live-chart");
        let app = persist_test_app(&root);
        let reference = dummy_file(&root, "ref.mkv");
        let candidate = dummy_file(&root, "dist.mkv");
        let state = QualityRunState::new();
        let _guard = install_quality_test_host(&state);
        state.begin_with_timing(
            &reference,
            std::slice::from_ref(&candidate),
            &[30.0],
            0.0,
            &QUALITY_METRICS,
            "AUTO",
            false,
        );
        state.begin_file(&candidate);
        state.begin_metric(&candidate, QualityMetric::Psnr);
        state.append_live_frames(
            &candidate,
            QualityMetric::Psnr,
            &[(0, 40.0), (1, 41.0), (2, 41.5)],
        );
        let mut page = QualityPageState {
            reference,
            candidates: vec![QualityCandidateUi {
                path: candidate.clone(),
            }],
            persist_loaded: true,
            persist_blocked: true,
            ..QualityPageState::default()
        };
        let ctx = egui::Context::default();
        theme::Theme::dark().apply(&ctx, 1.0);
        let size = egui::vec2(1200.0, 900.0);

        let _ = click_page_text(&ctx, &app, &mut page, size, "图表窗口");
        assert!(page.show_chart, "运行中应能点击「图表窗口」打开图表");
        let opened = run_quality_frame(&ctx, &app, &mut page, size);
        let texts = collect_texts(&opened);
        assert!(
            texts.iter().any(|text| text == "dist.mkv（实时 3 帧）"),
            "图表应绘制当前运行快照中的实时序号：{texts:#?}"
        );
        let snapshot = state.snapshot();
        assert!(snapshot.running);
        assert_eq!(snapshot.files[0].cells[0].frames.len(), 3);
        assert_eq!(snapshot.files[0].cells[0].summary, None);

        state.append_live_frames(
            &candidate,
            QualityMetric::Psnr,
            &[(3, 42.0), (4, 42.25), (5, 42.3)],
        );
        let output = run_quality_frame(&ctx, &app, &mut page, size);
        let texts = collect_texts(&output);
        assert!(
            texts.iter().any(|text| text == "dist.mkv（实时 6 帧）"),
            "已打开窗口应在后续帧读取新增逐帧数据：{texts:#?}"
        );

        click_page_text(&ctx, &app, &mut page, size, "图表窗口");
        assert!(!page.show_chart, "运行中再次点击应关闭图表窗口");
        click_page_text(&ctx, &app, &mut page, size, "图表窗口");
        assert!(page.show_chart, "运行中仍可重新打开图表窗口");

        state.finish_metric(
            &candidate,
            QualityMetric::Psnr,
            &QualityResult {
                summary: Some(41.9),
                frames: vec![
                    (0, 40.0),
                    (1, 41.0),
                    (2, 41.5),
                    (3, 42.0),
                    (4, 42.25),
                    (5, 42.3),
                ],
                model_note: None,
                ..Default::default()
            },
        );
        state.finish(false, None);
        let output = run_quality_frame(&ctx, &app, &mut page, size);
        let texts = collect_texts(&output);
        assert!(texts.iter().any(|text| text == "dist.mkv（41.900）"));
        assert!(!state.snapshot().running);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn chart_explains_vmaf_curve_will_arrive_after_process_finishes() {
        let state = QualityRunState::new();
        state.begin(
            "ref.mkv",
            &["dist.mkv".to_owned()],
            &QUALITY_METRICS,
            "AUTO",
        );
        state.begin_file("dist.mkv");
        state.begin_metric("dist.mkv", QualityMetric::Vmaf);
        let running = state.snapshot();
        let ctx = egui::Context::default();
        let theme = theme::Theme::dark();
        theme.apply(&ctx, 1.0);
        let mut page = QualityPageState {
            show_chart: true,
            chart_metric: 2,
            ..QualityPageState::default()
        };
        let mut texts = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1440.0, 900.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |_ui| {
                render_chart_window(&ctx, &mut page, &running, theme);
            });
            texts = collect_texts(&output);
            output.textures_delta.clear();
        }
        assert!(
            texts
                .iter()
                .any(|text| text.contains("VMAF 曲线在进程完成后显示")),
            "VMAF 运行中应如实提示曲线要等进程结束：{texts:#?}"
        );
        assert!(
            texts
                .iter()
                .any(|text| text.contains("PSNR / SSIM / XPSNR")),
            "应提示运行中可查看其它已实时更新的指标"
        );

        state.finish_metric(
            "dist.mkv",
            QualityMetric::Vmaf,
            &QualityResult {
                summary: Some(90.5),
                frames: vec![(0, 88.0), (1, 92.0), (2, 91.5)],
                model_note: Some("libvmaf 3.0.0".to_owned()),
                ..Default::default()
            },
        );
        state.finish(false, None);
        let finished = state.snapshot();
        let mut texts = Vec::new();
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1440.0, 900.0),
                )),
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |_ui| {
                render_chart_window(&ctx, &mut page, &finished, theme);
            });
            texts = collect_texts(&output);
            output.textures_delta.clear();
        }
        assert!(texts.iter().any(|text| text == "dist.mkv（90.500）"));
        assert!(
            !texts
                .iter()
                .any(|text| text.contains("VMAF 曲线在进程完成后显示"))
        );
    }

    #[test]
    fn result_table_blank_click_clears_selection_and_outside_or_row_click_keeps_policy() {
        let root = quality_test_root("table-blank-clear");
        let app = persist_test_app(&root);
        let state = QualityRunState::new();
        let _guard = install_quality_test_host(&state);
        let mut page = QualityPageState {
            reference: "/videos/ref.mkv".to_owned(),
            candidates: vec![
                QualityCandidateUi {
                    path: "/videos/a.mkv".to_owned(),
                },
                QualityCandidateUi {
                    path: "/videos/b.mkv".to_owned(),
                },
            ],
            persist_loaded: true,
            persist_blocked: true,
            ..QualityPageState::default()
        };
        page.selected_rows.insert(0);
        page.selected_rows.insert(1);
        let ctx = egui::Context::default();
        theme::Theme::dark().apply(&ctx, 1.0);
        let size = egui::vec2(1200.0, 900.0);
        let geometry = collect_text_geometries(&run_quality_frame(&ctx, &app, &mut page, size));
        let text_rect = |label: &str| {
            geometry
                .iter()
                .find(|(text, _)| text == label)
                .map(|(_, rect)| *rect)
                .unwrap_or_else(|| panic!("缺少文本「{label}」"))
        };
        let row_b = text_rect("b.mkv");

        click_page_text(&ctx, &app, &mut page, size, "清除记录");
        assert_eq!(
            page.selected_rows,
            BTreeSet::from([0, 1]),
            "点击按钮不得清空结果表选择"
        );
        page.selected_rows.clear();
        page.selected_rows.extend([0, 1]);

        let title = text_rect("对比文件列表");
        click_page_pos(&ctx, &app, &mut page, size, title.center());
        assert_eq!(
            page.selected_rows,
            BTreeSet::from([0, 1]),
            "点击表格外部不得清空结果表选择"
        );

        click_page_text(&ctx, &app, &mut page, size, "b.mkv");
        assert_eq!(
            page.selected_rows,
            BTreeSet::from([1]),
            "点击行仍按原有单选/多选逻辑处理"
        );
        page.selected_rows.clear();
        page.selected_rows.extend([0, 1]);

        let blank = egui::pos2(row_b.center().x, row_b.bottom() + 90.0);
        click_page_pos(&ctx, &app, &mut page, size, blank);
        assert!(
            page.selected_rows.is_empty(),
            "点击结果表体空白处应清除选择（点击点：{blank:?}，b 行：{row_b:?}）"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn result_table_side_gutter_between_highlight_card_and_table_edge_clears_selection() {
        let root = quality_test_root("table-side-gutter");
        let app = persist_test_app(&root);
        let state = QualityRunState::new();
        let _guard = install_quality_test_host(&state);
        let mut page = QualityPageState {
            reference: "/videos/ref.mkv".to_owned(),
            candidates: vec![
                QualityCandidateUi {
                    path: "/videos/a.mkv".to_owned(),
                },
                QualityCandidateUi {
                    path: "/videos/b.mkv".to_owned(),
                },
            ],
            persist_loaded: true,
            persist_blocked: true,
            ..QualityPageState::default()
        };
        page.selected_rows.insert(0);
        page.selected_rows.insert(1);
        let ctx = egui::Context::default();
        let dark = theme::Theme::dark();
        dark.apply(&ctx, 1.0);
        let size = egui::vec2(1200.0, 900.0);
        for _ in 0..3 {
            let _ = run_quality_frame(&ctx, &app, &mut page, size);
        }
        let frame = run_quality_frame(&ctx, &app, &mut page, size);
        let row_b = collect_text_geometries(&frame)
            .into_iter()
            .find(|(text, _)| text == "b.mkv")
            .map(|(_, rect)| rect)
            .expect("缺少文本「b.mkv」");
        let reserve = ctx
            .style_of(egui::Theme::Dark)
            .spacing
            .scroll
            .allocated_width();
        let cards: Vec<egui::Rect> = collect_rect_geometries(&frame)
            .into_iter()
            .filter(|(rect, fill)| {
                *fill == dark.list_surface_row_selected
                    && rect.width() > 300.0
                    && (rect.center().y - row_b.center().y).abs() < 12.0
            })
            .map(|(rect, _)| rect)
            .collect();
        assert_eq!(
            cards.len(),
            1,
            "应找到 b 行的选中高亮卡：row_b={row_b:?} cards={cards:?}"
        );
        let card = cards[0];
        // 行矩形左缘 = 高亮卡左缘 − 滚动槽 gutter；取其与高亮卡之间的侧边空白。
        let side_gutter = egui::pos2(card.left() - reserve * 0.5, card.center().y);
        assert!(
            side_gutter.x < card.left() && side_gutter.x > card.left() - reserve,
            "对照点应落在高亮卡与表左缘之间：side={side_gutter:?} card={card:?} reserve={reserve}"
        );
        click_page_pos(&ctx, &app, &mut page, size, side_gutter);
        assert!(
            page.selected_rows.is_empty(),
            "点击结果表高亮卡与表格左缘之间的侧边空白应清除选择（点击点：{side_gutter:?}，card：{card:?}，rows={:?}）",
            page.selected_rows
        );
        let _ = fs::remove_dir_all(&root);
    }

    // ---- 图表滚轮跟随 Page 目标（严格原版） ----

    use ffmpegfreeui_rs_platform::input::WheelScrollLines;

    fn quality_chart_raw(ppp: f32, events: Vec<egui::Event>) -> egui::RawInput {
        let mut raw = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(800.0, 600.0),
            )),
            events,
            ..Default::default()
        };
        raw.viewports
            .get_mut(&egui::ViewportId::ROOT)
            .expect("root viewport")
            .native_pixels_per_point = Some(ppp);
        raw
    }

    fn quality_wheel_notch(dy: f32) -> egui::Event {
        egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Line,
            delta: egui::vec2(0.0, dy),
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Wheel,
            modifiers: egui::Modifiers::NONE,
        }
    }

    fn run_quality_chart_wheel_frame(
        ctx: &egui::Context,
        policy: WheelScrollLines,
        ppp: f32,
        events: Vec<egui::Event>,
        zoom: &mut f32,
        offset: &mut f32,
        chart_theme: theme::Theme,
    ) -> Vec<egui::Event> {
        let mut raw = quality_chart_raw(ppp, events);
        crate::app::apply_wheel_raw_input(ctx, &mut raw, policy);
        let seen: Vec<egui::Event> = raw
            .events
            .iter()
            .filter(|event| matches!(event, egui::Event::MouseWheel { .. }))
            .cloned()
            .collect();
        let series: &[ChartSeries] = &[];
        let mut out = ctx.run_ui(raw, |ui| {
            widgets::page_scroll(ui, "quality-chart-wheel-page", |ui| {
                multi_line_chart(ui, series, QualityMetric::Psnr, chart_theme, zoom, offset);
            });
        });
        out.textures_delta.clear();
        seen
    }

    #[test]
    fn charts_keep_zoom_on_page_target_under_system_disabled_0() {
        let chart_theme = theme::Theme::dark();
        let ctx = egui::Context::default();
        chart_theme.apply(&ctx, 1.0);
        let pos = egui::pos2(300.0, 120.0);
        let mut zoom = 1.0_f32;
        let mut offset = 0.0_f32;
        for _ in 0..2 {
            let _ = run_quality_chart_wheel_frame(
                &ctx,
                WheelScrollLines::Unknown,
                1.0,
                vec![egui::Event::PointerMoved(pos)],
                &mut zoom,
                &mut offset,
                chart_theme,
            );
        }
        assert!((zoom - 1.0).abs() < 1e-6, "初始缩放应为 1");
        let events = run_quality_chart_wheel_frame(
            &ctx,
            WheelScrollLines::Disabled,
            1.0,
            vec![egui::Event::PointerMoved(pos), quality_wheel_notch(1.0)],
            &mut zoom,
            &mut offset,
            chart_theme,
        );
        assert_eq!(events.len(), 1, "系统 0 下 Page 目标仍应保留图表滚轮");
        match &events[0] {
            egui::Event::MouseWheel {
                unit,
                delta,
                modifiers,
                ..
            } => {
                assert_eq!(*unit, egui::MouseWheelUnit::Point);
                assert!(
                    (delta.y - 40.0).abs() < 1e-4,
                    "Page 固定 40 设备像素/ppp，实际 {}",
                    delta.y
                );
                assert_eq!(*modifiers, egui::Modifiers::NONE);
            }
            other => panic!("期望 MouseWheel，实际 {other:?}"),
        }
        assert!(
            (zoom - 1.15).abs() < 0.01,
            "系统 Disabled(0) 下图表仍应跟随 Page 目标缩放到 1.15×，实际 {zoom}"
        );
    }

    #[test]
    fn charts_zoom_once_per_notch_under_page_fixed_40_device_px() {
        let chart_theme = theme::Theme::dark();
        for ppp in [1.0_f32, 1.5, 2.0] {
            let ctx = egui::Context::default();
            chart_theme.apply(&ctx, 1.0);
            let pos = egui::pos2(300.0, 120.0);
            let mut zoom = 1.0_f32;
            let mut offset = 0.0_f32;
            for _ in 0..2 {
                let _ = run_quality_chart_wheel_frame(
                    &ctx,
                    WheelScrollLines::Page,
                    ppp,
                    vec![egui::Event::PointerMoved(pos)],
                    &mut zoom,
                    &mut offset,
                    chart_theme,
                );
            }
            let events = run_quality_chart_wheel_frame(
                &ctx,
                WheelScrollLines::Page,
                ppp,
                vec![egui::Event::PointerMoved(pos), quality_wheel_notch(1.0)],
                &mut zoom,
                &mut offset,
                chart_theme,
            );
            assert_eq!(events.len(), 1, "ppp={ppp}");
            match &events[0] {
                egui::Event::MouseWheel { unit, delta, .. } => {
                    assert_eq!(*unit, egui::MouseWheelUnit::Point, "ppp={ppp}");
                    assert!(
                        (delta.y - 40.0 / ppp).abs() < 1e-4,
                        "ppp={ppp}: Page 固定 40 设备像素应为 40/ppp 逻辑点，实际 {}",
                        delta.y
                    );
                }
                other => panic!("期望 MouseWheel，实际 {other:?}"),
            }
            assert!(
                (zoom - 1.15).abs() < 0.01,
                "ppp={ppp}: 单格应只缩放一步（1.15×），实际 {zoom}"
            );
        }
    }

    // ---- 图表数值映射/渲染断言 ----

    fn chart_series_fixture(
        frames: Vec<(u32, f64)>,
        fps: f64,
        start_seconds: f64,
    ) -> Vec<ChartSeries> {
        vec![(
            "clip.mkv".to_owned(),
            f64::NAN,
            frames,
            fps,
            start_seconds,
            false,
        )]
    }

    /// 以固定 400 逻辑像素宽度渲染图表，便于用已知矩形反推 x/y 映射。
    fn run_quality_chart_sized(
        ctx: &egui::Context,
        series: &[ChartSeries],
        metric: QualityMetric,
        chart_theme: theme::Theme,
        zoom: &mut f32,
        offset: &mut f32,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                events,
                ..egui::RawInput::default()
            },
            |ui| {
                ui.allocate_ui_with_layout(
                    egui::vec2(400.0, 500.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| multi_line_chart(ui, series, metric, chart_theme, zoom, offset),
                );
            },
        );
        output.textures_delta.clear();
        output
    }

    fn chart_background_rect(output: &egui::FullOutput, chart_theme: theme::Theme) -> egui::Rect {
        collect_rect_geometries(output)
            .into_iter()
            .find(|(rect, fill)| *fill == chart_theme.chart_bg && rect.width() > 300.0)
            .map(|(rect, _)| rect)
            .expect("应绘制图表背景矩形")
    }

    fn collect_chart_paths(output: &egui::FullOutput) -> Vec<(egui::Color32, Vec<egui::Pos2>)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(egui::Color32, Vec<egui::Pos2>)>) {
            match shape {
                egui::Shape::Path(path) => {
                    if let egui::epaint::ColorMode::Solid(color) = path.stroke.color {
                        out.push((color, path.points.clone()));
                    }
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clipped in &output.shapes {
            walk(&clipped.shape, &mut out);
        }
        out
    }

    #[test]
    fn chart_mapping_uses_real_frame_numbers_metric_ranges_and_zoom() {
        let series =
            chart_series_fixture(vec![(0, 0.2), (3, 0.9), (40, 0.4), (99, 0.7)], 25.0, 0.4);
        assert_eq!(chart_last_frame(&series), 99);
        assert_eq!(chart_total_frames(&series), 100.0);
        let chart = egui::Rect::from_min_size(egui::pos2(50.0, 20.0), egui::vec2(200.0, 100.0));
        let (from, to) = chart_view(100.0, 1.0, 0.0);
        assert_eq!((from, to), (0.0, 100.0));
        let span = chart_span(100.0, 1.0);
        assert_eq!(span, 100.0);
        // x 轴只按帧号线性映射：3 帧落在 3% 宽度，而不是采样点序号对应的 1/4 宽度。
        assert!((chart_x_of(chart, from, span, 0.0) - chart.left()).abs() < 1e-4);
        assert!((chart_x_of(chart, from, span, 3.0) - (chart.left() + 6.0)).abs() < 1e-3);
        assert!((chart_x_of(chart, from, span, 50.0) - chart.center().x).abs() < 1e-3);
        assert!((chart_x_of(chart, from, span, 99.0) - (chart.left() + 198.0)).abs() < 1e-3);
        assert!((chart_x_of(chart, from, span, 100.0) - chart.right()).abs() < 1e-3);
        // 缩放/偏移：视野按比例起点定位，越界偏移夹到 [0, max_offset]。
        assert_eq!(chart_view(100.0, 2.0, 0.5), (25.0, 75.0));
        assert_eq!(chart_view(100.0, 2.0, -3.0), (0.0, 50.0));
        assert_eq!(chart_view(100.0, 2.0, 9.0), (50.0, 100.0));
        let (from, span) = {
            let (from, to) = chart_view(100.0, 2.0, 0.5);
            (from, to - from)
        };
        assert!((chart_x_of(chart, from, span, 25.0) - chart.left()).abs() < 1e-3);
        assert!((chart_x_of(chart, from, span, 50.0) - chart.center().x).abs() < 1e-3);
        assert!((chart_x_of(chart, from, span, 75.0) - chart.right()).abs() < 1e-3);
        // y 轴量程：SSIM 固定 0..1、VMAF 固定 0..100，PSNR 按有限数据 floor/ceil。
        assert_eq!(chart_y_range(&series, QualityMetric::Ssim), (0.0, 1.0));
        assert_eq!(chart_y_range(&series, QualityMetric::Vmaf), (0.0, 100.0));
        let psnr_series = chart_series_fixture(vec![(0, 30.2), (1, 37.8)], 25.0, 0.0);
        assert_eq!(
            chart_y_range(&psnr_series, QualityMetric::Psnr),
            (30.0, 38.0)
        );
        let no_frames = chart_series_fixture(Vec::new(), 25.0, 0.0);
        assert_eq!(chart_y_range(&no_frames, QualityMetric::Psnr), (0.0, 100.0));
        // y 映射：低分在底、高分在顶；越界值夹在绘图区内。
        assert!((chart_y_of(chart, (0.0, 1.0), 0.0) - chart.bottom()).abs() < 1e-3);
        assert!((chart_y_of(chart, (0.0, 1.0), 1.0) - chart.top()).abs() < 1e-3);
        assert!((chart_y_of(chart, (0.0, 1.0), 0.5) - chart.center().y).abs() < 1e-3);
        assert!((chart_y_of(chart, (30.0, 38.0), 34.0) - chart.center().y).abs() < 1e-3);
        assert!((chart_y_of(chart, (0.0, 1.0), 5.0) - chart.top()).abs() < 1e-3);
        assert!((chart_y_of(chart, (0.0, 1.0), -5.0) - chart.bottom()).abs() < 1e-3);
        // 悬浮读数里的时间同样由真实帧号/帧率/起始秒换算（稀疏帧 3 与 99）。
        assert_eq!(frame_timestamp(3, 25.0, 0.4), "00:00:00.520");
        assert_eq!(frame_timestamp(99, 25.0, 0.4), "00:00:04.360");
    }

    #[test]
    fn chart_draws_sparse_scoring_frames_at_numeric_positions() {
        let chart_theme = theme::Theme::dark();
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        chart_theme.apply(&ctx, 1.0);
        let series =
            chart_series_fixture(vec![(0, 0.2), (3, 0.9), (40, 0.4), (99, 0.7)], 25.0, 0.4);
        let mut zoom = 1.0_f32;
        let mut offset = 0.0_f32;
        // 首帧完成布局，第二帧输出稳定形状。
        let _ = run_quality_chart_sized(
            &ctx,
            &series,
            QualityMetric::Ssim,
            chart_theme,
            &mut zoom,
            &mut offset,
            Vec::new(),
        );
        let output = run_quality_chart_sized(
            &ctx,
            &series,
            QualityMetric::Ssim,
            chart_theme,
            &mut zoom,
            &mut offset,
            Vec::new(),
        );
        let chart = chart_background_rect(&output, chart_theme).shrink2(egui::vec2(56.0, 24.0));
        let y_range = chart_y_range(&series, QualityMetric::Ssim);
        assert_eq!(y_range, (0.0, 1.0));
        let (from, to) = chart_view(chart_total_frames(&series), zoom, offset);
        let span = to - from;
        let expected: Vec<egui::Pos2> = series[0]
            .2
            .iter()
            .map(|(frame, value)| {
                egui::pos2(
                    chart_x_of(chart, from, span, f64::from(*frame)),
                    chart_y_of(chart, y_range, *value),
                )
            })
            .collect();
        let paths = collect_chart_paths(&output);
        let (_, line) = paths
            .iter()
            .find(|(color, points)| {
                *color == chart_theme.chart_series()[0] && points.len() == expected.len()
            })
            .unwrap_or_else(|| panic!("缺少 4 点折线：{paths:?}"));
        for (index, (actual, expected_point)) in line.iter().zip(expected.iter()).enumerate() {
            assert!(
                (actual.x - expected_point.x).abs() < 0.01,
                "第 {index} 点 x 应为 {:?}（按帧号映射），实际 {:?}",
                expected_point.x,
                actual.x
            );
            assert!(
                (actual.y - expected_point.y).abs() < 0.01,
                "第 {index} 点 y 应为 {:?}（按 0..1 分数映射），实际 {:?}",
                expected_point.y,
                actual.y
            );
        }
        // 稀疏帧 3 必须位于 3% 宽度处，而不是采样点序号次席的 25%。
        assert!(
            (line[1].x - (chart.left() + 0.03 * chart.width())).abs() < 0.01,
            "稀疏帧应按真实帧号定位，而非采样点序号：{:?}",
            line[1].x
        );
        let texts = collect_text_geometries(&output);
        let find_text = |needle: &str| -> egui::Rect {
            texts
                .iter()
                .find(|(text, _)| text == needle)
                .map(|(_, rect)| *rect)
                .unwrap_or_else(|| panic!("缺少图表文本「{needle}」：{texts:?}"))
        };
        for (value, label) in [
            (0.0, "0.00"),
            (0.25, "0.25"),
            (0.5, "0.50"),
            (0.75, "0.75"),
            (1.0, "1.00"),
        ] {
            let rect = find_text(label);
            let expected_y = chart_y_of(chart, y_range, value);
            assert!(
                (rect.center().y - expected_y).abs() <= 1.0,
                "刻度「{label}」应位于 y={expected_y}，实际 {:?}",
                rect.center().y
            );
        }
        // x 轴两端标签使用真实帧号范围（0 与 max_frame + 1 = 100），紧贴绘图区左右。
        let left = find_text("第 0 帧");
        let right = find_text("第 100 帧");
        assert!((left.left() - chart.left()).abs() <= 1.0, "{left:?}");
        assert!((right.right() - chart.right()).abs() <= 1.0, "{right:?}");
        assert!(left.top() >= chart.bottom(), "{left:?}");
        assert!(right.top() >= chart.bottom(), "{right:?}");
    }

    #[test]
    fn chart_zoom_offset_filters_frames_and_maps_psnr_range() {
        let chart_theme = theme::Theme::dark();
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        chart_theme.apply(&ctx, 1.0);
        let series = chart_series_fixture(
            vec![(0, 30.2), (10, 34.5), (37, 37.8), (60, 32.5), (99, 31.0)],
            25.0,
            0.0,
        );
        let mut zoom = 2.0_f32;
        let mut offset = 0.4_f32;
        let _ = run_quality_chart_sized(
            &ctx,
            &series,
            QualityMetric::Psnr,
            chart_theme,
            &mut zoom,
            &mut offset,
            Vec::new(),
        );
        let output = run_quality_chart_sized(
            &ctx,
            &series,
            QualityMetric::Psnr,
            chart_theme,
            &mut zoom,
            &mut offset,
            Vec::new(),
        );
        let chart = chart_background_rect(&output, chart_theme).shrink2(egui::vec2(56.0, 24.0));
        let total = chart_total_frames(&series);
        assert_eq!(total, 100.0);
        let (from, to) = chart_view(total, zoom, offset);
        assert!(
            (from - 20.0).abs() < 1e-4 && (to - 70.0).abs() < 1e-4,
            "视野应为 [20, 70]，实际 [{from}, {to}]"
        );
        let y_range = chart_y_range(&series, QualityMetric::Psnr);
        assert_eq!(y_range, (30.0, 38.0));
        let paths = collect_chart_paths(&output);
        let (_, line) = paths
            .iter()
            .find(|(color, points)| *color == chart_theme.chart_series()[0] && points.len() == 2)
            .unwrap_or_else(|| panic!("缩放视野内应只绘制帧 37 与 60 的两点折线：{paths:?}"));
        let span = to - from;
        for (actual, (frame, value)) in line.iter().zip([(37u32, 37.8_f64), (60, 32.5)]) {
            let expected = egui::pos2(
                chart_x_of(chart, from, span, f64::from(frame)),
                chart_y_of(chart, y_range, value),
            );
            assert!(
                (actual.x - expected.x).abs() < 0.01 && (actual.y - expected.y).abs() < 0.01,
                "帧 {frame} 应映射到 {expected:?}，实际 {actual:?}"
            );
        }
        let texts = collect_text_geometries(&output);
        let find_text = |needle: &str| -> egui::Rect {
            texts
                .iter()
                .find(|(text, _)| text == needle)
                .map(|(_, rect)| *rect)
                .unwrap_or_else(|| panic!("缺少图表文本「{needle}」：{texts:?}"))
        };
        // 视野两端的 x 轴标签为 from/to（20 与 70），而非数据首尾帧。
        assert!(find_text("第 20 帧").left() >= chart.left() - 1.0);
        assert!(find_text("第 70 帧").right() <= chart.right() + 1.0);
        // PSNR 自适应量程 30..38 的刻度文本与 y 坐标。
        for (value, label) in [
            (30.0, "30"),
            (32.0, "32"),
            (34.0, "34"),
            (36.0, "36"),
            (38.0, "38"),
        ] {
            let rect = find_text(label);
            let expected_y = chart_y_of(chart, y_range, value);
            assert!(
                (rect.center().y - expected_y).abs() <= 1.0,
                "刻度「{label}」应位于 y={expected_y}，实际 {:?}",
                rect.center().y
            );
        }
    }

    #[test]
    fn chart_hover_readout_uses_sparse_frame_score_and_time() {
        let chart_theme = theme::Theme::dark();
        let ctx = egui::Context::default();
        crate::theme::install_fonts(&ctx, "");
        chart_theme.apply(&ctx, 1.0);
        let series =
            chart_series_fixture(vec![(0, 0.2), (3, 0.9), (40, 0.4), (99, 0.7)], 25.0, 0.4);
        let mut zoom = 1.0_f32;
        let mut offset = 0.0_f32;
        let _ = run_quality_chart_sized(
            &ctx,
            &series,
            QualityMetric::Ssim,
            chart_theme,
            &mut zoom,
            &mut offset,
            Vec::new(),
        );
        let layout = run_quality_chart_sized(
            &ctx,
            &series,
            QualityMetric::Ssim,
            chart_theme,
            &mut zoom,
            &mut offset,
            Vec::new(),
        );
        let chart = chart_background_rect(&layout, chart_theme).shrink2(egui::vec2(56.0, 24.0));
        let (from, to) = chart_view(chart_total_frames(&series), zoom, offset);
        let pointer = egui::pos2(chart_x_of(chart, from, to - from, 3.0), chart.center().y);
        let mut output = layout;
        for _ in 0..2 {
            output = run_quality_chart_sized(
                &ctx,
                &series,
                QualityMetric::Ssim,
                chart_theme,
                &mut zoom,
                &mut offset,
                vec![egui::Event::PointerMoved(pointer)],
            );
        }
        let expected = format!(
            "clip.mkv：{}    第 4 帧  00:00:00.520",
            format_score(QualityMetric::Ssim, 0.9)
        );
        let texts = collect_text_geometries(&output);
        assert!(
            texts.iter().any(|(text, _)| *text == expected),
            "缺少悬浮读数「{expected}」：{texts:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Web/host page persistence (GET/PUT/clear/remove) shared-page behavior
    // -----------------------------------------------------------------------

    fn synthetic_quality_media() -> MediaInfo {
        let mut media = MediaInfo::default();
        let mut video = ffmpegfreeui_rs_core::probe::StreamInfo::default();
        video.codec_type = "video".to_owned();
        video.width = Some(1920);
        video.height = Some(1080);
        video.pix_fmt = Some("yuv420p".to_owned());
        video.r_frame_rate = Some("25/1".to_owned());
        video.avg_frame_rate = Some("25/1".to_owned());
        video.fps = Some(25.0);
        media.streams.push(video);
        media.format.duration = Some(60.0);
        media
    }

    fn finished_quality_snapshot(reference: &str, candidate: &str) -> QualityRunSnapshot {
        let state = QualityRunState::new();
        state.begin(
            reference,
            std::slice::from_ref(&candidate.to_owned()),
            &[QualityMetric::Psnr],
            "AUTO",
        );
        state.begin_file(candidate);
        state.begin_metric(candidate, QualityMetric::Psnr);
        state.finish_metric(
            candidate,
            QualityMetric::Psnr,
            &QualityResult {
                summary: Some(40.5),
                frames: vec![(3, 40.0), (4, 40.5)],
                first_frame: 3,
                processed_frames: 2,
                total_frames: 10,
                frame_step: 1,
                ..Default::default()
            },
        );
        state.finish(false, None);
        state.snapshot()
    }

    struct SubmittedQuality {
        preserve_existing: bool,
        page_config: Option<QualityPageConfig>,
        reference: String,
    }

    struct RecordedRemove {
        paths: Vec<String>,
        all: bool,
        snapshot: QualityRunSnapshot,
        config: QualityPageConfig,
    }

    struct FakePersistenceInner {
        state: QualityPageHostState,
        run: Arc<QualityRunState>,
        saves: Mutex<Vec<QualityPageConfig>>,
        clears: Mutex<Vec<(Option<String>, QualityRunSnapshot)>>,
        removes: Mutex<Vec<RecordedRemove>>,
        submitted: Mutex<Vec<SubmittedQuality>>,
    }

    #[derive(Clone)]
    struct FakePersistenceHost {
        inner: Arc<FakePersistenceInner>,
    }

    impl FakePersistenceHost {
        fn new(run: &Arc<QualityRunState>) -> Self {
            Self {
                inner: Arc::new(FakePersistenceInner {
                    state: QualityPageHostState::new(),
                    run: Arc::clone(run),
                    saves: Mutex::new(Vec::new()),
                    clears: Mutex::new(Vec::new()),
                    removes: Mutex::new(Vec::new()),
                    submitted: Mutex::new(Vec::new()),
                }),
            }
        }

        fn state(&self) -> &QualityPageHostState {
            &self.inner.state
        }

        fn ready(&self, view: QualityPageHostView) {
            self.inner.state.apply_load(view);
        }

        fn fail_load(&self, message: &str) {
            self.inner.state.apply_load_error(message.to_owned());
        }

        fn install(&self) -> TestHostGuard {
            let host: Arc<dyn ToolsHost> = Arc::new(self.clone());
            TEST_HOST.with(|slot| *slot.borrow_mut() = Some(host));
            TestHostGuard
        }

        fn record_submit(
            &self,
            job: QualityJob,
            preserve_existing: bool,
            page_config: Option<QualityPageConfig>,
        ) {
            self.inner
                .submitted
                .lock()
                .expect("记录质量提交")
                .push(SubmittedQuality {
                    preserve_existing,
                    page_config,
                    reference: job.reference.to_string_lossy().into_owned(),
                });
        }
    }

    impl QualityPagePersistence for FakePersistenceHost {
        fn snapshot(&self) -> QualityPageHostSnapshot {
            self.inner.state.snapshot()
        }
        fn ensure_loaded(&self) {
            if self.inner.state.snapshot().load.is_none() {
                self.inner.state.begin_load();
            }
        }
        fn save_config(&self, config: QualityPageConfig) {
            self.inner.saves.lock().expect("记录配置保存").push(config);
        }
        fn clear_records(&self, path: Option<String>) {
            self.inner
                .clears
                .lock()
                .expect("记录清除")
                .push((path, self.inner.run.snapshot()));
        }
        fn remove_files(&self, paths: Vec<String>, all: bool, config: QualityPageConfig) {
            self.inner
                .removes
                .lock()
                .expect("记录移除")
                .push(RecordedRemove {
                    paths,
                    all,
                    snapshot: self.inner.run.snapshot(),
                    config,
                });
        }
    }

    impl ToolsHost for FakePersistenceHost {
        fn ffmpeg_display(&self, _feature: FfmpegFeature) -> String {
            "ffmpeg".to_owned()
        }
        fn ffprobe_display(&self, _feature: FfmpegFeature) -> String {
            "ffprobe".to_owned()
        }
        fn capabilities(&self) -> Option<FfmpegCapabilities> {
            None
        }
        fn vmaf_filter_help(&self) -> Option<String> {
            None
        }
        fn probe_media(&self, _feature: FfmpegFeature, _path: &Path) -> Result<MediaInfo, String> {
            Ok(synthetic_quality_media())
        }
        fn submit_queue(&self, _request: crate::pages::tools::ToolRunRequest) {}
        fn notify(&self, _level: ToolNotifyLevel, _text: String) {}
        fn quality_run_state(&self) -> Option<Arc<QualityRunState>> {
            Some(Arc::clone(&self.inner.run))
        }
        fn quality_page_persistence(&self) -> Option<Arc<dyn QualityPagePersistence>> {
            Some(Arc::new(self.clone()))
        }
        fn submit_quality_run(
            &self,
            job: QualityJob,
            _commands: Vec<QualityCommand>,
            _note: String,
            preserve_existing: bool,
        ) -> Result<(), String> {
            self.record_submit(job, preserve_existing, None);
            Ok(())
        }
        fn submit_quality_run_with_page_config(
            &self,
            job: QualityJob,
            _commands: Vec<QualityCommand>,
            _note: String,
            preserve_existing: bool,
            page_config: Option<QualityPageConfig>,
        ) -> Result<(), String> {
            self.record_submit(job, preserve_existing, page_config);
            Ok(())
        }
    }

    fn host_page_view(
        document: Option<serde_json::Value>,
        snapshot: Option<QualityRunSnapshot>,
    ) -> QualityPageHostView {
        QualityPageHostView {
            document,
            active_run_id: None,
            evaluation_run_id: Some("run-1".to_owned()),
            blocked: None,
            snapshot,
        }
    }

    #[test]
    fn quality_start_requires_persisted_page_loaded() {
        assert!(quality_start_enabled(true, false, false, false, true));
        assert!(!quality_start_enabled(true, false, false, false, false));
        assert!(
            quality_start_enabled(true, true, true, false, false),
            "取消运行不受页面加载门控"
        );
        assert!(!quality_start_enabled(false, false, false, false, true));
        assert!(!quality_start_enabled(true, false, true, false, true));
        assert!(!quality_start_enabled(true, false, false, true, true));
    }

    #[test]
    fn host_persisted_page_gates_until_loaded_then_applies_config_and_submits_page_config() {
        let root = quality_test_root("host-page-load");
        let app = persist_test_app(&root);
        let reference = dummy_file(&root, "ref.mp4");
        let candidate = dummy_file(&root, "cand.mp4");
        // 旧本地文件不得在宿主持久化路径下被读取（不回退旧无持久化/本地文件路径）。
        fs::write(
            root.join("QualityPage.json"),
            serde_json::json!({
                "version": 4,
                "reference": "/local/stale.mkv",
                "candidates": ["/local/stale-cand.mkv"],
            })
            .to_string(),
        )
        .expect("写旧本地页面");
        let old_local = fs::read_to_string(root.join("QualityPage.json")).expect("读旧本地页面");
        let run = QualityRunState::new();
        let host = FakePersistenceHost::new(&run);
        let _guard = host.install();
        let ctx = egui::Context::default();
        theme::Theme::dark().apply(&ctx, 1.0);
        let size = egui::vec2(1200.0, 900.0);
        let mut page = QualityPageState::default();

        // 首次进入：GET 未返回（Loading）前不启用开始/不写配置，旧本地文件不生效。
        let _ = run_quality_frame(&ctx, &app, &mut page, size);
        assert!(!page.persist_loaded);
        assert_eq!(page.status, HOST_PAGE_LOADING_STATUS);
        assert!(page.reference.is_empty());
        assert!(!quality_start_enabled(
            true,
            false,
            false,
            false,
            page.persist_loaded
        ));
        assert!(host.inner.saves.lock().expect("saves").is_empty());
        page.head = "local-edit".to_owned();
        let _ = run_quality_frame(&ctx, &app, &mut page, size);
        assert!(
            host.inner.saves.lock().expect("saves").is_empty(),
            "加载完成前不写配置"
        );
        page.head.clear();

        // GET 返回：应用服务端配置（v3 start/duration 迁移）+ 恢复快照（含 frames）。
        let snapshot = finished_quality_snapshot(&reference, &candidate);
        let document = serde_json::json!({
            "version": 4,
            "reference": reference,
            "candidates": [candidate],
            "start": "1",
            "duration": "10",
            "metric_flags": [false, true, true, true],
            "sampling_flags": [false, true, true, true],
            "thresholds": ["0.1", "0.001", "0.1", "0.1"],
            "trim_edges": false,
            "trim_outliers": false,
            "pool_index": 1,
            "subsample_index": 2,
            "model": {"label": "AUTO", "cuda": false, "local": false},
            "local_models": [],
            "chart_metric": 2,
        });
        host.ready(host_page_view(Some(document), Some(snapshot)));
        let _ = run_quality_frame(&ctx, &app, &mut page, size);
        assert!(page.persist_loaded);
        assert_eq!(page.reference, reference);
        assert_eq!(page.candidates.len(), 1);
        assert_eq!(page.candidates[0].path, candidate);
        assert_eq!(page.head, "1", "legacy start 迁移为片头");
        assert_eq!(page.tail, "11", "legacy start+duration 迁移为片尾");
        assert_eq!(page.metric_flags, [false, true, true, true]);
        assert_eq!(page.chart_metric, 2);
        assert_eq!(page.pool_index, 1);
        assert_eq!(page.subsample_index, 2);
        assert!(page.errors.is_empty(), "{:?}", page.errors);
        assert!(page.status.is_empty(), "{}", page.status);
        assert!(!page.persist_blocked);
        assert_eq!(
            page.last_persisted,
            persisted_config_value(&page).to_string()
        );
        let restored = run.snapshot();
        assert!(restored.finished && !restored.running);
        assert_eq!(restored.files[0].path, candidate);
        assert_eq!(
            restored.files[0].cells[metric_index(QualityMetric::Psnr)].frames,
            vec![(3, 40.0), (4, 40.5)],
            "共享页应用快照后曲线帧可读"
        );
        assert!(quality_start_enabled(
            true,
            false,
            false,
            false,
            page.persist_loaded
        ));
        assert_eq!(
            old_local,
            fs::read_to_string(root.join("QualityPage.json")).expect("读旧本地页面")
        );

        // 开始评测：提交同时携带当前页面配置 page_config 与 preserve_existing。
        let _ = click_page_text(&ctx, &app, &mut page, size, "开始评测");
        let submitted = host.inner.submitted.lock().expect("submitted");
        assert_eq!(submitted.len(), 1, "page.errors={:?}", page.errors);
        let submitted = &submitted[0];
        assert!(!submitted.preserve_existing);
        let config = submitted.page_config.as_ref().expect("应携带 page_config");
        assert_eq!(config.reference, page.reference);
        assert_eq!(config.candidates, vec![page.candidates[0].path.clone()]);
        assert_eq!(config.head, "1");
        assert_eq!(config.tail, "11");
        assert_eq!(config.chart_metric, 2);
        assert_eq!(config.metric_flags, [false, true, true, true]);
        assert_eq!(submitted.reference, page.reference);
        drop(_guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn host_persisted_page_save_freezes_while_running_and_flushes_latest_config() {
        let root = quality_test_root("host-page-save");
        let app = persist_test_app(&root);
        let run = QualityRunState::new();
        let host = FakePersistenceHost::new(&run);
        let _guard = host.install();
        let ctx = egui::Context::default();
        theme::Theme::dark().apply(&ctx, 1.0);
        let size = egui::vec2(1200.0, 900.0);
        let mut page = QualityPageState::default();
        host.ready(host_page_view(
            Some(serde_json::json!({
                "version": 4,
                "reference": "",
                "candidates": [],
            })),
            None,
        ));
        let _ = run_quality_frame(&ctx, &app, &mut page, size);
        assert!(page.persist_loaded);
        assert!(host.inner.saves.lock().expect("saves").is_empty());

        page.head = "3.5".to_owned();
        let _ = run_quality_frame(&ctx, &app, &mut page, size);
        {
            let saves = host.inner.saves.lock().expect("saves");
            assert_eq!(saves.len(), 1, "配置变化应提交宿主保存");
            assert_eq!(saves[0].head, "3.5");
        }
        assert_eq!(
            page.last_persisted,
            persisted_config_value(&page).to_string()
        );

        run.begin(
            "/media/ref.mkv",
            &["/media/cand.mkv".to_owned()],
            &[QualityMetric::Psnr],
            "AUTO",
        );
        assert!(run.snapshot().running);
        page.head = "4.5".to_owned();
        let _ = run_quality_frame(&ctx, &app, &mut page, size);
        assert_eq!(
            host.inner.saves.lock().expect("saves").len(),
            1,
            "运行中不发送配置保存"
        );
        assert_ne!(
            page.last_persisted,
            persisted_config_value(&page).to_string(),
            "运行中积压最新配置"
        );
        run.finish(false, None);
        let _ = run_quality_frame(&ctx, &app, &mut page, size);
        {
            let saves = host.inner.saves.lock().expect("saves");
            assert_eq!(saves.len(), 2, "终态后补存积压的最新配置");
            assert_eq!(saves[1].head, "4.5");
        }
        drop(_guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn host_persisted_page_blocked_and_load_failure_do_not_fallback_to_local_file() {
        let root = quality_test_root("host-page-blocked");
        let app = persist_test_app(&root);
        let old_local = serde_json::json!({
            "version": 4,
            "reference": "/local/stale.mkv",
            "candidates": ["/local/stale-cand.mkv"],
        })
        .to_string();
        fs::write(root.join("QualityPage.json"), &old_local).expect("写旧本地页面");
        let run = QualityRunState::new();
        let host = FakePersistenceHost::new(&run);
        let _guard = host.install();
        let ctx = egui::Context::default();
        theme::Theme::dark().apply(&ctx, 1.0);
        let size = egui::vec2(1200.0, 900.0);
        let mut page = QualityPageState::default();

        let blocked_message = "质量评测页面状态版本较新（5），已保留原文件并暂停自动保存。";
        host.ready(QualityPageHostView {
            document: None,
            active_run_id: None,
            evaluation_run_id: None,
            blocked: Some(QualityPageBlockedView {
                reason: "version_newer".to_owned(),
                message: blocked_message.to_owned(),
            }),
            snapshot: None,
        });
        let _ = run_quality_frame(&ctx, &app, &mut page, size);
        assert!(page.persist_loaded);
        assert!(page.persist_blocked);
        assert!(page.errors.iter().any(|error| error == blocked_message));
        assert!(page.reference.is_empty(), "blocked 不读取旧本地文件");
        page.head = "blocked-edit".to_owned();
        let _ = run_quality_frame(&ctx, &app, &mut page, size);
        assert!(
            host.inner.saves.lock().expect("saves").is_empty(),
            "blocked 暂停配置写"
        );
        assert_eq!(
            fs::read_to_string(root.join("QualityPage.json")).expect("读旧本地页面"),
            old_local,
            "宿主持久化路径不写本地文件"
        );

        // GET 失败（如 404/405/网络失败）：明确报错并保持未加载，不回退本地文件。
        let load_error = "读取质量评测页面状态失败：HTTP 404: Not Found";
        host.fail_load(load_error);
        let _ = run_quality_frame(&ctx, &app, &mut page, size);
        assert!(!page.persist_loaded);
        assert!(page.errors.iter().any(|error| error == load_error));
        assert!(!quality_start_enabled(
            true,
            false,
            false,
            false,
            page.persist_loaded
        ));
        page.head = "failed-edit".to_owned();
        let _ = run_quality_frame(&ctx, &app, &mut page, size);
        assert!(host.inner.saves.lock().expect("saves").is_empty());

        // 服务端恢复（空页面）：错误提示清除、解除 blocked、恢复后允许保存。
        host.ready(host_page_view(None, None));
        let _ = run_quality_frame(&ctx, &app, &mut page, size);
        assert!(page.persist_loaded);
        assert!(!page.persist_blocked);
        assert!(page.errors.is_empty(), "{:?}", page.errors);
        page.head = "ok".to_owned();
        let _ = run_quality_frame(&ctx, &app, &mut page, size);
        let saves = host.inner.saves.lock().expect("saves");
        assert_eq!(saves.len(), 1);
        assert_eq!(saves[0].head, "ok");
        assert_eq!(
            fs::read_to_string(root.join("QualityPage.json")).expect("读旧本地页面"),
            old_local,
            "宿主持久化路径不写本地文件"
        );
        drop(_guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn host_persisted_page_clear_and_remove_call_host_after_local_semantics() {
        let root = quality_test_root("host-page-actions");
        let app = persist_test_app(&root);
        let reference = dummy_file(&root, "ref.mkv");
        let candidate_a = dummy_file(&root, "a.mkv");
        let candidate_b = dummy_file(&root, "b.mkv");
        let run = QualityRunState::new();
        let host = FakePersistenceHost::new(&run);
        let _guard = host.install();
        let ctx = egui::Context::default();
        theme::Theme::dark().apply(&ctx, 1.0);
        let size = egui::vec2(1200.0, 900.0);
        let mut page = QualityPageState::default();
        host.ready(host_page_view(
            Some(serde_json::json!({
                "version": 4,
                "reference": reference,
                "candidates": [candidate_a, candidate_b],
            })),
            None,
        ));
        let _ = run_quality_frame(&ctx, &app, &mut page, size);
        assert!(page.persist_loaded);
        assert_eq!(page.candidates.len(), 2);

        // 本地先建结果快照（模拟已加载/已评测数据）。
        run.begin(
            &reference,
            &[candidate_a.clone(), candidate_b.clone()],
            &[QualityMetric::Psnr],
            "AUTO",
        );
        for path in [&candidate_a, &candidate_b] {
            run.begin_file(path);
            run.begin_metric(path, QualityMetric::Psnr);
            run.finish_metric(
                path,
                QualityMetric::Psnr,
                &QualityResult {
                    summary: Some(40.0),
                    frames: vec![(0, 40.0)],
                    ..Default::default()
                },
            );
        }
        run.finish(false, None);
        page.selected_rows.insert(0);
        let _ = click_page_text(&ctx, &app, &mut page, size, "移除文件");
        assert_eq!(page.candidates.len(), 1);
        assert_eq!(page.candidates[0].path, candidate_b);
        {
            let removes = host.inner.removes.lock().expect("removes");
            assert_eq!(removes.len(), 1);
            let recorded = &removes[0];
            assert_eq!(recorded.paths, vec![candidate_a.clone()]);
            assert!(!recorded.all);
            assert_eq!(
                recorded.config.candidates,
                vec![candidate_b.clone()],
                "宿主调用携带移除后的页面配置"
            );
            assert_eq!(
                recorded.snapshot.files.len(),
                1,
                "宿主调用前本地语义已移除快照文件"
            );
            assert_eq!(recorded.snapshot.files[0].path, candidate_b);
        }
        assert!(
            host.inner.saves.lock().expect("saves").is_empty(),
            "本地移除后不因指纹差异回写旧候选"
        );
        assert_eq!(
            page.last_persisted,
            persisted_config_value(&page).to_string()
        );

        page.selected_rows.clear();
        page.selected_rows.insert(0);
        let _ = click_page_text(&ctx, &app, &mut page, size, "清除记录");
        {
            let clears = host.inner.clears.lock().expect("clears");
            assert_eq!(clears.len(), 1);
            assert_eq!(clears[0].0.as_deref(), Some(candidate_b.as_str()));
            let snapshot_at_call = &clears[0].1;
            assert_eq!(
                snapshot_at_call.files[0].state,
                QualityCellState::Waiting,
                "宿主调用前本地已清除记录"
            );
            assert_eq!(
                snapshot_at_call.files[0].cells[metric_index(QualityMetric::Psnr)].state,
                QualityCellState::Waiting
            );
        }
        let _ = click_page_text(&ctx, &app, &mut page, size, "清除全部");
        {
            let clears = host.inner.clears.lock().expect("clears");
            assert_eq!(clears.len(), 2);
            assert_eq!(clears[1].0, None);
        }
        let _ = click_page_text(&ctx, &app, &mut page, size, "移除全部");
        assert!(page.candidates.is_empty());
        {
            let removes = host.inner.removes.lock().expect("removes");
            assert_eq!(removes.len(), 2);
            let recorded = &removes[1];
            assert!(recorded.paths.is_empty());
            assert!(recorded.all);
            assert!(recorded.config.candidates.is_empty());
            assert!(
                recorded.snapshot.files.is_empty(),
                "宿主调用前本地已清空快照"
            );
        }
        drop(_guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn host_persisted_page_remove_then_readd_saves_candidate_again() {
        let root = quality_test_root("host-page-readd");
        let app = persist_test_app(&root);
        let candidate_a = dummy_file(&root, "a.mkv");
        let candidate_b = dummy_file(&root, "b.mkv");
        let run = QualityRunState::new();
        let host = FakePersistenceHost::new(&run);
        let _guard = host.install();
        let ctx = egui::Context::default();
        theme::Theme::dark().apply(&ctx, 1.0);
        let size = egui::vec2(1200.0, 900.0);
        let mut page = QualityPageState::default();
        host.ready(host_page_view(
            Some(serde_json::json!({
                "version": 4,
                "reference": "",
                "candidates": [candidate_a, candidate_b],
            })),
            None,
        ));
        let _ = run_quality_frame(&ctx, &app, &mut page, size);
        assert!(page.persist_loaded);
        assert_eq!(page.candidates.len(), 2);

        // 移除最后一个候选（b）→ 按原顺序加回：移除后 UI 指纹已更新，加回必须再次提交保存。
        page.selected_rows.insert(1);
        let _ = click_page_text(&ctx, &app, &mut page, size, "移除文件");
        assert_eq!(page.candidates.len(), 1);
        assert_eq!(page.candidates[0].path, candidate_a);
        assert!(host.inner.saves.lock().expect("saves").is_empty());
        page.candidates.push(QualityCandidateUi {
            path: candidate_b.clone(),
        });
        let _ = run_quality_frame(&ctx, &app, &mut page, size);
        {
            let saves = host.inner.saves.lock().expect("saves");
            assert_eq!(saves.len(), 1, "加回候选后应重新提交保存");
            assert_eq!(
                saves[0].candidates,
                vec![candidate_a.clone(), candidate_b.clone()]
            );
        }
        assert_eq!(
            page.last_persisted,
            persisted_config_value(&page).to_string()
        );

        // 移除全部 → 按原顺序加回全部：同样不因旧指纹跳过保存。
        let _ = click_page_text(&ctx, &app, &mut page, size, "移除全部");
        assert!(page.candidates.is_empty());
        assert_eq!(host.inner.saves.lock().expect("saves").len(), 1);
        page.candidates.push(QualityCandidateUi {
            path: candidate_a.clone(),
        });
        page.candidates.push(QualityCandidateUi {
            path: candidate_b.clone(),
        });
        let _ = run_quality_frame(&ctx, &app, &mut page, size);
        {
            let saves = host.inner.saves.lock().expect("saves");
            assert_eq!(saves.len(), 2, "移除全部后加回候选应重新提交保存");
            assert_eq!(
                saves[1].candidates,
                vec![candidate_a.clone(), candidate_b.clone()]
            );
        }
        drop(_guard);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn host_persisted_page_session_epoch_resets_local_page_and_run_state() {
        let root = quality_test_root("host-page-session");
        let app = persist_test_app(&root);
        let reference = dummy_file(&root, "ref.mkv");
        let candidate = dummy_file(&root, "cand.mkv");
        let run = QualityRunState::new();
        let host = FakePersistenceHost::new(&run);
        let _guard = host.install();
        let ctx = egui::Context::default();
        theme::Theme::dark().apply(&ctx, 1.0);
        let size = egui::vec2(1200.0, 900.0);
        let mut page = QualityPageState::default();
        let snapshot = finished_quality_snapshot(&reference, &candidate);
        host.ready(host_page_view(
            Some(serde_json::json!({
                "version": 4,
                "reference": reference,
                "candidates": [candidate],
                "head": "2",
            })),
            Some(snapshot),
        ));
        let _ = run_quality_frame(&ctx, &app, &mut page, size);
        assert!(page.persist_loaded);
        assert_eq!(page.reference, reference);
        assert!(!run.snapshot().files.is_empty());

        host.state().reset_session();
        let _ = run_quality_frame(&ctx, &app, &mut page, size);
        assert!(!page.persist_loaded, "新会话重新 GET");
        assert!(page.reference.is_empty());
        assert!(page.candidates.is_empty());
        assert!(page.head.is_empty());
        assert!(page.errors.is_empty());
        assert!(page.last_persisted.is_empty());
        assert!(!page.persist_blocked);
        assert_eq!(page.status, HOST_PAGE_LOADING_STATUS);
        assert_eq!(page.persist_epoch, 1);
        let cleared = run.snapshot();
        assert!(cleared.files.is_empty());
        assert!(!cleared.running && !cleared.finished);
        drop(_guard);
        let _ = fs::remove_dir_all(&root);

        // shell 清理入口移除 egui 临时页面状态。
        let reset_ctx = egui::Context::default();
        reset_ctx.data_mut(|data| {
            data.insert_temp(
                egui::Id::unique("tools-quality"),
                QualityPageState {
                    reference: "/stale".to_owned(),
                    ..QualityPageState::default()
                },
            );
        });
        assert!(
            reset_ctx
                .data(|data| data.get_temp::<QualityPageState>(egui::Id::unique("tools-quality")))
                .is_some()
        );
        reset_page_state(&reset_ctx);
        assert!(
            reset_ctx
                .data(|data| data.get_temp::<QualityPageState>(egui::Id::unique("tools-quality")))
                .is_none()
        );
    }
}
