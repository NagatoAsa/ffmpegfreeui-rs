//! 编码队列持久化（3FUI `QueueTasks.json` 等价实现；v0.6.5 P1-A 加固 v2）。
//!
//! 行为参考 3FUI 6.6.0 `功能/编码队列持久化_v6.vb`（MIT，行为参考、Rust 独立实现）：
//! - 队列非空时写 `<数据目录>/QueueTasks.json` + `<数据目录>/QueueTasks.json.bak` **双写**：
//!   主文件写成功后写备份，两者均为「同目录唯一临时文件 + 写入 + fsync + rename + 目录 fsync」；
//! - 队列为空时**先删备份再删主文件**（避免清空后的队列从旧备份恢复）；
//! - 加载顺序：主文件 → 备份；读取前清理 JSON 首尾 NUL/空白（断电/NUL 填充场景）并兼容 BOM；
//! - 校验 `version` / `tasks`（必填）与**任务 ID 非空且不重复**；
//! - 损坏/无效文件**归档**为 `<文件>.corrupt-<Unix 毫秒>-<序号>`（保留原始数据），
//!   主坏备好 → 静默从备份恢复；主备都坏 → 返回聚合中文错误，且归档后**下次保存可重建**；
//!   归档失败 → [`PersistError::Corrupt`]（调用方暂停保存，避免覆盖原位用户数据）；
//! - 保存 IO 异常返回错误（不 panic、不清空调用方内存队列）。
//!
//! 与 3FUI 的差异（记录，非用户可见行为）：
//! - 字段名用英文 snake_case 自有 schema（3FUI 用 VB 中文属性名）；语义逐字段对齐；
//!   本格式**不读取 3FUI 原生 `QueueTasks.json`**（键名/类型不同），仅等价持久化自身；
//! - 枚举持久化形态：3FUI `JsonSO` 注册了 `JsonStringEnumConverter`
//!   （`功能/Module1.vb:217`），原生文件写**成员名字符串**；本 schema `TaskState`/`StepState`
//!   写 3FUI 数值（读取兼容数值/成员名/中文名），`CommandStage` 写成员名（与 3FUI 一致）；
//! - `restored` 为 `Option` 子对象，并额外持久化 Linux 进程身份 `start_ticks`/`boot_id`
//!   （3FUI 只存 PID + 启动时间 UTC；两者用于防 PID 复用误判，见主计划 §3.1）；
//! - `saved_at_utc` 为 RFC 3339 毫秒精度字符串（3FUI 为 .NET `DateTime` 的 ISO 8601）；
//! - 不持久化日志/错误列表/实时输出/`已实际开始标记`（与 3FUI 快照一致）；
//! - 归档文件名用 `<Unix 毫秒>-<进程内序号>` 而非 3FUI 的 GUID（跨平台/可读，语义等价）；
//! - **W3 已知差异**：`AviSynthCachePath`/`VapourSynthCachePath` 暂写空串——当前 `Task`
//!   没有这两个字段（帧服务器脚本路径由引擎按任务 ID 派生，不随任务存）；3FUI 用它们做
//!   完成后脚本清理，该清理偏差随 W4 帧服务器清理项一并处理。
//!
//! 本模块只提供 DTO/读写/迁移，不含引擎语义（PID 存活校验、断开→已停止归一、
//! `allow_auto_start` 恢复策略等由队列引擎层决定，见 W3-2/W3-4）。

use std::collections::HashSet;
use std::fs;
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::preset::{CommandStage, PresetV6};
use crate::queue::cache::{PendingTask, PendingTaskCache};
use crate::queue::{Progress, Step, StepState, Task, TaskId, TaskState};
use crate::settings::DataPaths;

/// 队列持久化文件名（3FUI `Path.Combine(Application.StartupPath, "QueueTasks.json")`）。
pub const QUEUE_FILE_NAME: &str = "QueueTasks.json";

/// 队列持久化备份文件后缀（3FUI 6.6.0 `持久化备份路径 = 持久化路径 & ".bak"`）。
pub const QUEUE_BACKUP_SUFFIX: &str = ".bak";

/// 队列持久化 schema 版本（3FUI `队列持久化文件_v6.版本 = 1`）。
pub const QUEUE_FILE_VERSION: u32 = 1;

/// 队列持久化错误（坏文件/版本不符时保留原文件，由 UI 明确报错）。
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
    /// JSON 解析/序列化失败。
    #[error("队列文件 JSON 解析失败：{0}")]
    Json(#[from] serde_json::Error),
    /// 文件 schema 版本与当前程序不兼容。
    #[error("队列文件版本不兼容：文件版本 {actual}，当前支持 {expected}")]
    VersionMismatch {
        /// 当前程序支持的版本。
        expected: u32,
        /// 文件里的版本。
        actual: u32,
    },
    /// 队列文件损坏/无效：原文件已**归档**为 `.corrupt-*`（保留原始数据），
    /// 主/备均不可用时返回聚合中文错误。调用方（引擎/UI）应提示用户，但**不得**
    /// 因此永久禁止后续保存（坏文件已移走，重写新文件是安全的）。
    #[error("{0}")]
    Archived(String),
    /// 队列文件损坏/无效且**归档失败**：原文件仍在原位，调用方应暂停保存以避免覆盖用户数据。
    #[error("{0}")]
    Corrupt(String),
}

/// 队列持久化文件根结构（3FUI `队列持久化文件_v6`）。
///
/// `version` / `tasks` **必填**：缺失时 serde 报错（调用方保留原文件），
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

    /// 没有任务（保存时会删除文件）。
    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty()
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
    /// 预设（命令行任务为 `None`）。
    pub preset: Option<PresetV6>,
    /// 现成命令行 argv（集成工具任务）。
    pub command_line: Option<Vec<String>>,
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
            (Some(preset), _) => Task::new_preset(self.input.clone(), preset.clone()),
            (None, Some(argv)) => Task::new_command_line(self.name.clone(), argv.clone()),
            // 理论不可达（保存入口保证预设/命令行至少一个非空）：保底为空命令行任务。
            (None, None) => Task::new_command_line(self.name.clone(), Vec::new()),
        };
        task.id = self.id.clone();
        task.name = self.name.clone();
        task.input = self.input.clone();
        task.output = self.output.clone();
        task.output_auto_named = self.output_auto_named;
        task.state = self.state;
        task.steps = self.steps.iter().map(StepSnapshot::to_step).collect();
        task.current_step = self.current_step;
        task.allow_auto_start = self.allow_auto_start;
        task.manual_stop = self.manual_stop;
        task.schedule_after_completion = self.schedule_after_completion;
        // 恢复进程身份：交给引擎层做 PID 复用校验（`/proc` starttime + boot_id），
        // 通过后由 `Task::restore_disconnected` 置断开态，失败则归一「已停止」。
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

/// 进度快照（3FUI `编码进度_v6` 的可持久化字段 + FreeFUI 展示附加字段）。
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
/// 唯一类型定义在 [`crate::queue::engine::RestoredProcess`]（W3-2 引擎持有，
/// 恢复时用它做 PID 复用校验）；本模块只复用持久化 DTO 并 re-export，避免两套身份类型。
/// 字段：`pid`、`start_ticks`（`/proc/<pid>/stat` 第 22 字段 `starttime`）、
/// `boot_id`（`/proc/sys/kernel/random/boot_id`）、`saved_output_kb`。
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

/// 单个候选文件的读取结果。
enum CandidateFile {
    /// 文件不存在（不记错误，继续尝试备份/迁移旧缓存）。
    Missing,
    /// 文件有效（已通过版本与任务校验）。
    Valid(QueueFile),
    /// 文件损坏/无效（含原因），需要归档为 `.corrupt-*`。
    Invalid(String),
}

/// 尝试读取一份队列文件（主文件或备份）。
///
/// - `Missing`：文件不存在；
/// - `Invalid`：内容损坏/版本不符/任务无效（原因文本供归档 + 聚合错误）；
/// - `Err(Io)`：读取本身失败（权限等）→ 直接上抛，不归档、不尝试后续（保护用户数据）。
fn try_read_queue_file(path: &Path) -> Result<CandidateFile, PersistError> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(CandidateFile::Missing),
        Err(source) => {
            return Err(PersistError::Io {
                path: path.to_path_buf(),
                source,
            });
        }
    };
    // 3FUI 6.6.0 `json.Trim(ChrW(0), " ", Tab, LF, CR)`：只清边界噪声，正文仍由 serde 校验。
    let trimmed = trim_json_boundary(&bytes);
    if trimmed.is_empty() {
        return Ok(CandidateFile::Invalid(
            "队列文件为空或仅包含空字节".to_owned(),
        ));
    }
    let file: QueueFile = match serde_json::from_slice(trimmed) {
        Ok(file) => file,
        Err(error) => return Ok(CandidateFile::Invalid(format!("JSON 解析失败：{error}"))),
    };
    if file.version != QUEUE_FILE_VERSION {
        return Ok(CandidateFile::Invalid(format!(
            "队列文件版本不兼容：文件版本 {}，当前支持 {}",
            file.version, QUEUE_FILE_VERSION
        )));
    }
    if let Err(reason) = validate_queue_file(&file) {
        return Ok(CandidateFile::Invalid(reason));
    }
    Ok(CandidateFile::Valid(file))
}

/// 校验任务列表：任务 ID 必须非空且不重复（3FUI 6.6.0 `尝试读取队列快照` 的 ID 校验）。
fn validate_queue_file(file: &QueueFile) -> Result<(), String> {
    let mut ids: HashSet<&str> = HashSet::with_capacity(file.tasks.len());
    for task in &file.tasks {
        let id = task.id.as_str();
        if id.trim().is_empty() {
            return Err("队列持久化文件包含无效任务（任务 ID 为空）".to_owned());
        }
        if !ids.insert(id) {
            return Err(format!("队列持久化文件包含重复的任务 ID：{id}"));
        }
    }
    Ok(())
}

/// 归档一个损坏/无效的队列文件：`<文件>.corrupt-<Unix 毫秒>-<进程内序号>`。
///
/// 返回归档路径；归档失败返回 `Err(())`（原文件保留原位，调用方应暂停保存）。
fn archive_corrupt_file(path: &Path) -> Result<PathBuf, ()> {
    static CORRUPT_COUNTER: AtomicU64 = AtomicU64::new(0);
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or(0);
    let sequence = CORRUPT_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut os = path.as_os_str().to_os_string();
    os.push(format!(".corrupt-{millis}-{sequence}"));
    let archive = PathBuf::from(os);
    fs::rename(path, &archive).map_err(|_| ())?;
    if let Some(parent) = archive.parent() {
        sync_parent_dir(parent);
    }
    Ok(archive)
}

/// 记录一次损坏文件归档尝试（成功/失败都追加聚合错误文本）。
fn record_archive_attempt(
    path: &Path,
    reason: String,
    errors: &mut Vec<String>,
    archive_failed: &mut bool,
) {
    match archive_corrupt_file(path) {
        Ok(archive) => errors.push(format!("{reason}\n原文件已保留在 {}", archive.display())),
        Err(()) => {
            *archive_failed = true;
            errors.push(format!(
                "{reason}\n归档失败，原文件保留在 {}",
                path.display()
            ));
        }
    }
}

/// 加载队列持久化文件；主文件与 `.bak` 都不存在返回 `Ok(None)`。
///
/// 3FUI 6.6.0 `恢复持久化队列` 语义：
/// 1. 先读主文件（清理首尾 NUL/空白），无效则归档为 `.corrupt-*` 后回退 `.bak`；
/// 2. 备份有效 → 静默使用备份内容（主文件已归档保留，后续保存会重建主文件）；
/// 3. 主/备文件都不存在 → `Ok(None)`（调用方走旧缓存迁移）；
/// 4. 所有存在的文件都无效 → 全部归档，返回 [`PersistError::Archived`] 聚合中文错误，
///    **不禁止后续保存**（下次保存重建主文件 + 备份）；
/// 5. 任一坏文件归档失败 → [`PersistError::Corrupt`]（调用方应暂停保存，原文件仍在原位）；
/// 6. 读取 IO 失败（权限等）→ [`PersistError::Io`]，不归档、不继续（保护用户数据）。
pub fn load(path: &Path) -> Result<Option<QueueFile>, PersistError> {
    let mut errors: Vec<String> = Vec::new();
    let mut archive_failed = false;

    match try_read_queue_file(path)? {
        CandidateFile::Missing => {}
        CandidateFile::Valid(file) => return Ok(Some(file)),
        CandidateFile::Invalid(reason) => {
            record_archive_attempt(path, reason, &mut errors, &mut archive_failed);
        }
    }

    let backup = queue_backup_path(path);
    match try_read_queue_file(&backup)? {
        CandidateFile::Missing => {}
        CandidateFile::Valid(file) => {
            eprintln!(
                "[freefui][警告] 队列主文件损坏（已归档），已从备份恢复：{}",
                backup.display()
            );
            return Ok(Some(file));
        }
        CandidateFile::Invalid(reason) => {
            record_archive_attempt(&backup, reason, &mut errors, &mut archive_failed);
        }
    }

    if errors.is_empty() {
        Ok(None)
    } else if archive_failed {
        Err(PersistError::Corrupt(format!(
            "队列持久化文件损坏且归档失败（原文件已保留；本会话暂停保存）：\n{}",
            errors.join("\n")
        )))
    } else {
        Err(PersistError::Archived(format!(
            "队列持久化文件损坏（原文件已归档保留；下次保存会重建）：\n{}",
            errors.join("\n")
        )))
    }
}

/// 保存队列持久化文件（主文件 + `.bak` 双写，均原子写/fsync，UTF-8 无 BOM，缩进 JSON）。
///
/// 3FUI 6.6.0 `保存队列快照` 语义：
/// - 非空：先写主文件，成功后再写备份；任一失败返回错误（不 panic、不清空调用方内存队列）；
/// - 空队列：**先删备份再删主文件**（避免清空后的队列从旧备份恢复）。
pub fn save(path: &Path, file: &QueueFile) -> Result<(), PersistError> {
    let backup = queue_backup_path(path);
    if file.tasks.is_empty() {
        remove_file(&backup)?;
        return remove_file(path);
    }
    let json = serde_json::to_vec_pretty(file)?;
    write_atomic(path, &json)?;
    write_atomic(&backup, &json)?;
    Ok(())
}

/// 按数据目录保存队列（`DataPaths::root/QueueTasks.json` + `.bak`；空队列删除两者）。
///
/// [`save`] 的便捷封装，供引擎/退出流程直接传运行中任务列表。
pub fn save_queue(data: &DataPaths, tasks: &[Task]) -> Result<(), PersistError> {
    save(&queue_file_path(data), &QueueFile::from_tasks(tasks))
}

/// 按数据目录加载队列；主/备都不存在返回 `Ok(None)`（错误策略同 [`load`]）。
pub fn load_queue(data: &DataPaths) -> Result<Option<QueueFile>, PersistError> {
    load(&queue_file_path(data))
}

/// 读取旧未处理任务缓存文件（`Cache/QueuePendingTasks_v6.json`）用于一次性迁移。
///
/// 3FUI `恢复持久化队列`：无 `QueueTasks.json` 时调 `迁移旧未处理任务缓存()` →
/// `加载未处理任务缓存()`。本函数只负责读取+版本校验（不存在 → `Ok(None)`），
/// 迁移语义由 [`migrate_from_pending_cache`] 提供；调用方负责保存新格式并删除旧文件
/// （见引擎 `startup()` 的 W3-6 集成）。坏 JSON/版本不符返回错误（调用方保留旧文件、不阻塞启动）。
pub fn load_legacy_pending_cache(
    data: &DataPaths,
) -> Result<Option<PendingTaskCache>, PersistError> {
    let path = crate::queue::cache::cache_file_path(data);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
        Err(source) => return Err(PersistError::Io { path, source }),
    };
    let bytes = strip_utf8_bom_bytes(&bytes);
    let cache: PendingTaskCache = serde_json::from_slice(bytes)?;
    if cache.version != crate::queue::cache::CACHE_VERSION {
        return Err(PersistError::VersionMismatch {
            expected: crate::queue::cache::CACHE_VERSION,
            actual: cache.version,
        });
    }
    Ok(Some(cache))
}

/// 读取进程身份：`(starttime, boot_id)`。
///
/// Linux 下读 `/proc/<pid>/stat` 第 22 字段 `starttime` 与
/// `/proc/sys/kernel/random/boot_id`；进程不存在/无权限/非 Linux 平台返回 `None`。
/// 恢复时用它校验「保存的 PID 仍是同一个进程」，防止 PID 复用导致误判断开或误杀
/// （主计划 §3.1 安全硬化；3FUI 只比较 PID）。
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

/// 旧未处理任务缓存（`QueuePendingTasks_v6.json`）→ 新队列文件（3FUI `迁移旧未处理任务缓存`）。
///
/// 按 3FUI `加载未处理任务缓存` 语义：只接受「有预设或有命令行」的项；
/// 重新生成任务 ID；`allow_auto_start = false`（不会被自动调度重启）；其余字段搬运。
/// 迁移后的文件由调用方保存并删除旧缓存（见 W3-4）。
pub fn migrate_from_pending_cache(cache: &PendingTaskCache) -> QueueFile {
    let tasks = cache
        .tasks
        .iter()
        .filter_map(pending_task_to_snapshot)
        .collect();
    QueueFile::new(tasks)
}

/// 旧缓存项 → 任务快照（3FUI `加载未处理任务缓存` 的字段搬运与语义）。
fn pending_task_to_snapshot(item: &PendingTask) -> Option<TaskSnapshot> {
    // 3FUI：`hasPreset = item.预设数据 IsNot Nothing`、
    //       `hasCommand = Not String.IsNullOrWhiteSpace(item.命令行)`，两者皆无则跳过。
    let has_preset = item.preset.is_some();
    let has_command = item
        .command_line
        .as_ref()
        .is_some_and(|argv| !argv.is_empty());
    if !has_preset && !has_command {
        return None;
    }
    Some(TaskSnapshot {
        // 3FUI：`Dim task As New 编码任务_v6` 使用默认新 GUID。
        id: TaskId::new(),
        name: item.name.clone(),
        input: item.input.clone(),
        output: item.output.clone(),
        output_auto_named: item.output_auto_named,
        preset: item.preset.clone(),
        command_line: item.command_line.clone(),
        state: TaskState::Pending,
        // 3FUI：`.允许自动启动 = False`。
        allow_auto_start: false,
        ..TaskSnapshot::default()
    })
}

/// 去掉 UTF-8 BOM 字节（3FUI `File.ReadAllText` 自动跳过；容忍手工编辑过的文件）。
///
/// 其余非法 UTF-8 不在这里“清洗”：交给 `serde_json::from_slice` 报错并保留文件。
fn strip_utf8_bom_bytes(bytes: &[u8]) -> &[u8] {
    bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes)
}

/// 清理 JSON 边界噪声：3FUI 6.6.0 `json.Trim(ChrW(0), " ", Tab, LF, CR)`。
///
/// 只清理字节级首尾 NUL/空白（断电/NUL 填充场景），正文仍完整交给 serde 校验；
/// 同时兼容 UTF-8 BOM（等价 3FUI `File.ReadAllText(Encoding.UTF8)` 自动跳过）。
fn trim_json_boundary(bytes: &[u8]) -> &[u8] {
    fn is_noise(byte: u8) -> bool {
        matches!(byte, 0x00 | b' ' | b'\t' | b'\n' | b'\r')
    }
    fn trim_edges(mut slice: &[u8]) -> &[u8] {
        while let Some((first, rest)) = slice.split_first() {
            if !is_noise(*first) {
                break;
            }
            slice = rest;
        }
        while let Some((last, rest)) = slice.split_last() {
            if !is_noise(*last) {
                break;
            }
            slice = rest;
        }
        slice
    }
    let mut slice = trim_edges(bytes);
    if let Some(rest) = slice.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        slice = trim_edges(rest);
    }
    slice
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
fn write_atomic(path: &Path, bytes: &[u8]) -> Result<(), PersistError> {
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
        std::process::id(),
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

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 测试里逐个设置字段更直观

    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use super::*;
    use crate::preset::io::PresetIo;

    // ---- 测试工具 ----

    /// 测试用临时目录守卫（Drop 时递归删除）。
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("系统时间早于 UNIX_EPOCH")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "freefui-queue-persist-{tag}-{}-{nanos}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir_all(&path).expect("创建测试临时目录");
            Self { path }
        }

        /// `QueueTasks.json` 完整路径。
        fn file(&self) -> PathBuf {
            self.path.join(QUEUE_FILE_NAME)
        }

        /// 目录内文件名（排序；用于断言无 `.tmp` 残留）。
        fn entries(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(&self.path)
                .expect("读取测试临时目录")
                .map(|entry| {
                    entry
                        .expect("读取目录项")
                        .file_name()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
            names.sort();
            names
        }

        /// 双写成功后目录内的期望文件名（主文件 + `.bak`，排序）。
        fn saved_file_names() -> Vec<String> {
            let mut names = vec![
                QUEUE_FILE_NAME.to_owned(),
                format!("{QUEUE_FILE_NAME}{QUEUE_BACKUP_SUFFIX}"),
            ];
            names.sort();
            names
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.path).ok();
        }
    }

    /// Unix 目录权限守卫：Drop 时恢复原权限（用于制造写入失败并保证临时目录可清理）。
    #[cfg(unix)]
    struct DirPermissionGuard {
        path: PathBuf,
        original: fs::Permissions,
    }

    #[cfg(unix)]
    impl DirPermissionGuard {
        /// 把目录设为只读（0o555）。
        fn readonly(path: &Path) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let original = fs::metadata(path).expect("读取目录权限").permissions();
            let mut readonly = original.clone();
            readonly.set_mode(0o555);
            fs::set_permissions(path, readonly).expect("设置只读目录权限");
            Self {
                path: path.to_path_buf(),
                original,
            }
        }
    }

    #[cfg(unix)]
    impl Drop for DirPermissionGuard {
        fn drop(&mut self) {
            fs::set_permissions(&self.path, self.original.clone()).ok();
        }
    }

    /// 3FUI 全量预设样本（189 个根属性）。
    fn sample_preset() -> PresetV6 {
        PresetIo::from_str_3fui(include_str!("../../tests/fixtures/3fui_full_clean.json"))
            .expect("3FUI 全量预设样本应可导入")
    }

    fn sample_step() -> Step {
        let mut step = Step::new(
            CommandStage::ProbeDuration,
            "ffprobe -v error -show_format x.mkv",
        );
        step.display_name = "ffprobe 获取时长".to_owned();
        step.actual_program = "/usr/bin/ffprobe".to_owned();
        step.actual_args = "-v error -show_format".to_owned();
        step.filter_graph = "[0:v]scale=1280:720[v]".to_owned();
        step.map_args = "-map 0:v:0".to_owned();
        step.output_filter_args = "-vf scale=1280:720".to_owned();
        step.needs_media_duration = true;
        step.note = "备注".to_owned();
        step.state = StepState::Running;
        step
    }

    fn sample_progress() -> Progress {
        let mut progress = Progress::default();
        progress.stage = "编码".to_owned();
        progress.total_seconds = 321.5;
        progress.current_seconds = 136.6;
        progress.percent = 0.425;
        progress.percent_text = "42.5%".to_owned();
        progress.speed = 2.5;
        progress.speed_text = "2.5x".to_owned();
        progress.eta_text = "1m13s".to_owned();
        progress.size_kb = 2048;
        progress.size_text = "2.0 MB".to_owned();
        progress.estimate_text = "4.7 MB".to_owned();
        progress.quality = "q=24".to_owned();
        progress.bitrate = 1500.5;
        progress.bitrate_text = "1500 kbps".to_owned();
        progress.finished = false;
        progress
    }

    /// 含 189 字段预设 + 步骤 + 进度的预设任务。
    fn sample_preset_task() -> Task {
        let mut task = Task::new_preset("/tmp/媒体/输入 文件.mkv", sample_preset());
        task.name = "任务一".to_owned();
        task.output = PathBuf::from("/tmp/媒体/输出.mp4");
        task.output_auto_named = true;
        task.state = TaskState::Paused;
        task.steps = vec![sample_step()];
        task.current_step = 0;
        task.allow_auto_start = false;
        task.manual_stop = true;
        // 混流/合并类任务为 false（3FUI `参与自动调度:=False`）。
        task.schedule_after_completion = false;
        // 恢复任务已保存耗时（3FUI `已保存耗时`）。
        task.saved_elapsed = Duration::from_millis(500);
        task.progress = sample_progress();
        task.input_size = 12345;
        task.media_duration = Some(321.5);
        task
    }

    /// 集成工具生成的命令行任务。
    fn sample_command_line_task() -> Task {
        let mut task = Task::new_command_line(
            "混流任务",
            vec![
                "ffmpeg".to_owned(),
                "-i".to_owned(),
                "a.mkv".to_owned(),
                "-c".to_owned(),
                "copy".to_owned(),
                "b.mkv".to_owned(),
            ],
        );
        task.input = PathBuf::from("/tmp/a.mkv");
        task.output = PathBuf::from("/tmp/b.mkv");
        task.state = TaskState::Completed;
        task.input_size = 1;
        task
    }

    // ---- 路径 ----

    #[test]
    fn queue_file_path_uses_data_root() {
        let data = DataPaths::from_root("/tmp/freefui 数据目录");
        let main = queue_file_path(&data);
        assert_eq!(
            main,
            PathBuf::from("/tmp/freefui 数据目录").join(QUEUE_FILE_NAME)
        );
        assert_eq!(
            queue_backup_path(&main),
            PathBuf::from("/tmp/freefui 数据目录")
                .join(format!("{QUEUE_FILE_NAME}{QUEUE_BACKUP_SUFFIX}")),
            "备份路径 = 主文件 + .bak（3FUI 6.6.0 `持久化备份路径`）"
        );
    }

    // ---- 往返 ----

    #[test]
    fn save_load_roundtrip_preserves_task_fields() {
        let dir = TempDir::new("roundtrip");
        let path = dir.file();
        let preset_task = sample_preset_task();
        let command_task = sample_command_line_task();
        let mut file = QueueFile::from_tasks(&[preset_task.clone(), command_task.clone()]);
        assert_eq!(file.version, QUEUE_FILE_VERSION);
        assert!(!file.saved_at_utc.is_empty());
        // 调用方填写/引擎补充的字段原样往返。
        file.tasks[0].avisynth_cache_path = "/tmp/cache/task.avs".to_owned();
        file.tasks[0].vapoursynth_cache_path = "/tmp/cache/task.vpy".to_owned();

        save(&path, &file).expect("保存队列文件");
        let text = fs::read_to_string(&path).expect("读取队列文件");
        assert!(text.starts_with('{'), "UTF-8 无 BOM 且为对象");
        assert!(!text.starts_with('\u{feff}'), "不得写 BOM");
        assert!(text.contains("\n  \"version\": 1"), "必须缩进 JSON");
        assert!(text.contains("\"saved_at_utc\""));

        let loaded = load(&path).expect("加载队列文件").expect("文件存在");
        assert_eq!(loaded, file, "反序列化必须与保存内容完全一致");
        assert_eq!(
            loaded.tasks[0].saved_elapsed_ms, 500,
            "已保存耗时 = 已保存耗时 + 计时器"
        );
        assert!(!loaded.tasks[0].schedule_after_completion);
        assert!(loaded.tasks[0].preset.is_some());
        // 预设按 3FUI JSON 全量往返（含 filter_order 的 instance_id）。
        assert_eq!(
            loaded.tasks[0].preset.as_ref(),
            preset_task.preset.as_ref(),
            "189 字段预设必须逐字段往返"
        );

        // 转换回任务：除运行态/恢复态字段外逐字段一致。
        let restored_preset_task = loaded.tasks[0].to_task();
        assert_eq!(restored_preset_task, preset_task);
        assert_eq!(loaded.tasks[1].to_task(), command_task);
    }

    #[test]
    fn save_queue_and_load_queue_helpers_use_data_root() {
        let dir = TempDir::new("helpers");
        let data = DataPaths::from_root(&dir.path);
        assert!(!queue_file_path(&data).exists());

        save_queue(&data, &[sample_preset_task()]).expect("按数据目录保存");
        assert!(
            queue_file_path(&data).exists(),
            "必须写到 root/QueueTasks.json"
        );
        let loaded = load_queue(&data)
            .expect("按数据目录加载")
            .expect("文件存在");
        assert_eq!(loaded.tasks.len(), 1);
        assert!(load_queue(&DataPaths::from_root(dir.path.join("missing")))
            .expect("缺失目录加载应成功")
            .is_none());
    }

    // ---- 空队列 ----

    #[test]
    fn save_empty_queue_deletes_file_and_tmp() {
        let dir = TempDir::new("empty");
        let path = dir.file();
        save(&path, &QueueFile::from_tasks(&[sample_preset_task()])).expect("首次保存");
        assert!(path.exists());
        assert_eq!(dir.entries(), TempDir::saved_file_names());

        // 模拟历史崩溃残留的旧临时文件：空队列删除时一并清理。
        let stale = dir.path.join(format!(".{QUEUE_FILE_NAME}.tmp-999999-0"));
        fs::write(&stale, b"stale").expect("写残留 tmp");
        assert!(stale.exists());

        save(&path, &QueueFile::new(Vec::new())).expect("空队列保存应删除文件");
        assert!(!path.exists(), "空队列必须删除持久化文件");
        assert!(
            !queue_backup_path(&path).exists(),
            "空队列必须删除 .bak 备份"
        );
        assert!(load(&path).expect("加载缺失文件").is_none());
        assert!(dir.entries().is_empty(), "不得残留 .tmp 文件");
    }

    #[test]
    fn load_missing_file_returns_none() {
        let dir = TempDir::new("missing");
        assert!(load(&dir.file()).expect("加载缺失文件应成功").is_none());
    }

    // ---- P1-A：坏文件归档 / 主备回退 / NUL 边界清理 / 重复 TaskId ----

    /// 目录内 `.corrupt-*` 归档路径（排序，断言用）。
    fn corrupt_archives(dir: &TempDir) -> Vec<PathBuf> {
        let mut archives: Vec<PathBuf> = fs::read_dir(&dir.path)
            .expect("读取临时目录")
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| path.to_string_lossy().contains(".corrupt-"))
            .collect();
        archives.sort();
        archives
    }

    #[test]
    fn bad_json_is_archived_and_reported() {
        let dir = TempDir::new("bad-json");
        let path = dir.file();
        let broken = "{ \"tasks\": [ 不是 JSON";
        fs::write(&path, broken).expect("写坏文件");

        let error = load(&path).expect_err("坏 JSON 必须报错");
        assert!(
            matches!(error, PersistError::Archived(_)),
            "错误类型必须是已归档：{error:?}"
        );
        assert!(
            error.to_string().contains("原文件已保留在"),
            "聚合错误需含归档路径：{error}"
        );
        assert!(!path.exists(), "坏主文件必须移入归档，主路径释放");
        let archives = corrupt_archives(&dir);
        assert_eq!(archives.len(), 1, "应有一个 .corrupt-* 归档：{archives:?}");
        assert_eq!(
            fs::read_to_string(&archives[0]).expect("读取归档"),
            broken,
            "归档文件必须保留原始字节"
        );
    }

    #[test]
    fn invalid_utf8_is_archived_and_reported() {
        let dir = TempDir::new("invalid-utf8");
        let path = dir.file();
        // `{ <0xFF 0xFE 非法 UTF-8> }`：严格读取报错后按坏文件归档（原始字节保留）。
        let invalid = [0x7B, 0xFF, 0xFE, 0x7D];
        fs::write(&path, invalid).expect("写非法 UTF-8 文件");

        let error = load(&path).expect_err("非法 UTF-8 必须报错");
        assert!(
            matches!(error, PersistError::Archived(_)),
            "错误类型必须是已归档：{error:?}"
        );
        assert!(!path.exists());
        let archives = corrupt_archives(&dir);
        assert_eq!(archives.len(), 1);
        assert_eq!(fs::read(&archives[0]).expect("读取归档"), invalid);
    }

    #[test]
    fn missing_version_or_tasks_is_archived() {
        // 缺 version（含空对象）与缺 tasks 都不得静默当成「版本 1 的空队列」，
        // 否则下次保存会删掉用户原文件（数据丢失）；按 3FUI 6.6.0 归档保留。
        for (index, (tag, content)) in [
            ("空对象", "{}"),
            ("缺 version", "{\"tasks\": []}"),
            ("缺 tasks", "{\"version\": 1}"),
        ]
        .into_iter()
        .enumerate()
        {
            let dir = TempDir::new(&format!("required-fields-{index}"));
            let path = dir.file();
            fs::write(&path, content).expect("写缺必填字段文件");
            let error = load(&path).expect_err("缺必填字段必须报错");
            assert!(
                matches!(error, PersistError::Archived(_)),
                "{tag} 必须报已归档错误：{error:?}"
            );
            let archives = corrupt_archives(&dir);
            assert_eq!(archives.len(), 1, "{tag} 应归档一份原文件");
            assert_eq!(
                fs::read_to_string(&archives[0]).expect("读取归档"),
                content,
                "{tag} 原始数据必须保留"
            );
        }
    }

    #[test]
    fn native_3fui_keys_are_archived_not_silently_accepted() {
        let dir = TempDir::new("native-3fui");
        let path = dir.file();
        // 3FUI 原生 `QueueTasks.json` 用中文属性名：本 schema 不兼容，必须明确报错并归档保留，
        // 绝不能静默解析成空队列后在下次保存时删掉它（已批准为文档化差异）。
        let native =
            "{\n  \"版本\": 1,\n  \"保存时间\": \"2026-11-22T09:15:44Z\",\n  \"任务\": []\n}";
        fs::write(&path, native).expect("写 3FUI 原生文件");
        let error = load(&path).expect_err("3FUI 原生键必须报错");
        assert!(
            matches!(error, PersistError::Archived(_)),
            "错误类型必须是已归档：{error:?}"
        );
        let archives = corrupt_archives(&dir);
        assert_eq!(archives.len(), 1);
        assert_eq!(fs::read_to_string(&archives[0]).expect("读取归档"), native);
    }

    #[test]
    fn version_mismatch_is_archived_and_reported() {
        let dir = TempDir::new("version");
        let path = dir.file();
        let future = "{\n  \"version\": 2,\n  \"saved_at_utc\": \"\",\n  \"tasks\": []\n}";
        fs::write(&path, future).expect("写未来版本文件");

        let error = load(&path).expect_err("版本不符必须报错");
        assert!(
            matches!(error, PersistError::Archived(_)),
            "错误类型必须是已归档：{error:?}"
        );
        assert!(error.to_string().contains("版本不兼容"));
        let archives = corrupt_archives(&dir);
        assert_eq!(archives.len(), 1);
        assert_eq!(fs::read_to_string(&archives[0]).expect("读取归档"), future);
    }

    #[test]
    fn json_boundary_nul_and_whitespace_is_tolerated() {
        let dir = TempDir::new("nul-padding");
        let path = dir.file();
        let file = QueueFile::from_tasks(&[sample_preset_task()]);
        let json = serde_json::to_vec_pretty(&file).expect("序列化");
        // 模拟断电/NUL 填充：JSON 前后各塞 NUL/空白（3FUI 6.6.0 `json.Trim(...)`）。
        let mut padded = vec![0u8; 8];
        padded.extend_from_slice(b" \t\r\n");
        padded.extend_from_slice(&[0u8; 4]);
        padded.extend_from_slice(&json);
        padded.extend_from_slice(b"\n\0 \0");
        fs::write(&path, padded).expect("写 NUL 填充文件");

        let loaded = load(&path)
            .expect("NUL/空白边界应可加载")
            .expect("文件存在");
        assert_eq!(loaded, file);
        assert!(corrupt_archives(&dir).is_empty(), "合法文件不得被归档");
    }

    #[test]
    fn duplicate_task_ids_are_rejected_and_archived() {
        let dir = TempDir::new("dup-ids");
        let path = dir.file();
        let snapshot = TaskSnapshot::from_task(&sample_preset_task());
        let file = QueueFile::new(vec![snapshot.clone(), snapshot]);
        let json = serde_json::to_vec_pretty(&file).expect("序列化");
        fs::write(&path, &json).expect("写重复 ID 文件");

        let error = load(&path).expect_err("重复 TaskId 必须拒绝");
        assert!(
            matches!(error, PersistError::Archived(_)),
            "错误类型必须是已归档：{error:?}"
        );
        assert!(
            error.to_string().contains("重复的任务 ID"),
            "错误需说明重复 ID：{error}"
        );
        let archives = corrupt_archives(&dir);
        assert_eq!(archives.len(), 1);
        assert_eq!(
            fs::read(&archives[0]).expect("读取归档"),
            json,
            "原始数据必须保留"
        );
    }

    #[test]
    fn corrupt_main_recovers_from_valid_backup() {
        let dir = TempDir::new("backup-recover");
        let path = dir.file();
        let file = QueueFile::from_tasks(&[sample_preset_task()]);
        save(&path, &file).expect("写主文件+备份");
        let backup = queue_backup_path(&path);
        assert!(backup.is_file(), "保存必须写 .bak 备份");
        fs::write(&path, b"{ bad main").expect("损坏主文件");

        let loaded = load(&path).expect("主坏备好应成功").expect("备份存在");
        assert_eq!(loaded, file);
        assert!(!path.exists(), "坏主文件应归档移走");
        assert!(backup.is_file(), "有效备份不得删除");
        assert_eq!(corrupt_archives(&dir).len(), 1);
    }

    #[test]
    fn missing_main_loads_from_backup() {
        let dir = TempDir::new("backup-only");
        let path = dir.file();
        let file = QueueFile::from_tasks(&[sample_preset_task()]);
        save(&path, &file).expect("写主文件+备份");
        let backup = queue_backup_path(&path);
        fs::remove_file(&path).expect("删除主文件");

        let loaded = load(&path).expect("主缺失备可用应成功").expect("备份存在");
        assert_eq!(loaded, file);
        assert!(backup.is_file());
        assert!(corrupt_archives(&dir).is_empty(), "备份有效时不得归档");
    }

    #[test]
    fn both_files_corrupt_are_archived_and_resave_works() {
        let dir = TempDir::new("both-corrupt");
        let path = dir.file();
        let backup = queue_backup_path(&path);
        let bad_main = b"{ bad main";
        let bad_backup = b"{ bad backup";
        fs::write(&path, bad_main).expect("写坏主文件");
        fs::write(&backup, bad_backup).expect("写坏备份");

        let error = load(&path).expect_err("主备都坏必须报错");
        assert!(
            matches!(error, PersistError::Archived(_)),
            "错误类型必须是已归档：{error:?}"
        );
        let archives = corrupt_archives(&dir);
        assert_eq!(archives.len(), 2, "主/备坏文件都必须归档：{archives:?}");
        let archived_bytes: Vec<Vec<u8>> = archives
            .iter()
            .map(|archive| fs::read(archive).expect("读取归档"))
            .collect();
        assert!(archived_bytes.contains(&bad_main.to_vec()));
        assert!(archived_bytes.contains(&bad_backup.to_vec()));
        assert!(!path.exists() && !backup.exists());

        // P1-A：归档后**不影响后续保存**（下次保存重建主文件 + 备份）。
        let file = QueueFile::from_tasks(&[sample_preset_task()]);
        save(&path, &file).expect("归档后应可重建保存");
        assert_eq!(load(&path).expect("读取"), Some(file));
        assert!(backup.is_file());
    }

    #[test]
    #[cfg(unix)]
    fn archive_failure_returns_corrupt_and_keeps_original() {
        let dir = TempDir::new("archive-fail");
        let path = dir.file();
        let bad = "{ 坏文件";
        fs::write(&path, bad).expect("写坏文件");
        let guard = DirPermissionGuard::readonly(&dir.path);
        let error = load(&path).expect_err("只读目录归档失败必须报错");
        assert!(
            matches!(error, PersistError::Corrupt(_)),
            "归档失败必须是 Corrupt（保位、暂停保存）：{error:?}"
        );
        drop(guard);
        assert_eq!(
            fs::read_to_string(&path).expect("原文件必须保留"),
            bad,
            "归档失败不得删除原文件"
        );
    }

    #[test]
    fn save_writes_identical_main_and_backup_and_empty_deletes_both() {
        let dir = TempDir::new("dual-write");
        let path = dir.file();
        let backup = queue_backup_path(&path);
        let file = QueueFile::from_tasks(&[sample_preset_task()]);
        save(&path, &file).expect("保存");
        assert_eq!(dir.entries(), {
            let mut expected = vec![
                QUEUE_FILE_NAME.to_owned(),
                format!("{QUEUE_FILE_NAME}{QUEUE_BACKUP_SUFFIX}"),
            ];
            expected.sort();
            expected
        });
        let main_bytes = fs::read(&path).expect("读取主文件");
        let backup_bytes = fs::read(&backup).expect("读取备份");
        assert_eq!(main_bytes, backup_bytes, "主文件与备份内容必须一致");
        assert_eq!(
            serde_json::from_slice::<QueueFile>(&main_bytes).expect("解析"),
            file
        );

        // 空队列：先删备份再删主文件，两者都不存在。
        save(&path, &QueueFile::new(Vec::new())).expect("空队列保存");
        assert!(!path.exists() && !backup.exists());
        assert!(load(&path).expect("加载空目录").is_none());
    }

    // ---- 字段默认值兼容 ----

    #[test]
    fn missing_fields_use_3fui_defaults_and_ignore_unknown() {
        let dir = TempDir::new("defaults");
        let path = dir.file();
        // version/tasks 必填（这里显式给出）；任务内字段缺省按 3FUI 属性初始化器默认值，
        // 未知字段（3FUI 未来版本新增）忽略，不拒绝整份文件。
        let json = r#"{
  "version": 1,
  "tasks": [
    {"name": "只有名称", "未来新增字段": {"a": 1}},
    {"id": "0123456789abcdef0123456789abcdef"}
  ]
}"#;
        fs::write(&path, json).expect("写缺省字段文件");
        let loaded = load(&path).expect("缺省字段应可加载").expect("文件存在");
        assert_eq!(loaded.version, QUEUE_FILE_VERSION);
        let first = &loaded.tasks[0];
        assert_eq!(first.name, "只有名称");
        assert_eq!(first.state, TaskState::Pending);
        assert!(first.schedule_after_completion, "3FUI 默认 True");
        assert_eq!(first.current_step, -1);
        assert!(first.allow_auto_start, "3FUI 自动开始选项默认 True");
        assert!(!first.manual_stop);
        assert!(first.steps.is_empty());
        assert_eq!(first.progress, ProgressSnapshot::default());
        assert_eq!(first.input_size, 0);
        assert_eq!(first.media_duration, None);
        assert_eq!(first.saved_elapsed_ms, 0);
        assert_eq!(first.restored, None);
        assert_eq!(first.avisynth_cache_path, "");
        assert_eq!(first.vapoursynth_cache_path, "");
        assert_eq!(first.id.as_str().len(), 32, "缺省 ID 生成 32 位十六进制");
        assert_eq!(
            loaded.tasks[1].id.as_str(),
            "0123456789abcdef0123456789abcdef",
            "已有 ID 必须原样保留"
        );
    }

    #[test]
    fn load_tolerates_utf8_bom() {
        let dir = TempDir::new("bom");
        let path = dir.file();
        let json = format!(
            "\u{feff}{}",
            serde_json::to_string(&QueueFile::from_tasks(&[sample_preset_task()])).expect("序列化")
        );
        fs::write(&path, json).expect("写带 BOM 文件");
        let loaded = load(&path).expect("带 BOM 文件应可加载").expect("文件存在");
        assert_eq!(loaded.tasks.len(), 1);
    }

    // ---- 原子写 ----

    #[test]
    fn atomic_write_overwrites_and_leaves_no_tmp() {
        let dir = TempDir::new("atomic");
        let path = dir.file();
        let mut first = sample_preset_task();
        first.name = "甲".to_owned();
        save(&path, &QueueFile::from_tasks(&[first])).expect("第一次保存");

        let mut second = sample_preset_task();
        second.name = "乙".to_owned();
        let second_file = QueueFile::from_tasks(&[second]);
        save(&path, &second_file).expect("第二次保存");

        assert_eq!(dir.entries(), TempDir::saved_file_names());
        let loaded = load(&path).expect("加载").expect("文件存在");
        assert_eq!(loaded.tasks[0].name, "乙");
        assert_eq!(loaded, second_file);
    }

    #[test]
    fn save_cleans_stale_tmp_files() {
        let dir = TempDir::new("stale-tmp");
        let path = dir.file();
        let stale = dir.path.join(format!(".{QUEUE_FILE_NAME}.tmp-999999-7"));
        fs::write(&stale, b"leftover").expect("写残留 tmp");

        save(&path, &QueueFile::from_tasks(&[sample_preset_task()])).expect("保存");
        assert!(!stale.exists(), "历史残留 tmp 必须被清理");
        assert_eq!(dir.entries(), TempDir::saved_file_names());
    }

    #[test]
    #[cfg(unix)]
    fn write_failure_keeps_original_and_leaves_no_tmp() {
        let dir = TempDir::new("write-failure");
        let path = dir.file();
        let original = QueueFile::from_tasks(&[sample_preset_task()]);
        save(&path, &original).expect("初始保存");
        let original_bytes = fs::read(&path).expect("读取初始文件");

        let guard = DirPermissionGuard::readonly(&dir.path);
        // root 等可无视目录权限：探测一次，若仍可写则本场景无法构造，直接跳过。
        let probe = dir.path.join(".permission-probe");
        if fs::write(&probe, b"probe").is_ok() {
            fs::remove_file(&probe).ok();
            drop(guard);
            return;
        }
        let mut changed_task = sample_preset_task();
        changed_task.name = "不应写入".to_owned();
        let error =
            save(&path, &QueueFile::from_tasks(&[changed_task])).expect_err("只读目录保存必须失败");
        assert!(
            matches!(error, PersistError::Io { .. }),
            "错误类型必须是 IO：{error:?}"
        );

        drop(guard); // 恢复目录权限后再断言内容/清理
        assert_eq!(fs::read(&path).expect("读取原文件"), original_bytes);
        assert_eq!(
            fs::read(queue_backup_path(&path)).expect("读取备份"),
            original_bytes,
            "保存失败不得破坏既有备份"
        );
        assert_eq!(
            dir.entries(),
            TempDir::saved_file_names(),
            "失败不得残留 tmp，且原文件保留"
        );
        assert_eq!(load(&path).expect("加载原文件"), Some(original));
    }

    // ---- 恢复进程信息 / 运行态字段 ----

    #[test]
    fn snapshot_captures_restored_process_schedule_and_elapsed() {
        let mut task = sample_preset_task();
        task.process_id = Some(4321);
        task.progress.size_kb = 2048;
        let saved_process = RestoredProcess {
            pid: 4321,
            start_ticks: 777,
            boot_id: "boot-1".to_owned(),
            // 引擎 spawn 后写 0；保存快照必须按 3FUI :107 用进度输出大小覆盖。
            saved_output_kb: 0,
        };
        task.saved_process = Some(saved_process.clone());

        let snapshot = TaskSnapshot::from_task(&task);
        let expected_process = RestoredProcess {
            saved_output_kb: 2048,
            ..saved_process.clone()
        };
        assert_eq!(
            snapshot.restored,
            Some(expected_process.clone()),
            "保存的进程身份必须进入 restored，且 output_kb 用 progress.size_kb 覆盖"
        );
        assert_eq!(
            snapshot.saved_elapsed_ms, 500,
            "已保存耗时 = 已保存耗时 + 计时器"
        );
        assert_eq!(
            snapshot.saved_elapsed_ms,
            task.total_elapsed().as_millis() as u64
        );
        assert!(!snapshot.schedule_after_completion, "完成后自动调度透传");

        // 快照 → 任务：恢复身份 / 已保存耗时 / 自动调度接线。
        let restored = snapshot.to_task();
        assert_eq!(restored.saved_process, Some(expected_process));
        assert_eq!(restored.saved_elapsed, Duration::from_millis(500));
        assert!(!restored.schedule_after_completion);
        assert_eq!(
            restored.process_id, None,
            "PID 由引擎校验后决定是否接管（恢复）"
        );

        // 引擎只填了 process_id 时回退保留 PID 与进度输出大小。
        let mut fallback = sample_preset_task();
        fallback.saved_process = None;
        fallback.process_id = Some(777);
        let fallback_snapshot = TaskSnapshot::from_task(&fallback);
        assert_eq!(
            fallback_snapshot.restored,
            Some(RestoredProcess {
                pid: 777,
                start_ticks: 0,
                boot_id: String::new(),
                saved_output_kb: 2048,
            })
        );

        // 无进程的任务不写 restored。
        let idle = TaskSnapshot::from_task(&sample_preset_task());
        assert_eq!(idle.restored, None);
    }

    #[test]
    fn saved_output_kb_uses_progress_like_3fui() {
        let dir = TempDir::new("saved-output-kb");
        let path = dir.file();
        let mut task = sample_preset_task();
        task.process_id = Some(4321);
        task.progress.size_kb = 12345;
        task.saved_process = Some(RestoredProcess {
            pid: 4321,
            start_ticks: 99,
            boot_id: "boot".to_owned(),
            saved_output_kb: 0,
        });

        let file = QueueFile::from_tasks(&[task]);
        assert_eq!(
            file.tasks[0]
                .restored
                .as_ref()
                .map(|process| process.saved_output_kb),
            Some(12345),
            "3FUI :107 保存时用进度输出大小覆盖"
        );
        save(&path, &file).expect("保存");
        let loaded = load(&path).expect("加载").expect("文件存在");
        assert_eq!(
            loaded.tasks[0]
                .restored
                .as_ref()
                .map(|process| process.saved_output_kb),
            Some(12345),
            "往返后仍是进度输出大小"
        );
    }

    #[test]
    fn process_identity_reads_self_pid() {
        let (start_ticks, boot_id) =
            process_identity(std::process::id()).expect("Linux 下自身进程身份必须可读");
        assert!(start_ticks > 0, "starttime 必须为正");
        assert!(!boot_id.is_empty(), "boot_id 必须非空");
        assert_eq!(
            process_identity(u32::MAX - 1),
            None,
            "不存在的 PID 必须返回 None"
        );
    }

    #[test]
    fn runtime_step_fields_are_not_persisted() {
        let mut task = sample_preset_task();
        task.steps[0].push_output_line("运行输出 1");
        task.steps[0].exit_code = Some(1);

        let snapshot = TaskSnapshot::from_task(&task);
        let json = serde_json::to_string(&snapshot).expect("序列化快照");
        assert!(!json.contains("output_cache"), "不得持久化运行输出缓存");
        assert!(!json.contains("exit_code"), "不得持久化退出码");

        let restored = snapshot.to_task();
        assert_eq!(restored.steps.len(), 1);
        assert!(restored.steps[0].output_cache.is_empty());
        assert_eq!(restored.steps[0].exit_code, None);
        assert_eq!(restored.steps[0].command_line, task.steps[0].command_line);
    }

    // ---- 旧缓存迁移 ----

    #[test]
    fn migrate_from_pending_cache_follows_3fui_semantics() {
        let cache = PendingTaskCache {
            version: 1,
            saved_at_secs: 123,
            tasks: vec![
                PendingTask {
                    name: "甲".to_owned(),
                    input: PathBuf::from("/tmp/a.mkv"),
                    output: PathBuf::from("/tmp/a.mp4"),
                    output_auto_named: true,
                    preset: Some(sample_preset()),
                    command_line: None,
                    allow_auto_start: true,
                },
                PendingTask {
                    name: "乙".to_owned(),
                    input: PathBuf::new(),
                    output: PathBuf::new(),
                    output_auto_named: false,
                    preset: None,
                    command_line: Some(vec!["ffmpeg".to_owned(), "-y".to_owned()]),
                    allow_auto_start: true,
                },
                // 3FUI：既无预设又无命令行的项跳过。
                PendingTask {
                    name: "无效".to_owned(),
                    ..PendingTask::default()
                },
                // 3FUI `String.IsNullOrWhiteSpace(命令行)`：空命令行视为无命令。
                PendingTask {
                    name: "空命令".to_owned(),
                    command_line: Some(Vec::new()),
                    ..PendingTask::default()
                },
            ],
        };

        let file = migrate_from_pending_cache(&cache);
        assert_eq!(file.version, QUEUE_FILE_VERSION);
        assert!(!file.saved_at_utc.is_empty());
        assert_eq!(file.tasks.len(), 2, "无效缓存项必须跳过");
        assert_eq!(
            file.tasks[0].preset.as_ref(),
            cache.tasks[0].preset.as_ref(),
            "预设内容必须原样搬运"
        );
        assert_eq!(file.tasks[0].input, PathBuf::from("/tmp/a.mkv"));
        assert_eq!(file.tasks[0].output, PathBuf::from("/tmp/a.mp4"));
        assert!(file.tasks[0].output_auto_named);
        assert_eq!(file.tasks[0].state, TaskState::Pending);
        assert!(!file.tasks[0].allow_auto_start, "3FUI 迁移后固定 False");
        assert_eq!(
            file.tasks[1].command_line.as_deref(),
            Some(&["ffmpeg".to_owned(), "-y".to_owned()][..])
        );
        assert!(!file.tasks[1].allow_auto_start);
        assert_ne!(file.tasks[0].id, file.tasks[1].id, "迁移重新生成任务 ID");
        assert_eq!(file.tasks[0].id.as_str().len(), 32);
        assert_eq!(file.tasks[0].current_step, -1);
        assert_eq!(file.tasks[0].restored, None);

        // 迁移结果可直接保存/加载。
        let dir = TempDir::new("migrated");
        let path = dir.file();
        save(&path, &file).expect("保存迁移文件");
        assert_eq!(load(&path).expect("加载迁移文件"), Some(file));
    }

    #[test]
    fn migrate_empty_pending_cache_produces_empty_file() {
        let file = migrate_from_pending_cache(&PendingTaskCache::default());
        assert!(file.is_empty());
        assert_eq!(file.version, QUEUE_FILE_VERSION);
    }

    // ---- 时间戳 ----

    #[test]
    fn utc_timestamp_is_rfc3339_millis() {
        assert_eq!(format_utc_rfc3339(UNIX_EPOCH), "1970-01-01T00:00:00.000Z");
        assert_eq!(
            format_utc_rfc3339(UNIX_EPOCH + Duration::from_secs(951_782_400)),
            "2000-02-29T00:00:00.000Z",
            "闰年 2 月 29 日"
        );
        assert_eq!(
            format_utc_rfc3339(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
            "2023-11-14T22:13:20.000Z"
        );
        assert_eq!(
            format_utc_rfc3339(UNIX_EPOCH + Duration::from_millis(1_700_000_000_123)),
            "2023-11-14T22:13:20.123Z"
        );
    }
}
