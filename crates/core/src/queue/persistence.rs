//! 编码队列持久化：检查点 + 增量 journal v2（兼容旧版全量 JSON）。
//!
//! 行为参考 3FUI 6.6.0/6.6.1 队列持久化（MIT，行为参考、Rust 独立实现），但**不读写上游
//! 行格式**；本模块使用自有英文 schema（`FFMPEGFREEUI-RS Queue Journal v1`），读取时兼容
//! **以 `Queue Journal v1` 结尾**的历史首行（旧品牌前缀的旧文件仍可恢复）：
//!
//! 文件格式（`<数据目录>/QueueTasks.json`，UTF-8 无 BOM、`LF` 换行）：
//! 1. 首行 ASCII 格式标识 [`JOURNAL_FORMAT_LINE`]；
//! 2. 一行检查点头 JSON `{version, seq, saved_at_utc, task_count}`；
//! 3. `task_count` 行任务 JSON（顺序即队列顺序）；
//! 4. 之后每行一条增量 JSON `{seq, updates, deletes, order}`：
//!    `updates` 是整条任务快照（新增/变化），`deletes` 是任务 ID，
//!    `order` 仅在顺序变化时给出完整任务 ID 顺序；
//! 5. 行尾 `\n` 是提交标记：恢复时丢弃没有换行的尾记录（含恰好完整但未提交的 JSON）。
//!
//! 写入与压缩：
//! - 主文件 + `.bak` **双写**；检查点用「同目录唯一临时文件 + 写入 + fsync + rename + 目录 fsync」
//!   原子替换，增量用 `O_APPEND + write + fsync` 追加（两份写相同字节）；
//! - 触发完整检查点重写的条件：首次写入（进程内无状态）、旧格式/文件头不匹配、任一副本
//!   缺失或长度不符、累计增量字节数 ≥ max(4 MiB, 检查点字节数)；空队列走删除分支
//!   （先删备份再删主文件，保持 v0.6.5 行为）；
//! - 追加前用同目录临时探针确认数据目录可写（journal 压缩/修复/坏文件归档都需要目录写权限）；
//!   任一写入失败立即失效进程内状态，下一次保存从两份文件探测最大序号后重建检查点；
//! - 序号只增不减：重建时取两份文件与内存状态的最大序号 +1，避免旧副本被误判为更新。
//!
//! 读取：
//! - 主文件是 journal 时再解析 `.bak`，两份有效取**序号更大**者（相同取主）；
//! - 主文件缺失/损坏/序号异常时回退 `.bak`；坏文件归档为 `<文件>.corrupt-<Unix 毫秒>-<序号>`
//!   （保留原始数据）后继续；
//! - 旧版全量 JSON（首行不是标识）按 [`QueueFile`] 读取兼容，下次保存自动重建为 journal；
//! - 历史 journal 首行只要以 `Queue Journal v1` 结尾即按 journal 读取（旧品牌前缀文件可恢复），
//!   下次保存自动改写为 [`JOURNAL_FORMAT_LINE`]；
//! - 读取前清理文件边界 NUL/空白（断电/NUL 填充场景）并兼容 BOM；校验任务 ID 非空且不重复、
//!   增量序号连续、`order` 为当前任务集合的合法排列；
//! - 两份都存在但都无效 → 全部归档，返回 [`PersistError::Archived`] 聚合中文错误，
//!   归档后**下次保存可重建**；归档失败 → [`PersistError::Corrupt`]
//!   （调用方暂停保存，避免覆盖原位用户数据）；
//! - 保存/读取 IO 异常返回错误（不 panic、不清空调用方内存队列）。
//!
//! 与 3FUI 的差异（记录，非用户可见行为）：
//! - journal 行格式/字段名/标识为本项目自有英文 schema（只参考「检查点 + 增量 + 换行提交 +
//!   4 MiB 压缩阈值 + 主备择新」机制），**不读取 3FUI 原生 `QueueTasks.json`**；
//! - 旧版全量 JSON 的字段与 v0.6.5 完全相同（向后兼容）：英文 snake_case、枚举形态
//!   （`TaskState`/`StepState` 写 3FUI 数值并兼容成员名/中文名；`CommandStage` 写成员名）、
//!   `restored` 子对象（含 Linux 进程身份 `start_ticks`/`boot_id`）、RFC 3339 毫秒
//!   `saved_at_utc`、不持久化日志/错误列表/实时输出等约定均保留；
//! - **W3 已知差异**：`AviSynthCachePath`/`VapourSynthCachePath` 暂写空串——当前 `Task`
//!   没有这两个字段（帧服务器脚本路径由引擎按任务 ID 派生，不随任务存）。
//!
//! 本模块只提供 DTO/读写/迁移，不含引擎语义（PID 存活校验、断开→已停止归一、
//! `allow_auto_start` 恢复策略等由队列引擎层决定，见 W3-2/W3-4）。

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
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

/// 队列持久化 schema 版本（3FUI `队列持久化文件_v6.版本 = 1`；旧版全量 JSON 兼容字段）。
pub const QUEUE_FILE_VERSION: u32 = 1;

/// v2 journal 首行格式标识（本项目自有英文 schema，**不是** 3FUI 上游标识）。
pub const JOURNAL_FORMAT_LINE: &str = "FFMPEGFREEUI-RS Queue Journal v1";

/// v1 journal 首行通用后缀：历史文件可能带不同品牌前缀，**读取兼容**只看该后缀，
/// 写入始终使用 [`JOURNAL_FORMAT_LINE`]。
const JOURNAL_MARKER_SUFFIX: &str = "Queue Journal v1";

/// 首行是否为 v1 journal 标识（接受任意品牌前缀、以 `Queue Journal v1` 结尾；容忍行尾 `\r`）。
fn is_journal_marker(line: &[u8]) -> bool {
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    line.ends_with(JOURNAL_MARKER_SUFFIX.as_bytes())
}

/// journal 检查点/增量体的 schema 版本（首行标识已含 v1，body 再写一次便于独立校验）。
pub const JOURNAL_SCHEMA_VERSION: u32 = 1;

/// 压缩阈值下限：累计增量字节 ≥ max(此值, 检查点字节数) 时下次保存重写完整检查点。
pub const JOURNAL_COMPACT_MIN_BYTES: u64 = 4 * 1024 * 1024;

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

/// 队列逻辑快照（旧版全量 JSON 的根结构；journal v2 恢复后也统一转成本类型）。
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

/// journal 检查点头（首行格式标识之后的第二行）。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalCheckpointHeader {
    /// 检查点 schema 版本（固定 [`JOURNAL_SCHEMA_VERSION`]）。
    version: u32,
    /// 检查点序号（检查点/增量每次写入递增；恢复时主/备择大）。
    seq: u64,
    /// 保存时间（UTC RFC 3339 字符串；仅供排查，不参与逻辑）。
    #[serde(default)]
    saved_at_utc: String,
    /// 紧随其后的任务行数（用于识别被截断的检查点）。
    task_count: usize,
}

/// journal 增量记录（检查点之后每行一条；行尾换行 = 提交标记）。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalIncrement {
    /// 序号（必须等于前一条记录序号 +1）。
    seq: u64,
    /// 新增/变化任务的完整快照（按任务 ID 覆盖，新任务按出现顺序追加）。
    #[serde(default)]
    updates: Vec<TaskSnapshot>,
    /// 删除的任务 ID。
    #[serde(default)]
    deletes: Vec<TaskId>,
    /// 顺序变化时的完整任务 ID 顺序（未变化时省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    order: Option<Vec<TaskId>>,
}

/// 解析出的 journal 逻辑状态。
struct JournalContents {
    /// 最后一条有效记录序号。
    seq: u64,
    /// 检查点保存时间。
    saved_at_utc: String,
    /// 应用全部有效增量后的任务（顺序即队列顺序）。
    tasks: Vec<TaskSnapshot>,
    /// 尾部存在未写完/无法解析的尾记录：已忽略，下次保存会重建检查点。
    torn_tail: bool,
}

impl JournalContents {
    /// 转为统一逻辑快照（旧版全量 JSON 与 journal 共用 [`QueueFile`]）。
    fn into_queue_file(self) -> QueueFile {
        QueueFile {
            version: QUEUE_FILE_VERSION,
            saved_at_utc: self.saved_at_utc,
            tasks: self.tasks,
        }
    }
}

/// 单个候选文件（主文件或 `.bak`）的读取结果。
enum CandidateFile {
    /// 文件不存在（不记错误，继续尝试备份/迁移旧缓存）。
    Missing,
    /// 有效 v2 journal（已应用全部完整增量）。
    Journal(JournalContents),
    /// 有效旧版全量 JSON（下次保存重建为 journal）。
    Legacy(QueueFile),
    /// 文件损坏/无效（含原因），需要归档为 `.corrupt-*`。
    Invalid(String),
}

/// 尝试读取一份队列文件（v2 journal 或旧版全量 JSON）。
///
/// - `Missing`：文件不存在；
/// - `Journal` / `Legacy`：内容有效（已通过版本、任务 ID、增量序号与顺序校验）；
/// - `Invalid`：内容损坏/版本不符/任务无效（原因文本供归档 + 聚合错误）；
/// - `Err(Io)`：读取本身失败（权限等）→ 直接上抛，不归档、不继续（保护用户数据）。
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
    // 首行是本项目 journal 标识 → 按行解析；否则按旧版全量 JSON 解析（v0.6.5 兼容）。
    if let Some(journal_bytes) = journal_payload(&bytes) {
        return Ok(match parse_journal(journal_bytes) {
            Ok(contents) => CandidateFile::Journal(contents),
            Err(reason) => CandidateFile::Invalid(format!("journal 解析失败：{reason}")),
        });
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
    Ok(CandidateFile::Legacy(file))
}

/// 识别 v2 journal 首行标识，返回从首行标识开始的切片（容忍 BOM/首部 NUL/空白填充）。
///
/// 首行只要求以 [`JOURNAL_MARKER_SUFFIX`] 结尾：历史文件即使带旧品牌前缀也能恢复；
/// 写入仍使用 [`JOURNAL_FORMAT_LINE`]。
fn journal_payload(bytes: &[u8]) -> Option<&[u8]> {
    let bytes = strip_utf8_bom_bytes(bytes);
    let bytes = trim_leading_noise(bytes);
    let marker_end = bytes
        .iter()
        .position(|byte| *byte == b'\n')
        .unwrap_or(bytes.len());
    is_journal_marker(&bytes[..marker_end]).then_some(bytes)
}

/// 按 `\n` 切分 journal，返回 `(去掉行尾 \r 的行, 是否有换行提交标记)`。
fn journal_lines(bytes: &[u8]) -> Vec<(&[u8], bool)> {
    let mut lines = Vec::new();
    let mut start = 0;
    for (index, byte) in bytes.iter().enumerate() {
        if *byte == b'\n' {
            let mut line = &bytes[start..index];
            if line.ends_with(b"\r") {
                line = &line[..line.len() - 1];
            }
            lines.push((line, true));
            start = index + 1;
        }
    }
    if start < bytes.len() {
        let mut line = &bytes[start..];
        if line.ends_with(b"\r") {
            line = &line[..line.len() - 1];
        }
        lines.push((line, false));
    }
    lines
}

/// 行内容是否只含 NUL/空白（断电填充/尾部噪声）。
fn is_noise_line(line: &[u8]) -> bool {
    line.iter()
        .all(|byte| matches!(byte, 0x00 | b' ' | b'\t' | b'\r'))
}

/// 解析 v2 journal。
///
/// 尾记录未写完（没有换行提交标记）或最后一条完整记录无法解析时**忽略该尾记录**
/// （断电/写入中断场景）；中间记录损坏、检查点被截断、增量序号不连续、任务 ID/顺序非法则报错。
fn parse_journal(bytes: &[u8]) -> Result<JournalContents, String> {
    let lines = journal_lines(bytes);
    let mut lines = lines.into_iter();
    let Some((marker, _)) = lines.next() else {
        return Err("journal 为空".to_owned());
    };
    if !is_journal_marker(marker) {
        return Err(format!(
            "首行格式标识不匹配：{}",
            String::from_utf8_lossy(marker)
        ));
    }
    let Some((header_line, header_complete)) = lines.next() else {
        return Err("journal 缺少检查点头".to_owned());
    };
    if !header_complete {
        return Err("检查点头未写完（文件被截断）".to_owned());
    }
    let header: JournalCheckpointHeader = serde_json::from_slice(header_line)
        .map_err(|error| format!("检查点头 JSON 解析失败：{error}"))?;
    if header.version != JOURNAL_SCHEMA_VERSION {
        return Err(format!(
            "检查点版本不兼容：文件版本 {}，当前支持 {}",
            header.version, JOURNAL_SCHEMA_VERSION
        ));
    }
    let mut tasks: Vec<TaskSnapshot> = Vec::with_capacity(header.task_count.min(1024));
    for _ in 0..header.task_count {
        let Some((task_line, complete)) = lines.next() else {
            return Err("检查点任务行缺失（文件被截断）".to_owned());
        };
        if !complete {
            return Err("检查点任务行未写完（文件被截断）".to_owned());
        }
        let task: TaskSnapshot = serde_json::from_slice(task_line)
            .map_err(|error| format!("检查点任务行 JSON 解析失败：{error}"))?;
        tasks.push(task);
    }
    validate_task_snapshot_ids(&tasks)?;

    let remaining: Vec<(&[u8], bool)> = lines.collect();
    let remaining_len = remaining.len();
    let mut seq = header.seq;
    let mut torn_tail = false;
    for (index, (line, complete)) in remaining.into_iter().enumerate() {
        let is_last = index + 1 == remaining_len;
        if is_noise_line(line) {
            continue;
        }
        if !complete {
            // 没有换行提交标记：即使 JSON 恰好完整也视为未提交的尾记录。
            torn_tail = true;
            break;
        }
        let increment: JournalIncrement = match serde_json::from_slice(line) {
            Ok(increment) => increment,
            Err(error) => {
                if is_last {
                    // 换行先于数据落盘等极端撕裂：最后一条记录损坏时按未完成尾记录忽略。
                    torn_tail = true;
                    break;
                }
                return Err(format!("增量行 JSON 解析失败：{error}"));
            }
        };
        let expected = seq
            .checked_add(1)
            .ok_or_else(|| "增量序号溢出".to_owned())?;
        if increment.seq != expected {
            return Err(format!(
                "增量序号不连续：期望 {expected}，实际 {}",
                increment.seq
            ));
        }
        apply_increment(&mut tasks, &increment)?;
        seq = increment.seq;
    }

    Ok(JournalContents {
        seq,
        saved_at_utc: header.saved_at_utc,
        tasks,
        torn_tail,
    })
}

/// 应用一条增量记录：更新/新增 → 删除 → 可选整体顺序重写。
fn apply_increment(
    tasks: &mut Vec<TaskSnapshot>,
    increment: &JournalIncrement,
) -> Result<(), String> {
    let mut updated_ids: HashSet<&str> = HashSet::with_capacity(increment.updates.len());
    for update in &increment.updates {
        let id = update.id.as_str();
        if id.trim().is_empty() {
            return Err("增量更新包含空任务 ID".to_owned());
        }
        if !updated_ids.insert(id) {
            return Err(format!("增量更新包含重复的任务 ID：{id}"));
        }
        match tasks.iter().position(|task| task.id == update.id) {
            Some(position) => tasks[position] = update.clone(),
            None => tasks.push(update.clone()),
        }
    }

    let mut deleted_ids: HashSet<&str> = HashSet::with_capacity(increment.deletes.len());
    for id in &increment.deletes {
        if id.as_str().trim().is_empty() {
            return Err("增量删除包含空任务 ID".to_owned());
        }
        if !deleted_ids.insert(id.as_str()) {
            return Err(format!("增量删除包含重复的任务 ID：{id}"));
        }
        let Some(position) = tasks.iter().position(|task| &task.id == id) else {
            return Err(format!("增量删除引用未知任务 ID：{id}"));
        };
        tasks.remove(position);
    }

    if let Some(order) = &increment.order {
        if order.len() != tasks.len() {
            return Err(format!(
                "增量输出顺序长度非法：顺序 {} 项，任务 {} 项",
                order.len(),
                tasks.len()
            ));
        }
        let mut seen: HashSet<&str> = HashSet::with_capacity(order.len());
        let mut reordered: Vec<TaskSnapshot> = Vec::with_capacity(order.len());
        for id in order {
            if !seen.insert(id.as_str()) {
                return Err(format!("增量输出顺序包含重复任务 ID：{id}"));
            }
            let Some(position) = tasks.iter().position(|task| &task.id == id) else {
                return Err(format!("增量输出顺序引用未知任务 ID：{id}"));
            };
            reordered.push(tasks[position].clone());
        }
        *tasks = reordered;
    }
    Ok(())
}

/// 校验任务列表：任务 ID 必须非空且不重复（3FUI 6.6.0 `尝试读取队列快照` 的 ID 校验）。
fn validate_task_snapshot_ids(tasks: &[TaskSnapshot]) -> Result<(), String> {
    let mut ids: HashSet<&str> = HashSet::with_capacity(tasks.len());
    for task in tasks {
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

/// 校验任务列表：任务 ID 必须非空且不重复（3FUI 6.6.0 `尝试读取队列快照` 的 ID 校验）。
fn validate_queue_file(file: &QueueFile) -> Result<(), String> {
    validate_task_snapshot_ids(&file.tasks)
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
/// v2 journal 读取策略：
/// 1. 先解析主文件；主文件有效 journal 时再解析 `.bak`，两份有效取**序号更大**者（相同取主）；
/// 2. 主文件缺失/损坏/序号异常时回退 `.bak`；坏文件归档为 `.corrupt-*` 后继续；
/// 3. 旧版全量 JSON 仍可读取（成功返回后，下次保存自动重建为 journal）；
/// 4. 所有存在的文件都无效 → 全部归档，返回 [`PersistError::Archived`] 聚合中文错误，
///    **不禁止后续保存**（下次保存重建 journal）；
/// 5. 任一坏文件归档失败 → [`PersistError::Corrupt`]（调用方应暂停保存，原文件仍在原位）；
/// 6. 读取 IO 失败（权限等）→ [`PersistError::Io`]，不继续（保护用户数据）。
///
/// 加载不修改进程内追加缓存：随后保存仍可基于「磁盘与缓存一致」追加增量；
/// 若文件已被外部改写/归档，保存前的头/长度校验会强制重建检查点。
pub fn load(path: &Path) -> Result<Option<QueueFile>, PersistError> {
    let backup = queue_backup_path(path);
    let mut errors: Vec<String> = Vec::new();
    let mut archive_failed = false;

    match try_read_queue_file(path)? {
        CandidateFile::Journal(main_contents) => {
            // 主文件已是 journal：再读备份比较序号。备份读取/归档失败不影响主文件可用性。
            let backup_candidate = match try_read_queue_file(&backup) {
                Ok(candidate) => candidate,
                Err(error) => {
                    eprintln!(
                        "[ffmpegfreeui-rs][警告] 读取队列备份失败（继续使用主文件）：{error}"
                    );
                    CandidateFile::Missing
                }
            };
            let (contents, chosen_path) = match backup_candidate {
                CandidateFile::Journal(backup_contents)
                    if backup_contents.seq > main_contents.seq =>
                {
                    (backup_contents, backup.as_path())
                }
                CandidateFile::Journal(_) => (main_contents, path),
                CandidateFile::Legacy(_) | CandidateFile::Missing => (main_contents, path),
                CandidateFile::Invalid(reason) => {
                    // 主文件有效：坏备份归档后继续（不因备份坏而拒绝主文件）。
                    let mut backup_errors: Vec<String> = Vec::new();
                    let mut backup_archive_failed = false;
                    record_archive_attempt(
                        &backup,
                        reason,
                        &mut backup_errors,
                        &mut backup_archive_failed,
                    );
                    log_recovered_archives(&backup_errors, backup_archive_failed);
                    (main_contents, path)
                }
            };
            warn_torn_tail(chosen_path, &contents);
            return Ok(Some(contents.into_queue_file()));
        }
        CandidateFile::Legacy(file) => {
            // 旧版全量 JSON：直接使用；首次保存会重建为 journal。
            return Ok(Some(file));
        }
        CandidateFile::Missing => {}
        CandidateFile::Invalid(reason) => {
            record_archive_attempt(path, reason, &mut errors, &mut archive_failed);
        }
    }

    // 主文件缺失/损坏：尝试备份。
    match try_read_queue_file(&backup)? {
        CandidateFile::Missing => {}
        CandidateFile::Journal(contents) => {
            warn_torn_tail(&backup, &contents);
            log_recovered_archives(&errors, archive_failed);
            return Ok(Some(contents.into_queue_file()));
        }
        CandidateFile::Legacy(file) => {
            eprintln!(
                "[ffmpegfreeui-rs][警告] 队列主文件不可用，已从备份恢复旧版全量 JSON（下次保存重建 journal）：{}",
                backup.display()
            );
            log_recovered_archives(&errors, archive_failed);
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

/// 加载成功但归档了非关键坏副本时的告警（不影响返回的数据）。
fn log_recovered_archives(errors: &[String], archive_failed: bool) {
    if errors.is_empty() {
        return;
    }
    let state = if archive_failed {
        "损坏且归档失败（原文件保留）"
    } else {
        "损坏已归档"
    };
    eprintln!(
        "[ffmpegfreeui-rs][警告] 队列文件{state}（已继续使用可用副本）：\n{}",
        errors.join("\n")
    );
}

/// 尾部记录不完整时提示（数据已按完整前缀恢复；下次保存会重建检查点）。
fn warn_torn_tail(path: &Path, contents: &JournalContents) {
    if contents.torn_tail {
        eprintln!(
            "[ffmpegfreeui-rs][警告] 队列 journal 尾部记录不完整，已忽略（下次保存会重建检查点）：{}",
            path.display()
        );
    }
}

/// 进程内 journal 写入状态（按主文件路径缓存；仅用于把全量快照差分成增量行）。
struct JournalState {
    /// 已提交到两份文件的任务快照（顺序 = 队列顺序；用于计算下一条增量）。
    tasks: Vec<TaskSnapshot>,
    /// 最后一条已提交记录序号（检查点或增量）。
    seq: u64,
    /// 当前检查点序号（用于校验主/备文件头未被外部改写）。
    checkpoint_seq: u64,
    /// 当前检查点任务数（用于校验主/备文件头）。
    checkpoint_task_count: usize,
    /// 主文件期望字节长度（含已追加增量）。
    main_len: u64,
    /// `.bak` 期望字节长度（含已追加增量）。
    backup_len: u64,
    /// 当前检查点字节数（压缩阈值：增量 ≥ max(4 MiB, 检查点字节数)）。
    checkpoint_bytes: u64,
    /// 自当前检查点以来累计追加的增量字节数。
    increment_bytes: u64,
}

/// 进程内 journal 状态表（同进程多路径/并发保存用互斥量串行化写入）。
static JOURNAL_STATES: Mutex<Vec<(PathBuf, JournalState)>> = Mutex::new(Vec::new());

/// 加锁获取进程内状态表（锁中毒时恢复内部数据，避免 panic 传播）。
fn journal_states() -> std::sync::MutexGuard<'static, Vec<(PathBuf, JournalState)>> {
    JOURNAL_STATES
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// 丢弃某个主文件路径的进程内追加状态（外部加载/写入失败后强制下次重建检查点）。
fn forget_journal_state(path: &Path) {
    let mut states = journal_states();
    forget_journal_state_locked(&mut states, path);
}

/// [`forget_journal_state`] 的已加锁版本。
fn forget_journal_state_locked(states: &mut Vec<(PathBuf, JournalState)>, path: &Path) {
    if let Some(index) = states.iter().position(|(known, _)| known == path) {
        states.remove(index);
    }
}

/// 保存队列持久化文件（主文件 + `.bak` 双写；检查点原子写，增量追加 + fsync）。
///
/// v2 journal 语义：
/// - 队列为空：**先删备份再删主文件**（保持 v0.6.5 行为，避免空队列从旧备份恢复），
///   并清进程内状态；
/// - 队列非空：能追加时只追加一条增量（没有变化也写空增量，使「立即保存」真实落盘/报错）；
///   满足压缩条件时重写完整检查点；
/// - 主/备写入相同字节；任一写入失败返回错误（不 panic、不清空调用方内存队列），
///   并失效进程内状态（下一次保存自动探测序号并重建检查点）。
///
/// 检查点重建条件（[`journal_needs_compaction`]）：无进程内状态、旧格式/文件头不匹配、
/// 任一副本缺失或长度不符、累计增量字节 ≥ max(4 MiB, 检查点字节数)。
pub fn save(path: &Path, file: &QueueFile) -> Result<(), PersistError> {
    let backup = queue_backup_path(path);
    if file.tasks.is_empty() {
        remove_file(&backup)?;
        remove_file(path)?;
        forget_journal_state(path);
        return Ok(());
    }

    let mut states = journal_states();
    let position = states.iter().position(|(known, _)| known == path);
    let (compact, previous_seq) = match position {
        Some(index) => {
            let state = &states[index].1;
            (journal_needs_compaction(path, &backup, state), state.seq)
        }
        None => (true, 0),
    };

    if compact {
        // 序号只增不减：取磁盘两份副本与内存状态的最大序号 +1，避免旧副本被误判为更新。
        let seq = next_compaction_seq(path, &backup, previous_seq);
        let bytes = encode_checkpoint(file, seq)?;
        let len = bytes.len() as u64;
        if let Err(error) = write_atomic(path, &bytes).and_then(|()| write_atomic(&backup, &bytes))
        {
            forget_journal_state_locked(&mut states, path);
            return Err(error);
        }
        let state = JournalState {
            tasks: file.tasks.clone(),
            seq,
            checkpoint_seq: seq,
            checkpoint_task_count: file.tasks.len(),
            main_len: len,
            backup_len: len,
            checkpoint_bytes: len,
            increment_bytes: 0,
        };
        match position {
            Some(index) => states[index].1 = state,
            None => states.push((path.to_path_buf(), state)),
        }
        return Ok(());
    }

    let index = match position {
        Some(index) => index,
        None => {
            // 不可达：无状态时 compact 必为 true；保底按错误处理而不是 panic。
            return Err(PersistError::Io {
                path: path.to_path_buf(),
                source: std::io::Error::other("队列 journal 状态缺失"),
            });
        }
    };
    let seq = match states[index].1.seq.checked_add(1) {
        Some(seq) => seq,
        None => {
            return Err(PersistError::Io {
                path: path.to_path_buf(),
                source: std::io::Error::new(ErrorKind::InvalidData, "队列 journal 序号已耗尽"),
            });
        }
    };
    let increment = build_increment(&states[index].1.tasks, &file.tasks, seq);
    let mut line = serde_json::to_vec(&increment)?;
    line.push(b'\n');
    // 追加不会创建文件；但 journal 的压缩/副本修复/坏文件归档都要求数据目录可写，
    // 提前用同目录临时探针确认（也保持「数据目录只读 → 保存报错」的既有可靠性语义）。
    ensure_parent_writable(path)?;
    if let Err(error) = append_journal_line(path, &line) {
        forget_journal_state_locked(&mut states, path);
        return Err(error);
    }
    if let Err(error) = append_journal_line(&backup, &line) {
        forget_journal_state_locked(&mut states, path);
        return Err(error);
    }
    let line_len = line.len() as u64;
    let state = &mut states[index].1;
    state.tasks = file.tasks.clone();
    state.seq = seq;
    state.main_len += line_len;
    state.backup_len += line_len;
    state.increment_bytes += line_len;
    Ok(())
}

/// 是否需要重写完整检查点（否则只追加增量）。
fn journal_needs_compaction(path: &Path, backup: &Path, state: &JournalState) -> bool {
    let threshold = state.checkpoint_bytes.max(JOURNAL_COMPACT_MIN_BYTES);
    if state.increment_bytes >= threshold {
        return true;
    }
    // 文件被外部改写/删除、或上一轮只写成一份副本时重建（否则追加会基于错误基线）。
    if !journal_file_matches(path, state.main_len, state) {
        return true;
    }
    if !journal_file_matches(backup, state.backup_len, state) {
        return true;
    }
    false
}

/// 校验文件长度与「首行格式标识 + 检查点头（版本/序号/任务数）」是否与内存状态一致。
fn journal_file_matches(path: &Path, expected_len: u64, state: &JournalState) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() || metadata.len() != expected_len {
        return false;
    }
    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let read_len = usize::try_from(metadata.len().min(1024)).unwrap_or(1024);
    let mut head = vec![0u8; read_len];
    if file.read_exact(&mut head).is_err() {
        return false;
    }
    let Some(marker_end) = head.iter().position(|byte| *byte == b'\n') else {
        return false;
    };
    // 这里严格要求**当前**标识：历史首行文件在首次保存时头不匹配 → 重建检查点，
    // 从而自然升级为 [`JOURNAL_FORMAT_LINE`]。
    if &head[..marker_end] != JOURNAL_FORMAT_LINE.as_bytes() {
        return false;
    }
    let header_start = marker_end + 1;
    let Some(header_end_offset) = head[header_start..].iter().position(|byte| *byte == b'\n')
    else {
        return false;
    };
    let header_bytes = &head[header_start..header_start + header_end_offset];
    let Ok(header) = serde_json::from_slice::<JournalCheckpointHeader>(header_bytes) else {
        return false;
    };
    header.version == JOURNAL_SCHEMA_VERSION
        && header.seq == state.checkpoint_seq
        && header.task_count == state.checkpoint_task_count
}

/// 重建检查点的下一个序号：max(主文件序号, 备份序号, 内存提示) +1。
fn next_compaction_seq(path: &Path, backup: &Path, hint: u64) -> u64 {
    journal_seq_on_disk(path)
        .max(journal_seq_on_disk(backup))
        .max(hint)
        .saturating_add(1)
}

/// 读取一份文件的有效 journal 序号；缺失/旧格式/损坏返回 0（重建序号只增不减）。
fn journal_seq_on_disk(path: &Path) -> u64 {
    let Ok(bytes) = fs::read(path) else {
        return 0;
    };
    let Some(payload) = journal_payload(&bytes) else {
        return 0;
    };
    parse_journal(payload)
        .map(|contents| contents.seq)
        .unwrap_or(0)
}

/// 编码完整检查点：格式标识行 + 检查点头 + 每个任务一行（紧凑 JSON，UTF-8 无 BOM）。
fn encode_checkpoint(file: &QueueFile, seq: u64) -> Result<Vec<u8>, PersistError> {
    let header = JournalCheckpointHeader {
        version: JOURNAL_SCHEMA_VERSION,
        seq,
        saved_at_utc: file.saved_at_utc.clone(),
        task_count: file.tasks.len(),
    };
    let mut bytes = Vec::new();
    bytes.extend_from_slice(JOURNAL_FORMAT_LINE.as_bytes());
    bytes.push(b'\n');
    serde_json::to_writer(&mut bytes, &header)?;
    bytes.push(b'\n');
    for task in &file.tasks {
        serde_json::to_writer(&mut bytes, task)?;
        bytes.push(b'\n');
    }
    Ok(bytes)
}

/// 由上一份已提交快照与当前快照生成增量（未变化任务不写；顺序变化才带完整 `order`）。
fn build_increment(previous: &[TaskSnapshot], next: &[TaskSnapshot], seq: u64) -> JournalIncrement {
    let previous_by_id: HashMap<&str, &TaskSnapshot> = previous
        .iter()
        .map(|task| (task.id.as_str(), task))
        .collect();
    let next_ids: HashSet<&str> = next.iter().map(|task| task.id.as_str()).collect();
    let updates: Vec<TaskSnapshot> = next
        .iter()
        .filter(|task| match previous_by_id.get(task.id.as_str()) {
            Some(previous_task) => *previous_task != *task,
            None => true,
        })
        .cloned()
        .collect();
    let deletes: Vec<TaskId> = previous
        .iter()
        .filter(|task| !next_ids.contains(task.id.as_str()))
        .map(|task| task.id.clone())
        .collect();
    let previous_order: Vec<&str> = previous.iter().map(|task| task.id.as_str()).collect();
    let next_order: Vec<&str> = next.iter().map(|task| task.id.as_str()).collect();
    let order = if previous_order == next_order {
        None
    } else {
        Some(next.iter().map(|task| task.id.clone()).collect())
    };
    JournalIncrement {
        seq,
        updates,
        deletes,
        order,
    }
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

/// 追加前确认父目录可写：journal 的压缩、副本修复与坏文件归档都需要目录写权限。
///
/// 用同目录临时探针（创建后立即删除）；失败返回 Io，避免在只读目录里无限追加出无法压缩的
/// journal，也保持「数据目录只读 → 保存报错」的既有可靠性语义。
fn ensure_parent_writable(path: &Path) -> Result<(), PersistError> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent).map_err(|source| PersistError::Io {
        path: parent.to_path_buf(),
        source,
    })?;
    let probe = parent.join(format!(
        "{}probe-{}-{}",
        temp_file_prefix(QUEUE_FILE_NAME),
        std::process::id(),
        TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    match fs::File::create(&probe) {
        Ok(_) => {
            fs::remove_file(&probe).ok();
            Ok(())
        }
        Err(source) => Err(PersistError::Io {
            path: path.to_path_buf(),
            source,
        }),
    }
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

/// 去掉首部 NUL/空白（journal 首行标识检测用；断电/NUL 填充场景）。
fn trim_leading_noise(mut bytes: &[u8]) -> &[u8] {
    while let Some((first, rest)) = bytes.split_first() {
        if !matches!(first, 0x00 | b' ' | b'\t' | b'\n' | b'\r') {
            break;
        }
        bytes = rest;
    }
    bytes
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

#[cfg(all(test, unix))]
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
                "ffmpegfreeui-rs-queue-persist-{tag}-{}-{nanos}-{}",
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

    /// 名字唯一的命令行任务（journal 增量/顺序测试用）。
    fn command_task_named(name: &str) -> Task {
        let mut task =
            Task::new_command_line(name, vec!["ffmpeg".to_owned(), "-version".to_owned()]);
        task.name = name.to_owned();
        task
    }

    /// journal 文件的行（不含行尾换行）。注意：journal 每行均为紧凑 JSON。
    fn journal_text_lines(path: &Path) -> Vec<String> {
        fs::read_to_string(path)
            .expect("读取 journal 文本")
            .lines()
            .map(str::to_owned)
            .collect()
    }

    /// 用给定首行替换 journal 标识行（保留其余字节，用于构造历史/非法首行）。
    fn journal_with_first_line(bytes: &[u8], first_line: &str) -> Vec<u8> {
        let newline = bytes
            .iter()
            .position(|byte| *byte == b'\n')
            .expect("journal 标识行必须有换行");
        let mut replaced = first_line.as_bytes().to_vec();
        replaced.extend_from_slice(&bytes[newline..]);
        replaced
    }

    /// 解析 journal 首行标识 + 检查点头（断言格式）。
    fn parsed_journal_header(path: &Path) -> JournalCheckpointHeader {
        let lines = journal_text_lines(path);
        assert_eq!(
            lines.first().map(String::as_str),
            Some(JOURNAL_FORMAT_LINE),
            "首行必须是 journal 格式标识"
        );
        serde_json::from_str(lines.get(1).expect("检查点头行")).expect("解析检查点头")
    }

    /// 解析一条增量行。
    fn parsed_increment(line: &str) -> JournalIncrement {
        serde_json::from_str(line).expect("解析增量行")
    }

    /// 任务 ID 顺序（断言 journal 恢复顺序用）。
    fn task_ids(tasks: &[TaskSnapshot]) -> Vec<TaskId> {
        tasks.iter().map(|task| task.id.clone()).collect()
    }

    // ---- 路径 ----

    #[test]
    fn queue_file_path_uses_data_root() {
        let data = DataPaths::from_root("/tmp/ffmpegfreeui-rs 数据目录");
        let main = queue_file_path(&data);
        assert_eq!(
            main,
            PathBuf::from("/tmp/ffmpegfreeui-rs 数据目录").join(QUEUE_FILE_NAME)
        );
        assert_eq!(
            queue_backup_path(&main),
            PathBuf::from("/tmp/ffmpegfreeui-rs 数据目录")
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
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(
            lines.first().copied(),
            Some(JOURNAL_FORMAT_LINE),
            "首行必须是自有 journal 格式标识（不是 3FUI 上游标识、也不是旧版 JSON 对象）"
        );
        assert!(!text.starts_with('\u{feff}'), "不得写 BOM");
        let header: JournalCheckpointHeader =
            serde_json::from_str(lines.get(1).expect("检查点头行")).expect("解析检查点头");
        assert_eq!(header.version, JOURNAL_SCHEMA_VERSION);
        assert_eq!(header.seq, 1, "首次写入序号从 1 起");
        assert_eq!(header.task_count, 2);
        assert_eq!(header.saved_at_utc, file.saved_at_utc);
        assert_eq!(lines.len(), 2 + 2, "检查点头 + 每个任务一行");
        assert_eq!(
            lines[2],
            serde_json::to_string(&file.tasks[0]).expect("序列化任务"),
            "任务行是紧凑 JSON"
        );
        assert_eq!(
            fs::read(&path).expect("读取主文件"),
            fs::read(queue_backup_path(&path)).expect("读取备份"),
            "主文件与备份内容必须一致"
        );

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
            main_bytes
                .split(|byte| *byte == b'\n')
                .next()
                .map(|line| line.to_vec()),
            Some(JOURNAL_FORMAT_LINE.as_bytes().to_vec()),
            "首行必须是 journal 标识（不再写旧版缩进 JSON）"
        );
        let loaded = load(&path).expect("加载").expect("文件存在");
        assert_eq!(loaded, file);

        // 空队列：先删备份再删主文件，两者都不存在。
        save(&path, &QueueFile::new(Vec::new())).expect("空队列保存");
        assert!(!path.exists() && !backup.exists());
        assert!(load(&path).expect("加载空目录").is_none());
    }

    // ---- journal v2：检查点 + 增量 / 压缩 / 序号 / 尾截断 / 旧格式重建 ----

    #[test]
    fn journal_first_save_writes_checkpoint_and_increment_appends() {
        let dir = TempDir::new("journal-incremental");
        let path = dir.file();
        let backup = queue_backup_path(&path);
        let mut first_task = sample_preset_task();
        first_task.name = "第一版".to_owned();
        let first = QueueFile::from_tasks(std::slice::from_ref(&first_task));

        save(&path, &first).expect("首次保存写检查点");
        let lines = journal_text_lines(&path);
        assert_eq!(lines.first().map(String::as_str), Some(JOURNAL_FORMAT_LINE));
        assert_eq!(lines.len(), 3, "检查点 = 标识行 + 检查点头 + 1 任务行");
        let header = parsed_journal_header(&path);
        assert_eq!(header.version, JOURNAL_SCHEMA_VERSION);
        assert_eq!(header.seq, 1, "首次写入序号从 1 起");
        assert_eq!(header.task_count, 1);
        assert_eq!(
            lines[2],
            serde_json::to_string(&first.tasks[0]).expect("序列化任务"),
            "任务行是紧凑 JSON"
        );
        assert_eq!(
            fs::read(&path).expect("读取主文件"),
            fs::read(&backup).expect("读取备份"),
            "主备双写相同内容"
        );

        // 第二次保存同内容：写空增量（保证「立即保存」真实落盘），检查点不重写。
        save(&path, &first).expect("第二次保存");
        let lines = journal_text_lines(&path);
        assert_eq!(lines.len(), 4, "只追加一条增量，不重写检查点");
        let noop = parsed_increment(&lines[3]);
        assert_eq!(noop.seq, 2);
        assert!(noop.updates.is_empty() && noop.deletes.is_empty() && noop.order.is_none());
        assert_eq!(
            load(&path).expect("加载").expect("文件存在").tasks,
            first.tasks
        );

        // 第三次保存改任务名（同一 TaskId）：只追加一条包含 update 的增量。
        let mut renamed_task = first_task.clone();
        renamed_task.name = "新名字".to_owned();
        let second = QueueFile::from_tasks(std::slice::from_ref(&renamed_task));
        let before = fs::read(&path).expect("读取").len();
        save(&path, &second).expect("增量保存");
        let after = fs::read(&path).expect("读取").len();
        assert!(after > before, "增量保存只追加字节，不重写检查点");
        let lines = journal_text_lines(&path);
        assert_eq!(lines.len(), 5);
        let increment = parsed_increment(&lines[4]);
        assert_eq!(increment.seq, 3);
        assert_eq!(increment.updates.len(), 1);
        assert_eq!(increment.updates[0].name, "新名字");
        assert!(increment.deletes.is_empty());
        assert!(increment.order.is_none(), "顺序未变不写 order");
        let loaded = load(&path).expect("加载").expect("文件存在");
        assert_eq!(loaded.tasks, second.tasks, "增量恢复后逐字段一致");
        assert_eq!(
            fs::read(&path).expect("读取主文件"),
            fs::read(&backup).expect("读取备份"),
            "追加后主备仍逐字节一致"
        );
    }

    #[test]
    fn journal_increment_records_deletes_and_order() {
        let dir = TempDir::new("journal-order");
        let path = dir.file();
        let task_a = command_task_named("A");
        let task_b = command_task_named("B");
        let task_c = command_task_named("C");
        save(
            &path,
            &QueueFile::from_tasks(&[task_a.clone(), task_b.clone(), task_c.clone()]),
        )
        .expect("写检查点");
        save(
            &path,
            &QueueFile::from_tasks(&[task_c.clone(), task_a.clone()]),
        )
        .expect("追加增量");

        let lines = journal_text_lines(&path);
        let increment = parsed_increment(lines.last().expect("增量行"));
        assert!(
            increment.updates.is_empty(),
            "未变化任务不写 update：{:?}",
            increment.updates
        );
        assert_eq!(increment.deletes, vec![task_b.id.clone()]);
        assert_eq!(
            increment.order,
            Some(vec![task_c.id.clone(), task_a.id.clone()]),
            "排序变更以完整顺序数组重写"
        );

        let loaded = load(&path).expect("加载").expect("文件存在");
        assert_eq!(
            task_ids(&loaded.tasks),
            vec![task_c.id.clone(), task_a.id.clone()],
            "恢复顺序必须与增量 order 一致"
        );
        assert_eq!(
            loaded.tasks,
            QueueFile::from_tasks(&[task_c, task_a]).tasks,
            "更新/删除/排序后的逻辑状态正确"
        );
    }

    #[test]
    fn journal_compacts_after_increment_bytes_threshold() {
        let dir = TempDir::new("journal-compact");
        let path = dir.file();
        let backup = queue_backup_path(&path);
        let base = sample_preset_task();
        save(&path, &QueueFile::from_tasks(std::slice::from_ref(&base))).expect("写小检查点");
        assert!(
            (fs::read(&path).expect("读取").len() as u64) < JOURNAL_COMPACT_MIN_BYTES,
            "检查点应小于压缩阈值"
        );

        // 一次变化任务的完整快照行超过 4 MiB：累计增量达到阈值。
        let mut huge_task = base.clone();
        huge_task.name = "x".repeat(JOURNAL_COMPACT_MIN_BYTES as usize + 4096);
        save(
            &path,
            &QueueFile::from_tasks(std::slice::from_ref(&huge_task)),
        )
        .expect("追加超阈值增量");
        let grown = fs::read(&path).expect("读取").len() as u64;
        assert!(
            grown >= JOURNAL_COMPACT_MIN_BYTES,
            "追加后 journal 应超过阈值：{grown}"
        );

        // 下一次保存触发压缩：重写为只含检查点的格式。
        let mut renamed = base.clone();
        renamed.name = "压缩后".to_owned();
        save(
            &path,
            &QueueFile::from_tasks(std::slice::from_ref(&renamed)),
        )
        .expect("触发压缩");
        let text = fs::read_to_string(&path).expect("读取压缩后的 journal");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "压缩后只剩标识行 + 检查点头 + 1 任务行");
        assert_eq!(lines[0], JOURNAL_FORMAT_LINE);
        let header = parsed_journal_header(&path);
        assert!(header.seq > 2, "压缩后序号继续递增：{}", header.seq);
        assert!(
            text.len() < JOURNAL_COMPACT_MIN_BYTES as usize,
            "压缩后文件应回落"
        );
        assert_eq!(
            fs::read(&path).expect("读取主文件"),
            fs::read(&backup).expect("读取备份"),
            "压缩后主备一致"
        );
        let loaded = load(&path).expect("加载").expect("文件存在");
        assert_eq!(loaded.tasks[0].name, "压缩后");
    }

    #[test]
    fn journal_truncated_tail_is_ignored() {
        // keep=1：只丢换行提交标记（JSON 恰好完整）；keep=12：JSON 本身被截断。
        for (tag, keep) in [("no-newline", 1usize), ("partial-json", 12usize)] {
            let dir = TempDir::new(&format!("journal-truncated-{tag}"));
            let path = dir.file();
            let backup = queue_backup_path(&path);
            let mut first_task = sample_preset_task();
            first_task.name = "完整版本".to_owned();
            let first = QueueFile::from_tasks(std::slice::from_ref(&first_task));
            save(&path, &first).expect("写检查点");
            let mut renamed = first_task.clone();
            renamed.name = "被截断的增量".to_owned();
            save(
                &path,
                &QueueFile::from_tasks(std::slice::from_ref(&renamed)),
            )
            .expect("追加减量");

            // 主/备都截断（模拟两份追加都在同一时刻断电）。
            for target in [&path, &backup] {
                let bytes = fs::read(target).expect("读取 journal");
                assert!(bytes.len() > keep);
                fs::write(target, &bytes[..bytes.len() - keep]).expect("截断尾记录");
            }

            let loaded = load(&path).expect("尾截断应可恢复").expect("文件存在");
            assert_eq!(
                loaded.tasks, first.tasks,
                "{tag}：应忽略未提交尾记录并回退到最后完整状态"
            );
        }
    }

    #[test]
    fn journal_main_and_backup_pick_larger_sequence() {
        let dir = TempDir::new("journal-seq-pick");
        let path = dir.file();
        let backup = queue_backup_path(&path);
        let main_file = QueueFile::from_tasks(&[command_task_named("主文件任务")]);
        let backup_file = QueueFile::from_tasks(&[command_task_named("备份任务")]);
        fs::write(
            &path,
            encode_checkpoint(&main_file, 5).expect("编码主检查点"),
        )
        .expect("写主文件");
        fs::write(
            &backup,
            encode_checkpoint(&backup_file, 7).expect("编码备检查点"),
        )
        .expect("写备份");
        let loaded = load(&path).expect("加载").expect("文件存在");
        assert_eq!(loaded.tasks[0].name, "备份任务", "两份有效取序号更大者");
        assert!(path.is_file(), "较小的有效主文件不归档");

        // 序号相同：优先主文件。
        let main_file2 = QueueFile::from_tasks(&[command_task_named("主二")]);
        let backup_file2 = QueueFile::from_tasks(&[command_task_named("备二")]);
        fs::write(
            &path,
            encode_checkpoint(&main_file2, 9).expect("编码主检查点 2"),
        )
        .expect("写主文件 2");
        fs::write(
            &backup,
            encode_checkpoint(&backup_file2, 9).expect("编码备检查点 2"),
        )
        .expect("写备份 2");
        let loaded = load(&path).expect("加载").expect("文件存在");
        assert_eq!(loaded.tasks[0].name, "主二", "序号相同优先主文件");
    }

    #[test]
    fn journal_sequence_gap_falls_back_to_backup() {
        let dir = TempDir::new("journal-seq-gap");
        let path = dir.file();
        let backup = queue_backup_path(&path);
        let main_file = QueueFile::from_tasks(&[command_task_named("坏序号")]);
        let backup_file = QueueFile::from_tasks(&[command_task_named("备份有效")]);
        let mut main_bytes = encode_checkpoint(&main_file, 3).expect("编码主检查点");
        let gap = JournalIncrement {
            seq: 5, // 期望 4，序号不连续
            updates: Vec::new(),
            deletes: Vec::new(),
            order: None,
        };
        main_bytes.extend(serde_json::to_vec(&gap).expect("序列化增量"));
        main_bytes.push(b'\n');
        fs::write(&path, main_bytes).expect("写序号异常的主文件");
        fs::write(
            &backup,
            encode_checkpoint(&backup_file, 2).expect("编码备检查点"),
        )
        .expect("写备份");

        let loaded = load(&path).expect("加载").expect("文件存在");
        assert_eq!(loaded.tasks[0].name, "备份有效");
        assert!(!path.exists(), "序号异常的主文件应归档移走");
        assert_eq!(corrupt_archives(&dir).len(), 1);
    }

    #[test]
    fn journal_old_json_is_rebuilt_on_next_save() {
        let dir = TempDir::new("journal-legacy-rebuild");
        let path = dir.file();
        let backup = queue_backup_path(&path);
        let file = QueueFile::from_tasks(&[sample_preset_task()]);
        let legacy = serde_json::to_vec_pretty(&file).expect("旧格式 JSON");
        fs::write(&path, &legacy).expect("写旧格式主文件");
        fs::write(&backup, &legacy).expect("写旧格式备份");

        let loaded = load(&path).expect("旧格式应可加载").expect("文件存在");
        assert_eq!(loaded, file, "旧版全量 JSON 逐字段兼容");
        assert!(
            !fs::read_to_string(&path)
                .expect("读取")
                .starts_with(JOURNAL_FORMAT_LINE),
            "加载不修改文件，保留旧格式直到下次保存"
        );

        save(&path, &loaded).expect("旧格式后保存应重建 journal");
        let text = fs::read_to_string(&path).expect("读取");
        assert_eq!(
            text.lines().next(),
            Some(JOURNAL_FORMAT_LINE),
            "下次保存重建为新格式"
        );
        let header = parsed_journal_header(&path);
        assert_eq!(header.task_count, 1);
        assert_eq!(
            fs::read_to_string(&backup)
                .expect("读取备份")
                .lines()
                .next(),
            Some(JOURNAL_FORMAT_LINE),
            "备份同样重建"
        );
        assert_eq!(
            load(&path).expect("加载").expect("文件存在").tasks,
            file.tasks
        );
    }

    #[test]
    fn journal_marker_is_new_brand_and_accepts_legacy_suffix() {
        assert_eq!(
            JOURNAL_FORMAT_LINE, "FFMPEGFREEUI-RS Queue Journal v1",
            "写入标识必须使用当前品牌"
        );
        assert!(is_journal_marker(JOURNAL_FORMAT_LINE.as_bytes()));
        // 读取兼容：任意品牌前缀 + 通用后缀（构造历史文件时使用中性 legacy 标记）。
        assert!(is_journal_marker(b"LEGACY Queue Journal v1"));
        assert!(is_journal_marker(b"LEGACY Queue Journal v1\r"));
        assert!(!is_journal_marker(b"NOT-A-JOURNAL"));
        assert!(!is_journal_marker(b"LEGACY Queue Journal v2"));
        assert!(!is_journal_marker(b"legacy queue journal v1"));
    }

    #[test]
    fn journal_legacy_marker_is_read_and_upgraded_on_next_save() {
        let dir = TempDir::new("journal-legacy-marker");
        let path = dir.file();
        let backup = queue_backup_path(&path);
        let file = QueueFile::from_tasks(&[sample_preset_task()]);
        let checkpoint = encode_checkpoint(&file, 1).expect("编码检查点");
        let legacy = journal_with_first_line(&checkpoint, "LEGACY Queue Journal v1");
        fs::write(&path, &legacy).expect("写历史首行主文件");
        fs::write(&backup, &legacy).expect("写历史首行备份");

        let loaded = load(&path)
            .expect("历史首行 journal 应可加载")
            .expect("文件存在");
        assert_eq!(loaded, file, "历史首行 journal 内容逐字段兼容");
        assert!(
            fs::read_to_string(&path)
                .expect("读取")
                .starts_with("LEGACY Queue Journal v1"),
            "加载不得改写历史首行"
        );

        save(&path, &loaded).expect("历史首行后保存应升级标识");
        for target in [&path, &backup] {
            let lines = journal_text_lines(target);
            assert_eq!(
                lines.first().map(String::as_str),
                Some(JOURNAL_FORMAT_LINE),
                "保存后首行必须升级为当前标识：{}",
                target.display()
            );
        }
        assert_eq!(
            load(&path).expect("加载").expect("文件存在").tasks,
            file.tasks
        );
    }

    #[test]
    fn journal_unknown_first_line_is_rejected_and_archived() {
        let dir = TempDir::new("journal-unknown-marker");
        let path = dir.file();
        let backup = queue_backup_path(&path);
        let file = QueueFile::from_tasks(&[sample_preset_task()]);
        let checkpoint = encode_checkpoint(&file, 1).expect("编码检查点");
        fs::write(&path, journal_with_first_line(&checkpoint, "NOT-A-JOURNAL"))
            .expect("写非法首行 journal");

        let error = load(&path).expect_err("首行不匹配必须拒绝");
        assert!(
            matches!(error, PersistError::Archived(_)),
            "错误类型必须是已归档：{error:?}"
        );
        assert!(!path.exists(), "非法首行文件应归档移走");
        assert!(!backup.exists(), "无备份时不得凭空创建备份");
        assert_eq!(corrupt_archives(&dir).len(), 1);
    }

    #[test]
    fn journal_corrupt_backup_is_archived_when_main_valid() {
        let dir = TempDir::new("journal-corrupt-backup");
        let path = dir.file();
        let backup = queue_backup_path(&path);
        let file = QueueFile::from_tasks(&[sample_preset_task()]);
        save(&path, &file).expect("保存");
        fs::write(&backup, "{ 坏备份").expect("损坏备份");

        let loaded = load(&path).expect("主文件有效应成功").expect("文件存在");
        assert_eq!(loaded, file);
        assert!(!backup.exists(), "坏备份应归档移走");
        assert!(path.is_file(), "有效主文件保留");
        assert_eq!(corrupt_archives(&dir).len(), 1);
    }

    #[test]
    fn journal_save_after_empty_rebuilds_checkpoint() {
        let dir = TempDir::new("journal-after-empty");
        let path = dir.file();
        save(&path, &QueueFile::from_tasks(&[sample_preset_task()])).expect("首次保存");
        save(&path, &QueueFile::new(Vec::new())).expect("空队列删除");
        assert!(!path.exists());

        let file = QueueFile::from_tasks(&[sample_preset_task()]);
        save(&path, &file).expect("空队列后重建");
        let lines = journal_text_lines(&path);
        assert_eq!(lines.first().map(String::as_str), Some(JOURNAL_FORMAT_LINE));
        assert_eq!(lines.len(), 3, "空队列删除后重新写完整检查点");
        assert_eq!(parsed_journal_header(&path).seq, 1, "序号从 1 重新开始");
        assert_eq!(load(&path).expect("加载").expect("文件存在"), file);
    }

    #[test]
    fn journal_duplicate_task_ids_are_rejected_and_archived() {
        let dir = TempDir::new("journal-duplicate-ids");
        let path = dir.file();
        let snapshot = TaskSnapshot::from_task(&sample_preset_task());
        let bytes = encode_checkpoint(&QueueFile::new(vec![snapshot.clone(), snapshot]), 1)
            .expect("编码含重复 ID 的检查点");
        fs::write(&path, &bytes).expect("写重复 ID journal");

        let error = load(&path).expect_err("重复 TaskId 必须拒绝");
        assert!(
            matches!(error, PersistError::Archived(_)),
            "错误类型必须是已归档：{error:?}"
        );
        assert!(
            error.to_string().contains("重复的任务 ID"),
            "错误需说明重复 ID：{error}"
        );
        assert!(!path.exists());
        assert_eq!(corrupt_archives(&dir).len(), 1);
    }

    #[test]
    fn journal_sequence_floor_avoids_stale_backup_selection() {
        let dir = TempDir::new("journal-seq-floor");
        let path = dir.file();
        let backup = queue_backup_path(&path);
        let stale = QueueFile::from_tasks(&[command_task_named("旧副本")]);
        let fresh = QueueFile::from_tasks(&[command_task_named("新检查点")]);
        fs::write(&path, encode_checkpoint(&stale, 41).expect("编码旧检查点")).expect("写旧主文件");

        // 首次保存（无进程内状态）必须使用比磁盘旧副本更大的序号，避免旧副本被误判为更新。
        save(&path, &fresh).expect("保存");
        assert_eq!(parsed_journal_header(&path).seq, 42);
        assert_eq!(parsed_journal_header(&backup).seq, 42);
        assert_eq!(
            load(&path).expect("加载").expect("文件存在").tasks,
            fresh.tasks
        );
    }

    #[test]
    fn journal_boundary_nul_and_whitespace_is_tolerated() {
        let dir = TempDir::new("journal-nul-padding");
        let path = dir.file();
        let file = QueueFile::from_tasks(&[sample_preset_task()]);
        save(&path, &file).expect("保存");
        let bytes = fs::read(&path).expect("读取");
        // 模拟断电/NUL 填充：首尾塞 NUL/空白。
        let mut padded = vec![0u8; 8];
        padded.extend_from_slice(b" \t\r\n");
        padded.extend_from_slice(&bytes);
        padded.extend_from_slice(b"\n\0 \0");
        fs::write(&path, padded).expect("写 NUL 填充 journal");

        let loaded = load(&path)
            .expect("NUL/空白边界 journal 应可加载")
            .expect("文件存在");
        assert_eq!(loaded, file);
        assert!(corrupt_archives(&dir).is_empty(), "合法 journal 不得被归档");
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
        // 第二次保存只追加增量，检查点的 saved_at_utc 保持首次保存时间；任务内容必须一致。
        assert_eq!(loaded.tasks, second_file.tasks);
        assert_eq!(
            fs::read(&path).expect("读取主文件"),
            fs::read(queue_backup_path(&path)).expect("读取备份"),
            "增量追加后主备仍一致"
        );
        assert_eq!(
            journal_text_lines(&path).len(),
            3 + 1,
            "检查点（标识+头+1 任务行）+ 1 条增量"
        );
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
