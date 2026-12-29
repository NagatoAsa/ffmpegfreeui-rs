//! 工具后台运行注册表、运行状态与桌面状态镜像接口。
//!
//! - [`ToolRunState`]：单个后台运行（抽流/比特率/质量评测）的状态（供 `GET /tools/runs/{id}`
//!   与测试使用）；
//! - [`RunRegistry`]/[`RunHandle`]：进程内运行 id 分配、状态更新与取消（`start_*` 返回
//!   `ToolRunId`，`run_status`/`cancel_run` 查询/取消）；状态仅内存保存，重启丢失；
//! - [`ExtractSink`]/[`BitrateSink`]/[`QualitySink`]/[`VmafCheckSink`]/[`StreamProbeSink`]：
//!   桌面工具页状态的镜像回调。service 不依赖 `ui`；app `tool_host.rs` 实现这些接口转发到
//!   UI 状态对象，测试可用记录型 sink；Web 侧不安装 sink，只读运行注册表状态。
//! - [`VmafCheckState`]/[`StreamProbeState`]：与 UI 同语义的 service 原生运行状态，
//!   分别实现 [`VmafCheckSink`]/[`StreamProbeSink`]（测试/非桌面调用方使用）。

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use ffmpegfreeui_rs_core::probe::streams::StreamSelectorData;
use ffmpegfreeui_rs_core::tools::bitrate::{
    BitrateAnalysis, BitratePoint, BitratePrecision, BitrateView,
};
use ffmpegfreeui_rs_core::tools::quality::{QualityMetric, QualityResult};

use crate::api::error::{ApiError, ErrorCode};
use crate::api::tools::{
    BITRATE_POINTS_PAGE_LIMIT_MAX, ToolBitrateAnalysisSummary, ToolBitrateFileDto,
    ToolBitrateFileErrorKind, ToolBitratePointsPageDto, ToolBitrateResultDto, ToolKind, ToolRunDto,
    ToolRunId, ToolRunProgressDto, ToolRunState as ApiToolRunState,
};

/// 每个工具保留的终态运行记录上限（active 记录不计入且永不淘汰）。
pub const MAX_TERMINAL_RUNS_PER_TOOL: usize = 8;

// ---------------------------------------------------------------------------
// 运行状态与注册表
// ---------------------------------------------------------------------------

/// 后台工具运行状态（约定）。
#[derive(Debug, Clone, PartialEq)]
pub enum ToolRunState {
    /// 运行中（进度百分比/说明可选）。
    Running {
        /// 百分比（0.0..=100.0）。
        percent: Option<f64>,
        /// 进度说明。
        message: Option<String>,
    },
    /// 正常完成（`outputs` 为已产生的输出文件；无输出文件为空）。
    Completed {
        /// 已产生的输出文件路径。
        outputs: Vec<PathBuf>,
    },
    /// 失败（`error` 为简体中文错误）。
    Failed {
        /// 失败原因。
        error: String,
    },
    /// 已取消。
    Cancelled,
}

impl ToolRunState {
    /// 是否仍在运行。
    #[must_use]
    pub fn is_running(&self) -> bool {
        matches!(self, Self::Running { .. })
    }
}

/// 运行记录（注册表内部）。
#[derive(Debug)]
struct RunRecord {
    id: ToolRunId,
    tool: ToolKind,
    state: ToolRunState,
    cancel: Arc<AtomicBool>,
    /// 比特率逐文件结果（运行中累积；仅在终态随 DTO 返回）。
    bitrate: Option<ToolBitrateResultDto>,
    /// 比特率每文件完整采样点（与 `bitrate.files` 同序；`None` = 无结果或已清理）。
    /// 不随终态 DTO 输出；分页访问器在注册表锁内拷贝请求页。
    bitrate_points: Option<Vec<Option<Vec<BitratePoint>>>>,
    /// 同一工具只保留最新活动运行（桌面取消/测试用；历史运行仍可按 id 查询）。
    active: bool,
}

/// 进程内工具运行注册表（`Arc<Mutex<_>>` 共享给运行线程与 `ToolService`）。
#[derive(Debug, Default)]
pub(crate) struct RunRegistry {
    next_id: u64,
    records: Vec<RunRecord>,
    active: HashMap<ToolKind, ToolRunId>,
}

/// 一次后台运行的句柄（运行线程用它更新状态并轮询取消）。
#[derive(Debug, Clone)]
pub(crate) struct RunHandle {
    id: ToolRunId,
    registry: Arc<Mutex<RunRegistry>>,
    cancel: Arc<AtomicBool>,
}

impl RunRegistry {
    fn find_mut(&mut self, id: &str) -> Option<&mut RunRecord> {
        self.records.iter_mut().find(|record| record.id == id)
    }

    fn update_running(&mut self, id: &str, percent: Option<f64>, message: Option<String>) {
        if let Some(record) = self.find_mut(id)
            && let ToolRunState::Running {
                percent: current_percent,
                message: current_message,
            } = &mut record.state
        {
            if percent.is_some() {
                *current_percent = percent;
            }
            if message.is_some() {
                *current_message = message;
            }
        }
    }

    fn finish(&mut self, id: &str, state: ToolRunState) {
        let mut tool = None;
        let mut finished_tool = None;
        if let Some(record) = self.find_mut(id) {
            let was_running = record.state.is_running();
            record.state = state;
            if was_running {
                finished_tool = Some(record.tool);
            }
            if record.active {
                record.active = false;
                tool = Some(record.tool);
            }
        }
        if let Some(tool) = tool
            && self.active.get(&tool).is_some_and(|active| active == id)
        {
            self.active.remove(&tool);
        }
        if let Some(tool) = finished_tool {
            if tool == ToolKind::Bitrate {
                // 新比特率终态清空其他终态记录的点数（摘要保留）。
                self.clear_other_bitrate_points(id);
            }
            self.evict_terminal_records(tool);
        }
    }

    fn fail(&mut self, id: &str, error: String) {
        self.finish(id, ToolRunState::Failed { error });
    }

    fn cancel(&mut self, id: &str) -> bool {
        if let Some(record) = self.find_mut(id)
            && record.state.is_running()
        {
            record.cancel.store(true, Ordering::SeqCst);
            return true;
        }
        false
    }

    fn cancel_active(&mut self, tool: ToolKind) -> bool {
        let Some(id) = self.active.get(&tool).cloned() else {
            return false;
        };
        self.cancel(&id)
    }

    pub(crate) fn active_running(&self, tool: ToolKind) -> bool {
        self.active
            .get(&tool)
            .and_then(|id| self.records.iter().find(|record| &record.id == id))
            .is_some_and(|record| record.state.is_running())
    }

    fn status(&self, id: &str) -> Option<ToolRunDto> {
        self.records
            .iter()
            .find(|record| record.id == id)
            .map(run_dto)
    }

    /// 淘汰某工具最旧的终态记录，保持终态记录数 ≤ [`MAX_TERMINAL_RUNS_PER_TOOL`]。
    /// active 记录永不淘汰。
    fn evict_terminal_records(&mut self, tool: ToolKind) {
        loop {
            let terminal = self
                .records
                .iter()
                .filter(|record| record.tool == tool && !record.state.is_running())
                .count();
            if terminal <= MAX_TERMINAL_RUNS_PER_TOOL {
                break;
            }
            let Some(position) = self.records.iter().position(|record| {
                record.tool == tool && !record.state.is_running() && !record.active
            }) else {
                break;
            };
            self.records.remove(position);
        }
    }

    /// 新比特率运行进入终态时清空其他终态比特率记录的 points（摘要保留）。
    fn clear_other_bitrate_points(&mut self, keep_id: &str) {
        for record in &mut self.records {
            if record.id != keep_id
                && record.tool == ToolKind::Bitrate
                && !record.state.is_running()
                && let Some(points) = record.bitrate_points.as_mut()
            {
                points.fill(None);
            }
        }
    }

    /// 读取某终态比特率文件的分页采样点。
    ///
    /// 在锁内只拷贝请求页，不在持锁期间做 JSON 序列化/网络。
    fn bitrate_points_page(
        &self,
        run_id: &str,
        file_index: usize,
        offset: usize,
        limit: usize,
    ) -> Result<ToolBitratePointsPageDto, ApiError> {
        if limit == 0 || limit > BITRATE_POINTS_PAGE_LIMIT_MAX {
            return Err(ApiError::new(
                ErrorCode::InvalidRequest,
                format!("limit 必须在 1 到 {BITRATE_POINTS_PAGE_LIMIT_MAX} 之间"),
            ));
        }
        let record = self
            .records
            .iter()
            .find(|record| record.id == run_id)
            .ok_or_else(|| {
                ApiError::new(ErrorCode::RunNotFound, format!("运行记录不存在：{run_id}"))
            })?;
        if record.tool != ToolKind::Bitrate {
            return Err(ApiError::new(
                ErrorCode::Conflict,
                "不是比特率运行".to_owned(),
            ));
        }
        if record.state.is_running() {
            return Err(ApiError::new(
                ErrorCode::Conflict,
                "运行尚未结束，无法读取比特率结果".to_owned(),
            ));
        }
        let file = record
            .bitrate
            .as_ref()
            .and_then(|bitrate| bitrate.files.get(file_index))
            .ok_or_else(|| {
                ApiError::new(
                    ErrorCode::NotFound,
                    format!("比特率文件不存在：{file_index}"),
                )
            })?;
        let Some(summary) = file.analysis.as_ref() else {
            return Err(ApiError::new(
                ErrorCode::Conflict,
                "该文件没有可用的比特率结果".to_owned(),
            ));
        };
        let total = summary.point_count;
        if offset > total {
            return Err(ApiError::new(
                ErrorCode::InvalidRequest,
                format!("offset 超出范围：{offset}（总点数 {total}）"),
            ));
        }
        if total == 0 {
            return Ok(ToolBitratePointsPageDto {
                offset,
                limit,
                total: 0,
                points: Vec::new(),
            });
        }
        let Some(points) = record
            .bitrate_points
            .as_ref()
            .and_then(|slots| slots.get(file_index))
            .and_then(|slot| slot.as_ref())
        else {
            return Err(ApiError::new(
                ErrorCode::Conflict,
                "比特率结果已清理".to_owned(),
            ));
        };
        let end = offset.saturating_add(limit).min(total);
        let page = points.get(offset..end).unwrap_or_default().to_vec();
        Ok(ToolBitratePointsPageDto {
            offset,
            limit,
            total,
            points: page,
        })
    }
}

/// 运行记录 → API DTO。
fn run_dto(record: &RunRecord) -> ToolRunDto {
    let mut dto = ToolRunDto {
        id: record.id.clone(),
        tool: record.tool,
        state: ApiToolRunState::Running,
        progress: ToolRunProgressDto::default(),
        outputs: Vec::new(),
        error: None,
        bitrate: None,
    };
    match &record.state {
        ToolRunState::Running { percent, message } => {
            dto.state = ApiToolRunState::Running;
            dto.progress = ToolRunProgressDto {
                percent: *percent,
                message: message.clone(),
            };
        }
        ToolRunState::Completed { outputs } => {
            dto.state = ApiToolRunState::Completed;
            dto.outputs = outputs
                .iter()
                .map(|output| output.to_string_lossy().into_owned())
                .collect();
        }
        ToolRunState::Failed { error } => {
            dto.state = ApiToolRunState::Failed;
            dto.error = Some(error.clone());
        }
        ToolRunState::Cancelled => {
            dto.state = ApiToolRunState::Cancelled;
        }
    }
    // 运行中只返回进度，不放大轮询体积；终态才附带逐文件结果。
    if !record.state.is_running() {
        dto.bitrate = record.bitrate.clone();
    }
    dto
}

impl RunHandle {
    /// 是否已请求取消（`cancel_run`/`cancel_active_run` 置位）。
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// 共享取消标志（可取消探测/读取线程轮询）。
    pub(crate) fn cancel_flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.cancel)
    }

    /// 更新运行中状态（仅在仍为 `Running` 时生效）。
    pub fn set_running(&self, percent: Option<f64>, message: Option<String>) {
        if let Ok(mut registry) = self.registry.lock() {
            let id = self.id.clone();
            registry.update_running(&id, percent, message);
        }
    }

    fn with_record(&self, update: impl FnOnce(&mut RunRecord)) {
        if let Ok(mut registry) = self.registry.lock() {
            let id = self.id.clone();
            if let Some(record) = registry.find_mut(&id) {
                update(record);
            }
        }
    }

    /// 比特率运行开始：初始化逐文件结果槽（与桌面 sink 独立）。
    pub fn bitrate_begin(&self, files: usize) {
        self.with_record(|record| {
            record.bitrate = Some(ToolBitrateResultDto {
                files: (0..files)
                    .map(|index| ToolBitrateFileDto {
                        index,
                        ..ToolBitrateFileDto::default()
                    })
                    .collect(),
            });
            record.bitrate_points = Some(vec![None; files]);
        });
    }

    /// 记录某文件的流选择/可用流/时长。
    pub fn bitrate_set_streams(
        &self,
        index: usize,
        selected: String,
        available: String,
        duration: f64,
    ) {
        self.with_record(|record| {
            if let Some(file) = record
                .bitrate
                .as_mut()
                .and_then(|bitrate| bitrate.files.get_mut(index))
            {
                file.selected = selected;
                file.available = available;
                file.duration = duration;
            }
        });
    }

    /// 记录某文件的逐帧码率分析结果。
    pub fn bitrate_set_result(&self, index: usize, analysis: BitrateAnalysis) {
        let summary = ToolBitrateAnalysisSummary::from_analysis(&analysis);
        let points = analysis.points;
        self.with_record(|record| {
            if let Some(file) = record
                .bitrate
                .as_mut()
                .and_then(|bitrate| bitrate.files.get_mut(index))
            {
                file.analysis = Some(summary);
                file.error = None;
                file.error_kind = None;
            }
            if let Some(slot) = record
                .bitrate_points
                .as_mut()
                .and_then(|slots| slots.get_mut(index))
            {
                *slot = Some(points);
            }
        });
    }

    /// 记录某文件的失败/停止状态（与桌面 sink 的 `BitrateErrorKind` 对应）。
    pub fn bitrate_set_error(&self, index: usize, status: BitrateErrorKind, error: String) {
        let kind = match status {
            BitrateErrorKind::Failed => ToolBitrateFileErrorKind::Failed,
            BitrateErrorKind::Stopped => ToolBitrateFileErrorKind::Stopped,
        };
        self.with_record(|record| {
            if let Some(file) = record
                .bitrate
                .as_mut()
                .and_then(|bitrate| bitrate.files.get_mut(index))
            {
                file.error = Some(error);
                file.error_kind = Some(kind);
            }
        });
    }

    /// 正常完成。
    pub fn complete(&self, outputs: Vec<PathBuf>) {
        if let Ok(mut registry) = self.registry.lock() {
            let id = self.id.clone();
            registry.finish(&id, ToolRunState::Completed { outputs });
        }
    }

    /// 失败。
    pub fn fail(&self, error: impl Into<String>) {
        if let Ok(mut registry) = self.registry.lock() {
            let id = self.id.clone();
            registry.fail(&id, error.into());
        }
    }

    /// 标记取消完成。
    pub fn mark_cancelled(&self) {
        if let Ok(mut registry) = self.registry.lock() {
            let id = self.id.clone();
            registry.finish(&id, ToolRunState::Cancelled);
        }
    }
}

/// 创建共享的运行注册表与运行句柄（供 `ToolService` 启动后台运行）。
pub(crate) fn start_run(
    registry: &Arc<Mutex<RunRegistry>>,
    tool: ToolKind,
) -> (RunHandle, ToolRunId) {
    // 先分配记录（在注册表锁内），再让句柄持同一注册表 Arc。
    let mut guard = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.next_id += 1;
    let id = format!("{}-{}", tool.as_str(), guard.next_id);
    let cancel = Arc::new(AtomicBool::new(false));
    if let Some(previous) = guard.active.remove(&tool) {
        for record in &mut guard.records {
            if record.id == previous {
                record.active = false;
            }
        }
    }
    guard.records.push(RunRecord {
        id: id.clone(),
        tool,
        state: ToolRunState::Running {
            percent: None,
            message: None,
        },
        cancel: Arc::clone(&cancel),
        bitrate: None,
        bitrate_points: None,
        active: true,
    });
    guard.active.insert(tool, id.clone());
    // 新运行创建时也执行淘汰（新记录为 active，不计入 terminal 上限）。
    guard.evict_terminal_records(tool);
    drop(guard);
    let handle = RunHandle {
        id: id.clone(),
        registry: Arc::clone(registry),
        cancel,
    };
    (handle, id)
}

/// 不持有句柄时把运行标记为失败（线程无法启动等）。
pub(crate) fn fail_run(registry: &Arc<Mutex<RunRegistry>>, id: &str, error: impl Into<String>) {
    let mut guard = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.fail(id, error.into());
}

/// 取消运行（`cancel_run`）。
pub(crate) fn cancel_run(registry: &Arc<Mutex<RunRegistry>>, id: &str) -> bool {
    let mut guard = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.cancel(id)
}

/// 取消某工具最新活动运行（桌面适配器取消入口）。
pub(crate) fn cancel_active_run(registry: &Arc<Mutex<RunRegistry>>, tool: ToolKind) -> bool {
    let mut guard = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.cancel_active(tool)
}

/// 查询运行状态。
pub(crate) fn run_status(registry: &Arc<Mutex<RunRegistry>>, id: &str) -> Option<ToolRunDto> {
    let guard = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.status(id)
}

/// 读取比特率运行某文件的采样点分页（锁内拷贝请求页，锁外由调用方序列化）。
///
/// 错误语义（`ApiError`，沿用既有错误码）：
/// - 未知 run → 404 `run_not_found`；越界文件序号 → 404 `not_found`；
/// - 非比特率运行 / 运行中 / 文件无分析 / points 已清理 → 409 `conflict`；
/// - limit 非法（0 或 > [`BITRATE_POINTS_PAGE_LIMIT_MAX`]）/ offset > total → 422 `invalid_request`。
pub(crate) fn bitrate_points_page(
    registry: &Arc<Mutex<RunRegistry>>,
    id: &str,
    file_index: usize,
    offset: usize,
    limit: usize,
) -> Result<ToolBitratePointsPageDto, ApiError> {
    let guard = registry
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    guard.bitrate_points_page(id, file_index, offset, limit)
}

// ---------------------------------------------------------------------------
// 桌面状态镜像接口（app 适配器/测试实现；service 不依赖 ui）
// ---------------------------------------------------------------------------

/// 抽流运行状态镜像（对应 UI `ExtractRunState` 的状态迁移）。
pub trait ExtractSink: Send + Sync {
    /// 开始一轮（`total` = 待抽取流数量）。
    fn extract_begin(&self, total: usize);
    /// 开始某个流（`index` 0 起）。
    fn extract_begin_stream(&self, index: usize, current: String, percent: f64);
    /// 设置进度百分比。
    fn extract_set_percent(&self, percent: f64);
    /// 某个流完成。
    fn extract_finish_stream(&self, completed: usize);
    /// 失败。
    fn extract_fail(&self, error: String);
    /// 结束一轮。
    fn extract_finish(&self, cancelled: bool);
}

/// 比特率单文件失败/停止类别（映射 UI `BitrateFileStatus::{Failed,Stopped}`）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitrateErrorKind {
    /// 分析失败。
    Failed,
    /// 用户停止。
    Stopped,
}

/// 比特率分析运行状态镜像（对应 UI `BitrateRunState`）。
pub trait BitrateSink: Send + Sync {
    /// 开始一轮（`files` = 每项的 `(路径, 选择符)`）。
    fn bitrate_begin(
        &self,
        files: Vec<(String, String)>,
        precision: BitratePrecision,
        view: BitrateView,
    );
    /// 开始读取某文件。
    fn bitrate_begin_file(&self, index: usize);
    /// 写入可用流/实际选择/时长。
    fn bitrate_set_streams(&self, index: usize, selected: String, available: String, duration: f64);
    /// 写入分析结果。
    fn bitrate_set_result(&self, index: usize, analysis: BitrateAnalysis);
    /// 写入错误/停止状态。
    fn bitrate_set_error(&self, index: usize, status: BitrateErrorKind, error: String);
    /// 结束一轮。
    fn bitrate_finish(&self, cancelled: bool);
    /// 线程启动失败：所有等待/读取中的文件置失败（对应 UI `BitrateRunState::fail_all`）。
    fn bitrate_fail_all(&self, message: &str);
}

/// 质量评测开始参数（镜像 UI `QualityRunState::begin_with_timing` 入参）。
#[derive(Debug, Clone, PartialEq)]
pub struct QualityBegin {
    /// 原视频路径文本。
    pub reference: String,
    /// 对比文件路径文本。
    pub candidates: Vec<String>,
    /// 对比文件帧率。
    pub candidate_fps: Vec<f64>,
    /// 起始秒数。
    pub start_seconds: f64,
    /// 勾选的指标。
    pub metrics: Vec<QualityMetric>,
    /// AUTO/手动模型说明。
    pub note: String,
    /// 「不覆盖」保留已有成绩。
    pub preserve_existing: bool,
    /// VMAF 汇总池化方式（解析结果用；UI 状态不保存）。
    pub pool: ffmpegfreeui_rs_core::tools::quality::VmafPool,
}

/// 质量评测运行状态镜像（对应 UI `QualityRunState` 的状态迁移）。
pub trait QualitySink: Send + Sync {
    /// 开始一轮评测。
    fn quality_begin(&self, begin: QualityBegin);
    /// 文件开始处理。
    fn quality_begin_file(&self, path: &str);
    /// 指标开始处理。
    fn quality_begin_metric(&self, path: &str, metric: QualityMetric);
    /// 清空当前尝试的实时帧。
    fn quality_reset_live_metric(&self, path: &str, metric: QualityMetric);
    /// 追加一份记录（命令、错误、结果）。
    fn quality_log(&self, line: &str);
    /// 指标完成。
    fn quality_finish_metric(&self, path: &str, metric: QualityMetric, result: &QualityResult);
    /// 指标失败。
    fn quality_fail_metric(&self, path: &str, metric: QualityMetric, error: &str);
    /// 指标取消。
    fn quality_cancel_metric(&self, path: &str, metric: QualityMetric);
    /// 文件完成。
    fn quality_finish_file(&self, path: &str);
    /// 更新已处理帧数。
    fn quality_set_processed_frames(&self, path: &str, metric: QualityMetric, frames: u32);
    /// 追加运行中已解析的逐帧数据。
    fn quality_append_live_frames(&self, path: &str, metric: QualityMetric, frames: &[(u32, f64)]);
    /// 替换运行中单元格的逐帧数据（VMAF 前缀 JSON）。
    fn quality_replace_live_frames(&self, path: &str, metric: QualityMetric, frames: &[(u32, f64)]);
    /// 结束整轮评测。
    fn quality_finish(&self, cancelled: bool, error: Option<&str>);
    /// 是否已请求取消（UI 质量页直接对共享状态调用 `request_cancel`）。
    fn quality_cancel_requested(&self) -> bool {
        false
    }
}

/// 「检查其他 VMAF 模型」快照（与 UI `VmafModelCheckSnapshot` 同字段）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VmafCheckSnapshot {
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
    /// 验证成功、需按原名追加的模型。
    pub other_models: Vec<String>,
    /// 本轮扫描时 libvmaf_cuda 是否可用。
    pub cuda_available: bool,
    /// 扫描/启动级错误（单模型验证失败只跳过，不算错误）。
    pub error: Option<String>,
}

/// 「检查其他 VMAF 模型」状态镜像接口。
pub trait VmafCheckSink: Send + Sync {
    /// 开始一轮检查（`total=0` 视为已完成）。
    fn vmaf_check_begin(&self, total: usize, cuda_available: bool);
    /// 记录一个候选的验证结果。
    fn vmaf_check_progress(&self, checked: usize, model: &str, valid: bool);
    /// 结束一轮检查。
    fn vmaf_check_finish(&self, error: Option<&str>);
    /// 是否已请求取消。
    fn vmaf_check_cancel_requested(&self) -> bool {
        false
    }
    /// 标记取消（快照 `cancelled=true`）。
    fn vmaf_check_cancel(&self) {}
}

/// service 原生「检查其他 VMAF 模型」共享状态（测试/非桌面调用方）。
#[derive(Debug, Default)]
pub struct VmafCheckState {
    inner: Mutex<VmafCheckSnapshot>,
    cancel: AtomicBool,
}

impl VmafCheckState {
    /// 新建状态。
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// 当前快照。
    #[must_use]
    pub fn snapshot(&self) -> VmafCheckSnapshot {
        self.inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 是否已请求取消。
    #[must_use]
    pub fn cancel_requested(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// 请求取消（置取消标志并标记快照 `cancelled=true`）。
    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        if let Ok(mut snapshot) = self.inner.lock() {
            snapshot.cancelled = true;
        }
    }

    /// 开始一轮（`total=0` 视为已完成）。
    pub fn begin(&self, total: usize, cuda_available: bool) {
        let mut snapshot = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *snapshot = VmafCheckSnapshot {
            running: total > 0,
            finished: total == 0,
            total,
            cuda_available,
            ..VmafCheckSnapshot::default()
        };
    }

    /// 记录一个候选的验证结果。
    pub fn progress(&self, checked: usize, model: &str, valid: bool) {
        let mut snapshot = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        snapshot.checked = checked;
        snapshot.current_model = model.to_owned();
        if valid {
            snapshot.other_models.push(model.to_owned());
        }
    }

    /// 结束一轮。
    pub fn finish(&self, error: Option<String>) {
        let mut snapshot = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        snapshot.running = false;
        snapshot.finished = true;
        snapshot.error = error;
    }
}

impl VmafCheckSink for VmafCheckState {
    fn vmaf_check_begin(&self, total: usize, cuda_available: bool) {
        self.begin(total, cuda_available);
    }

    fn vmaf_check_progress(&self, checked: usize, model: &str, valid: bool) {
        self.progress(checked, model, valid);
    }

    fn vmaf_check_finish(&self, error: Option<&str>) {
        self.finish(error.map(str::to_owned));
    }

    fn vmaf_check_cancel_requested(&self) -> bool {
        self.cancel_requested()
    }

    fn vmaf_check_cancel(&self) {
        self.request_cancel();
    }
}

/// 媒体流探测快照（与 UI `StreamProbeSnapshot` 同语义）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum StreamProbeSnapshot {
    /// 尚未读取任何文件（3FUI 打开时列表为空）。
    #[default]
    Idle,
    /// 正在读取。
    Loading,
    /// 读取完成（可能没有任何流）。
    Ready(StreamSelectorData),
    /// ffprobe 成功退出但没有任何输出。
    EmptyOutput,
    /// 读取失败（文案已按 3FUI 逐字生成）。
    Error(String),
    /// 已取消。
    Cancelled,
}

/// 媒体流探测状态镜像接口（对应 UI `StreamProbeState`）。
pub trait StreamProbeSink: Send + Sync {
    /// 开始读取（取消标志复位、快照置 Loading）。
    fn stream_probe_begin(&self);
    /// 成功读取到结果。
    fn stream_probe_ready(&self, data: StreamSelectorData);
    /// ffprobe 成功但没有输出。
    fn stream_probe_empty_output(&self);
    /// 读取失败。
    fn stream_probe_error(&self, message: &str);
    /// 立即取消（置取消标志并把快照标为 Cancelled）。
    fn stream_probe_cancel(&self);
    /// 记录后台 ffprobe 子进程 pid（0 = 无进程）。
    fn stream_probe_set_child_pid(&self, pid: u32);
    /// 子进程退出/被回收后清空 pid。
    fn stream_probe_clear_child_pid(&self);
    /// 是否已请求取消。
    fn stream_probe_cancel_requested(&self) -> bool {
        false
    }
}

/// service 原生媒体流探测共享状态（测试/非桌面调用方）。
#[derive(Debug, Default)]
pub struct StreamProbeState {
    snapshot: Mutex<StreamProbeSnapshot>,
    cancel: AtomicBool,
    child_pid: AtomicU32,
}

impl StreamProbeState {
    /// 新建状态（Idle）。
    #[must_use]
    pub fn new() -> Arc<Self> {
        Arc::new(Self::default())
    }

    /// 当前快照。
    #[must_use]
    pub fn snapshot(&self) -> StreamProbeSnapshot {
        self.snapshot
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// 是否已请求取消。
    #[must_use]
    pub fn cancel_requested(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// 开始读取（取消标志复位、快照置 Loading）。
    pub fn begin(&self) {
        self.cancel.store(false, Ordering::SeqCst);
        self.set(StreamProbeSnapshot::Loading);
    }

    /// 成功读取到结果；若已请求取消则不覆盖 Cancelled。
    pub fn ready(&self, data: StreamSelectorData) {
        if !self.cancel_requested() {
            self.set(StreamProbeSnapshot::Ready(data));
        }
    }

    /// ffprobe 成功但没有输出。
    pub fn empty_output(&self) {
        if !self.cancel_requested() {
            self.set(StreamProbeSnapshot::EmptyOutput);
        }
    }

    /// 读取失败。
    pub fn error(&self, message: impl Into<String>) {
        if !self.cancel_requested() {
            self.set(StreamProbeSnapshot::Error(message.into()));
        }
    }

    /// 记录后台 ffprobe 子进程 pid（0 = 无进程）。
    pub fn set_child_pid(&self, pid: u32) {
        self.child_pid.store(pid, Ordering::SeqCst);
    }

    /// 当前后台 ffprobe 子进程 pid（0 = 无进程）。
    #[must_use]
    pub fn child_pid(&self) -> u32 {
        self.child_pid.load(Ordering::SeqCst)
    }

    /// 子进程退出/被回收后清空 pid。
    pub fn clear_child_pid(&self) {
        self.child_pid.store(0, Ordering::SeqCst);
    }

    /// 请求取消（后台轮询线程负责杀进程组；不立即改快照）。
    pub fn request_cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    /// 立即取消（窗口关闭/换文件）：置取消标志并把快照标为 Cancelled。
    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.set(StreamProbeSnapshot::Cancelled);
    }

    fn set(&self, snapshot: StreamProbeSnapshot) {
        if let Ok(mut guard) = self.snapshot.lock() {
            *guard = snapshot;
        }
    }
}

impl StreamProbeSink for StreamProbeState {
    fn stream_probe_begin(&self) {
        self.begin();
    }

    fn stream_probe_ready(&self, data: StreamSelectorData) {
        self.ready(data);
    }

    fn stream_probe_empty_output(&self) {
        self.empty_output();
    }

    fn stream_probe_error(&self, message: &str) {
        self.error(message);
    }

    fn stream_probe_cancel(&self) {
        self.cancel();
    }

    fn stream_probe_set_child_pid(&self, pid: u32) {
        self.set_child_pid(pid);
    }

    fn stream_probe_clear_child_pid(&self) {
        self.clear_child_pid();
    }

    fn stream_probe_cancel_requested(&self) -> bool {
        self.cancel_requested()
    }
}

// ---------------------------------------------------------------------------
// 进程注入端口（ProcessRunner / ProcessControl）
// ---------------------------------------------------------------------------

/// 工具子进程标准流配置。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessStdio {
    /// 空设备（`/dev/null` / `NUL`）。
    Null,
    /// 管道（由调用方读取）。
    Piped,
    /// 继承父进程。
    Inherit,
}

/// 一次工具子进程启动/输出规格（纯数据，不绑定真实平台 `Command` 构造细节）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessSpec {
    /// 可执行程序路径。
    pub program: PathBuf,
    /// 参数列表（不含程序名）。
    pub args: Vec<String>,
    /// 标准输入。
    pub stdin: ProcessStdio,
    /// 标准输出。
    pub stdout: ProcessStdio,
    /// 标准错误。
    pub stderr: ProcessStdio,
    /// 后台运行：Unix 独立进程组 / Windows 隐藏控制台（由 `ProcessControl` 配置）。
    pub background: bool,
}

impl ProcessSpec {
    /// 后台启动子进程规格（stdin/stdout/stderr/background 显式指定）。
    #[must_use]
    pub fn spawn(
        program: impl Into<PathBuf>,
        args: Vec<String>,
        stdin: ProcessStdio,
        stdout: ProcessStdio,
        stderr: ProcessStdio,
        background: bool,
    ) -> Self {
        Self {
            program: program.into(),
            args,
            stdin,
            stdout,
            stderr,
            background,
        }
    }

    /// 短命令输出规格（stdin 置空、stdout/stderr 管道，后台标志由调用方补充）。
    #[must_use]
    pub fn output(program: impl Into<PathBuf>, args: Vec<String>) -> Self {
        Self {
            program: program.into(),
            args,
            stdin: ProcessStdio::Null,
            stdout: ProcessStdio::Piped,
            stderr: ProcessStdio::Piped,
            background: false,
        }
    }
}

/// 工具子进程启动端口（生产默认走 `system`；测试可注入 fake/脚本）。
///
/// `control` 由调用方传入，使 `background` 规格可由 [`ProcessControl`] 统一配置
/// （Unix 独立进程组 / Windows 隐藏控制台），测试 fake 可记录而不接触真实平台。
pub trait ProcessRunner: Send + Sync {
    /// 按规格启动子进程。
    fn spawn(&self, spec: &ProcessSpec, control: &dyn ProcessControl) -> std::io::Result<Child>;
    /// 按规格运行并等待短命令输出。
    fn output(&self, spec: &ProcessSpec, control: &dyn ProcessControl) -> std::io::Result<Output>;
}

/// 工具子进程控制端口（后台创建标志 + 进程组/进程树终止）。
pub trait ProcessControl: Send + Sync {
    /// 配置后台运行（Unix 独立进程组 / Windows 隐藏控制台）。
    fn configure_background(&self, command: &mut Command);
    /// 向进程组/进程树发送终止信号（不持有 Child 时的同步取消用）。
    fn terminate_process_group(&self, pid: u32);
}

/// 生产 `ProcessControl`：Unix 独立进程组 + `kill -KILL -pgid`；Windows 隐藏控制台 +
/// 原生进程树终止（与旧 `configure_background_command`/`kill_process_group_id` 一致）。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemProcessControl;

impl ProcessControl for SystemProcessControl {
    fn configure_background(&self, command: &mut Command) {
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        ffmpegfreeui_rs_platform::command::configure(command);
    }

    fn terminate_process_group(&self, pid: u32) {
        #[cfg(windows)]
        {
            // 原生 Toolhelp + TerminateProcess：不启动 taskkill 控制台子进程。
            ffmpegfreeui_rs_platform::process::terminate_process_tree(pid);
        }
        #[cfg(unix)]
        {
            let _ = std::process::Command::new("kill")
                .args(["-KILL", &format!("-{pid}")])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

/// 生产 `ProcessRunner`：通过 `platform::command` 构造命令（Windows 隐藏控制台），按规格设置
/// 标准流，并在 `background` 时委托 [`ProcessControl::configure_background`]。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemProcessRunner;

impl SystemProcessRunner {
    fn build(spec: &ProcessSpec, control: &dyn ProcessControl) -> Command {
        let mut command = ffmpegfreeui_rs_platform::command::new(&spec.program);
        command.args(&spec.args);
        command
            .stdin(stdio(spec.stdin))
            .stdout(stdio(spec.stdout))
            .stderr(stdio(spec.stderr));
        if spec.background {
            control.configure_background(&mut command);
        }
        command
    }
}

impl ProcessRunner for SystemProcessRunner {
    fn spawn(&self, spec: &ProcessSpec, control: &dyn ProcessControl) -> std::io::Result<Child> {
        Self::build(spec, control).spawn()
    }

    fn output(&self, spec: &ProcessSpec, control: &dyn ProcessControl) -> std::io::Result<Output> {
        Self::build(spec, control).output()
    }
}

fn stdio(kind: ProcessStdio) -> Stdio {
    match kind {
        ProcessStdio::Null => Stdio::null(),
        ProcessStdio::Piped => Stdio::piped(),
        ProcessStdio::Inherit => Stdio::inherit(),
    }
}

/// 工具层进程注入组合（`ProcessRunner` + `ProcessControl`）。
///
/// 生产用 [`ToolProcess::platform`]；测试用 [`ToolProcess::new`] 注入 fake/脚本 runner 与
/// 记录型 control（不直接触发真实平台探测/终止）。
#[derive(Clone)]
pub struct ToolProcess {
    runner: Arc<dyn ProcessRunner>,
    control: Arc<dyn ProcessControl>,
}

impl ToolProcess {
    /// 生产实现（`SystemProcessRunner` + `SystemProcessControl`）。
    #[must_use]
    pub fn platform() -> Self {
        Self::new(
            Arc::new(SystemProcessRunner),
            Arc::new(SystemProcessControl),
        )
    }

    /// 注入自定义 runner/control（测试/高级调用方）。
    #[must_use]
    pub fn new(runner: Arc<dyn ProcessRunner>, control: Arc<dyn ProcessControl>) -> Self {
        Self { runner, control }
    }

    /// 启动子进程。
    pub fn spawn(&self, spec: &ProcessSpec) -> std::io::Result<Child> {
        self.runner.spawn(spec, self.control.as_ref())
    }

    /// 运行并等待输出。
    pub fn output(&self, spec: &ProcessSpec) -> std::io::Result<Output> {
        self.runner.output(spec, self.control.as_ref())
    }

    /// 只终止进程组/进程树（同步取消；由轮询线程收尸）。
    pub fn terminate_process_group(&self, pid: u32) {
        self.control.terminate_process_group(pid);
    }

    /// 终止进程组并收尸（`kill -KILL` 进程组 + `child.kill/wait`）。
    pub fn terminate_child(&self, child: &mut Child) {
        self.control.terminate_process_group(child.id());
        let _ = child.kill();
        let _ = child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;

    use ffmpegfreeui_rs_core::tools::bitrate::BitratePoint;

    use crate::api::error::ErrorCode;
    use crate::api::tools::BITRATE_POINTS_PAGE_LIMIT_MAX;

    fn test_analysis(points: usize) -> BitrateAnalysis {
        BitrateAnalysis {
            points: (0..points)
                .map(|index| BitratePoint {
                    time: index as f64,
                    kbps: 100.0 + index as f64,
                    kilobits: 100.0 + index as f64,
                    duration: 1.0,
                    video_frames: 1,
                    audio_packets: 0,
                    keyframes: 0,
                })
                .collect(),
            avg_kbps: 100.0,
            min_kbps: 50.0,
            max_kbps: 150.0,
            duration: points as f64,
            has_video: true,
            has_audio: false,
        }
    }

    fn registry() -> Arc<Mutex<RunRegistry>> {
        Arc::new(Mutex::new(RunRegistry::default()))
    }

    fn start_bitrate_run(registry: &Arc<Mutex<RunRegistry>>, files: usize) -> (RunHandle, String) {
        let (handle, id) = start_run(registry, ToolKind::Bitrate);
        handle.bitrate_begin(files);
        (handle, id)
    }

    fn finish_bitrate_run(registry: &Arc<Mutex<RunRegistry>>, points: usize) -> String {
        let (handle, id) = start_bitrate_run(registry, 1);
        handle.bitrate_set_result(0, test_analysis(points));
        handle.complete(Vec::new());
        id
    }

    fn finish_extract_run(registry: &Arc<Mutex<RunRegistry>>) -> String {
        let (handle, id) = start_run(registry, ToolKind::Extract);
        handle.complete(Vec::new());
        id
    }

    fn finish_quality_run(registry: &Arc<Mutex<RunRegistry>>) -> String {
        let (handle, id) = start_run(registry, ToolKind::Quality);
        handle.complete(Vec::new());
        id
    }

    fn page_error(
        registry: &Arc<Mutex<RunRegistry>>,
        id: &str,
        index: usize,
        offset: usize,
        limit: usize,
    ) -> ApiError {
        bitrate_points_page(registry, id, index, offset, limit).expect_err("应返回明确错误")
    }

    #[test]
    fn summary_and_points_are_stored_separately_and_page_accessor_validates() {
        let registry = registry();
        let (handle, id) = start_bitrate_run(&registry, 1);
        handle.bitrate_set_streams(0, "v:0, a:0".to_owned(), "v:0, a:0".to_owned(), 3.0);
        handle.bitrate_set_result(0, test_analysis(5));
        // 运行中省略 bitrate；points 仅终态可读。
        let running = run_status(&registry, &id).expect("运行中状态");
        assert!(
            running.bitrate.is_none(),
            "运行中应省略 bitrate：{running:?}"
        );
        let error = page_error(&registry, &id, 0, 0, 8_192);
        assert_eq!(error.code, ErrorCode::Conflict);
        assert!(error.message.contains("运行尚未结束"), "{}", error.message);

        handle.complete(Vec::new());
        let done = run_status(&registry, &id).expect("终态状态");
        let bitrate = done.bitrate.as_ref().expect("终态 bitrate");
        let file = &bitrate.files[0];
        let summary = file.analysis.as_ref().expect("摘要");
        assert_eq!(summary.point_count, 5);
        assert_eq!(summary.avg_kbps, 100.0);
        assert_eq!(summary.min_kbps, 50.0);
        assert_eq!(summary.max_kbps, 150.0);
        assert_eq!(summary.duration, 5.0);
        assert!(summary.has_video);
        assert!(!summary.has_audio);
        let value = serde_json::to_value(&done).expect("序列化终态");
        assert!(
            value["bitrate"]["files"][0]["analysis"]
                .get("points")
                .is_none(),
            "终态 DTO 不得含 points：{value}"
        );
        assert_eq!(value["bitrate"]["files"][0]["analysis"]["point_count"], 5);

        let page = bitrate_points_page(&registry, &id, 0, 0, 2).expect("第一页");
        assert_eq!((page.offset, page.limit, page.total), (0, 2, 5));
        assert_eq!(page.points.len(), 2);
        assert_eq!(page.points[0].time, 0.0);
        assert_eq!(page.points[1].time, 1.0);
        let page = bitrate_points_page(&registry, &id, 0, 4, 10).expect("末页");
        assert_eq!(page.points.len(), 1);
        assert_eq!(page.points[0].time, 4.0);
        let page = bitrate_points_page(&registry, &id, 0, 5, 10).expect("offset==total 空页");
        assert_eq!(page.total, 5);
        assert!(page.points.is_empty());
        let error = page_error(&registry, &id, 0, 6, 10);
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        let error = page_error(&registry, &id, 0, 0, 0);
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        let error = page_error(&registry, &id, 0, 0, BITRATE_POINTS_PAGE_LIMIT_MAX + 1);
        assert_eq!(error.code, ErrorCode::InvalidRequest);
        let error = page_error(&registry, &id, 1, 0, 10);
        assert_eq!(error.code, ErrorCode::NotFound);
        let error = page_error(&registry, "missing-run", 0, 0, 10);
        assert_eq!(error.code, ErrorCode::RunNotFound);

        let extract = finish_extract_run(&registry);
        let error = page_error(&registry, &extract, 0, 0, 10);
        assert_eq!(error.code, ErrorCode::Conflict);
        assert!(
            error.message.contains("不是比特率运行"),
            "{}",
            error.message
        );

        let (handle, id) = start_bitrate_run(&registry, 1);
        handle.complete(Vec::new());
        let error = page_error(&registry, &id, 0, 0, 10);
        assert_eq!(error.code, ErrorCode::Conflict);
        assert!(
            error.message.contains("该文件没有可用的比特率结果"),
            "{}",
            error.message
        );
    }

    #[test]
    fn new_bitrate_terminal_clears_other_terminal_points_but_keeps_summaries() {
        let registry = registry();
        let old = finish_bitrate_run(&registry, 4);
        let extract = finish_extract_run(&registry);
        let quality = finish_quality_run(&registry);
        let (active, active_id) = start_bitrate_run(&registry, 1);
        active.bitrate_set_result(0, test_analysis(2));
        // 新运行 active 期间，旧 terminal 的 points 仍可读。
        let page = bitrate_points_page(&registry, &old, 0, 0, 10).expect("active 时旧点仍可读");
        assert_eq!(page.total, 4);

        active.complete(Vec::new());
        let old_dto = run_status(&registry, &old).expect("旧记录仍在");
        let old_summary = old_dto.bitrate.as_ref().unwrap().files[0]
            .analysis
            .as_ref()
            .expect("旧摘要保留");
        assert_eq!(
            old_summary.point_count, 4,
            "清理 points 后 point_count 仍保留"
        );
        let error = page_error(&registry, &old, 0, 0, 10);
        assert_eq!(error.code, ErrorCode::Conflict);
        assert!(
            error.message.contains("比特率结果已清理"),
            "{}",
            error.message
        );
        let page = bitrate_points_page(&registry, &active_id, 0, 0, 10).expect("当前终态点数");
        assert_eq!(page.total, 2);
        // 其他工具记录不受 bitrate points 清理影响。
        assert!(run_status(&registry, &extract).is_some());
        assert!(run_status(&registry, &quality).is_some());
        // 其他工具终态淘汰也不影响 bitrate 记录点数。
        for _ in 0..(MAX_TERMINAL_RUNS_PER_TOOL + 2) {
            let _ = finish_extract_run(&registry);
            let _ = finish_quality_run(&registry);
        }
        assert!(run_status(&registry, &active_id).is_some());
        let page = bitrate_points_page(&registry, &active_id, 0, 0, 10).expect("其他工具不影响点");
        assert_eq!(page.total, 2);
    }

    #[test]
    fn terminal_records_are_capped_per_tool_and_active_records_are_never_evicted() {
        let registry = registry();
        let ids: Vec<String> = (0..=MAX_TERMINAL_RUNS_PER_TOOL)
            .map(|_| finish_extract_run(&registry))
            .collect();
        assert!(
            run_status(&registry, &ids[0]).is_none(),
            "超过上限后最旧的 terminal 记录应被淘汰"
        );
        for id in &ids[1..] {
            assert!(run_status(&registry, id).is_some(), "其余记录应保留：{id}");
        }
        assert_eq!(ids.len(), MAX_TERMINAL_RUNS_PER_TOOL + 1);

        // active 记录永不淘汰（直接构造注册表以覆盖“存在超限 terminal 且同工具仍有 active”场景）。
        let mut guard = RunRegistry::default();
        for index in 0..MAX_TERMINAL_RUNS_PER_TOOL {
            guard.records.push(RunRecord {
                id: format!("extract-old-{index}"),
                tool: ToolKind::Extract,
                state: ToolRunState::Completed {
                    outputs: Vec::new(),
                },
                cancel: Arc::new(AtomicBool::new(false)),
                bitrate: None,
                bitrate_points: None,
                active: false,
            });
        }
        guard.records.push(RunRecord {
            id: "extract-active".to_owned(),
            tool: ToolKind::Extract,
            state: ToolRunState::Running {
                percent: Some(0.0),
                message: None,
            },
            cancel: Arc::new(AtomicBool::new(false)),
            bitrate: None,
            bitrate_points: None,
            active: true,
        });
        guard.records.push(RunRecord {
            id: "extract-new".to_owned(),
            tool: ToolKind::Extract,
            state: ToolRunState::Completed {
                outputs: Vec::new(),
            },
            cancel: Arc::new(AtomicBool::new(false)),
            bitrate: None,
            bitrate_points: None,
            active: false,
        });
        guard.evict_terminal_records(ToolKind::Extract);
        assert!(
            guard
                .records
                .iter()
                .any(|record| record.id == "extract-active"),
            "active 记录不得被淘汰"
        );
        assert!(
            guard
                .records
                .iter()
                .all(|record| record.id != "extract-old-0"),
            "应淘汰最旧 terminal 记录"
        );
        let terminal = guard
            .records
            .iter()
            .filter(|record| record.tool == ToolKind::Extract && !record.state.is_running())
            .count();
        assert_eq!(terminal, MAX_TERMINAL_RUNS_PER_TOOL);
    }

    #[test]
    fn bitrate_terminal_records_are_capped_and_evicted_ids_are_not_found() {
        let registry = registry();
        let ids: Vec<String> = (0..=MAX_TERMINAL_RUNS_PER_TOOL)
            .map(|_| finish_bitrate_run(&registry, 1))
            .collect();
        assert!(run_status(&registry, &ids[0]).is_none());
        let error = page_error(&registry, &ids[0], 0, 0, 10);
        assert_eq!(error.code, ErrorCode::RunNotFound);
        for id in &ids[1..] {
            assert!(run_status(&registry, id).is_some());
        }
        // 最新终态带点；旧终态摘要仍在但 points 被清理。
        let newest =
            bitrate_points_page(&registry, ids.last().unwrap(), 0, 0, 10).expect("最新终态点数");
        assert_eq!(newest.total, 1);
        let previous = bitrate_points_page(&registry, &ids[ids.len() - 2], 0, 0, 10)
            .expect_err("旧终态点数已清理");
        assert_eq!(previous.code, ErrorCode::Conflict);
        assert!(previous.message.contains("比特率结果已清理"));
    }

    #[test]
    fn points_pages_and_status_queries_are_safe_under_concurrent_starts() {
        let registry = registry();
        let (handle, id) = start_bitrate_run(&registry, 1);
        handle.bitrate_set_result(0, test_analysis(200));
        handle.complete(Vec::new());
        let barrier = Arc::new(Barrier::new(5));
        let mut threads = Vec::new();
        for _ in 0..3 {
            let registry = Arc::clone(&registry);
            let id = id.clone();
            let barrier = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                for _ in 0..200 {
                    let _ = run_status(&registry, &id);
                    match bitrate_points_page(&registry, &id, 0, 0, 64) {
                        Ok(page) => assert_eq!(page.points.len(), 64.min(page.total)),
                        Err(error) => assert!(
                            matches!(error.code, ErrorCode::Conflict | ErrorCode::RunNotFound),
                            "并发读取不应出现其他错误：{error:?}"
                        ),
                    }
                }
            }));
        }
        {
            let registry = Arc::clone(&registry);
            let barrier = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                for _ in 0..20 {
                    let _ = finish_extract_run(&registry);
                    let _ = finish_quality_run(&registry);
                    let (handle, _id) = start_run(&registry, ToolKind::Bitrate);
                    handle.bitrate_begin(1);
                    handle.bitrate_set_result(0, test_analysis(10));
                    handle.complete(Vec::new());
                }
            }));
        }
        {
            let registry = Arc::clone(&registry);
            let barrier = Arc::clone(&barrier);
            threads.push(std::thread::spawn(move || {
                barrier.wait();
                for _ in 0..20 {
                    let _ = finish_bitrate_run(&registry, 1);
                }
            }));
        }
        for thread in threads {
            thread.join().expect("并发线程不应 panic");
        }
    }
}
