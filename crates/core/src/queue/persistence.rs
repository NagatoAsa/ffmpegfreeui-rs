//! 编码队列持久化：v3（`3FUI Queue Journal v3`，见子模块 [`journal_v3`]）。
//!
//! 行为对齐 3FUI 6.6.9+ 队列持久化（行为参考、Rust 独立实现）：首行精确
//! [`JOURNAL_FORMAT_LINE`]，检查点头未压缩、任务/增量行 `base64(gzip(JSON))`、预设表去重、
//! 主备双写、尾行 LF 提交标记、损坏归档 `.corrupt-<32hex>`、旧格式不读取不归档不迁移。
//! 读写/写入线程协议见 [`journal_v3`]；本模块保留逻辑快照模型（[`QueueFile`]、
//! [`TaskSnapshot`]、[`StepSnapshot`]、[`ProgressSnapshot`]）与低层原子文件工具。
//!
//! v0.11.0 起不再提供旧 v2 journal / 旧全量 JSON 兼容读取、旧 pending 缓存迁移；
//! 引擎恢复/保存见 `engine.rs`，旧 pending 清理辅助见 `cache.rs` 与 [`journal_v3`]。

use crate::time::{Duration, SystemTime, UNIX_EPOCH};
use std::fs;
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::ffmpeg::{ALL_FFMPEG_FEATURES, FfmpegFeature};
use crate::preset::{CommandStage, PresetV6};
use crate::queue::{Progress, Step, StepState, Task, TaskId, TaskState};
use crate::settings::DataPaths;

pub mod journal_v3;

/// 队列持久化文件名（3FUI `Path.Combine(Application.StartupPath, "QueueTasks.json")`）。
pub const QUEUE_FILE_NAME: &str = "QueueTasks.json";

/// 队列持久化备份文件后缀（3FUI 6.6.0 `持久化备份路径 = 持久化路径 & ".bak"`）。
pub const QUEUE_BACKUP_SUFFIX: &str = ".bak";

/// 逻辑快照 schema 版本（[`QueueFile`] 逻辑模型字段；不写入 v3 wire）。
pub const QUEUE_FILE_VERSION: u32 = 1;

/// 压缩阈值下限：累计增量字节 ≥ max(此值, 检查点字节数) 时下次保存重写完整检查点。
pub const JOURNAL_COMPACT_MIN_BYTES: u64 = 4 * 1024 * 1024;

// ---- v3 持久化导出（引擎/测试通过本模块或 queue 根使用） ----

pub use journal_v3::{
    BeginWrite, JOURNAL_COMPACT_RETRY, JOURNAL_FORMAT_LINE, JournalLoad, JournalWriter,
    JournalWriterCommand, JournalWriterEvent, LoadedJournal, QUEUE_SAVE_DEBOUNCE, SnapshotRequest,
    SnapshotResponse, WriteFailure, WriteFinished, WriteKind, WriteSummary, WriterSeed,
    delete_legacy_pending_caches, legacy_pending_cache_paths, load_journal,
};

/// 低层持久化文件工具错误（供 [`write_atomic`]、[`append_journal_line`] 等使用）。
#[derive(Debug, thiserror::Error)]
pub enum PersistError {
    /// 读取/写入/删除队列文件失败。
    #[error("队列文件 {path} 读写失败：{source}")]
    Io {
        /// 出错的文件（或目录）路径。
        path: PathBuf,
        /// 底层 IO 错误。
        #[source]
        source: std::io::Error,
    },
}

/// 队列逻辑快照（v3 读取结果与任务快照转换的统一模型）。
///
/// 旧版文件里 `version` / `tasks` **必填**：缺失时 serde 报错（调用方保留原文件），
/// 避免 `{}` 或异种 JSON 被静默当成「版本 1 的空队列」并在下次保存时删掉原文件。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueueFile {
    /// schema 版本（固定 [`QUEUE_FILE_VERSION`]）。
    pub version: u32,
    /// 保存时间（UTC RFC 3339 字符串；仅供排查，不参与逻辑；缺省可读）。
    #[serde(default)]
    pub saved_at_utc: String,
    /// 任务快照列表（顺序即队列顺序）。
    pub tasks: Vec<TaskSnapshot>,
}

impl Default for QueueFile {
    fn default() -> Self {
        Self {
            version: QUEUE_FILE_VERSION,
            saved_at_utc: String::new(),
            tasks: Vec::new(),
        }
    }
}

impl QueueFile {
    /// 由任务快照列表新建（自动填 `version` 与当前 UTC 时间）。
    pub fn new(tasks: Vec<TaskSnapshot>) -> Self {
        Self {
            version: QUEUE_FILE_VERSION,
            saved_at_utc: utc_now_rfc3339(),
            tasks,
        }
    }

    /// 由运行中的任务生成快照文件（保存入口的便捷封装）。
    pub fn from_tasks(tasks: &[Task]) -> Self {
        Self::new(tasks.iter().map(TaskSnapshot::from_task).collect())
    }

    /// 快照列表 → 任务列表（状态归一/PID 校验由引擎层完成）。
    pub fn to_tasks(&self) -> Vec<Task> {
        self.tasks.iter().map(TaskSnapshot::to_task).collect()
    }

    /// 没有任务。
    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }
}

/// 逻辑快照 FFmpeg 功能默认值与 wire 解析（容错；v3 `FFmpeg功能` 读取复用）。
fn default_ffmpeg_feature() -> FfmpegFeature {
    FfmpegFeature::PrimaryEncode
}

fn is_primary_ffmpeg_feature(feature: &FfmpegFeature) -> bool {
    *feature == FfmpegFeature::PrimaryEncode
}

/// 解析 3FUI `FFmpeg功能` wire 值：中文成员名/数值 0..7；缺失/空/未知/非法值回退主要编码任务并告警。
pub(crate) fn parse_ffmpeg_feature_wire(value: &serde_json::Value) -> FfmpegFeature {
    let parsed = match value {
        serde_json::Value::Null => Some(FfmpegFeature::PrimaryEncode),
        serde_json::Value::String(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                Some(FfmpegFeature::PrimaryEncode)
            } else if let Ok(number) = trimmed.parse::<i64>() {
                index_to_feature(number)
            } else {
                FfmpegFeature::from_3fui_name(trimmed)
            }
        }
        serde_json::Value::Number(number) => number.as_i64().and_then(index_to_feature),
        _ => None,
    };
    match parsed {
        Some(feature) => feature,
        None => {
            eprintln!(
                "[ffmpegfreeui-rs][警告] 队列任务的 FFmpeg功能 值无效（{value}），已回退为主要编码任务"
            );
            FfmpegFeature::PrimaryEncode
        }
    }
}

fn index_to_feature(index: i64) -> Option<FfmpegFeature> {
    usize::try_from(index)
        .ok()
        .and_then(|index| ALL_FFMPEG_FEATURES.get(index).copied())
}

/// 逻辑快照 `TaskSnapshot` 的 `ffmpeg_feature` 字段适配：非默认值写中文功能名，读取容错回退默认。
mod ffmpeg_feature_codec {
    use super::*;

    pub(super) fn serialize<S: serde::Serializer>(
        feature: &FfmpegFeature,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(feature.to_3fui_name())
    }

    pub(super) fn deserialize<'de, D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> Result<FfmpegFeature, D::Error> {
        let value = serde_json::Value::deserialize(deserializer)?;
        Ok(parse_ffmpeg_feature_wire(&value))
    }
}

/// 逻辑快照的预设字段适配：模型共享 `Arc<PresetV6>`，逻辑 JSON 字段仍内嵌预设内容
/// （读取时为每个任务分配新 Arc，不做去重；v3 wire 预设表去重由 [`journal_v3`] 处理）。
///
/// 预设表去重/gzip 等 v3 wire 规则由后续持久化任务实现，不在本模块此次机械适配中引入。
mod arc_preset {
    use std::sync::Arc;

    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    use crate::preset::PresetV6;

    pub(super) fn serialize<S: Serializer>(
        value: &Option<Arc<PresetV6>>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        value.as_deref().serialize(serializer)
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Arc<PresetV6>>, D::Error> {
        Option::<PresetV6>::deserialize(deserializer).map(|preset| preset.map(Arc::new))
    }
}

/// 单个任务的持久化快照（3FUI `编码任务快照_v6` + 恢复进程信息）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TaskSnapshot {
    /// 任务 ID（3FUI GUID "N"；恢复时保留）。
    pub id: TaskId,
    /// 任务名称。
    pub name: String,
    /// 输入文件。
    pub input: PathBuf,
    /// 输出文件。
    pub output: PathBuf,
    /// 输出文件是否由自动命名生成。
    pub output_auto_named: bool,
    /// 预设（命令行任务为 `None`；逻辑快照共享不可变 Arc，v2 JSON 仍内嵌预设内容）。
    #[serde(default, with = "arc_preset")]
    pub preset: Option<Arc<PresetV6>>,
    /// 现成命令行 argv（集成工具任务）。
    pub command_line: Option<Vec<String>>,
    /// FFmpeg 功能（3FUI `FFmpeg功能`；默认主要编码任务；逻辑 JSON 省略默认值）。
    #[serde(
        default = "default_ffmpeg_feature",
        skip_serializing_if = "is_primary_ffmpeg_feature",
        with = "ffmpeg_feature_codec"
    )]
    pub ffmpeg_feature: FfmpegFeature,
    /// 任务状态（3FUI 数值；读取兼容成员名/中文名）。
    pub state: TaskState,
    /// 完成后自动调度队列（3FUI `完成后自动调度队列`，默认 `True`）。
    pub schedule_after_completion: bool,
    /// 编码步骤快照（不含输出缓存/退出码等运行态）。
    pub steps: Vec<StepSnapshot>,
    /// 当前步骤索引（-1 = 无）。
    pub current_step: i32,
    /// 是否允许自动启动（恢复策略由引擎层决定）。
    pub allow_auto_start: bool,
    /// 是否被手动停止。
    pub manual_stop: bool,
    /// 进度快照。
    pub progress: ProgressSnapshot,
    /// 输入文件大小（字节，0 = 未知）。
    pub input_size: u64,
    /// 媒体总时长（秒，`None` = 未知）。
    pub media_duration: Option<f64>,
    /// AviSynth 帧服务器缓存脚本路径（3FUI `AviSynthCachePath`）。
    pub avisynth_cache_path: String,
    /// VapourSynth 帧服务器缓存脚本路径（3FUI `VapourSynthCachePath`）。
    pub vapoursynth_cache_path: String,
    /// 已保存耗时（毫秒；3FUI `已保存耗时`，恢复后与新的计时器叠加）。
    pub saved_elapsed_ms: u64,
    /// 恢复进程信息（3FUI `恢复进程ID/进程启动时间Utc/恢复输出大小KB`；
    /// 仅「正在处理/已暂停」且有子进程时非空）。
    pub restored: Option<RestoredProcess>,
}

impl Default for TaskSnapshot {
    fn default() -> Self {
        Self {
            id: TaskId::default(),
            name: String::new(),
            input: PathBuf::new(),
            output: PathBuf::new(),
            output_auto_named: false,
            preset: None,
            command_line: None,
            ffmpeg_feature: FfmpegFeature::PrimaryEncode,
            state: TaskState::Pending,
            schedule_after_completion: true,
            steps: Vec::new(),
            current_step: -1,
            allow_auto_start: true,
            manual_stop: false,
            progress: ProgressSnapshot::default(),
            input_size: 0,
            media_duration: None,
            avisynth_cache_path: String::new(),
            vapoursynth_cache_path: String::new(),
            saved_elapsed_ms: 0,
            restored: None,
        }
    }
}

impl TaskSnapshot {
    /// 由运行中的任务生成快照。
    pub fn from_task(task: &Task) -> Self {
        Self {
            id: task.id.clone(),
            name: task.name.clone(),
            input: task.input.clone(),
            output: task.output.clone(),
            output_auto_named: task.output_auto_named,
            preset: task.preset.clone(),
            command_line: task.command_line.clone(),
            ffmpeg_feature: task.ffmpeg_feature,
            state: task.state,
            // 3FUI `完成后自动调度队列`（默认 True；混流/合并任务为 False）。
            schedule_after_completion: task.schedule_after_completion,
            steps: task.steps.iter().map(StepSnapshot::from_step).collect(),
            current_step: task.current_step,
            allow_auto_start: task.allow_auto_start,
            manual_stop: task.manual_stop,
            progress: ProgressSnapshot::from_progress(&task.progress),
            input_size: task.input_size,
            media_duration: task.media_duration,
            // 3FUI `AviSynthCachePath`/`VapourSynthCachePath`：当前 Task 不保存脚本路径，
            // 恢复时由引擎按任务 ID 重算（`command::frameserver` 派生规则）。
            avisynth_cache_path: String::new(),
            vapoursynth_cache_path: String::new(),
            // 3FUI `已保存耗时 = 总耗时`（已保存耗时 + 计时器）。
            saved_elapsed_ms: task.total_elapsed().as_millis() as u64,
            restored: restored_process_from_task(task),
        }
    }

    /// 快照 → 任务基础数据（状态归一 / PID 存活校验 / 自动启动抑制由引擎层决定）。
    pub fn to_task(&self) -> Task {
        let mut task = match (&self.preset, &self.command_line) {
            (Some(preset), _) => Task::new_preset(self.input.clone(), Arc::clone(preset)),
            (None, Some(argv)) => Task::new_command_line(self.name.clone(), argv.clone()),
            // 理论不可达（保存入口保证预设/命令行至少一个非空）：保底为空命令行任务。
            (None, None) => Task::new_command_line(self.name.clone(), Vec::new()),
        };
        task.id = self.id.clone();
        task.name = self.name.clone();
        task.input = self.input.clone();
        task.output = self.output.clone();
        task.output_auto_named = self.output_auto_named;
        task.ffmpeg_feature = self.ffmpeg_feature;
        task.state = self.state;
        task.steps = self.steps.iter().map(StepSnapshot::to_step).collect();
        task.current_step = self.current_step;
        task.allow_auto_start = self.allow_auto_start;
        task.manual_stop = self.manual_stop;
        task.schedule_after_completion = self.schedule_after_completion;
        // 恢复进程身份：交给引擎层做 PID 复用校验（内存身份用 starttime + boot_id；
        // v3 恢复用进程绝对启动时间），通过后由 `Task::restore_disconnected`
        // 置断开态，失败则归一「已停止」。
        task.saved_process = self.restored.clone();
        task.saved_elapsed = Duration::from_millis(self.saved_elapsed_ms);
        task.progress = self.progress.to_progress();
        task.input_size = self.input_size;
        task.media_duration = self.media_duration;
        // `avisynth_cache_path`/`vapoursynth_cache_path` 由帧服务器脚本派生规则重算。
        task
    }
}

/// 由任务的保存身份（或当前 PID 回退）生成恢复进程信息。
///
/// 3FUI `编码队列持久化_v6.vb:107`：
/// `.恢复输出大小KB = If(task.进度 Is Nothing, task.恢复输出大小KB, task.进度.输出大小KB)`
/// —— 保存时优先用当前进度里的输出大小（本项目的 `task.progress` 恒存在，故始终以
/// `task.progress.size_kb` 覆盖 `saved_process.saved_output_kb`，不看 spawn 时写入的 0）。
fn restored_process_from_task(task: &Task) -> Option<RestoredProcess> {
    let mut process = match &task.saved_process {
        Some(process) => process.clone(),
        // 回退：引擎只填了 `process_id`（进程刚启动、身份尚未补填）时至少保留 PID。
        None => RestoredProcess {
            pid: task.process_id?,
            start_ticks: 0,
            boot_id: String::new(),
            start_time_utc_ms: None,
            saved_output_kb: 0,
        },
    };
    process.saved_output_kb = task.progress.size_kb;
    Some(process)
}

/// 编码步骤快照（3FUI `编码步骤快照_v6`；不含运行态的 `输出缓存`/退出码）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StepSnapshot {
    /// 命令行阶段（3FUI 枚举成员名）。
    pub stage: CommandStage,
    /// 显示名称。
    pub display_name: String,
    /// 命令行显示字符串。
    pub command_line: String,
    /// 实际执行文件名。
    pub actual_program: String,
    /// 实际执行参数。
    pub actual_args: String,
    /// 滤镜图。
    pub filter_graph: String,
    /// `-map` 参数文本。
    pub map_args: String,
    /// 输出滤镜参数文本。
    pub output_filter_args: String,
    /// 是否需要媒体总时长。
    pub needs_media_duration: bool,
    /// 说明/备注。
    pub note: String,
    /// 步骤状态。
    pub state: StepState,
}

impl Default for StepSnapshot {
    fn default() -> Self {
        Self {
            stage: CommandStage::default(),
            display_name: String::new(),
            command_line: String::new(),
            actual_program: String::new(),
            actual_args: String::new(),
            filter_graph: String::new(),
            map_args: String::new(),
            output_filter_args: String::new(),
            needs_media_duration: false,
            note: String::new(),
            state: StepState::Pending,
        }
    }
}

impl StepSnapshot {
    /// 由步骤生成快照（忽略输出缓存/退出码）。
    pub fn from_step(step: &Step) -> Self {
        Self {
            stage: step.stage,
            display_name: step.display_name.clone(),
            command_line: step.command_line.clone(),
            actual_program: step.actual_program.clone(),
            actual_args: step.actual_args.clone(),
            filter_graph: step.filter_graph.clone(),
            map_args: step.map_args.clone(),
            output_filter_args: step.output_filter_args.clone(),
            needs_media_duration: step.needs_media_duration,
            note: step.note.clone(),
            state: step.state,
        }
    }

    /// 快照 → 步骤（输出缓存/退出码为空）。
    pub fn to_step(&self) -> Step {
        Step {
            stage: self.stage,
            display_name: self.display_name.clone(),
            command_line: self.command_line.clone(),
            actual_program: self.actual_program.clone(),
            actual_args: self.actual_args.clone(),
            filter_graph: self.filter_graph.clone(),
            map_args: self.map_args.clone(),
            output_filter_args: self.output_filter_args.clone(),
            needs_media_duration: self.needs_media_duration,
            note: self.note.clone(),
            state: self.state,
            output_cache: Vec::new(),
            exit_code: None,
        }
    }
}

/// 进度快照（3FUI `编码进度_v6` 的可持久化字段 + ffmpegfreeui-rs 展示附加字段）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ProgressSnapshot {
    /// 当前阶段显示名。
    pub stage: String,
    /// 总时长（秒）。
    pub total_seconds: f64,
    /// 当前已处理时长（秒）。
    pub current_seconds: f64,
    /// 百分比（0.0..=1.0）。
    pub percent: f64,
    /// 百分比文本（`F1%`）。
    pub percent_text: String,
    /// 速度倍数（`speed=`）。
    pub speed: f64,
    /// 效率文本。
    pub speed_text: String,
    /// ETA 文本。
    pub eta_text: String,
    /// 输出大小（KB）。
    pub size_kb: u64,
    /// 输出大小文本。
    pub size_text: String,
    /// 预估最终大小文本。
    pub estimate_text: String,
    /// 质量文本（`q=`）。
    pub quality: String,
    /// 比特率数值（kbits/s）。
    pub bitrate: f64,
    /// 比特率文本。
    pub bitrate_text: String,
    /// 是否收到过 `progress=end`。
    pub finished: bool,
}

impl ProgressSnapshot {
    /// 由进度生成快照。
    pub fn from_progress(progress: &Progress) -> Self {
        Self {
            stage: progress.stage.clone(),
            total_seconds: progress.total_seconds,
            current_seconds: progress.current_seconds,
            percent: progress.percent,
            percent_text: progress.percent_text.clone(),
            speed: progress.speed,
            speed_text: progress.speed_text.clone(),
            eta_text: progress.eta_text.clone(),
            size_kb: progress.size_kb,
            size_text: progress.size_text.clone(),
            estimate_text: progress.estimate_text.clone(),
            quality: progress.quality.clone(),
            bitrate: progress.bitrate,
            bitrate_text: progress.bitrate_text.clone(),
            finished: progress.finished,
        }
    }

    /// 快照 → 进度。
    pub fn to_progress(&self) -> Progress {
        Progress {
            stage: self.stage.clone(),
            total_seconds: self.total_seconds,
            current_seconds: self.current_seconds,
            percent: self.percent,
            percent_text: self.percent_text.clone(),
            speed: self.speed,
            speed_text: self.speed_text.clone(),
            eta_text: self.eta_text.clone(),
            size_kb: self.size_kb,
            size_text: self.size_text.clone(),
            estimate_text: self.estimate_text.clone(),
            quality: self.quality.clone(),
            bitrate: self.bitrate,
            bitrate_text: self.bitrate_text.clone(),
            finished: self.finished,
        }
    }
}

/// 恢复进程信息（3FUI `恢复进程ID` / `进程启动时间Utc` / `恢复输出大小KB` 的等价物）。
///
/// 唯一类型定义在 [`crate::queue::engine::RestoredProcess`]（引擎持有
/// 恢复时用它做 PID 复用校验）；本模块只复用持久化 DTO 并 re-export，避免两套身份类型。
/// 字段：`pid`、`start_ticks`（`/proc/<pid>/stat` 第 22 字段 `starttime`）、
/// `boot_id`（`/proc/sys/kernel/random/boot_id`）、`start_time_utc_ms`（Unix 毫秒 UTC，
/// 平台无法提供时为 `None`）、`saved_output_kb`。
pub use crate::queue::engine::RestoredProcess;

/// 队列持久化文件路径：`DataPaths::root/QueueTasks.json`。
pub fn queue_file_path(data: &DataPaths) -> PathBuf {
    data.root.join(QUEUE_FILE_NAME)
}

/// 队列持久化备份文件路径：`<主文件>.bak`（3FUI 6.6.0 `持久化备份路径`）。
pub fn queue_backup_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(QUEUE_BACKUP_SUFFIX);
    PathBuf::from(os)
}

/// 追加一条已带换行的 journal 记录并 fsync（`O_APPEND` 原子定位；换行即提交标记）。
fn append_journal_line(path: &Path, line: &[u8]) -> Result<(), PersistError> {
    let result = (|| -> std::io::Result<()> {
        let mut file = fs::OpenOptions::new().append(true).open(path)?;
        file.write_all(line)?;
        file.flush()?;
        file.sync_all()
    })();
    result.map_err(|source| PersistError::Io {
        path: path.to_path_buf(),
        source,
    })
}

/// 读取进程身份：`(starttime, boot_id)`。
///
/// Linux 下读 `/proc/<pid>/stat` 第 22 字段 `starttime` 与
/// `/proc/sys/kernel/random/boot_id`；进程不存在/无权限/非 Linux 平台返回 `None`。
/// 恢复时用它校验「保存的 PID 仍是同一个进程」，防止 PID 复用导致误判断开或误杀
/// （安全硬化；3FUI 只比较 PID）。
pub fn process_identity(pid: u32) -> Option<(u64, String)> {
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // 第 2 字段 `comm` 可能含空格/括号：只从最后一个 ')' 之后取数值字段。
        let after_comm = stat.rsplit_once(')')?.1;
        let mut fields = after_comm.split_whitespace();
        // after_comm 的第 1 个字段是 state（第 3 字段），starttime（第 22 字段）下标为 19。
        let start_ticks = fields.nth(19)?.parse::<u64>().ok()?;
        let boot_id = fs::read_to_string("/proc/sys/kernel/random/boot_id").ok()?;
        Some((start_ticks, boot_id.trim().to_owned()))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        None
    }
}

/// 去掉 UTF-8 BOM 字节（3FUI `File.ReadAllText` 自动跳过；容忍手工编辑过的文件）。
///
/// 其余非法 UTF-8 不在这里“清洗”：交给 `serde_json::from_slice` 报错并保留文件。
fn strip_utf8_bom_bytes(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

/// 原子写临时文件名计数器（保证同进程内多次保存/并发保存的临时文件名不冲突）。
static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// 临时文件前缀：`.<file>.tmp-`（3FUI 用 `target & "." & Guid & ".tmp"`，这里用 pid+计数器）。
fn temp_file_prefix(file_name: &str) -> String {
    format!(".{file_name}.tmp-")
}

/// 清理同目录下该目标文件的历史残留临时文件（崩溃/旧版本遗留），尽力而为。
fn cleanup_stale_temps(parent: &Path, file_name: &str) {
    let prefix = temp_file_prefix(file_name);
    let Ok(entries) = fs::read_dir(parent) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(&prefix) {
            fs::remove_file(entry.path()).ok();
        }
    }
}

/// 用「同目录唯一临时文件 + 写入 + fsync + rename」原子替换文件。
pub(crate) fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), PersistError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| PersistError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .ok_or_else(|| PersistError::Io {
            path: path.to_path_buf(),
            source: std::io::Error::new(ErrorKind::InvalidInput, "队列文件路径缺少文件名"),
        })?;
    // 唯一临时文件名（同目录 + 隐藏前缀），避免并发/残留同名互相覆盖或误删他人 tmp。
    let temp_path = parent.join(format!(
        "{}{}-{}",
        temp_file_prefix(&file_name),
        crate::runtime::process_id(),
        TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let result = (|| -> std::io::Result<()> {
        let mut file = fs::File::create(&temp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        fs::rename(&temp_path, path)
    })();
    if let Err(source) = result {
        fs::remove_file(&temp_path).ok();
        return Err(PersistError::Io {
            path: path.to_path_buf(),
            source,
        });
    }
    // 目录 fsync（尽力而为）：rename 的元数据持久化；失败不影响保存结果。
    sync_parent_dir(parent);
    // 顺带清理同前缀的历史残留 tmp（崩溃/旧进程遗留），保证目录内只剩目标文件。
    cleanup_stale_temps(parent, &file_name);
    Ok(())
}

/// 删除文件；不存在视为成功（3FUI `If File.Exists(...) Then File.Delete`）。
///
/// 空队列删除时顺带清理同目标文件的历史残留 tmp。
fn remove_file(path: &Path) -> Result<(), PersistError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned());
    let result = match fs::remove_file(path) {
        Ok(()) => {
            if let Some(parent) = parent {
                sync_parent_dir(parent);
            }
            Ok(())
        }
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
        Err(source) => Err(PersistError::Io {
            path: path.to_path_buf(),
            source,
        }),
    };
    if let (Some(parent), Some(file_name)) = (parent, file_name) {
        cleanup_stale_temps(parent, &file_name);
    }
    result
}

/// 对父目录 `fsync`（尽力而为；不支持目录 fsync 的平台忽略错误）。
fn sync_parent_dir(parent: &Path) {
    if let Ok(dir) = fs::File::open(parent) {
        let _ = dir.sync_all();
    }
}

/// 由 `SystemTime` 生成 RFC 3339 UTC 毫秒时间戳（如 `2026-11-22T09:15:44.123Z`）。
fn format_utc_rfc3339(time: SystemTime) -> String {
    let duration = time.duration_since(UNIX_EPOCH).unwrap_or_default();
    let seconds = duration.as_secs();
    let millis = duration.subsec_millis();
    let days = (seconds / 86_400) as i64;
    let second_of_day = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    let hour = second_of_day / 3_600;
    let minute = (second_of_day % 3_600) / 60;
    let second = second_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

/// 由「1970-01-01 起的天数」求公历日期（Howard Hinnant `civil_from_days` 算法）。
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// 当前 UTC 时间（RFC 3339 毫秒精度）。
fn utc_now_rfc3339() -> String {
    format_utc_rfc3339(SystemTime::now())
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时间")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-persist-{tag}-{}-{unique}",
            crate::runtime::process_id()
        ));
        fs::create_dir_all(&dir).expect("创建临时目录");
        dir
    }

    fn temp_entries(parent: &Path, prefix: &str) -> Vec<String> {
        fs::read_dir(parent)
            .expect("读取目录")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with(prefix))
            .collect()
    }

    /// rename 失败（目标是目录）：原目标保留，临时文件被清理。
    #[test]
    fn write_atomic_rename_failure_preserves_target_and_cleans_temp() {
        let dir = temp_dir("atomic-rename-fail");
        let target = dir.join("QueueTasks.json");
        fs::create_dir_all(&target).expect("目标目录");
        fs::write(target.join("keep"), b"original").expect("原内容");

        let error = write_atomic(&target, b"new").expect_err("目标是目录时 rename 必须失败");
        assert!(matches!(error, PersistError::Io { .. }));
        assert!(target.is_dir(), "原目标必须保留");
        assert_eq!(
            fs::read(target.join("keep")).expect("读取原内容"),
            b"original",
            "失败不得改动原目标内容"
        );
        assert!(
            temp_entries(&dir, ".QueueTasks.json.tmp-").is_empty(),
            "失败后必须清理本次临时文件：{:?}",
            temp_entries(&dir, ".QueueTasks.json.tmp-")
        );
        fs::remove_dir_all(&dir).ok();
    }

    /// 只读目录（临时文件创建失败）：原文件保留，目录不残留临时文件。
    #[test]
    fn write_atomic_create_failure_preserves_original_and_cleans_temp() {
        use std::os::unix::fs::PermissionsExt;

        let dir = temp_dir("atomic-create-fail");
        let target = dir.join("QueueTasks.json");
        fs::write(&target, b"original").expect("写原文件");
        let original_permissions = fs::metadata(&dir).expect("目录元数据").permissions();
        let mut readonly = original_permissions.clone();
        readonly.set_mode(0o555);
        fs::set_permissions(&dir, readonly).expect("设置只读目录");

        let result = write_atomic(&target, b"new");
        fs::set_permissions(&dir, original_permissions).expect("恢复目录权限");

        let error = result.expect_err("只读目录下写入必须失败");
        assert!(matches!(error, PersistError::Io { .. }));
        assert_eq!(
            fs::read(&target).expect("读取原文件"),
            b"original",
            "失败不得改写原文件"
        );
        assert!(
            temp_entries(&dir, ".QueueTasks.json.tmp-").is_empty(),
            "失败后不得残留临时文件"
        );
        fs::remove_dir_all(&dir).ok();
    }

    /// 毫秒时间戳格式：RFC 3339 UTC，毫秒固定 3 位（含前导零）。
    #[test]
    fn format_utc_rfc3339_uses_three_digit_milliseconds() {
        assert_eq!(
            format_utc_rfc3339(UNIX_EPOCH + Duration::from_millis(0)),
            "1970-01-01T00:00:00.000Z"
        );
        assert_eq!(
            format_utc_rfc3339(UNIX_EPOCH + Duration::from_millis(1_700_000_000_777)),
            "2023-11-14T22:13:20.777Z"
        );
        assert_eq!(
            format_utc_rfc3339(UNIX_EPOCH + Duration::from_millis(1_700_000_000_005)),
            "2023-11-14T22:13:20.005Z",
            "毫秒前导零必须保留"
        );
    }

    /// 进程身份读取自身进程：Linux 返回正 starttime 与非空 boot_id。
    #[cfg(target_os = "linux")]
    #[test]
    fn process_identity_reads_self_pid() {
        let (start_ticks, boot_id) =
            process_identity(crate::runtime::process_id()).expect("Linux 下自身进程身份必须可读");
        assert!(start_ticks > 0, "starttime 必须为正");
        assert!(!boot_id.is_empty(), "boot_id 必须非空");
        assert_eq!(boot_id, boot_id.trim(), "boot_id 应去除首尾空白");
    }
}
