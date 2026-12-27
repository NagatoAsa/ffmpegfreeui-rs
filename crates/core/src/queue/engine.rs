//! 队列调度引擎：单所有者线程 + 跨 beam-channel 命令/事件。
//!
//! 设计要点：
//! - 单所有者事件循环：独立线程独占 `Vec<Task>` 与运行中子进程，外部只通过
//!   [`QueueCommand`] 发命令、通过 [`QueueEvent`] 收事件(`crossbeam-channel`)，无锁竞争；
//! - 并发上限 = `clamp（设置 + 1, 1, 10）`（3FUI 公式，见 [`concurrency_limit`]）；自动调度只处理
//!   `allow_auto_start == true` 的任务；手动 [`QueueCommand::Start`] 可绕过上限；暂停任务占槽；
//! - 阶段循环：`ffprobe 获取时长`（需要时）→ 普通单次 / 二次编码两遍；ffprobe 成功后解析时长、
//!   重建步骤并从第 0 步重跑（跳过 ffprobe）；二压两遍各自 0→100%（每阶段重置进度）；
//! - 暂停/恢复/停止走 [`ChildHandle`]（SIGSTOP / SIGCONT / SIGTERM→SIGKILL 进程组）；
//! - **修正 3FUI 怪癖**：手动停止后关闭 `allow_auto_start`，不会被自动调度重启；
//! - 事件节流：进度事件 ≤10Hz/任务；快照只在结构/状态变化时发送；日志按增量发送；
//! - 清理：每任务临时产物通过 [`TempCleanup`] 统一登记，任务结束（成功/失败/停止）时清理；
//!   帧服务器脚本(`.avs`/`.vpy`)在任务开始时生成并登记到 [`TempCleanup`]（同时由计划端口
//!   以 `temp_files` 声明），任务结束即删除（3FUI `编码任务_v6.vb:541,878,922-928`）；
//!   退出 [`ShutdownMode::Detach`] 时**不清理**（断开进程可能仍在使用），下次启动恢复时
//!   按「内容与当前模板渲染结果一致」清理残留（只删本项目生成的文件，不碰用户文件）。
//!   **二压 passlog 不登记清理**：3FUI 不清理 `3fui-v6-passlog-*`（有意差异，见
//!   `platform::cleanup` 模块文档），避免与上游行为不一致或误删复用输入词干的文件；
//!   失败输出只在本阶段开始不存在、本阶段新建且无其它任务使用时按配置删除；
//! - 公平调度：自动调度带起始索引，先 `[start,N)` 后回绕 `[0,start)`，遇「允许自动启动+
//!   已停止+停止清理中」任务停住并记录，完成回调按 `IndexOf(task)` 续调度（3FUI 编码队列_v6.vb:591-695）；
//! - 队列持久化（v3 journal，见 `persistence::journal_v3`）：启动用 `load_journal` 恢复
//!   `QueueTasks.json`（v3 有效/空检查点/无文件/旧格式/损坏/修复/主备选择）；旧 v1/v2 journal、
//!   旧全量 JSON 与旧 pending 缓存一律不读取、不归档、不迁移（仅成功恢复 v3 后删除旧 pending
//!   两处历史路径）；结构/状态/进度变化只登记相关任务，首次请求起 500ms 合并写盘
//!   ([`QUEUE_SAVE_DEBOUNCE`])、失败 5s 重试；进程启动写 PID 后立即保存、退出/立即保存/Detach
//!   同步保存运行中任务快照；空队列写空检查点；坏文件归档失败时保留原文件并暂停本会话保存
//!   并发出 [`QueueEvent::QueueLoadFailed`]，不阻塞启动；
//! - 断开任务(-6)：恢复时按 `/proc/<pid>/stat` starttime + boot_id 校验身份
//!   存活 → 保留状态 + `disconnected=true`（进程仍在跑但无法重连输入输出），内部每 2s 轮询
//!   ([`DISCONNECT_POLL_INTERVAL`])；暂停/恢复/停止发 SIGSTOP/SIGCONT/SIGTERM→SIGKILL 到进程组；
//! - 退出模式 [`ShutdownMode`]：StopRunning（杀任务）/ WaitRunning（等自然结束）/ Detach
//!   （不杀子进程、进程组保持、立即保存队列，下次启动恢复为断开）。
//!
//! ## 分层说明（重要）
//!
//! `platform` 依赖 `core`，因此 `core` 不能反向依赖 `platform`。引擎在本文件定义**端口 trait**
//! （[`ProcessRunner`] / [`ChildHandle`] / [`PlanProvider`] / [`TempCleanup`] 等），
//! 生产接线由 `platform` 提供适配实现（platform 依赖 core，方向合法），`app` 只负责组装：
//! - 进程：`platform::engine_adapter` 把 `platform::process::{SpawnSpec, ChildHandle}` 适配为
//!   本文件端口（接线）；
//! - 计划：生产实现 [`CorePlanProvider`] 直接调用 `core::command::generate_plan`（已落地）；
//!   转换点：`command::GeneratedStage`（`program: ProcessProgram`、argv 不含程序名）
//!   → 本文件 [`GeneratedStage`]（`program` 留空，由引擎按阶段映射到配置的 ffmpeg/ffprobe 路径）；
//! - 临时文件：`TempCleanup` 与 `platform::cleanup::TempArtifacts` 语义一致，可直接转接。
//!
//! 单测/集成测试用真实 `sh -c` 子进程实现端口（见 `crates/core/tests/common/`）。

use crate::time::{Duration, Instant, SystemTime};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use serde::{Deserialize, Serialize};

use crate::command::probe_duration_command;
use crate::command::segment::{
    generate_merge_plan, scan_probe_stage, segment_encode_stage, validate_segment_stage,
};
use crate::ffmpeg::{FeaturePrograms, FeatureProgramsTable, FfmpegFeature};
use crate::preset::{CommandStage, OutputFileParamUsage, PresetV6};
use crate::queue::diagnostics::truncate_key_log;
use crate::queue::log::{LatestProgress, LogBuffer, LogCategory, LogEntry};
use crate::queue::output_roots::{OUTPUT_OUT_OF_ROOT_MESSAGE, OutputRootError, OutputRoots};
use crate::queue::output_safety::{
    cleanup_candidate_for_stage, other_task_uses_output, output_compare_key,
};
use crate::queue::persistence::{
    BeginWrite, JOURNAL_COMPACT_RETRY, JournalLoad, JournalWriter, JournalWriterEvent,
    SnapshotRequest, SnapshotResponse, TaskSnapshot, WriteFailure, WriteFinished, WriteKind,
    WriteSummary, WriterSeed, load_journal, queue_backup_path, queue_file_path,
};
use crate::queue::progress::{
    ClipInfo, MediaDurationHint, Progress, ProgressParser, calculate_effective_total,
    extract_duration_seconds, format_size, is_progress_line,
};
use crate::queue::segment::{
    SaveIndexNext, SegmentAction, SegmentHashPurpose, SegmentIoWait, SegmentPhase, SegmentRun,
    ThreadSegmentIo, atomic_replace,
};
use crate::queue::{
    DiagnosticSession, ExecToken, Step, StepState, Task, TaskFailureSummary, TaskId, TaskState,
    stage_display_name,
};
use crate::segment::{
    CheckpointKeyInputs, SegmentIndex, checkpoint_dir, checkpoint_key, conflict, enabled,
    index_reusable, is_short_input, layout, manifest_text, path_abs_lexical,
};
use crate::settings::{DataPaths, FailedOutputDelete, TaskNameObfuscation};

/// 进度事件节流间隔（每任务 ≤10Hz）。
pub const PROGRESS_EVENT_INTERVAL: Duration = Duration::from_millis(100);

/// 队列持久化写盘去抖周期（3FUI `请求保存队列` 的 `Timer.Change(500, ...)`）。
pub const QUEUE_SAVE_DEBOUNCE: Duration = Duration::from_millis(500);

/// 断开任务内部轮询周期（3FUI 恢复监视器 `New Timer(..., 2000)`，持久化_v6.vb:199）。
pub const DISCONNECT_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// 断开任务内部轮询首检延迟（3FUI 恢复监视器首次 `1000`ms，持久化_v6.vb:199）。
pub const DISCONNECT_POLL_INITIAL_DELAY: Duration = Duration::from_secs(1);

/// 等待写入线程响应（`SnapshotRequest`/`WriteFinished`）的上限（防线程异常时永久阻塞）。
const WRITER_RESPONSE_TIMEOUT: Duration = Duration::from_secs(30);

/// 超时后等待旧写入线程完成并重建 Writer 的上限（旧线程可能仍在慢写盘，期间不能并发写）。
const WRITER_REBUILD_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

// ---------------------------------------------------------------------------
// 端口：进程控制（生产实现：platform 适配器 / 测试：真实 sh 子进程）
// ---------------------------------------------------------------------------

/// 子进程启动规格。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnSpec {
    /// 可执行文件路径。
    pub program: PathBuf,
    /// 已切分好的参数列表。
    pub argv: Vec<String>,
    /// 工作目录（`None` 表示继承当前目录）。
    pub cwd: Option<PathBuf>,
}

impl SpawnSpec {
    /// 新建规格。
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            argv: Vec::new(),
            cwd: None,
        }
    }

    /// 追加一个参数。
    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.argv.push(arg.into());
        self
    }

    /// 追加多个参数。
    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.argv.extend(args.into_iter().map(Into::into));
        self
    }

    /// 设置工作目录。
    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }
}

/// 子进程输出事件（与 `platform::process::LineEvent` 形状一致，便于适配）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LineEvent {
    /// 正常的一行（不含行分隔符）。
    Line(String),
    /// 超长行被截断。
    Truncated {
        /// 保留的前缀文本。
        text: String,
        /// 被丢弃的字节数。
        dropped_bytes: usize,
    },
    /// 读取错误。
    Error(String),
}

impl LineEvent {
    /// 事件文本。
    pub fn text(&self) -> &str {
        match self {
            Self::Line(text) | Self::Truncated { text, .. } => text,
            Self::Error(message) => message,
        }
    }
}

/// 进程退出信息。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExitInfo {
    /// 是否成功（退出码 0）。
    pub success: bool,
    /// 退出码（被信号杀死时为 `None`）。
    pub code: Option<i32>,
}

impl ExitInfo {
    /// 由退出码构造。
    pub fn from_code(code: Option<i32>) -> Self {
        Self {
            success: code == Some(0),
            code,
        }
    }
}

/// 进程控制错误（消息为简体中文，便于直接写日志）。
#[derive(Debug, thiserror::Error)]
pub enum ProcessError {
    /// 启动失败。
    #[error("启动进程失败：{0}")]
    Spawn(String),
    /// 等待失败。
    #[error("等待进程失败：{0}")]
    Wait(String),
    /// 进程操作（暂停/恢复/终止）失败。
    #[error("进程操作失败：{0}")]
    Operation(String),
}

/// 运行中的子进程句柄（引擎用端口）。
pub trait ChildHandle: Send {
    /// 子进程 pid（也是进程组 id）。
    fn pid(&self) -> u32;
    /// stdout 行事件通道。
    fn stdout_lines(&self) -> &Receiver<LineEvent>;
    /// stderr 行事件通道。
    fn stderr_lines(&self) -> &Receiver<LineEvent>;
    /// 非阻塞等待：已结束返回 `Some`。
    fn try_wait(&mut self) -> Result<Option<ExitInfo>, ProcessError>;
    /// 阻塞等待进程结束。
    fn wait(&mut self) -> Result<ExitInfo, ProcessError>;
    /// 暂停整个进程组(SIGSTOP)。
    fn suspend(&mut self) -> Result<(), ProcessError>;
    /// 恢复整个进程组(SIGCONT)。
    fn resume(&mut self) -> Result<(), ProcessError>;
    /// 终止整个进程组（SIGTERM → 宽限 → SIGKILL）。
    fn terminate_tree(&mut self, grace: Duration) -> Result<(), ProcessError>;
    /// 把该子进程**及其后代**（含包装器派生出的真实编码进程）绑定到指定逻辑核。
    ///
    /// 返回实际生效的处理器掩码（位图，bit n = 逻辑核 n）。平台实现必须先应用、
    /// 再回读校验；无法生效时返回错误，由引擎写任务日志 **并输出 stderr**（不允许静默）。
    /// 默认实现表示平台不支持。
    fn set_affinity(&mut self, cores: &[u32]) -> Result<u64, ProcessAffinityError> {
        let _ = cores;
        Err(ProcessAffinityError::Other(
            "当前平台不支持设置处理器核心".to_owned(),
        ))
    }
    /// 放弃对子进程的控制（退出 `ShutdownMode::Detach` 用）：
    /// 停止读取管道、不杀子进程、保持进程组。
    ///
    /// 返回 `true` 表示实现已接管「不再收尸/不再终止」的职责（平台 adapter 应
    /// override：停止行读取线程并让 `Drop` 不调用 `terminate_tree`）；默认 `false`
    /// 表示调用方应**保留句柄不析构**（引擎侧泄漏该句柄以免 `Drop` 杀死进程）。
    fn detach(&mut self) -> bool {
        false
    }
}

/// 子进程启动端口（测试可用真实 `sh -c` 进程实现）。
pub trait ProcessRunner: Send + Sync {
    /// 启动子进程并接管其输出。
    fn spawn(&self, spec: SpawnSpec) -> Result<Box<dyn ChildHandle>, ProcessError>;
}

// ---------------------------------------------------------------------------
// 端口：断开任务进程身份 / 进程组信号（3FUI `检查恢复进程` 的 Linux 硬化实现）
// ---------------------------------------------------------------------------

/// 进程当前身份：`/proc/<pid>/stat` 第 22 字段 `starttime` + 机器 `boot_id`。
///
/// 恢复队列时用它区分「同一进程」与「PID 复用」；`start_ticks == 0` / `boot_id` 为空
/// 表示身份未知（旧数据/非 Linux）：**未知身份禁止发送任何信号**（防 PID 复用误杀）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProcessIdentity {
    /// 进程 pid。
    pub pid: u32,
    /// 进程启动时刻（`/proc/<pid>/stat` 第 22 字段 `starttime`，单位 clock tick）。
    pub start_ticks: u64,
    /// 启动时的机器 boot id(`/proc/sys/kernel/random/boot_id`)。
    pub boot_id: String,
}

/// 进程组信号（3FUI 暂停/恢复/停止断开任务用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProcessSignal {
    /// `SIGSTOP`：暂停。
    Stop,
    /// `SIGCONT`：恢复。
    Continue,
    /// `SIGTERM`：请求终止。
    Terminate,
    /// `SIGKILL`：强制终止。
    Kill,
}

impl ProcessSignal {
    /// 信号名（`kill` 命令行参数用）。
    pub fn name(self) -> &'static str {
        match self {
            Self::Stop => "STOP",
            Self::Continue => "CONT",
            Self::Terminate => "TERM",
            Self::Kill => "KILL",
        }
    }
}

/// 断开任务进程控制端口：身份校验 + 进程组信号 + 处理器核心绑定（测试可注入 fake）。
///
/// 生产实现 [`SystemProcessControl`] 在 Linux 上读 `/proc` 并用系统 `kill` 命令
/// 向进程组发信号（core 不引入 `libc` 依赖）；非 Linux 平台返回不支持的默认实现。
/// 处理器核心绑定（3FUI `Process.ProcessorAffinity`）由 platform 的原生实现覆盖
/// （Windows `SetProcessAffinityMask`、Linux `sched_setaffinity`），core 不再自行
/// 启动 `taskset` 子进程——那样在 Windows 上必然失败并污染任务日志。
pub trait ProcessControl: Send + Sync {
    /// 查询进程当前身份；进程不存在/平台不支持返回 `None`。
    fn identity(&self, pid: u32) -> Option<ProcessIdentity>;
    /// 进程的绝对启动时刻（Unix 毫秒 UTC）；进程不存在、身份不符或平台无法提供时返回 `None`。
    ///
    /// 用于 v3 持久化的 `进程启动时间Utc`。默认不提供（`None`），由平台实现覆盖：
    /// Linux 由 `/proc/<pid>/stat` 的 starttime 与系统 boot time 换算，Windows 由进程
    /// 创建时间（FILETIME）换算。实现必须校验传入身份仍对应当前进程（防 PID 复用/跨启动误认）。
    fn identity_start_utc(&self, _identity: &ProcessIdentity) -> Option<i64> {
        None
    }
    /// 向进程组（组 id 等于 pid）发送信号。
    fn signal_group(&self, pgid: u32, signal: ProcessSignal) -> Result<(), ProcessError>;
    /// 是否支持断开任务控制（非 Linux 平台返回 `false`）。
    fn supported(&self) -> bool {
        true
    }
    /// 是否支持把子进程绑定到指定处理器核心。
    ///
    /// 仅作能力探测/诊断用途；任务运行期绑定走 [`ChildHandle::set_affinity`]
    /// （需要子进程句柄才能覆盖 Job/包装器派生出的真实编码进程）。
    fn supports_affinity(&self) -> bool {
        false
    }
}

/// 处理器核心绑定失败类型（对齐 3FUI `编码任务_v6.vb:580-587` 的两类异常）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProcessAffinityError {
    /// 进程已退出（3FUI `InvalidOperationException`；短命 ffprobe 常见，静默忽略）。
    ProcessGone,
    /// 其余错误（3FUI `Win32Exception`；写任务日志，不中断任务）。
    Other(String),
}

impl std::fmt::Display for ProcessAffinityError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ProcessGone => formatter.write_str("进程已退出"),
            Self::Other(message) => formatter.write_str(message),
        }
    }
}

impl std::error::Error for ProcessAffinityError {}

/// 生产用进程控制：Linux `/proc` 身份校验 + `kill` 命令发送进程组信号。
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemProcessControl;

impl SystemProcessControl {
    /// 新建。
    pub fn new() -> Self {
        Self
    }
}

impl ProcessControl for SystemProcessControl {
    fn identity(&self, pid: u32) -> Option<ProcessIdentity> {
        if pid == 0 {
            return None;
        }
        let (start_ticks, boot_id) = crate::queue::persistence::process_identity(pid)?;
        Some(ProcessIdentity {
            pid,
            start_ticks,
            boot_id,
        })
    }

    fn signal_group(&self, pgid: u32, signal: ProcessSignal) -> Result<(), ProcessError> {
        if pgid == 0 {
            return Err(ProcessError::Operation("进程组 id 为 0".to_owned()));
        }
        let status = std::process::Command::new("kill")
            .arg(format!("-{}", signal.name()))
            .arg("--")
            .arg(format!("-{pgid}"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map_err(|error| ProcessError::Operation(format!("调用 kill 失败：{error}")))?;
        if status.success() {
            Ok(())
        } else {
            Err(ProcessError::Operation(format!(
                "向进程组 {pgid} 发送信号 {} 失败",
                signal.name()
            )))
        }
    }

    fn supported(&self) -> bool {
        cfg!(target_os = "linux")
    }
}

/// 解析 `/proc/<pid>/stat` 第 22 字段 `starttime`（comm 可能含空格/括号，从最后一个 `）` 之后切）。
/// 断开任务保存的进程身份（3FUI 持久化 `恢复进程ID/进程启动时间Utc/恢复输出大小KB`
/// 的 Linux 硬化版；`pid/start_ticks/boot_id` 由引擎在进程启动时填写）。
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct RestoredProcess {
    /// 恢复的进程 PID。
    pub pid: u32,
    /// 进程启动时刻（`/proc/<pid>/stat` 第 22 字段 `starttime`；0 = 未知）。
    pub start_ticks: u64,
    /// 启动时的机器 boot id（空 = 未知）。
    pub boot_id: String,
    /// 进程绝对启动时刻（Unix 毫秒 UTC；平台无法提供或旧数据为 `None`）。
    pub start_time_utc_ms: Option<i64>,
    /// 保存时输出大小（KB；3FUI `恢复输出大小KB`）。
    pub saved_output_kb: u64,
}

/// [`RestoredProcess`] 的别名（对外文档用名，同一类型）。
pub type SavedProcessIdentity = RestoredProcess;

// ---------------------------------------------------------------------------
// 端口：命令计划（生产实现：core::command::generate_plan 适配器）
// ---------------------------------------------------------------------------

/// 引擎要执行的单个命令阶段（等价于 `command::GeneratedStage` 的引擎侧视图）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GeneratedStage {
    /// 阶段（复用 3FUI `命令行阶段` 枚举）。
    pub stage: CommandStage,
    /// 可执行文件；为空时引擎按阶段使用配置的 ffmpeg/ffprobe。
    pub program: PathBuf,
    /// 命令行显示文本（日志/查看参数用）。
    pub display: String,
    /// 已切分参数。
    pub argv: Vec<String>,
    /// 滤镜图。
    pub filter_graph: String,
    /// `-map` 参数文本。
    pub map_args: String,
    /// 输出滤镜参数文本。
    pub output_filter_args: String,
    /// 是否需要媒体总时长。
    pub needs_duration: bool,
    /// 阶段说明。
    pub note: String,
    /// 需要任务结束时清理的临时文件。
    ///
    /// 生产计划端口把任务帧服务器脚本(`.avs`/`.vpy`)登记在这里（见
    /// `platform::engine_adapter`），引擎启动任务时还会在生成脚本后立即登记一次；
    /// [`TempCleanup`] 去重，因此两条路径不会重复删除。
    pub temp_files: Vec<PathBuf>,
    /// 需要按前缀族清理的临时产物（前缀族接口保留给调用方/后续产物；引擎不做隐式匹配）。
    pub temp_prefixes: Vec<PathBuf>,
    /// 需要递归清理的临时目录。
    pub temp_dirs: Vec<PathBuf>,
}

impl GeneratedStage {
    /// 新建阶段（其余字段为空）。
    pub fn new(stage: CommandStage, display: impl Into<String>) -> Self {
        Self {
            stage,
            display: display.into(),
            ..Self::default()
        }
    }

    /// 由真实 `core::command::GeneratedStage`转换。
    ///
    /// 注意：`command` 侧的 argv **不含程序名**，`program` 是 [`crate::command::ProcessProgram`]
    /// 枚举；本引擎的 `program` 留空表示「按阶段自动选择配置里的 ffmpeg/ffprobe 路径」
    /// （`ProbeDuration` → ffprobe，其余 → ffmpeg）。
    pub fn from_command_stage(stage: &crate::command::GeneratedStage) -> Self {
        Self {
            stage: stage.stage,
            program: PathBuf::new(),
            display: stage.display.clone(),
            argv: stage.argv.clone(),
            filter_graph: stage.filter_graph.clone(),
            map_args: stage.map_args.clone(),
            output_filter_args: stage.output_filter_args.clone(),
            needs_duration: stage.needs_duration,
            note: stage.note.clone(),
            temp_files: Vec::new(),
            temp_prefixes: Vec::new(),
            temp_dirs: Vec::new(),
        }
    }
}

/// 一次任务执行计划（阶段顺序即执行顺序）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CommandPlan {
    /// 阶段列表。
    pub stages: Vec<GeneratedStage>,
}

impl CommandPlan {
    /// 由阶段列表构造。
    pub fn new(stages: Vec<GeneratedStage>) -> Self {
        Self { stages }
    }

    /// 阶段数量。
    pub fn len(&self) -> usize {
        self.stages.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.stages.is_empty()
    }
}

/// 命令计划提供者（生产实现：调用 `core::command::generate_plan`；测试：脚本化 fake）。
pub trait PlanProvider: Send + Sync {
    /// 生成一次任务的完整执行计划。
    ///
    /// `media_duration_seconds` 已知时，实现方应省略 `ffprobe 获取时长` 阶段。
    fn plan(
        &self,
        preset: &PresetV6,
        input: &Path,
        output: &Path,
        media_duration_seconds: Option<f64>,
    ) -> CommandPlan;

    /// 生成带帧服务器脚本后缀的执行计划（3FUI `帧服务器脚本后缀:=task.ID`）。
    ///
    /// 默认实现忽略 `script_suffix` 并调用 [`PlanProvider::plan`]，保证既有实现无需改动；
    /// [`CorePlanProvider`] 会把它传给 `core::command::generate_plan`。
    fn plan_with_scripts(
        &self,
        preset: &PresetV6,
        input: &Path,
        output: &Path,
        media_duration_seconds: Option<f64>,
        script_suffix: &str,
    ) -> CommandPlan {
        let _ = script_suffix;
        self.plan(preset, input, output, media_duration_seconds)
    }

    /// 生成 `ffprobe 获取时长` 阶段（计划里该阶段 argv 为空时引擎会调用）。
    fn probe_duration(&self, input: &Path) -> GeneratedStage;

    /// 按功能生成带帧服务器脚本后缀的执行计划（3FUI 任务开始时按 `FFmpeg功能` 解析）。
    ///
    /// 默认忽略功能并调用 [`PlanProvider::plan_with_scripts`]，既有 fake/测试计划器无需改动；
    /// 生产计划端口（platform 的 `CorePlanProvider`）按功能解析 ffmpeg/ffprobe。任务开始后
    /// 引擎持有本次执行的功能程序快照，ffprobe 成功后重建步骤与后续阶段都沿用同一快照。
    fn plan_with_scripts_for(
        &self,
        _feature: FfmpegFeature,
        preset: &PresetV6,
        input: &Path,
        output: &Path,
        media_duration_seconds: Option<f64>,
        script_suffix: &str,
    ) -> CommandPlan {
        self.plan_with_scripts(preset, input, output, media_duration_seconds, script_suffix)
    }

    /// 按功能生成 `ffprobe 获取时长` 阶段。
    ///
    /// 默认忽略功能并调用 [`PlanProvider::probe_duration`]，既有 fake/测试计划器无需改动。
    fn probe_duration_for(&self, _feature: FfmpegFeature, input: &Path) -> GeneratedStage {
        self.probe_duration(input)
    }

    /// 运行时更新 ffmpeg/ffprobe 路径（设置热重载）。
    ///
    /// 默认实现忽略：固定/测试计划端口通常把可执行文件路径写死在阶段里；
    /// 生产计划端口（platform 的 `CorePlanProvider`）必须实现，否则设置页修改
    /// 路径后新任务仍会启动旧 ffmpeg（而界面/日志显示新路径）。
    fn update_programs(&self, _ffmpeg: &Path, _ffprobe: &Path) {}

    /// 运行时更新 8 个功能的 ffmpeg/ffprobe 路径表（设置热重载）。
    ///
    /// 默认实现忽略：只有生产计划端口需要按功能热更新；旧实现仍可通过
    /// [`PlanProvider::update_programs`] 兼容“所有功能使用同一对路径”。
    fn update_feature_programs(&self, _programs: &FeatureProgramsTable) {}
}

/// 生产用计划提供者：直接调用 `core::command::generate_plan`。
///
/// 这是引擎端口与真实命令生成 API 的唯一转换点；`platform` 的 adapter 只需把
/// `command::GeneratedStage` → 本文件 [`GeneratedStage`]（或直接复用本类型）。
#[derive(Debug, Default, Clone, Copy)]
pub struct CorePlanProvider;

impl CorePlanProvider {
    /// 新建。
    pub fn new() -> Self {
        Self
    }
}

impl PlanProvider for CorePlanProvider {
    fn plan(
        &self,
        preset: &PresetV6,
        input: &Path,
        output: &Path,
        media_duration_seconds: Option<f64>,
    ) -> CommandPlan {
        let generated =
            crate::command::generate_plan(preset, input, output, media_duration_seconds, "");
        CommandPlan {
            stages: generated
                .stages
                .iter()
                .map(GeneratedStage::from_command_stage)
                .collect(),
        }
    }

    fn plan_with_scripts(
        &self,
        preset: &PresetV6,
        input: &Path,
        output: &Path,
        media_duration_seconds: Option<f64>,
        script_suffix: &str,
    ) -> CommandPlan {
        let generated = crate::command::generate_plan(
            preset,
            input,
            output,
            media_duration_seconds,
            script_suffix,
        );
        CommandPlan {
            stages: generated
                .stages
                .iter()
                .map(GeneratedStage::from_command_stage)
                .collect(),
        }
    }

    fn probe_duration(&self, input: &Path) -> GeneratedStage {
        GeneratedStage::from_command_stage(&crate::command::probe_duration_command(input))
    }
}

// ---------------------------------------------------------------------------
// 临时产物清理（等价 platform::cleanup::TempArtifacts 的引擎侧最小实现）
// ---------------------------------------------------------------------------

/// 任务级临时产物登记器：任务结束（成功/失败/停止）时统一清理。
#[derive(Debug, Default)]
pub struct TempCleanup {
    files: Vec<PathBuf>,
    prefixes: Vec<PathBuf>,
    dirs: Vec<PathBuf>,
}

impl TempCleanup {
    /// 新建空登记器。
    pub fn new() -> Self {
        Self::default()
    }

    /// 登记文件（同一路径只登记一次：计划端口与引擎启动路径可能重复登记帧服务器脚本）。
    pub fn register_file(&mut self, path: impl Into<PathBuf>) {
        let path = path.into();
        if !self.files.contains(&path) {
            self.files.push(path);
        }
    }

    /// 登记前缀族（删除父目录下以该前缀开头的条目）。
    pub fn register_prefix(&mut self, prefix: impl Into<PathBuf>) {
        let prefix = prefix.into();
        if !self.prefixes.contains(&prefix) {
            self.prefixes.push(prefix);
        }
    }

    /// 登记目录（递归删除）。
    pub fn register_dir(&mut self, dir: impl Into<PathBuf>) {
        let dir = dir.into();
        if !self.dirs.contains(&dir) {
            self.dirs.push(dir);
        }
    }

    /// 放弃清理职责（退出 `ShutdownMode::Detach` 用）：清空登记但不删除任何产物
    /// （断开进程可能仍在写 passlog、使用帧服务器脚本等临时文件），随后 `Drop` 不会清理；
    /// 脚本残留由下次启动恢复时按任务 ID 与模板内容清理。
    pub fn forget(&mut self) {
        self.files.clear();
        self.prefixes.clear();
        self.dirs.clear();
    }

    /// 清理全部登记项，返回删除成功的数量；幂等。
    pub fn cleanup(&mut self) -> usize {
        let mut removed = 0;
        for file in std::mem::take(&mut self.files) {
            if fs::remove_file(&file).is_ok() {
                removed += 1;
            }
        }
        for dir in std::mem::take(&mut self.dirs) {
            if fs::remove_dir_all(&dir).is_ok() {
                removed += 1;
            }
        }
        for prefix in std::mem::take(&mut self.prefixes) {
            removed += remove_by_prefix(&prefix);
        }
        removed
    }
}

impl Drop for TempCleanup {
    fn drop(&mut self) {
        self.cleanup();
    }
}

/// 回收站删除端口：把文件移入系统回收站，返回是否成功。
///
/// 平台实现由 `crates/app` 注入（Windows 用 shell `SHFileOperationW(FOF_ALLOWUNDO)`，
/// Linux 用 `gio trash` 默认实现）。core 只定义端口，不感知平台细节。
pub type RecycleFn = Arc<dyn Fn(&Path) -> bool + Send + Sync>;

/// 尝试把文件移入系统回收站；返回是否成功。
///
/// Linux 桌面用 `gio trash`（XDG 回收站规范）；命令不存在/失败返回 `false`，
/// 调用方按 3FUI「删除到回收站」语义回退为永久删除并记录日志。
/// 非 Unix 平台没有内置实现（由 `EngineConfig::recycle` 注入原生实现）。
#[cfg(unix)]
fn recycle_file(path: &Path) -> bool {
    use std::process::{Command, Stdio};
    Command::new("gio")
        .arg("trash")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// 非 Unix 平台的内置实现：没有可用的进程内回收站 API，返回 `false`
/// （生产路径由 `EngineConfig::recycle` 注入原生实现）。
#[cfg(not(unix))]
fn recycle_file(_path: &Path) -> bool {
    false
}

/// 删除父目录下所有以 `prefix` 文件名开头的条目。
fn remove_by_prefix(prefix: &Path) -> usize {
    let Some(parent) = prefix.parent() else {
        return 0;
    };
    let Some(name) = prefix.file_name() else {
        return 0;
    };
    let name = name.to_string_lossy();
    let Ok(entries) = fs::read_dir(parent) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let entry_name = entry.file_name().to_string_lossy().into_owned();
        if entry_name.starts_with(name.as_ref())
            && (fs::remove_file(entry.path()).is_ok() || fs::remove_dir_all(entry.path()).is_ok())
        {
            removed += 1;
        }
    }
    removed
}

// ---------------------------------------------------------------------------
// 命令 / 事件
// ---------------------------------------------------------------------------

/// 可在运行中重载的队列设置（3FUI 设置项即时生效；`设置_v6.vb:358-384`）。
#[derive(Debug, Clone, PartialEq)]
pub struct RuntimeSettings {
    /// 并发设置原始值（上限 = `clamp(setting + 1, 1, 10)`）。
    pub concurrency_setting: u32,
    /// 自动开始任务（会批量应用到未处理/已停止任务）。
    pub auto_start: bool,
    /// 任务日志保留条数（0 = 不限制）。
    pub log_keep: usize,
    /// 每个任务的进度日志保留条数（0 = 关闭；3FUI 6.6.2 默认关闭）。
    pub progress_log_keep: usize,
    /// 失败/停止输出清理方式。
    pub failed_output_delete: FailedOutputDelete,
    /// 8 个功能各自解析出的 ffmpeg/ffprobe 路径表（设置热重载时由 app 重新解析）。
    pub feature_programs: FeatureProgramsTable,
    /// 指定处理器核心（3FUI `指定处理器核心`；空 = 不限制）。引擎在每次子进程启动后通过
    /// [`ChildHandle::set_affinity`] 端口绑定整棵进程树（等价 3FUI `Process.ProcessorAffinity`，
    /// `编码任务_v6.vb:580-587`）；平台实现为 Windows `SetProcessAffinityMask`/Job 亲和、
    /// Linux `sched_setaffinity`，core 不再自行启动 `taskset`。
    pub affinity_cores: Vec<u32>,
    /// 任务名称混淆（3FUI `任务名称混淆`；入队时套用，见 [`obfuscate_task_name`]）。
    pub task_name_obfuscation: TaskNameObfuscation,
}

/// 队列命令（UI/远程 → 引擎单所有者线程）。
#[derive(Debug, Clone, PartialEq)]
pub enum QueueCommand {
    /// 用预设添加任务。
    AddPreset {
        /// 任务名称（空则用输入文件名）。
        name: String,
        /// 输入文件。
        input: PathBuf,
        /// 输出文件（为空时引擎尝试按预设自动命名）。
        output: PathBuf,
        /// 输出文件名是否由自动命名生成。
        output_auto_named: bool,
        /// 预设。
        preset: Box<PresetV6>,
        /// 是否允许自动启动。
        allow_auto_start: bool,
    },
    /// 一次添加一批共享同一预设快照的任务（3FUI 6.6.9 `发布任务批量`）。
    ///
    /// 引擎在单所有者循环内一次性按 `specs` 顺序创建全部任务、共享同一
    /// `Arc<PresetV6>`、只发布一次快照，并按 3FUI 6.6.9 条件只做一次自动调度判定。
    AddPresetBatch {
        /// 批量输入项（顺序即入队顺序；空输入跳过）。
        specs: Vec<BatchPresetSpec>,
        /// 同批任务共享的只读预设快照。
        preset: Arc<PresetV6>,
        /// 是否允许自动启动（仍受全局自动开始开关约束）。
        allow_auto_start: bool,
        /// 发起批次的结果关联编号（由桥/worker 透传，引擎不解释）。
        request_id: u64,
    },
    /// 用现成命令行添加任务（集成工具：混流/合并/抽流/质量评测等）。
    AddCommandLine {
        /// 任务名称。
        name: String,
        /// 输入文件（无则为空）。
        input: PathBuf,
        /// 输出文件（可为空）。
        output: PathBuf,
        /// 已切分参数。
        argv: Vec<String>,
        /// FFmpeg 功能（默认主要编码任务；工具入队可指定合并/混流/抽流/质量评测等）。
        feature: FfmpegFeature,
        /// 是否允许自动启动。
        allow_auto_start: bool,
    },
    /// 用现成命令行添加任务（显式指定是否参与完成后自动调度）。
    ///
    /// 3FUI `添加命令行任务（..., 参与自动调度）`：混流/合并传 `false`、
    /// Whisper 传 `true`；`AddCommandLine` 的 `schedule_after_completion`
    /// 默认取 `allow_auto_start`（等价 3FUI 双字段语义）。
    AddCommandLineTask {
        /// 任务名称。
        name: String,
        /// 输入文件（无则为空）。
        input: PathBuf,
        /// 输出文件（可为空）。
        output: PathBuf,
        /// 已切分参数。
        argv: Vec<String>,
        /// FFmpeg 功能（默认主要编码任务）。
        feature: FfmpegFeature,
        /// 是否允许自动启动。
        allow_auto_start: bool,
        /// 完成后是否触发自动调度（3FUI `完成后自动调度队列`）。
        schedule_after_completion: bool,
    },
    /// 从持久化文件恢复的任务（显式恢复入口；启动静默恢复在 `startup` 内部完成）。
    ///
    /// 与「添加任务」不同：保留原 `TaskId`、不触发自动调度、不自动开始；
    /// 引擎对「正在处理/已暂停」任务按 `saved_process` 校验 PID 身份：
    /// 存活 → 保留状态并标记断开；不存在/不匹配 → 改「已停止」。
    /// 用 `persistence::QueueFile::to_tasks` 的产出入参。
    RestoreTasks(Vec<crate::queue::Task>),
    /// 轮询断开任务（app 2s tick 调用）：进程消失/身份不匹配 → 已停止并广播。
    PollDisconnected,
    /// 请求全量任务快照（含预设/步骤/保存的进程身份；app 持久化用）。
    RequestTasksSnapshot,
    /// 立即保存队列（app 退出前用 才接线持久化实现）。
    SaveQueueNow,
    /// 应用编码队列自恢复开关（3FUI `应用自恢复设置`）。
    ///
    /// 关闭：完成在途写入后停写、清空待写/排序/修复、清零字节计数与已保存预设 ID 集合、
    /// 删除主/备/旧 pending 缓存；保留内存队列与断开任务监视。
    /// 开启：从当前内存队列 0ms 重建完整检查点（空队列写空检查点），序号只增不减。
    SetSelfRecovery(bool),
    /// 手动开始（绕过并发上限；仅未处理任务生效）。
    Start(Vec<TaskId>),
    /// 暂停。
    Pause(Vec<TaskId>),
    /// 恢复。
    Resume(Vec<TaskId>),
    /// 停止（停止后的任务不会被自动重启）。
    Stop(Vec<TaskId>),
    /// 移除（仅允许移除可移除状态的任务）。
    Remove(Vec<TaskId>),
    /// 重置（仅允许重置已完成/已停止/错误的任务）。
    Reset(Vec<TaskId>),
    /// 重排队列顺序（必须给出完整队列顺序；运行中的任务位置不得变化）。
    Reorder(Vec<TaskId>),
    /// 上移。
    MoveUp(TaskId),
    /// 下移。
    MoveDown(TaskId),
    /// 设置全局自动开始开关，并批量应用到未处理/已停止任务
    /// （3FUI `应用自动开始任务设置`，`编码队列_v6.vb:526-538`）。
    SetAutoStart(bool),
    /// 取消指定任务的自动开始（仅未处理/已停止且当前允许自动开始的任务）。
    CancelAutoStart(Vec<TaskId>),
    /// 重命名任务（3FUI 标签编辑直接写回 `任务名称`，允许空名）。
    Rename {
        /// 任务 ID。
        id: TaskId,
        /// 新名称（原样写入；空串表示展示时回退到输入文件名）。
        name: String,
    },
    /// 设置单个任务的自动开始（允许重新启用）。
    SetTaskAutoStart {
        /// 任务 ID。
        id: TaskId,
        /// 是否允许自动开始。
        enabled: bool,
    },
    /// 用参数面板预设覆盖选中的未处理任务（3FUI `修改预设任务核心`）。
    ApplyPreset {
        /// 任务 ID 列表（引擎只修改存在的未处理预设任务）。
        ids: Vec<TaskId>,
        /// 新预设。
        preset: Box<PresetV6>,
    },
    /// 运行时设置重载（并发/自动开始/日志保留/失败清理/进程名）。
    ReloadSettings(Box<RuntimeSettings>),
    /// 关闭引擎；`stop_running=true` 立即停止运行中的任务，`false` 等待它们自然完成。
    Shutdown {
        /// 是否立即停止运行中的任务。
        stop_running: bool,
    },
    /// 关闭引擎并进入「断开」模式（3FUI 退出时保留运行中任务）：
    /// 停止调度、停读管道、**不杀子进程**（进程组保持）、**立即保存队列**（保留运行中状态与
    /// `saved_process` 身份），下次启动按 PID starttime+boot_id 恢复为「断开」。
    Detach,
    /// 请求立即发送一次全量快照（UI 主动刷新用；不改变队列状态）。
    RequestSnapshot,
}

/// 批量添加预设任务的一项：只携带输入路径。
///
/// 任务名称由引擎按 3FUI 规则从输入文件名回退并套用名称混淆配置；输出为空，
/// 启动前再由输出安全逻辑自动命名/预留。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchPresetSpec {
    /// 输入文件（或目录项；目录已由批量 worker 展开）。
    pub input: PathBuf,
}

/// 任务摘要（UI 列表/事件快照用）。
#[derive(Debug, Clone, PartialEq)]
pub struct TaskSummary {
    /// 任务 ID。
    pub id: TaskId,
    /// 显示名称。
    pub name: String,
    /// 输入文件。
    pub input: PathBuf,
    /// 输出文件。
    pub output: PathBuf,
    /// 输出文件是否自动命名生成。
    pub output_auto_named: bool,
    /// 任务使用的 FFmpeg 功能（按功能解析 ffmpeg/ffprobe；默认主要编码任务）。
    pub feature: FfmpegFeature,
    /// 任务状态。
    pub state: TaskState,
    /// 进度。
    pub progress: Progress,
    /// 当前步骤索引（-1 = 无）。
    pub current_step: i32,
    /// 步骤总数。
    pub step_count: usize,
    /// 当前步骤显示名。
    pub step_display: String,
    /// 当前步骤状态。
    pub step_state: StepState,
    /// 是否允许自动启动。
    pub allow_auto_start: bool,
    /// 是否被手动停止。
    pub manual_stop: bool,
    /// 是否为断开任务（进程仍在运行但无法重连输入输出；3FUI `恢复进程仍在运行`）。
    ///
    /// UI 显示规则见 `编码队列展示策略_v6.vb`：进度/效率/质量/比特率留空、
    /// 大小与已用时间后加「断开」、占并发槽但不得重连 stdout/stderr。
    pub disconnected: bool,
    /// 输入文件大小（字节）。
    pub input_size: u64,
    /// 已用时间（3FUI `总耗时` = 已保存耗时 + 计时器）。
    pub elapsed: Duration,
    /// 是否正在执行（VB `正在执行标记`，能力矩阵用）。
    pub executing: bool,
    /// 当前子进程 PID（无活动进程为 `None`）。
    pub pid: Option<u32>,
    /// 展示修订号（预设/步骤变化时 +1；UI 命令行/总览缓存失效用）。
    pub revision: u64,
    /// 已生成步骤的实际执行命令行（空表示尚无步骤/尚未生成）。
    pub step_commands: Vec<String>,
    /// 预设（命令行任务为 `None`；查看参数/应用预设/实时生成命令行用）。
    pub preset: Option<Arc<PresetV6>>,
    /// 失败阶段瞬态摘要（不持久化；用于失败弹窗/缺失引导）。
    pub failure: Option<TaskFailureSummary>,
    /// 现成命令行 argv（命令行任务；预设任务为 `None`）。
    pub command_line_args: Option<Vec<String>>,
}

impl TaskSummary {
    /// 由任务生成摘要（命令行文本按引擎配置的进程名生成）。
    pub fn from_task(task: &Task, config: &EngineConfig) -> Self {
        let (step_display, step_state) = task
            .current_step_ref()
            .map(|step| (step.display_name.clone(), step.state))
            .unwrap_or_default();
        Self {
            id: task.id.clone(),
            name: task.display_name(),
            input: task.input.clone(),
            output: task.output.clone(),
            output_auto_named: task.output_auto_named,
            feature: task.ffmpeg_feature,
            state: task.state,
            progress: task.progress.clone(),
            current_step: task.current_step,
            step_count: task.steps.len(),
            step_display,
            step_state,
            allow_auto_start: task.allow_auto_start,
            manual_stop: task.manual_stop,
            disconnected: task.disconnected,
            input_size: task.input_size,
            elapsed: task.total_elapsed(),
            executing: task.is_executing(),
            pid: task.process_id,
            revision: task.revision,
            step_commands: task
                .steps
                .iter()
                .map(|step| step_command_text(step, config, task.ffmpeg_feature))
                .collect(),
            preset: task.preset.clone(),
            failure: task.failure.clone(),
            command_line_args: task.command_line.clone(),
        }
    }
}

/// 单个步骤的实际执行命令行文本（3FUI `获取步骤执行命令行`）。
///
/// 步骤已实际启动（`实际执行文件名` 非空）时用实际进程名 + 实际参数；
/// 尚未启动按当前设置的进程名生成。
fn step_command_text(step: &Step, config: &EngineConfig, feature: FfmpegFeature) -> String {
    if !step.actual_program.trim().is_empty() {
        let program = crate::queue::format_process_name(&step.actual_program);
        let args = step.actual_args.trim();
        return if args.is_empty() {
            program
        } else {
            format!("{program} {args}")
        };
    }
    let (program, args) = actual_command_parts(config, feature, step.stage, &step.command_line);
    let args = args.trim();
    if args.is_empty() {
        program
    } else {
        format!("{program} {args}")
    }
}

/// 按 3FUI `格式化实际执行命令行` 生成「进程显示名 + 实际参数文本」。
///
/// - 进程显示名取设置里的 ffmpeg/ffprobe 进程名（空则回退）；
/// - `argv` 已切开时优先用 `display`（3FUI 命令行的引号文本）。
fn actual_command_parts(
    config: &EngineConfig,
    feature: FfmpegFeature,
    stage: CommandStage,
    display: &str,
) -> (String, String) {
    (program_display(config, feature, stage), display.to_owned())
}

/// 阶段对应的进程显示名（3FUI `获取FFmpeg进程文件名` / `获取FFprobe进程文件名`）。
///
/// 取该功能解析出的 ffmpeg/ffprobe 路径字符串（经 `format_process_name` 处理空白引号）；
/// 步骤已有 `actual_program` 时由 [`step_command_text`] 优先使用实际执行名。
fn program_display(config: &EngineConfig, feature: FfmpegFeature, stage: CommandStage) -> String {
    let programs = config.feature_programs.get(feature);
    let program = if stage == CommandStage::ProbeDuration {
        &programs.ffprobe
    } else {
        &programs.ffmpeg
    };
    crate::queue::format_process_name(&program.to_string_lossy())
}

/// 把子进程（含其后代/包装器派生的真实编码进程）绑定到指定处理器核心
/// （3FUI `Process.ProcessorAffinity`；`编码任务_v6.vb:580-587`）。
///
/// 走 [`ChildHandle::set_affinity`] 端口：平台实现负责「整棵树应用 + 回读校验」
/// （Windows Job 亲和 + `SetProcessAffinityMask`，Linux `sched_setaffinity`），
/// core 不再自行启动 `taskset` 子进程。
///
/// 返回 `Ok(Some(实际掩码))`（成功）/ `Ok(None)`（未配置或进程已退出，按 3FUI
/// `InvalidOperationException` 语义静默）/ `Err(诊断信息)`（需要写日志 + stderr）。
fn apply_child_affinity(
    child: &mut dyn ChildHandle,
    cores: &[u32],
) -> Result<Option<u64>, ProcessAffinityError> {
    if cores.is_empty() {
        return Ok(None);
    }
    match child.set_affinity(cores) {
        Ok(mask) => Ok(Some(mask)),
        Err(ProcessAffinityError::ProcessGone) => Ok(None),
        Err(error) => Err(error),
    }
}

/// 核心序号列表 → 逗号分隔文本（日志用，如 `0,1,2,3`）。
fn format_affinity_cores(cores: &[u32]) -> String {
    cores
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// 队列事件（引擎 → UI）。
#[derive(Debug, Clone, PartialEq)]
pub enum QueueEvent {
    /// 队列全量快照（结构/状态变化时发送）。
    Snapshot(Vec<TaskSummary>),
    /// 单个任务状态变化（UI 可据此局部刷新）。
    TaskUpdated(TaskId),
    /// 任务日志（增量；`reset=true` 时 `entries` 为全量重建快照）。
    TaskLog {
        /// 任务 ID。
        id: TaskId,
        /// 新增日志条目（`reset=true` 时为当前全量条目）。
        entries: Vec<LogEntry>,
        /// 当前日志版本号。
        version: u64,
        /// 当前日志结构版本号。
        structure_version: u64,
        /// 结构版本变化（清空/裁剪/重新开始）时置 `true`，接收方应清空本地缓存后重建。
        reset: bool,
        /// 最近一条完整原始进度行（独立于日志保留设置；`None` = 当前无进度行或已清空）。
        ///
        /// 即使进度日志保留关闭/被裁剪（`entries` 中没有进度条目），只要进度行更新，
        /// 引擎仍会发送 `TaskLog`（`entries` 可为空）以更新队列卡片底行。
        latest_progress: Option<LatestProgress>,
    },
    /// 任务进度（每任务 ≤10Hz）。
    TaskProgress {
        /// 任务 ID。
        id: TaskId,
        /// 进度。
        progress: Box<Progress>,
    },
    /// 队列发生变化（新增/移除/重排）。
    QueueChanged,
    /// 一批任务全部结束（3FUI `检查全部完成提示`）：app 侧按设置播放成功/错误提示音。
    BatchCompleted {
        /// 本批任务中是否出现过错误。
        has_error: bool,
    },
    /// 断开任务轮询结果（app 2s tick 调用 [`QueueCommand::PollDisconnected`] 后返回）。
    DisconnectedChecked {
        /// 本轮是否有任务从「断开」变为「已停止」（app 据此写盘/刷新）。
        changed: bool,
    },
    /// 恢复到队列完成（启动静默恢复与 [`QueueCommand::RestoreTasks`] 共用；
    /// 3FUI 恢复无用户提示，仅用于内部状态同步）。
    Restored {
        /// 恢复的任务数量。
        tasks: usize,
        /// 其中判定为「断开」（进程仍在运行）的任务数量。
        disconnected: usize,
    },
    /// 全量任务快照（含预设/步骤/保存的进程身份；app 持久化用）。
    TasksSnapshot(Vec<crate::queue::Task>),
    /// 队列立即保存结果（[`QueueCommand::SaveQueueNow`] 的应答）。
    QueueSaved {
        /// 持久化文件路径。
        path: PathBuf,
        /// 保存失败时的错误信息；`None` 表示成功。
        error: Option<String>,
    },
    /// 自恢复开关应用结果（[`QueueCommand::SetSelfRecovery`] 的应答）。
    SelfRecoveryApplied {
        /// 应用后的开关状态。
        enabled: bool,
        /// 关闭时删除缓存/同步 Writer 失败的错误；`None` 表示成功。
        error: Option<String>,
    },
    /// 断开任务的进程已消失（状态改「已停止」+ 清 PID）：UI 立即刷新该行。
    TaskDisconnected {
        /// 任务 ID。
        id: TaskId,
    },
    /// 队列持久化文件加载失败（坏 JSON/版本不符），或启动时关闭自恢复但删除缓存失败。
    ///
    /// 3FUI `恢复持久化队列` 抛 `InvalidDataException` 由 UI 弹窗；
    /// 引擎**保留原文件、不阻塞启动**，由 app 决定如何提示（不静默清洗）。
    /// app 按当前自恢复开关选择正文前缀（恢复编码队列失败：/删除编码队列缓存失败：）。
    QueueLoadFailed {
        /// 持久化文件路径。
        path: PathBuf,
        /// 错误信息（中文）。
        error: String,
    },
    /// 队列持久化写盘失败（如旧缓存迁移后写新文件失败；原文件/旧缓存均已保留）。
    QueueSaveFailed {
        /// 目标文件路径。
        path: PathBuf,
        /// 错误信息（中文）。
        error: String,
    },
    /// 引擎退出时的统计。
    Finished {
        /// 错误任务数。
        errors: usize,
        /// 已完成任务数。
        completed: usize,
    },
}

// ---------------------------------------------------------------------------
// 配置 / 引擎入口
// ---------------------------------------------------------------------------

/// 队列引擎配置。
#[derive(Clone)]
pub struct EngineConfig {
    /// 子进程启动端口。
    pub runner: Arc<dyn ProcessRunner>,
    /// 命令计划端口。
    pub planner: Arc<dyn PlanProvider>,
    /// 数据目录（`QueueTasks.json` 队列持久化文件、旧未处理任务缓存等）。
    pub data: DataPaths,
    /// 允许写入的输出根（原始路径列表；引擎启动时构造 [`OutputRoots`] 规范化校验）。
    ///
    /// `None` = 不限制输出位置（桌面默认，完全沿用既有行为）；`Some` = 任务创建/恢复/
    /// 自动开始/启动前校验最终输出必须位于这些根内；根配置无效时 fail-closed（所有输出拒绝
    /// 并记录错误）。桌面不设置，Web 传入媒体根。
    pub output_roots: Option<Vec<PathBuf>>,
    /// 8 个功能各自解析出的 ffmpeg/ffprobe 路径表（任务开始时按任务功能取一次快照）。
    pub feature_programs: FeatureProgramsTable,
    /// 事件循环 tick。
    pub tick: Duration,
    /// 并发设置原始值（3FUI 索引式：上限 = clamp(setting+1,1,10)）。
    pub concurrency_setting: u32,
    /// 全局自动开始开关（影响新任务默认值）。
    pub auto_start: bool,
    /// 任务日志保留条数（0 = 不限）。
    pub log_keep: usize,
    /// 每个任务的进度日志保留条数（0 = 关闭）。
    pub progress_log_keep: usize,
    /// 停止时 SIGTERM → SIGKILL 的宽限期。
    pub stop_grace: Duration,
    /// 失败/停止后对本任务本次创建的报废输出的处理方式
    /// （3FUI `任务失败自动删除输出文件` 三态；只处理 `.mp4`）。
    pub failed_output_delete: FailedOutputDelete,
    /// 是否启用编码队列自恢复（3FUI `启用编码队列自恢复`，默认开启）。
    ///
    /// 启动时关闭：不读取 v3 文件、不恢复任务，删除主/备/旧 pending 缓存；开启：按 v3 恢复。
    /// 运行期切换由 [`QueueCommand::SetSelfRecovery`] 处理。
    pub self_recovery_enabled: bool,
    /// 等待队列写入线程响应（`SnapshotRequest`/`WriteFinished`/禁用启用应答）的上限。
    ///
    /// 默认 30s；超时后引擎按令牌丢弃迟到事件并安全重建 Writer（等待旧写入线程退出后
    /// 以完整检查点重试），测试可缩短以覆盖慢写盘/超时路径。
    pub writer_response_timeout: Duration,
    /// 指定处理器核心（3FUI `指定处理器核心`；空 = 不限制）。
    pub affinity_cores: Vec<u32>,
    /// 任务名称混淆（3FUI `任务名称混淆`；默认不混淆）。
    pub task_name_obfuscation: TaskNameObfuscation,
    /// 断开任务进程控制端口（PID 身份校验 + 进程组信号 + 处理器核心绑定）。
    pub process_control: Arc<dyn ProcessControl>,
    /// 回收站删除端口（3FUI「失败输出删除到回收站」）。
    ///
    /// `None` 时用 Unix `gio trash` 默认实现；非 Unix 平台必须由 `crates/app`
    /// 注入原生实现（Windows `SHFileOperationW`），否则「删除到回收站」会退化为永久删除。
    pub recycle: Option<RecycleFn>,
    /// 断开任务内部轮询首检延迟（3FUI 恢复监视器首次 1000ms；测试可缩短）。
    pub disconnect_poll_initial_delay: Duration,
    /// 断开任务内部轮询周期（3FUI 恢复监视器 2000ms；测试可缩短）。
    pub disconnect_poll_interval: Duration,
    /// 分段后台 IO 端口（哈希/索引/清单/扫描校验解析；可注入假实现阻塞/取消测试）。
    pub segment_io: Arc<dyn crate::queue::segment::SegmentIo>,
    /// 测试专用：写入线程每次写盘前的延迟（纳秒，共享原子值；生产默认 0 且不启用）。
    #[cfg(test)]
    pub(crate) writer_test_delay_ns: Arc<std::sync::atomic::AtomicU64>,
}

impl EngineConfig {
    /// 以必需端口创建配置（其余为开发默认值）。
    pub fn new(
        runner: Arc<dyn ProcessRunner>,
        planner: Arc<dyn PlanProvider>,
        data: DataPaths,
    ) -> Self {
        Self {
            runner,
            planner,
            data,
            output_roots: None,
            feature_programs: FeatureProgramsTable::all_same("ffmpeg", "ffprobe"),
            tick: Duration::from_millis(50),
            concurrency_setting: 0,
            auto_start: true,
            log_keep: 500,
            progress_log_keep: 0,
            stop_grace: Duration::from_secs(2),
            failed_output_delete: FailedOutputDelete::RecycleBin,
            self_recovery_enabled: true,
            writer_response_timeout: WRITER_RESPONSE_TIMEOUT,
            affinity_cores: Vec::new(),
            task_name_obfuscation: TaskNameObfuscation::None,
            process_control: Arc::new(SystemProcessControl::new()),
            recycle: None,
            disconnect_poll_initial_delay: DISCONNECT_POLL_INITIAL_DELAY,
            disconnect_poll_interval: DISCONNECT_POLL_INTERVAL,
            segment_io: Arc::new(ThreadSegmentIo::new()),
            #[cfg(test)]
            writer_test_delay_ns: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    /// 设置分段后台 IO 端口（测试注入可阻塞/可取消假实现；生产默认线程 + channel）。
    pub fn with_segment_io(mut self, io: Arc<dyn crate::queue::segment::SegmentIo>) -> Self {
        self.segment_io = io;
        self
    }

    /// 设置允许写入的输出根（传入原始根目录；引擎启动时规范化为 [`OutputRoots`]）。
    ///
    /// 只能由 Web 运行时按媒体根设置；桌面保持默认 `None`（行为不变）。
    pub fn with_output_roots(mut self, roots: Vec<PathBuf>) -> Self {
        self.output_roots = Some(roots);
        self
    }

    /// 缩短/调整断开任务内部轮询（测试用；生产保持 3FUI 的 1000/2000ms）。
    pub fn with_disconnect_poll(mut self, initial_delay: Duration, interval: Duration) -> Self {
        self.disconnect_poll_initial_delay = initial_delay;
        self.disconnect_poll_interval = interval;
        self
    }

    /// 调整等待队列写入线程响应的上限（默认 30s；测试用更小值覆盖超时重建）。
    pub fn with_writer_response_timeout(mut self, timeout: Duration) -> Self {
        self.writer_response_timeout = timeout;
        self
    }

    /// 设置断开任务进程控制端口（测试注入 fake；生产默认 [`SystemProcessControl`]）。
    pub fn with_process_control(mut self, control: Arc<dyn ProcessControl>) -> Self {
        self.process_control = control;
        self
    }

    /// 设置回收站删除端口（Windows 必须注入原生实现；Linux 可留空用 `gio trash`）。
    pub fn with_recycle(mut self, recycle: RecycleFn) -> Self {
        self.recycle = Some(recycle);
        self
    }

    /// 设置 ffmpeg/ffprobe 路径：所有功能使用同一对路径（测试/自检/兼容）。
    pub fn with_programs(
        mut self,
        ffmpeg: impl Into<PathBuf>,
        ffprobe: impl Into<PathBuf>,
    ) -> Self {
        self.feature_programs = FeatureProgramsTable::all_same(ffmpeg, ffprobe);
        self
    }

    /// 设置按功能解析出的 ffmpeg/ffprobe 路径表。
    pub fn with_feature_programs(mut self, programs: FeatureProgramsTable) -> Self {
        self.feature_programs = programs;
        self
    }

    /// 设置单个功能的 ffmpeg/ffprobe 路径（其它功能保持原表）。
    pub fn with_feature_programs_for(
        mut self,
        feature: FfmpegFeature,
        ffmpeg: impl Into<PathBuf>,
        ffprobe: impl Into<PathBuf>,
    ) -> Self {
        self.feature_programs.set(
            feature,
            FeaturePrograms {
                ffmpeg: ffmpeg.into(),
                ffprobe: ffprobe.into(),
            },
        );
        self
    }

    /// 设置并发设置原始值。
    pub fn with_concurrency_setting(mut self, setting: u32) -> Self {
        self.concurrency_setting = setting;
        self
    }

    /// 设置事件循环 tick。
    pub fn with_tick(mut self, tick: Duration) -> Self {
        self.tick = tick;
        self
    }
}

/// 3FUI 并发上限公式：`clamp（设置 + 1, 1, 10）`。
pub fn concurrency_limit(setting: u32) -> usize {
    let value = i64::from(setting) + 1;
    value.clamp(1, 10) as usize
}

/// 队列引擎（命名空间；通过 [`QueueEngine::start`] 启动线程）。
pub struct QueueEngine;

impl QueueEngine {
    /// 启动队列引擎线程，返回命令发送端与事件接收端。
    pub fn start(config: EngineConfig) -> (Sender<QueueCommand>, Receiver<QueueEvent>) {
        let (command_tx, command_rx) = unbounded();
        let (event_tx, event_rx) = unbounded();
        let state = EngineState::new(config, event_tx);
        thread::Builder::new()
            .name("ffmpegfreeui-rs-queue-engine".to_owned())
            .spawn(move || state.run(command_rx))
            .expect("启动队列引擎线程失败");
        (command_tx, event_rx)
    }
}

// ---------------------------------------------------------------------------
// 引擎内部：单所有者状态
// ---------------------------------------------------------------------------

/// 引擎退出模式（3FUI 退出流程的引擎侧映射 app 生命周期用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShutdownMode {
    /// 立即停止运行中的任务后退出（3FUI `退出时清除所有任务`）。
    StopRunning,
    /// 等待运行中的任务自然完成（且不再调度新任务）后退出。
    WaitRunning,
    /// 停止调度、停读管道、**不杀子进程**（进程组保持）、退出前立即保存队列后退出；
    /// 下次启动按 PID 身份判定「断开/已停止」（3FUI 退出后队列自动恢复语义）。
    Detach,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskOutcome {
    Completed,
    Failed,
    Stopped,
}

/// 分段段循环的下一步（纯数据，便于释放对运行态的借用后再推进）。
enum SegmentLoopStep {
    /// 提交复用哈希（`part` 存在且索引有校验和）。
    HashReuse { index: usize, part: PathBuf },
    /// 编码该段（`truncate` = 先截断索引校验列表）。
    Encode { index: usize, truncate: bool },
    /// 提交清单写入。
    Manifest { path: PathBuf, text: String },
}

/// 后台 IO 已完成的结果（连同上下文）；未完成返回 `None`。
enum SegmentIoReady {
    LoadIndex(Result<Option<Vec<u8>>, String>),
    SaveIndex {
        next: SaveIndexNext,
        result: Result<(), String>,
    },
    WriteManifest(Result<(), String>),
    Hash {
        purpose: SegmentHashPurpose,
        index: usize,
        result: Result<String, String>,
    },
    FinishScan(Result<SegmentIndex, crate::segment::SegmentError>),
    FinishValidate {
        index: usize,
        frames: u64,
        result: Result<String, crate::segment::SegmentError>,
    },
}

/// 轮询当前等待中的后台 IO 结果（令牌不匹配/未完成 → `None`）。
fn segment_io_ready(runtime: &RunningTask) -> Option<SegmentIoReady> {
    let segment = runtime.segment.as_ref()?;
    let wait = segment.wait.as_ref()?;
    match wait {
        SegmentIoWait::LoadIndex { token, handle } if *token == segment.wait_token => {
            handle.try_take().map(SegmentIoReady::LoadIndex)
        }
        SegmentIoWait::SaveIndex {
            token,
            next,
            handle,
        } if *token == segment.wait_token => {
            handle.try_take().map(|result| SegmentIoReady::SaveIndex {
                next: *next,
                result,
            })
        }
        SegmentIoWait::WriteManifest { token, handle } if *token == segment.wait_token => {
            handle.try_take().map(SegmentIoReady::WriteManifest)
        }
        SegmentIoWait::Hash {
            token,
            purpose,
            index,
            handle,
        } if *token == segment.wait_token => handle.try_take().map(|result| SegmentIoReady::Hash {
            purpose: *purpose,
            index: *index,
            result,
        }),
        SegmentIoWait::FinishScan { token, handle } if *token == segment.wait_token => {
            handle.try_take().map(SegmentIoReady::FinishScan)
        }
        SegmentIoWait::FinishValidate {
            token,
            index,
            frames,
            handle,
        } if *token == segment.wait_token => {
            handle
                .try_take()
                .map(|result| SegmentIoReady::FinishValidate {
                    index: *index,
                    frames: *frames,
                    result,
                })
        }
        _ => None,
    }
}

/// 当前时间（Unix 纪元起纳秒；系统时间异常回退 0）。
fn unix_time_ns(time: crate::time::SystemTime) -> i128 {
    time.duration_since(crate::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as i128)
        .unwrap_or(0)
}

#[derive(Debug, Default, Clone, Copy)]
struct RunStats {
    completed: usize,
    errors: usize,
}

/// 运行中任务的引擎私有上下文。
struct RunningTask {
    token: ExecToken,
    /// 本次执行开始时按任务功能解析出的 ffmpeg/ffprobe 快照（探针/重建步骤/二压/合并沿用）。
    programs: FeaturePrograms,
    child: Option<Box<dyn ChildHandle>>,
    parser: ProgressParser,
    /// 当前阶段的诊断会话（每阶段新建/重置；进程输出非进度行喂入）。
    diagnostic: DiagnosticSession,
    cleanup: TempCleanup,
    /// 当前阶段失败/手动停止时允许清理的输出候选（每阶段开始生成）。
    cleanup_candidate: Option<PathBuf>,
    plan_stages: Vec<GeneratedStage>,
    last_progress_emit: Instant,
    progress_dirty: bool,
    last_log_seq: u64,
    /// 上次发送日志时的结构版本（变化时发送全量重建快照）。
    last_structure_version: u64,
    /// 上次发送的最近进度行序号（`None` = 尚未发送/当前无进度行）。
    last_progress_seq: Option<u64>,
    /// 分段运行态（普通任务为 `None`；不进入任务/步骤快照）。
    segment: Option<SegmentRun>,
}

/// 引擎侧待写任务集合：按首次登记顺序保存唯一任务 ID（等价 3FUI `待写任务` 集合）。
#[derive(Debug, Default)]
struct DirtyTasks {
    order: VecDeque<TaskId>,
    set: HashSet<TaskId>,
}

impl DirtyTasks {
    fn insert(&mut self, id: TaskId) {
        if self.set.insert(id.clone()) {
            self.order.push_back(id);
        }
    }

    fn remove(&mut self, id: &TaskId) {
        if self.set.remove(id) {
            self.order.retain(|existing| existing != id);
        }
    }

    /// 按登记顺序取出全部 ID 并清空集合。
    fn take_all(&mut self) -> Vec<TaskId> {
        self.set.clear();
        self.order.drain(..).collect()
    }

    fn is_empty(&self) -> bool {
        self.set.is_empty()
    }

    fn clear(&mut self) {
        self.set.clear();
        self.order.clear();
    }
}

/// 等待写入线程事件的失败类型（超时需重建 Writer；线程退出/不可用同样需恢复）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriterWaitError {
    /// 等待超过 `EngineConfig::writer_response_timeout`。
    Timeout,
    /// 写入线程已退出（通道断开）。
    Disconnected,
    /// 当前没有可用写入线程。
    Unavailable,
}

impl WriterWaitError {
    fn message(self) -> &'static str {
        match self {
            Self::Timeout => "等待队列写入线程响应超时",
            Self::Disconnected => "队列写入线程已退出",
            Self::Unavailable => "队列写入线程不可用",
        }
    }
}

/// 启动队列写入线程（测试可按 `EngineConfig` 的共享原子延迟注入慢写盘）。
fn spawn_engine_writer(
    config: &EngineConfig,
    path: &Path,
    seed: WriterSeed,
) -> Result<JournalWriter, String> {
    #[cfg(test)]
    {
        JournalWriter::spawn_with_test_delay(path, seed, Arc::clone(&config.writer_test_delay_ns))
    }
    #[cfg(not(test))]
    {
        let _ = config;
        JournalWriter::spawn(path, seed)
    }
}

/// 输出根强制状态（`EngineState::new` 时由 `EngineConfig::output_roots` 编译一次）。
enum OutputRootPolicy {
    /// 未配置（桌面）：完全沿用既有行为，不触碰文件系统。
    Unrestricted,
    /// 已配置且有效：所有最终输出必须位于规范根内。
    Enforced(OutputRoots),
    /// 已配置但无效：fail-closed，所有输出拒绝并记录配置错误。
    Invalid(OutputRootError),
}

struct EngineState {
    config: EngineConfig,
    event_tx: Sender<QueueEvent>,
    /// 输出根强制（`None` 配置 → `Unrestricted`，行为与既有完全一致）。
    output_roots: OutputRootPolicy,
    tasks: Vec<Task>,
    running: HashMap<TaskId, RunningTask>,
    auto_start_enabled: bool,
    shutdown: Option<ShutdownMode>,
    snapshot_dirty: bool,
    stats: RunStats,
    /// 3FUI `完成提示待播放`：有任务实际启动后等待整批结束。
    completion_pending: bool,
    /// 3FUI `全部任务已完成是否有错误`。
    completion_had_error: bool,
    /// 3FUI `自动调度起始索引队列`：待处理的自动调度请求（起始索引）。
    schedule_requests: VecDeque<usize>,
    /// 3FUI 6.6.0 `等待停止清理后调度起始索引`：并发位满/无任务可启动且存在
    /// 「已停止但仍在执行（停止清理中）」任务时记录扫描起点，其收尾后从这里继续。
    waiting_cleanup_start: Option<usize>,
    /// 队列写入线程（v3 两阶段协议；`None` 仅在线程启动失败/关闭后）。
    writer: Option<JournalWriter>,
    /// 当前有写入请求在写入线程中处理（从发送 `BeginWrite` 到收到 `WriteFinished`）。
    write_in_flight: bool,
    /// 当前在途写入令牌（`SnapshotRequest`/`WriteFinished` 必须与之一致，防迟到事件错配）。
    in_flight_token: Option<u64>,
    /// 超时/异常后正在回收的旧 Writer 线程（完成前不启动新 Writer，避免并发写盘）。
    writer_retire: Option<thread::JoinHandle<()>>,
    /// 下一次自动保存的到期时间（首次请求起 500ms、失败后 5s；已预约期间不重置）。
    save_deadline: Option<Instant>,
    /// 待写任务 ID（含已删除任务 ID；按登记顺序去重）。
    dirty_tasks: DirtyTasks,
    /// 待写新增任务 ID（按入队顺序；保存收集时转换为新增列表）。
    dirty_additions: Vec<TaskId>,
    /// 队列排序是否变化（保存时写完整 `顺序`）。
    dirty_order: bool,
    /// 待修复副本：下一次保存必须写完整检查点（加载修复/写入失败后）。
    repair: bool,
    /// 自恢复开关（运行期可变；关闭状态停写/不恢复，保留内存队列与断开监视）。
    self_recovery_enabled: bool,
    /// 恢复期抑制写盘/自动调度（3FUI `正在恢复队列`）。
    restoring: bool,
    /// 断开任务内部轮询的下次到期时间（3FUI 恢复监视器 1000/2000ms）。
    disconnect_poll_deadline: Instant,
    /// 持久化文件加载失败且归档失败/原文件未移走：保留原文件、本会话暂停保存，
    /// 自动保存跳过（可用 [`QueueEvent::QueueLoadFailed`] 提示）。
    queue_load_error: Option<String>,
}

/// 报废输出清理的执行结果（日志文本 + 是否调用过永久删除实现）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FailedOutputCleanup {
    /// 写入任务日志的一行（含 `[ffmpegfreeui-rs]` 前缀）；`None` = 无动作。
    pub message: Option<String>,
    /// 是否调用了「永久删除」实现（测试用：断言回收站成功时未走永久删除路径）。
    pub permanent_remove_attempted: bool,
}

/// 执行报废输出清理（3FUI `清理已报废MP4输出`，`编码任务_v6.vb:860-884`）。
///
/// `recycle` 与 `remove` 都以闭包注入，因此该「决策 + 副作用」可在任意平台单测：
/// - 回收站成功 → 只写「删除到回收站」，**不**调用 `remove`；
/// - 回收站不可用/失败 → 回退 `remove` 并写「（回收站不可用，已回退永久删除）」；
///   `remove` 报 `NotFound`（文件已被 shell 静默永久删除）同样按回退成功记录；
/// - `Permanently` → 直接 `remove`；`DoNothing` → 什么都不做。
///
/// 「回收站成功」由平台端口负责验证：`crates/platform` 的回收站实现只有在回收站条目
/// 确实增加时才返回 `true`，否则返回 `false` 走这里的回退分支。
fn cleanup_failed_output_file(
    action: FailedOutputDelete,
    reason: &str,
    output: &Path,
    // `RecycleFn` 是 `Arc<dyn Fn(..) -> bool + Send + Sync>`；这里只借用裸 `dyn Fn`，
    // 生产调用方负责把 `Arc` 降级成 `&dyn Fn`，测试可直接给普通闭包（无需 Send + Sync）。
    recycle: Option<&dyn Fn(&Path) -> bool>,
    remove: &dyn Fn(&Path) -> std::io::Result<()>,
) -> FailedOutputCleanup {
    match action {
        FailedOutputDelete::DoNothing => FailedOutputCleanup {
            message: None,
            permanent_remove_attempted: false,
        },
        FailedOutputDelete::RecycleBin => {
            let recycled = match recycle {
                Some(recycle) => recycle(output),
                None => recycle_file(output),
            };
            if recycled {
                return FailedOutputCleanup {
                    message: Some(format!(
                        "[ffmpegfreeui-rs] {reason}后已将报废 MP4 输出文件删除到回收站"
                    )),
                    permanent_remove_attempted: false,
                };
            }
            // 回退永久删除。`NotFound` 视为成功：回收站端口返回 false 的典型场景就是
            // shell32 已经静默永久删除了文件（无法写入 `$Recycle.Bin` 时 `SHFileOperationW`
            // 仍返回 0，见平台侧回收站条目校验），此时目标状态已达成，不能记成「删除失败」。
            let removed = match remove(output) {
                Ok(()) => Ok(()),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(error) => Err(error),
            };
            let message = match removed {
                Ok(()) => format!(
                    "[ffmpegfreeui-rs] {reason}后已永久删除报废 MP4 输出文件（回收站不可用，已回退永久删除）"
                ),
                Err(error) => {
                    format!("[ffmpegfreeui-rs] {reason}后删除报废 MP4 输出文件失败：{error}")
                }
            };
            FailedOutputCleanup {
                message: Some(message),
                permanent_remove_attempted: true,
            }
        }
        FailedOutputDelete::Permanently => {
            let message = match remove(output) {
                Ok(()) => format!("[ffmpegfreeui-rs] {reason}后已永久删除报废 MP4 输出文件"),
                Err(error) => {
                    format!("[ffmpegfreeui-rs] {reason}后删除报废 MP4 输出文件失败：{error}")
                }
            };
            FailedOutputCleanup {
                message: Some(message),
                permanent_remove_attempted: true,
            }
        }
    }
}

impl EngineState {
    fn new(config: EngineConfig, event_tx: Sender<QueueEvent>) -> Self {
        let auto_start_enabled = config.auto_start;
        let self_recovery_enabled = config.self_recovery_enabled;
        let disconnect_poll_initial_delay = config.disconnect_poll_initial_delay;
        let output_roots = match config.output_roots.as_ref() {
            None => OutputRootPolicy::Unrestricted,
            Some(roots) => match OutputRoots::new(roots.iter().cloned()) {
                Ok(roots) => OutputRootPolicy::Enforced(roots),
                Err(error) => {
                    // 输出根配置无效：fail-closed（所有输出拒绝），并把配置错误记录到 stderr
                    // 与后续每个被拒绝任务的系统日志。
                    eprintln!(
                        "[ffmpegfreeui-rs][警告] 输出根配置无效（所有输出将被拒绝）：{error}"
                    );
                    OutputRootPolicy::Invalid(error)
                }
            },
        };
        // 默认 writer（无 v3 文件/测试直接构造 EngineState 用）；`startup` 成功加载 v3 后
        // 会以加载状态重新 seed 替换。
        let writer = match spawn_engine_writer(
            &config,
            &queue_file_path(&config.data),
            WriterSeed::default(),
        ) {
            Ok(writer) => Some(writer),
            Err(error) => {
                eprintln!("[ffmpegfreeui-rs][警告] {error}");
                None
            }
        };
        Self {
            config,
            event_tx,
            output_roots,
            tasks: Vec::new(),
            running: HashMap::new(),
            auto_start_enabled,
            shutdown: None,
            snapshot_dirty: true,
            stats: RunStats::default(),
            completion_pending: false,
            completion_had_error: false,
            schedule_requests: VecDeque::new(),
            waiting_cleanup_start: None,
            writer,
            write_in_flight: false,
            in_flight_token: None,
            writer_retire: None,
            save_deadline: None,
            dirty_tasks: DirtyTasks::default(),
            dirty_additions: Vec::new(),
            dirty_order: false,
            repair: false,
            self_recovery_enabled,
            restoring: false,
            disconnect_poll_deadline: Instant::now() + disconnect_poll_initial_delay,
            queue_load_error: None,
        }
    }

    // ---- 主循环 ----

    fn run(mut self, command_rx: Receiver<QueueCommand>) {
        self.startup();
        let timeout = self.config.tick.max(Duration::from_millis(5));
        loop {
            match command_rx.recv_timeout(timeout) {
                Ok(command) => self.handle_command(command),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {
                    // 前端已退出：兜底停止运行中的任务，避免孤儿进程。
                    let ids = self.active_task_ids();
                    for id in ids {
                        self.stop_task(&id);
                    }
                    self.shutdown = Some(ShutdownMode::StopRunning);
                }
            }
            self.pump_tasks();
            if self.shutdown.is_none() {
                // 内部 2s 轮询断开任务（3FUI 恢复监视器；app 无需再调 PollDisconnected）。
                self.maybe_poll_disconnected();
                self.process_schedule_requests();
                self.check_completion_sound();
            }
            // 接收写入线程事件（WriteFinished 等）并处理 500ms/5s 保存调度。
            self.poll_writer_events();
            self.poll_writer_rebuild();
            self.maybe_flush_queue_save();
            self.flush_events();
            if self.shutdown.is_some() && self.running.is_empty() {
                break;
            }
        }
        self.finish();
    }

    /// 启动静默恢复（3FUI `FormMain_v6_Shown → 恢复持久化队列`，v3 journal）：
    ///
    /// - 有效 v3 快照（含空检查点）→ 恢复任务（保留 TaskId，不自动开始/调度；
    ///   Running/Paused 按保存的进程身份判定断开/已停止），初始化 writer 状态；
    ///   只有 `needs_repair` 或存在恢复后已结束进程时才登记待写并 500ms 后保存；
    ///   成功后删除旧 pending 两处历史位置（空检查点也算成功恢复）；
    /// - 无 v3 文件/旧 v1/v2 journal/旧全量 JSON/随机首行 → 空队列、无错误、不归档、
    ///   不迁移、不删除旧 pending（旧文件保留原位直到首次 v3 保存覆盖）；
    /// - 无可用快照且有读取/归档错误 → 发 [`QueueEvent::QueueLoadFailed`]；归档失败或
    ///   原文件未移走时保留原文件并暂停本会话自动保存，不阻塞启动。
    /// - 自恢复关闭（3FUI 6.6.11）→ **不读取任何队列文件**，删除主/备/旧 pending 缓存并
    ///   以禁用状态初始化 Writer（空队列）；删除失败发 [`QueueEvent::QueueLoadFailed`]
    ///   （app 以“删除编码队列缓存失败：”前缀提示）。
    fn startup(&mut self) {
        self.restoring = true;
        let path = queue_file_path(&self.config.data);
        if !self.self_recovery_enabled {
            // 禁用状态：Writer 以禁用 seed 启动，不读文件；删除缓存走 Writer 禁用路径
            // （等待在途写入为空），失败时回退直接删除并报告。
            let seed = WriterSeed {
                enabled: false,
                ..WriterSeed::default()
            };
            match spawn_engine_writer(&self.config, &path, seed) {
                Ok(writer) => self.writer = Some(writer),
                Err(error) => {
                    self.writer = None;
                    eprintln!("[ffmpegfreeui-rs][警告] {error}");
                }
            }
            if let Err(error) = self.disable_writer_and_delete_caches() {
                eprintln!("[ffmpegfreeui-rs][警告] 删除编码队列缓存失败：{error}");
                let _ = self.event_tx.send(QueueEvent::QueueLoadFailed {
                    path: path.clone(),
                    error,
                });
            }
            self.restoring = false;
            self.mark_snapshot();
            self.flush_events();
            return;
        }
        let mut restored_event: Option<(usize, usize)> = None;
        let mut changed_ids: Vec<TaskId> = Vec::new();
        let mut save_needed = false;
        match load_journal(&path) {
            JournalLoad::Loaded(loaded) => {
                let seed = WriterSeed::from_loaded(&loaded);
                match spawn_engine_writer(&self.config, &path, seed) {
                    Ok(writer) => self.writer = Some(writer),
                    Err(error) => {
                        self.writer = None;
                        eprintln!("[ffmpegfreeui-rs][警告] {error}");
                    }
                }
                if !loaded.read_errors.is_empty() {
                    eprintln!(
                        "[ffmpegfreeui-rs][警告] 恢复编码队列时忽略了损坏副本（已继续使用可用快照）：\n{}",
                        loaded.read_errors.join("\n")
                    );
                }
                let tasks = loaded.file.to_tasks();
                let count = tasks.len();
                if count > 0 {
                    let (disconnected, changed) = self.apply_restored_tasks(tasks);
                    restored_event = Some((count, disconnected));
                    changed_ids = changed;
                } else {
                    restored_event = Some((0, 0));
                }
                // 成功恢复一个 v3 快照（即使空检查点）→ 删除旧 pending 两处历史位置；
                // 删除失败只记错误、不阻塞。
                if let Err(error) =
                    crate::queue::cache::delete_legacy_pending_caches(&self.config.data)
                {
                    eprintln!("[ffmpegfreeui-rs][警告] 删除旧未处理任务缓存失败：{error}");
                }
                self.repair = loaded.needs_repair;
                save_needed = loaded.needs_repair || !changed_ids.is_empty();
            }
            JournalLoad::MissingOrUnsupported => {
                // 无 v3 快照：空队列、无错误；不迁移/不删除旧 pending；旧文件保留原位，
                // 直到第一次触发 v3 保存时被检查点原子替换。
            }
            JournalLoad::Failed {
                dialog_message,
                archive_failed,
            } => {
                // 归档失败（或原文件仍留在原位，如读取 IO 失败）：保留原文件并暂停本会话保存；
                // 归档成功且主备都已移走时允许后续保存重建（损坏数据已归档保留）。
                let unarchived =
                    archive_failed || path.exists() || queue_backup_path(&path).exists();
                if unarchived {
                    self.queue_load_error = Some(dialog_message.clone());
                    eprintln!(
                        "[ffmpegfreeui-rs][警告] 恢复编码队列失败（已保留原文件、本会话暂停保存）：{dialog_message}"
                    );
                } else {
                    eprintln!(
                        "[ffmpegfreeui-rs][警告] 恢复编码队列失败（损坏文件已归档保留，后续保存可重建）：{dialog_message}"
                    );
                }
                let _ = self.event_tx.send(QueueEvent::QueueLoadFailed {
                    path: path.clone(),
                    error: dialog_message,
                });
            }
        }
        self.restoring = false;
        // 恢复后已结束进程/状态归一 → 登记待写并 500ms 后保存；无修复/无变化不写盘。
        for id in changed_ids {
            self.mark_task_dirty(&id);
        }
        if save_needed {
            self.request_save();
        }
        if let Some((tasks, disconnected)) = restored_event {
            let _ = self.event_tx.send(QueueEvent::Restored {
                tasks,
                disconnected,
            });
        }
        // 3FUI 启动恢复不自动开始任何任务：这里不请求自动调度。
        self.mark_snapshot();
        self.flush_events();
    }

    fn finish(&mut self) {
        // 退出前立即保存队列（3FUI `FormClosing → 立即保存队列`，刷新运行中/暂停/执行中任务；
        // Detach 保留运行中状态与身份供下次恢复为断开）。写盘由 writer 线程同步完成，
        // 无待写/排序/修复且无运行中任务时不写盘。旧 pending 缓存不再写入/删除。
        if let Err(error) = self.perform_save_now(true) {
            eprintln!("[ffmpegfreeui-rs][警告] 退出前保存编码队列失败：{error}");
            // 写入线程超时/异常时等待旧线程退出并重建 Writer 后重试一次（修复检查点），
            // 避免退出时因单次慢写盘/超时丢失待保存的队列状态。
            if self.writer_retire.is_some() || self.writer.is_none() {
                match self.wait_for_writer_ready() {
                    Ok(()) => {
                        if let Err(error) = self.perform_save_now(true) {
                            eprintln!(
                                "[ffmpegfreeui-rs][警告] 退出前重试保存编码队列失败：{error}"
                            );
                        }
                    }
                    Err(error) => {
                        eprintln!(
                            "[ffmpegfreeui-rs][警告] 退出前等待队列写入线程重建失败：{error}"
                        );
                    }
                }
            }
        }
        // 回收旧 Writer 线程（若仍在退出）后关闭当前 Writer 并 join，确保退出后无残留写入线程。
        if let Some(handle) = self.writer_retire.take() {
            let _ = handle.join();
        }
        if let Some(writer) = self.writer.take() {
            writer.shutdown();
        }
        let _ = self.event_tx.send(QueueEvent::Finished {
            errors: self.stats.errors,
            completed: self.stats.completed,
        });
        let _ = self.event_tx.send(QueueEvent::Snapshot(self.summaries()));
        let _ = self.event_tx.send(QueueEvent::QueueChanged);
    }

    // ---- 命令处理 ----

    fn handle_command(&mut self, command: QueueCommand) {
        match command {
            QueueCommand::AddPreset {
                name,
                input,
                output,
                output_auto_named,
                preset,
                allow_auto_start,
            } => self.add_preset(
                name,
                input,
                output,
                output_auto_named,
                *preset,
                allow_auto_start,
            ),
            QueueCommand::AddPresetBatch {
                specs,
                preset,
                allow_auto_start,
                request_id,
            } => {
                self.publish_preset_batch(specs, preset, allow_auto_start, request_id);
            }
            QueueCommand::AddCommandLine {
                name,
                input,
                output,
                argv,
                feature,
                allow_auto_start,
            } => {
                // 3FUI `添加命令行任务（..., 参与自动调度）`：`参与自动调度` 同时决定
                // `允许自动启动` 与 `完成后自动调度队列`（此处旧变体按同一值兜底）。
                let schedule_after_completion = allow_auto_start;
                self.add_command_line(
                    name,
                    input,
                    output,
                    argv,
                    feature,
                    allow_auto_start,
                    schedule_after_completion,
                );
            }
            QueueCommand::AddCommandLineTask {
                name,
                input,
                output,
                argv,
                feature,
                allow_auto_start,
                schedule_after_completion,
            } => self.add_command_line(
                name,
                input,
                output,
                argv,
                feature,
                allow_auto_start,
                schedule_after_completion,
            ),
            QueueCommand::RestoreTasks(tasks) => self.restore_tasks(tasks),
            QueueCommand::PollDisconnected => {
                // 显式轮询（测试/外部触发）应答本轮是否变化；内部 2s tick 不发该事件。
                let changed = self.poll_disconnected();
                let _ = self
                    .event_tx
                    .send(QueueEvent::DisconnectedChecked { changed });
            }
            QueueCommand::RequestTasksSnapshot => {
                let _ = self
                    .event_tx
                    .send(QueueEvent::TasksSnapshot(self.tasks.clone()));
            }
            QueueCommand::SaveQueueNow => self.save_queue_now(),
            QueueCommand::Start(ids) => {
                for id in ids {
                    self.begin_task(&id);
                }
                self.mark_snapshot();
            }
            QueueCommand::Pause(ids) => {
                for id in ids {
                    self.pause_task(&id);
                }
                self.mark_snapshot();
            }
            QueueCommand::Resume(ids) => {
                for id in ids {
                    self.resume_task(&id);
                }
                self.mark_snapshot();
            }
            QueueCommand::Stop(ids) => {
                for id in ids {
                    self.stop_task(&id);
                }
                self.mark_snapshot();
            }
            QueueCommand::Remove(ids) => {
                self.remove_tasks(&ids);
            }
            QueueCommand::Reset(ids) => {
                self.reset_tasks(&ids);
            }
            QueueCommand::Reorder(ids) => {
                self.reorder(ids);
            }
            QueueCommand::MoveUp(id) => self.move_task(&id, -1),
            QueueCommand::MoveDown(id) => self.move_task(&id, 1),
            QueueCommand::SetAutoStart(enabled) => self.apply_auto_start_setting(enabled),
            QueueCommand::CancelAutoStart(ids) => {
                for id in ids {
                    if let Some(index) = self.find_index(&id) {
                        // 3FUI 6.6.0 `取消自动开始任务`：只对**未处理**且当前允许自动开始的任务生效
                        // （已停止任务不再自动启动，无需也不应改其字段）。
                        let task = &mut self.tasks[index];
                        if task.state == TaskState::Pending && task.allow_auto_start {
                            task.allow_auto_start = false;
                            self.mark_task_dirty(&id);
                        }
                    }
                }
                self.mark_snapshot();
            }
            QueueCommand::Rename { id, name } => {
                if let Some(index) = self.find_index(&id) {
                    // 3FUI 标签编辑：原样写回（空名允许，展示回退输入文件名）。
                    self.tasks[index].name = name;
                    self.mark_task_dirty(&id);
                    self.notify_updated(&id);
                    self.mark_snapshot();
                }
            }
            QueueCommand::SetTaskAutoStart { id, enabled } => {
                if let Some(index) = self.find_index(&id) {
                    self.tasks[index].allow_auto_start = enabled;
                    self.mark_task_dirty(&id);
                    self.notify_updated(&id);
                    self.mark_snapshot();
                }
            }
            QueueCommand::ApplyPreset { ids, preset } => {
                // Arc 语义：同一命令选中的任务共享同一新预设快照，整体替换各任务旧 Arc。
                let snapshot = Arc::new(*preset);
                let mut changed = false;
                for id in ids {
                    if let Some(index) = self.find_index(&id)
                        && self.tasks[index].apply_preset(Arc::clone(&snapshot))
                    {
                        self.mark_task_dirty(&id);
                        changed = true;
                    }
                }
                if changed {
                    self.mark_snapshot();
                }
            }
            QueueCommand::ReloadSettings(settings) => self.reload_settings(*settings),
            QueueCommand::SetSelfRecovery(enabled) => self.set_self_recovery(enabled),
            QueueCommand::Shutdown { stop_running } => self.begin_shutdown(stop_running),
            QueueCommand::Detach => self.begin_detach(),
            QueueCommand::RequestSnapshot => self.mark_snapshot(),
        }
    }

    /// 3FUI `应用自动开始任务设置`：全局开关 + 批量改未处理/已停止任务。
    ///
    /// 触发补满的差异：3FUI 设置变更本身**不触发**补满；本项目为兼容既有
    /// app/测试（`SetAutoStart(true)` 后立即补满，旧引擎每 tick 补满），仅在
    /// **关闭→开启的转变**时请求一次 start=0 的调度；`true→true` 的设置重载不重复补满。
    fn apply_auto_start_setting(&mut self, enabled: bool) {
        let was_enabled = self.auto_start_enabled;
        self.auto_start_enabled = enabled;
        let mut changed: Vec<TaskId> = Vec::new();
        for task in &mut self.tasks {
            // 3FUI 6.6.0 `应用自动开始任务设置`：只批量应用到**未处理**任务
            //（已停止任务不再自动启动，改字段无意义且会误导 UI）。
            if task.state == TaskState::Pending && task.allow_auto_start != enabled {
                task.allow_auto_start = enabled;
                changed.push(task.id.clone());
            }
        }
        for id in changed {
            self.mark_task_dirty(&id);
        }
        if enabled && !was_enabled {
            self.request_schedule(0);
        }
        self.mark_snapshot();
    }

    /// 运行时设置重载（3FUI 设置项即时生效）。
    fn reload_settings(&mut self, settings: RuntimeSettings) {
        self.config.concurrency_setting = settings.concurrency_setting;
        self.config.log_keep = settings.log_keep;
        self.config.progress_log_keep = settings.progress_log_keep;
        self.config.failed_output_delete = settings.failed_output_delete;
        // 功能表总是完整解析结果（不再有空路径保留旧值逻辑）。
        self.config.feature_programs = settings.feature_programs;
        // 计划端口可能在启动时把路径写死进阶段；把主功能对同步给旧实现
        // （`update_programs` 兼容“所有功能同一对”），再下发完整功能表
        // （生产计划端口实现 `update_feature_programs`；旧实现默认忽略）。
        let primary = self
            .config
            .feature_programs
            .get(FfmpegFeature::PrimaryEncode)
            .clone();
        self.config
            .planner
            .update_programs(&primary.ffmpeg, &primary.ffprobe);
        self.config
            .planner
            .update_feature_programs(&self.config.feature_programs);
        // 3FUI 性能调度「处理器核心」与「任务名称混淆」即时生效：
        // - 处理器核心在**下一次子进程启动**时应用（3FUI 原文「仅对新任务生效」）；
        // - 名称混淆只在入队时套用，已存在任务名称不回改（3FUI 同样在添加任务时套用）。
        self.config.affinity_cores = settings.affinity_cores;
        self.config.task_name_obfuscation = settings.task_name_obfuscation;
        let mut log_changed = false;
        for task in &mut self.tasks {
            log_changed |= task.log.set_limit(settings.log_keep);
            log_changed |= task.log.set_progress_limit(settings.progress_log_keep);
        }
        self.apply_auto_start_setting(settings.auto_start);
        // 结构版本已因裁剪变化：给所有任务补一次全量日志重建事件。
        if log_changed {
            for task in &self.tasks {
                if task.log.is_empty() {
                    continue;
                }
                let _ = self.event_tx.send(QueueEvent::TaskLog {
                    id: task.id.clone(),
                    entries: task.log.entries.iter().cloned().collect(),
                    version: task.log.version,
                    structure_version: task.log.structure_version,
                    reset: true,
                    latest_progress: task.log.latest_progress().cloned(),
                });
            }
        }
        self.mark_snapshot();
    }

    /// 3FUI `检查全部完成提示`：一批任务全部结束后发一次「整批结束」事件。
    fn check_completion_sound(&mut self) {
        if !self.completion_pending || self.tasks.is_empty() {
            if self.tasks.is_empty() {
                self.completion_pending = false;
                self.completion_had_error = false;
            }
            return;
        }
        // 3FUI 6.6.0：仍有未处理/运行中/执行中任务时不提示；已停止任务不再自动启动，
        // 不再把「Stopped + 可自动开始」算作忙碌（完成提示条件收敛）。
        let busy = self.tasks.iter().any(|task| {
            task.state == TaskState::Pending || task.state.is_running_like() || task.is_executing()
        });
        if busy {
            return;
        }
        let has_error = self.completion_had_error
            || self.tasks.iter().any(|task| task.state == TaskState::Error);
        self.completion_pending = false;
        self.completion_had_error = false;
        let _ = self.event_tx.send(QueueEvent::BatchCompleted { has_error });
    }

    /// 3FUI `华强买瓜宇宙任务名称列表`（`功能/编码队列_v6.vb:63-65`，逐字）。
    fn huaqiang_task_name() -> &'static str {
        use std::sync::atomic::{AtomicUsize, Ordering};
        const NAMES: [&str; 22] = [
            "有一个人前来买瓜",
            "哥们，这瓜多少钱一斤啊",
            "两块钱一斤",
            "这瓜皮子是金子做的还是瓜粒子是金子做的",
            "你瞧瞧现在这哪有瓜啊",
            "这都是大棚的瓜",
            "你嫌贵我还嫌贵呢",
            "你这瓜保熟嘛",
            "我开水果摊的能卖你生瓜蛋子",
            "我问你这瓜保熟嘛",
            "你是故意找茬是不是",
            "你要不要吧",
            "这瓜要熟我肯定要啊",
            "那它要是不熟怎么办啊",
            "要是不熟，我自己吃了它，满意了吧",
            "十五斤三十块",
            "你这哪够十五斤呐，你这秤有问题啊",
            "你TM故意找茬是不是，你到底要不要",
            "吸铁石",
            "这瓜要生的你自己吞进去啊",
            "你TM劈我瓜是吧",
            "萨日朗~",
        ];
        // 3FUI 用 `System.Random.Shared.Next`；这里用「时间纳秒 + 调用序号」得到无外部依赖的
        // 伪随机下标，测试只断言结果属于台词表。
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let tick = COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = crate::time::SystemTime::now()
            .duration_since(crate::time::UNIX_EPOCH)
            .map(|duration| duration.subsec_nanos() as usize)
            .unwrap_or(0);
        NAMES[(nanos ^ tick.wrapping_mul(0x9E37_79B9)) % NAMES.len()]
    }

    /// 3FUI `应用任务名称混淆`（`功能/编码队列_v6.vb:76-85`）：
    /// - 默认：原样；
    /// - 喵化：逐字符替换为「喵」（长度与原文一致；3FUI `String.Length` 按 UTF-16 code unit
    ///   计数，因此这里用 `encode_utf16.count`，代理对算 2）；
    /// - 华强买瓜宇宙：随机取一句台词。
    fn apply_task_name_obfuscation(raw: &str, mode: TaskNameObfuscation) -> String {
        match mode {
            TaskNameObfuscation::None => raw.to_owned(),
            TaskNameObfuscation::Neko => "喵".repeat(raw.encode_utf16().count()),
            TaskNameObfuscation::Huaqiang => Self::huaqiang_task_name().to_owned(),
        }
    }

    /// 入队名称：3FUI 先取「任务名称，空则输入文件名，再空则给定兜底名」，再套混淆。
    fn task_name_for_add(name: &str, input: &Path, fallback: &str) -> String {
        if !name.trim().is_empty() {
            return name.to_owned();
        }
        input
            .file_name()
            .map(|file| file.to_string_lossy().into_owned())
            .unwrap_or_else(|| fallback.to_owned())
    }

    fn add_preset(
        &mut self,
        name: String,
        input: PathBuf,
        output: PathBuf,
        output_auto_named: bool,
        preset: PresetV6,
        allow_auto_start: bool,
    ) {
        // 单条添加与批量添加走同一发布路径（3FUI 6.6.9 `发布任务批量` 语义）。
        let snapshot = Arc::new(preset);
        // 3FUI `编码队列_v6.vb:279`：先做「空名 → 输入文件名」回退，再按模式套混淆。
        let name = Self::task_name_for_add(&name, &input, "");
        let name = Self::apply_task_name_obfuscation(&name, self.config.task_name_obfuscation);
        let mut task = Task::new_preset(input, snapshot);
        task.name = name;
        task.output = output;
        task.output_auto_named = output_auto_named;
        self.publish_tasks(vec![task], allow_auto_start, true);
    }

    /// 批量添加预设任务（3FUI 6.6.9 `发布任务批量`）：
    /// 一次创建/追加全部任务、共享同一 `Arc<PresetV6>`、登记新增、发布一次快照，
    /// 并按上游条件做**一次**自动调度判定。
    fn publish_preset_batch(
        &mut self,
        specs: Vec<BatchPresetSpec>,
        preset: Arc<PresetV6>,
        allow_auto_start: bool,
        _request_id: u64,
    ) -> usize {
        let new_tasks: Vec<Task> = specs
            .into_iter()
            .filter(|spec| !spec.input.as_os_str().is_empty())
            .map(|spec| {
                // 3FUI `发布任务批量`：名称 = 应用任务名称混淆(输入文件名)。
                let raw = spec
                    .input
                    .file_name()
                    .map(|file| file.to_string_lossy().into_owned())
                    .unwrap_or_default();
                let name =
                    Self::apply_task_name_obfuscation(&raw, self.config.task_name_obfuscation);
                let mut task = Task::new_preset(spec.input, Arc::clone(&preset));
                task.name = name;
                task
            })
            .collect();
        self.publish_tasks(new_tasks, allow_auto_start, true)
    }

    /// 任务入队的共享发布路径（3FUI 6.6.9 `发布任务批量`；预设单条/批量与命令行添加共用）：
    ///
    /// - 任务按传入顺序追加，`allow_auto_start = 全局自动开始 && allow_auto_start`；
    /// - `schedule_after_completion` 为 `true` 的（预设/Whisper）完成后参与自动调度，
    ///   混流/合并等工具任务传 `false`；
    /// - 新增任务逐个登记待写（去抖保存只预约一次）；
    /// - 自动调度判定按 3FUI 6.6.9：
    ///   `新增中有可自动开始 且 队列不存在「完成后自动调度队列=true 且进行中」的任务`；
    ///   满足时从新区块起始下标请求一次调度；
    /// - 整批只 `mark_snapshot()` 一次（一次发布）。
    fn publish_tasks(
        &mut self,
        new_tasks: Vec<Task>,
        allow_auto_start: bool,
        schedule_after_completion: bool,
    ) -> usize {
        if new_tasks.is_empty() {
            return 0;
        }
        let start_index = self.tasks.len();
        for mut task in new_tasks {
            task.allow_auto_start = self.auto_start_enabled && allow_auto_start;
            task.schedule_after_completion = schedule_after_completion;
            task.log = LogBuffer::new(self.config.log_keep);
            task.log.set_progress_limit(self.config.progress_log_keep);
            let id = task.id.clone();
            self.tasks.push(task);
            self.mark_new_task_dirty(&id);
        }
        // 输出根强制（创建）：校验新任务的最终输出（自动命名按预设重算）；拒绝即任务
        // Error + 系统日志，不进入自动调度。`None` 模式不触碰任何行为。
        if !matches!(self.output_roots, OutputRootPolicy::Unrestricted) {
            for index in start_index..self.tasks.len() {
                if let Err(message) = self.validate_task_output_roots(&self.tasks[index]) {
                    self.reject_output_root(index, message);
                }
            }
        }
        let any_auto_start = self.tasks[start_index..]
            .iter()
            .any(|task| task.can_auto_start());
        let has_scheduling_running = self.tasks.iter().any(|task| {
            task.schedule_after_completion && (task.state.is_running_like() || task.is_executing())
        });
        if any_auto_start && !has_scheduling_running {
            self.request_schedule(start_index);
        }
        self.mark_snapshot();
        self.tasks.len() - start_index
    }

    #[allow(clippy::too_many_arguments)] // 与 3FUI 添加命令行任务的字段一一对应（功能/双调度标志）
    fn add_command_line(
        &mut self,
        name: String,
        input: PathBuf,
        output: PathBuf,
        argv: Vec<String>,
        feature: FfmpegFeature,
        allow_auto_start: bool,
        schedule_after_completion: bool,
    ) {
        // 3FUI `编码队列_v6.vb:307`：先做「空名 → 输入文件名 → 命令行任务」回退，再套混淆；
        // 模式为「默认」时也必须执行回退（此前 mode=None 分支会跳过，导致空任务名）。
        let name = Self::task_name_for_add(&name, &input, "命令行任务");
        let name = Self::apply_task_name_obfuscation(&name, self.config.task_name_obfuscation);
        let mut task = Task::new_command_line(name, argv);
        task.ffmpeg_feature = feature;
        task.input = input;
        task.output = output;
        // 3FUI 6.6.9：命令行添加同样走 `发布任务批量`（一次发布、一次 6.6.9 自动调度判定）。
        self.publish_tasks(vec![task], allow_auto_start, schedule_after_completion);
    }

    fn remove_tasks(&mut self, ids: &[TaskId]) {
        // 3FUI `释放资源`（`编码任务_v6.vb:878`，移除任务调用）删除帧服务器脚本；
        // 这里同样只删内容与模板渲染一致的文件（用户文件不受影响）。
        for task in self.tasks.iter() {
            if ids.contains(&task.id) && task.can_remove() {
                let _ = cleanup_task_frameserver_scripts(task);
            }
        }
        let mut changed = false;
        let mut removed_ids: Vec<TaskId> = Vec::new();
        self.tasks.retain(|task| {
            let should_remove = ids.contains(&task.id) && task.can_remove();
            if should_remove {
                changed = true;
                removed_ids.push(task.id.clone());
            }
            !should_remove
        });
        for id in removed_ids {
            self.mark_removed_task(&id);
        }
        if changed {
            self.mark_snapshot();
        }
    }

    fn reset_tasks(&mut self, ids: &[TaskId]) {
        let mut changed = false;
        for id in ids {
            if let Some(index) = self.find_index(id)
                && self.tasks[index].can_reset()
            {
                self.tasks[index].reset(false);
                // 3FUI 6.6.0 `重置`：`允许自动启动 = 允许自动启动 AndAlso 自动开始任务选项 = 0`
                // —— 重置后是否还允许自动启动受全局自动开始设置约束（引擎层持有该设置）。
                if !self.auto_start_enabled {
                    self.tasks[index].allow_auto_start = false;
                }
                self.mark_task_dirty(id);
                // 重置清空日志（结构版本 +1）：给日志窗口发送空的全量重建事件。
                let task = &self.tasks[index];
                let _ = self.event_tx.send(QueueEvent::TaskLog {
                    id: task.id.clone(),
                    entries: Vec::new(),
                    version: task.log.version,
                    structure_version: task.log.structure_version,
                    reset: true,
                    latest_progress: task.log.latest_progress().cloned(),
                });
                changed = true;
            }
        }
        if changed {
            self.mark_snapshot();
        }
    }

    /// 3FUI `重新排序`（`编码队列_v6.vb:540-554`）：
    /// 必须给出完整且无重复的队列顺序；任何不可排序任务的既有位置都不能变化。
    fn reorder(&mut self, order: Vec<TaskId>) {
        if order.is_empty() || order.len() != self.tasks.len() {
            return;
        }
        let mut seen: HashSet<&str> = HashSet::with_capacity(order.len());
        if order.iter().any(|id| !seen.insert(id.as_str())) {
            return;
        }
        if order
            .iter()
            .any(|id| !self.tasks.iter().any(|task| &task.id == id))
        {
            return;
        }
        for (index, id) in order.iter().enumerate() {
            let current = &self.tasks[index];
            if !current.can_sort() && &current.id != id {
                // 运行中的任务不能排序（UI 会提示「运行中的任务不能排序」并刷新列表）。
                return;
            }
        }
        let mut remaining = std::mem::take(&mut self.tasks);
        let mut ordered: Vec<Task> = Vec::with_capacity(remaining.len());
        for id in order {
            if let Some(position) = remaining.iter().position(|task| task.id == id) {
                ordered.push(remaining.remove(position));
            }
        }
        debug_assert!(remaining.is_empty());
        ordered.extend(remaining);
        self.tasks = ordered;
        self.mark_order_dirty();
        self.mark_snapshot();
    }

    fn move_task(&mut self, id: &TaskId, delta: isize) {
        let Some(index) = self.find_index(id) else {
            return;
        };
        if !self.tasks[index].can_sort() {
            return;
        }
        let target = if delta < 0 {
            index.checked_sub(1)
        } else if index + 1 < self.tasks.len() {
            Some(index + 1)
        } else {
            None
        };
        let Some(target) = target else {
            return;
        };
        if !self.tasks[target].can_sort() {
            return;
        }
        self.tasks.swap(index, target);
        self.mark_order_dirty();
        self.mark_snapshot();
    }

    fn begin_shutdown(&mut self, stop_running: bool) {
        if self.shutdown.is_some() {
            return;
        }
        if stop_running {
            // 3FUI `停止所有进行中任务`：含断开任务（要靠保存的 PID 身份终止进程组）。
            let ids = self.active_task_ids();
            for id in ids {
                self.stop_task(&id);
            }
            self.shutdown = Some(ShutdownMode::StopRunning);
        } else {
            // 等待模式：不再自动启动新任务，等运行中的任务自然结束。
            let mut changed: Vec<TaskId> = Vec::new();
            for task in &mut self.tasks {
                if task.state == TaskState::Pending && task.allow_auto_start {
                    task.allow_auto_start = false;
                    changed.push(task.id.clone());
                }
            }
            for id in changed {
                self.mark_task_dirty(&id);
            }
            self.shutdown = Some(ShutdownMode::WaitRunning);
        }
        self.mark_snapshot();
    }

    /// 退出「断开」模式([`ShutdownMode::Detach`])：停止调度、停读管道、不杀子进程。
    ///
    /// 运行中的子进程句柄会调用端口 [`ChildHandle::detach`]：实现返回 `true`（平台
    /// adapter 已接管）时正常释放；返回 `false` 时引擎**保留句柄不析构**(`Box::leak`)，
    /// 避免 `Drop` 里的兜底 `terminate_tree` 杀死进程。进程组保持，下次启动按
    /// `saved_process` 的 starttime/boot_id 判定「断开/已停止」。
    fn begin_detach(&mut self) {
        if self.shutdown.is_some() {
            return;
        }
        self.schedule_requests.clear();
        self.waiting_cleanup_start = None;
        let ids: Vec<TaskId> = self.running.keys().cloned().collect();
        for id in ids {
            let Some(mut runtime) = self.running.remove(&id) else {
                continue;
            };
            // 分段后台 IO 取消并丢弃结果（不阻塞退出；检查点不登记 TempCleanup）。
            if let Some(segment) = runtime.segment.as_mut() {
                segment.cancel();
                segment.discard_wait();
            }
            // 不清理临时产物：断开进程（如二压 passlog）可能仍在写。
            runtime.cleanup.forget();
            if let Some(mut child) = runtime.child.take()
                && !child.detach()
            {
                // 平台实现尚未 override：泄漏句柄以免 Drop 杀进程（进程组保持）。
                std::mem::forget(child);
            }
        }
        self.shutdown = Some(ShutdownMode::Detach);
        // Detach 的立即保存由 `finish` 同步执行（刷新运行中任务、保留 restored 身份供下次
        // 启动恢复为断开；非法文件时不覆盖原文件）；退出流程在 `Finished` 前完成写盘。
        self.mark_snapshot();
    }

    // ---- 调度（3FUI 编码队列_v6.vb:590-695 公平调度）----

    /// 3FUI `请求自动调度`：记录起始索引，由主循环统一消费（不递归、不在命令处理中直接调度）。
    fn request_schedule(&mut self, start_index: usize) {
        if self.shutdown.is_some() {
            return;
        }
        self.schedule_requests.push_back(start_index);
    }

    /// 主循环消费自动调度请求（3FUI `执行调度请求` 的同步单线程版）。
    fn process_schedule_requests(&mut self) {
        if self.shutdown.is_some() {
            self.schedule_requests.clear();
            return;
        }
        // 一次调度内 begin_task 失败可能再次入队（失败任务收尾）：循环消费直至清空，带防护上限。
        let mut guard = 0usize;
        let guard_limit = self.tasks.len() * 2 + 2;
        while let Some(start) = self.schedule_requests.pop_front() {
            guard += 1;
            if guard > guard_limit {
                self.schedule_requests.clear();
                break;
            }
            self.schedule_from(start);
        }
    }

    /// 3FUI 6.6.0 `调度待启动任务（起始索引）`：先扫 `[start, N)`，仍有空槽再回绕 `[0, start)`。
    ///
    /// 6.6.0 语义（回归）：只有「未处理 + 允许自动启动 + 未实际开始 + 未执行」的任务可被
    /// 自动启动——**已停止(Stopped)任务即使 `allow_auto_start=true` 也不会被重置重启**。
    /// 「等待停止清理后调度起始索引」在「并发位已满且仍有待启动任务」或「本轮没有启动任何
    /// 任务」且存在「已停止但仍执行（停止清理中）」任务时记录，待其收尾后从记录位置继续。
    fn schedule_from(&mut self, start_index: usize) {
        if self.shutdown.is_some() {
            return;
        }
        // 每个调度请求都重新评估等待清理起点（6.6.0 以单一索引取代旧的「等待任务」引用）。
        self.waiting_cleanup_start = None;
        if !self.auto_start_enabled {
            return;
        }
        let limit = concurrency_limit(self.config.concurrency_setting);
        let slots = limit.saturating_sub(self.active_slot_count());
        let start = start_index.min(self.tasks.len());
        let mut started = 0usize;
        for pass in 0..2 {
            if started >= slots {
                break;
            }
            let (range_start, range_end) = if pass == 0 {
                (start, self.tasks.len())
            } else {
                (0, start)
            };
            for index in range_start..range_end {
                if started >= slots {
                    break;
                }
                if !self.pending_auto_startable(index) {
                    continue;
                }
                let id = self.tasks[index].id.clone();
                if self.begin_task(&id) {
                    started += 1;
                }
            }
        }
        // 6.6.0：并发位满且仍有可自动启动任务（或本轮一个都没启动），同时存在停止清理中的
        // 任务时，记录本次扫描起点；其 `finish_execution` 后从该位置继续调度。
        let slots_full_and_pending = started >= slots
            && self
                .tasks
                .iter()
                .any(|task| task.state == TaskState::Pending && task.can_auto_start());
        let stopped_cleaning = self
            .tasks
            .iter()
            .any(|task| task.state == TaskState::Stopped && task.is_executing());
        if (slots_full_and_pending || started == 0) && stopped_cleaning {
            self.waiting_cleanup_start = Some(start);
        }
    }

    /// 可被自动调度启动的任务（3FUI 6.6.0 `可自动开始`：**仅未处理**，已停止不自动重启）。
    fn pending_auto_startable(&self, index: usize) -> bool {
        let task = &self.tasks[index];
        task.state == TaskState::Pending && task.can_auto_start()
    }

    /// 当前占用并发槽的任务数（3FUI `是否进行中任务(x) OrElse x.正在执行`；
    /// 暂停任务与停止清理中的任务都占槽，断开任务同样占槽）。
    fn active_slot_count(&self) -> usize {
        self.tasks
            .iter()
            .filter(|task| task.state.is_running_like() || task.is_executing())
            .count()
    }

    /// 任务结束后的调度起点（3FUI 6.6.0 `异步执行任务` 收尾逻辑）：
    ///
    /// - 停止请求（`结束执行` 返回 true）：只继续此前因并发位不足记录的等待清理起点，
    ///   并清空记录；**停止本身不推进队列**，且不受 `完成后自动调度队列` 门控；
    /// - 自然结束：从完成任务位置（`IndexOf(task)`）继续；`完成后自动调度队列=false` 不触发。
    ///
    /// 返回并消费的起点由调用方交给 [`Self::request_schedule`]。
    fn take_schedule_start_after_task_end(
        &mut self,
        index: usize,
        was_manual_stop: bool,
        schedule_after_completion: bool,
    ) -> Option<usize> {
        if was_manual_stop {
            self.waiting_cleanup_start.take()
        } else if schedule_after_completion {
            self.waiting_cleanup_start = None;
            Some(index)
        } else {
            self.waiting_cleanup_start = None;
            None
        }
    }

    /// 全部「进行中」任务 ID（正在处理/已暂停/执行中；含断开任务）。
    fn active_task_ids(&self) -> Vec<TaskId> {
        self.tasks
            .iter()
            .filter(|task| task.state.is_running_like() || task.is_executing())
            .map(|task| task.id.clone())
            .collect()
    }

    // ---- 任务启动 / 阶段执行 ----

    // ---- 输出根强制 ----

    /// 计算**创建期**任务的最终输出（纯计算，不修改任务/文件系统）：
    ///
    /// - 预设任务且输出为空或标记为自动命名：按预设重算自动命名（与启动时
    ///   `reserve_output` 同一算法，仅用于创建校验，不改写 `Task.output`）；
    /// - 其余取 `Task.output`（显式输出/命令行任务）；
    /// - 空输出或命名算法返回空路径（非正常输出用法/完全自己写）→ `None`。
    fn final_output_for_task(&self, task: &Task) -> Option<PathBuf> {
        let auto_name =
            task.preset.is_some() && (task.output.as_os_str().is_empty() || task.output_auto_named);
        if auto_name {
            let preset = task.preset.as_deref()?;
            let path = crate::command::output::compute_output_path(
                preset,
                &task.input,
                &HashSet::new(),
                SystemTime::now(),
            );
            (!path.as_os_str().is_empty()).then_some(path)
        } else if task.output.as_os_str().is_empty() {
            None
        } else {
            Some(task.output.clone())
        }
    }

    /// 计算**恢复期**任务的最终输出：`Task.output` 非空时直接使用（覆盖已完成/已停止等
    /// 历史状态的已确定输出）；输出为空（如未开始的自动命名任务）时按预设重算自动命名。
    fn restored_output_for_task(&self, task: &Task) -> Option<PathBuf> {
        if !task.output.as_os_str().is_empty() {
            return Some(task.output.clone());
        }
        let preset = task.preset.as_deref()?;
        let path = crate::command::output::compute_output_path(
            preset,
            &task.input,
            &HashSet::new(),
            SystemTime::now(),
        );
        (!path.as_os_str().is_empty()).then_some(path)
    }

    /// 按输出根策略校验候选路径：`Unrestricted` 直接通过（不触碰文件系统）；根配置无效时
    /// fail-closed；`None` 表示无输出路径（仅 `Enforced` 放行）。
    fn validate_output_roots_path(&self, path: Option<&Path>) -> Result<(), String> {
        match &self.output_roots {
            OutputRootPolicy::Unrestricted => Ok(()),
            OutputRootPolicy::Invalid(error) => Err(error.to_string()),
            OutputRootPolicy::Enforced(roots) => match path {
                None => Ok(()),
                Some(path) => roots
                    .validate_output(path)
                    .map(|_| ())
                    .map_err(|error| error.to_string()),
            },
        }
    }

    /// 创建时校验任务最终输出（自动命名按预设重算）；`Unrestricted` 不触碰文件系统。
    fn validate_task_output_roots(&self, task: &Task) -> Result<(), String> {
        if matches!(self.output_roots, OutputRootPolicy::Unrestricted) {
            return Ok(());
        }
        let path = self.final_output_for_task(task);
        self.validate_output_roots_path(path.as_deref())
    }

    /// 恢复时校验任务最终输出（所有状态；`Task.output` 优先，为空时按预设重算）；
    /// `Unrestricted` 不触碰文件系统。
    fn validate_restored_output_roots(&self, task: &Task) -> Result<(), String> {
        if matches!(self.output_roots, OutputRootPolicy::Unrestricted) {
            return Ok(());
        }
        let path = self.restored_output_for_task(task);
        self.validate_output_roots_path(path.as_deref())
    }

    /// 启动/恢复续写前校验已确定的最终输出（使用实际 `Task.output`，不重算自动命名）；
    /// `Unrestricted` 直接通过。
    fn validate_existing_output_roots(&self, task: &Task) -> Result<(), String> {
        if matches!(self.output_roots, OutputRootPolicy::Unrestricted) {
            return Ok(());
        }
        let path = (!task.output.as_os_str().is_empty()).then_some(task.output.as_path());
        self.validate_output_roots_path(path)
    }

    /// 输出根拒绝收尾：任务置 `Error` + 系统日志（含消息与路径）+ `TaskUpdated`/`TaskLog`；
    /// 不启动子进程、不改写/删除/迁移文件、不进入失败清理；计入 `BatchCompleted` 失败。
    fn reject_output_root(&mut self, index: usize, message: String) {
        let id = self.tasks[index].id.clone();
        let task = &mut self.tasks[index];
        task.set_startup_error(Some(message.clone()));
        // 输出根拒绝不是运行期失败：不生成失败摘要，也不触发失败输出清理。
        task.failure = None;
        task.log
            .append_system("", format!("[ffmpegfreeui-rs] {message}"));
        task.state = TaskState::Error;
        self.stats.errors += 1;
        // 即使本批没有任何任务真正启动，也要让整批完成提示按失败上报。
        self.completion_had_error = true;
        self.completion_pending = true;
        self.mark_task_dirty(&id);
        self.notify_updated(&id);
        self.mark_snapshot();
        self.emit_task_log_snapshot(index);
    }

    fn begin_task(&mut self, id: &TaskId) -> bool {
        let Some(index) = self.find_index(id) else {
            return false;
        };
        if !self.tasks[index].can_start() {
            return false;
        }
        // 分段运行时：启动前校验必须早于任何目录/进程/帧服务器脚本。
        // 冲突检查先于一切（`segment::conflict` 为唯一语义入口；不得落入命令生成的防御性
        // `InvalidIndex`）；仅主要编码任务 + 存在的本地文件；输出安全由 `reserve_output` 负责。
        let segment_requested = self.tasks[index].preset.as_deref().is_some_and(enabled);
        if segment_requested {
            let Some(preset) = self.tasks[index].preset.as_deref() else {
                unreachable!("segment_requested 仅在有预设时为真");
            };
            if let Some(conflict) = conflict(preset) {
                self.fail_to_start(index, conflict.message());
                return false;
            }
            if self.tasks[index].ffmpeg_feature != FfmpegFeature::PrimaryEncode
                || !self.tasks[index].input.is_file()
            {
                self.fail_to_start(index, "分段编码仅适用于本地文件的标准编码任务".to_owned());
                return false;
            }
        }
        // 任务级临时产物登记器提前创建：帧服务器脚本在任务开始时写出，任何后续启动失败
        // （生成失败/计划生成失败/执行令牌失效）都必须回滚，不能留下脚本残留。
        let mut cleanup = TempCleanup::new();
        if let Ok(metadata) = fs::metadata(&self.tasks[index].input) {
            self.tasks[index].input_size = metadata.len();
        }
        // 启动前统一预留输出（自动命名重算、同输出互斥、输出==输入、无输出/容器）。
        if let Err(message) = self.reserve_output(index) {
            if message.starts_with(OUTPUT_OUT_OF_ROOT_MESSAGE) {
                // 输出根拒绝：系统日志 + 不进入失败清理；任务 Error 且不 spawn。
                self.reject_output_root(index, message);
            } else {
                self.fail_to_start(index, message);
            }
            return false;
        }
        let dirty_id = self.tasks[index].id.clone();
        self.mark_task_dirty(&dirty_id);
        if segment_requested {
            // 分段任务：不经普通 `build_plan`/帧服务器脚本/自动输出目录创建；建立运行态后
            // 由异步 `LoadIndex` 动作推进（检查点目录在索引/短片回退判断后才创建）。
            let Some(preset) = self.tasks[index].preset.clone() else {
                unreachable!("segment_requested 仅在有预设时为真");
            };
            return self.begin_segment_task(index, preset, cleanup);
        }
        let preset = self.tasks[index].preset.clone();
        // 3FUI `编码队列_v6.vb:783,812-819`：任务开始前创建「输出位置 + 保留子文件夹结构」目录。
        if let Some(preset) = preset.as_ref() {
            // 3FUI 只在自动命名输出（计算输出位置时）创建输出目录；手动指定输出不创建。
            if self.tasks[index].output_auto_named
                && !self.tasks[index].output.as_os_str().is_empty()
                && let Err(error) = crate::command::output::create_output_directory(
                    preset,
                    &self.tasks[index].input,
                    &self.tasks[index].output,
                )
            {
                self.fail_to_start(index, format!("创建输出目录失败：{error}"));
                return false;
            }
        }
        // 3FUI `编码任务_v6.vb:810-826`：执行前按模板生成任务专属帧服务器脚本
        // （文件名带任务 ID 后缀，命令里的 `.avs/.vpy` 路径因此存在）。
        if let Some(preset) = preset {
            let input = self.tasks[index].input.clone();
            let base_dir = frame_server_template_base_dir();
            match crate::command::frameserver::generate_frameserver_scripts(
                &preset,
                &input,
                self.tasks[index].id.as_str(),
                &base_dir,
            ) {
                // 3FUI `编码任务_v6.vb:541,922-928`：任务结束（成功/失败/停止）删除本任务脚本。
                // 生成成功后立即登记到任务级清理器；启动中途失败时由 `cleanup` 的 `Drop` 回滚。
                Ok(scripts) => register_frameserver_scripts(&mut cleanup, &scripts),
                Err(error) => {
                    self.fail_to_start(index, error.to_string());
                    return false;
                }
            }
        }
        // 任务开始时按 `task.ffmpeg_feature` 解析一次；本次执行（探针/重建步骤/二压/合并）
        // 全部沿用该快照，期间设置重载不影响运行中任务；新任务使用新表。
        let programs = self
            .config
            .feature_programs
            .get(self.tasks[index].ffmpeg_feature)
            .clone();
        let plan_stages = match self.build_plan(index, &programs) {
            Ok(stages) => stages,
            Err(message) => {
                self.fail_to_start(index, message);
                return false;
            }
        };
        let token = self.tasks[index].begin_execution();
        if !token.is_valid() {
            return false;
        }

        self.tasks[index].log.clear();
        self.tasks[index].steps = plan_stages.iter().map(stage_to_step).collect();
        if self.tasks[index].command_line.is_some()
            && let Some(step) = self.tasks[index].steps.first_mut()
        {
            // 3FUI 命令行任务步骤显示名为「命令行」（不是「编码」）。
            step.display_name = "命令行".to_owned();
        }
        self.tasks[index].current_step = 0;
        self.tasks[index].progress = Progress::default();
        self.tasks[index].process_id = None;
        if !self.completion_pending {
            self.completion_had_error = false;
        }
        self.completion_pending = true;
        register_plan_temp(&mut cleanup, &plan_stages);
        let display_name = self.tasks[index].display_name();
        self.tasks[index]
            .log
            .append_system("", format!("[ffmpegfreeui-rs] 任务开始：{display_name}"));
        let mut runtime = RunningTask {
            token,
            programs,
            child: None,
            parser: ProgressParser::new(),
            diagnostic: DiagnosticSession::new(),
            cleanup,
            cleanup_candidate: None,
            plan_stages,
            last_progress_emit: Instant::now(),
            progress_dirty: false,
            last_log_seq: 0,
            last_structure_version: 0,
            last_progress_seq: None,
            segment: None,
        };
        if !self.spawn_current_stage(index, &mut runtime) {
            self.finalize_task(index, runtime, TaskOutcome::Failed);
            return false;
        }
        self.running.insert(id.clone(), runtime);
        self.notify_updated(id);
        self.mark_snapshot();
        true
    }

    fn fail_to_start(&mut self, index: usize, message: String) {
        self.tasks[index].set_startup_error(Some(message.clone()));
        self.tasks[index].log.append("", message, true);
        // 启动准备失败（预留/目录/脚本/计划/校验）：不产生弹窗失败信息。
        self.tasks[index].failure = None;
        self.tasks[index].state = TaskState::Error;
        self.stats.errors += 1;
        self.completion_had_error = true;
        let id = self.tasks[index].id.clone();
        self.mark_task_dirty(&id);
        self.notify_updated(&id);
        self.mark_snapshot();
        // 启动准备失败没有 `running` 泵/收尾链路，必须显式把失败日志作为全量重建事件送达 UI。
        self.emit_task_log_snapshot(index);
        // 启动准备失败（输出预留/目录/脚本/计划）不得卡住队列：推进自动调度。
        self.request_schedule(index);
    }

    /// 启动前预留输出（3FUI `为任务保留输出文件`）。
    ///
    /// - 无预设且无输出：无预留；
    /// - 预设存在且（输出为空或由自动命名生成）→ 每次启动重算自动命名：避让其它
    ///   运行中/执行中任务的输出、可自动开始的待启动任务输出（仅自动命名时），以及
    ///   已被文件/目录占用的候选；结果写回任务输出并标记为自动命名；
    /// - 候选为空时：仅「预设 + 常规输出用法 + 无完全自己写」失败（未指定输出/容器）；
    /// - 同输出互斥：任何带候选输出的任务（含手动输出/命令行任务）与其它运行中/执行中
    ///   任务输出比较键相等 → 拒绝；
    /// - 输出==输入：仅「预设 + 常规输出用法 + 无完全自己写」拒绝；
    /// - 输出根强制（`EngineConfig::output_roots` 为 `Some` 时）：已确定的最终输出（自动
    ///   命名候选或显式输出）必须落在允许根内，否则拒绝且不改写任务输出；根配置无效时
    ///   fail-closed（所有输出拒绝）。`None` 时完全跳过、不触碰文件系统。
    fn reserve_output(&mut self, index: usize) -> Result<(), String> {
        // 输出根配置无效：fail-closed，所有输出拒绝（消息以统一前缀开头，由 begin_task
        // 区分输出根拒绝与既有预留错误）。
        if let OutputRootPolicy::Invalid(error) = &self.output_roots {
            return Err(error.to_string());
        }
        let preset = self.tasks[index].preset.clone();
        let auto_name = preset.is_some()
            && (self.tasks[index].output.as_os_str().is_empty()
                || self.tasks[index].output_auto_named);
        // 占用集合：其它「正在处理/已暂停」或「正在执行」任务的非空输出（比较键）。
        let mut occupied_keys: HashSet<PathBuf> = HashSet::new();
        for (other, task) in self.tasks.iter().enumerate() {
            if other == index || task.output.as_os_str().is_empty() {
                continue;
            }
            if task.state.is_running_like() || task.is_executing() {
                occupied_keys.insert(output_compare_key(&task.output));
            }
        }
        let candidate = if auto_name {
            // 自动命名保留集合：占用集合 + 可自动开始的待启动任务（仅自动命名时）。
            let mut reserved: HashSet<PathBuf> = HashSet::new();
            for (other, task) in self.tasks.iter().enumerate() {
                if other == index || task.output.as_os_str().is_empty() {
                    continue;
                }
                let occupies = task.state.is_running_like() || task.is_executing();
                let auto_startable = task.state == TaskState::Pending
                    && task.schedule_after_completion
                    && task.can_auto_start();
                if occupies || auto_startable {
                    reserved.insert(task.output.clone());
                }
            }
            let Some(preset) = preset.as_ref() else {
                unreachable!("auto_name 仅在有预设时为真");
            };
            let input = self.tasks[index].input.clone();
            let path = crate::command::output::compute_output_path(
                preset,
                &input,
                &reserved,
                SystemTime::now(),
            );
            if path.as_os_str().is_empty() {
                // 非正常输出用法 / 完全自己写不预留也不报错；仅常规输出缺少容器/路径才失败。
                if preset.output_file_param_usage == OutputFileParamUsage::Normal
                    && preset.custom_full_command.trim().is_empty()
                {
                    return Err("未指定输出文件或输出容器，无法开始任务".to_owned());
                }
                return Ok(());
            }
            path
        } else {
            let output = self.tasks[index].output.clone();
            if output.as_os_str().is_empty() {
                // 无预设且输出为空：无预留。
                return Ok(());
            }
            output
        };
        let output_key = output_compare_key(&candidate);
        if occupied_keys.contains(&output_key) {
            return Err(format!(
                "另一个任务正在写入同一输出文件：{}",
                candidate.display()
            ));
        }
        if let Some(preset) = preset.as_ref()
            && preset.output_file_param_usage == OutputFileParamUsage::Normal
            && preset.custom_full_command.trim().is_empty()
            && output_key == output_compare_key(&self.tasks[index].input)
        {
            if enabled(preset) {
                return Err("分段输出不能覆盖原片".to_owned());
            }
            return Err("输出文件不能与输入文件相同，请修改输出位置或自动命名方式".to_owned());
        }
        // 输出根强制：只校验已确定的最终输出（自动命名候选/显式输出），不改变命名算法与
        // 任务输出路径；在写回自动命名结果之前校验，拒绝时不改写任务输出。
        if let OutputRootPolicy::Enforced(roots) = &self.output_roots
            && let Err(error) = roots.validate_output(&candidate)
        {
            return Err(error.to_string());
        }
        if auto_name {
            self.tasks[index].output = candidate;
            self.tasks[index].output_auto_named = true;
        }
        Ok(())
    }

    fn build_plan(
        &self,
        index: usize,
        programs: &FeaturePrograms,
    ) -> Result<Vec<GeneratedStage>, String> {
        let task = &self.tasks[index];
        let feature = task.ffmpeg_feature;
        if let Some(argv) = &task.command_line {
            // 3FUI 命令行任务只有一个「命令行」步骤（`编码任务_v6.vb:515-521`）。
            let mut stage =
                GeneratedStage::new(CommandStage::NormalSingle, crate::queue::display_argv(argv));
            stage.program = programs.ffmpeg.clone();
            stage.argv = argv.clone();
            return Ok(vec![stage]);
        }
        let Some(preset) = task.preset.as_ref() else {
            return Err("任务缺少预设与命令行，无法生成执行计划".to_owned());
        };
        // 输出为空：仅「正常使用输出文件」才必须拒绝（ffmpeg 会以空参数结尾立即失败）。
        // 3FUI 的「不附加输出 / 声明丢弃输出」允许空路径，plan 会按对应语义生成命令。
        if task.output.as_os_str().is_empty()
            && preset.output_file_param_usage == OutputFileParamUsage::Normal
            && preset.custom_full_command.trim().is_empty()
        {
            return Err("未指定输出文件或输出容器，无法开始任务".to_owned());
        }
        let mut plan = self.config.planner.plan_with_scripts_for(
            feature,
            preset,
            &task.input,
            &task.output,
            task.media_duration,
            task.id.as_str(),
        );
        if task.media_duration.is_some() {
            plan.stages
                .retain(|stage| stage.stage != CommandStage::ProbeDuration);
        }
        for stage in &mut plan.stages {
            if stage.stage == CommandStage::ProbeDuration && stage.argv.is_empty() {
                let generated = self.config.planner.probe_duration_for(feature, &task.input);
                // 探针阶段使用本次执行快照中该功能的 ffprobe（ffprobe 成功后重建步骤沿用）。
                stage.program = programs.ffprobe.clone();
                stage.argv = generated.argv;
                stage.display = generated.display;
                stage.needs_duration = generated.needs_duration;
            }
        }
        if plan.stages.is_empty() {
            return Err("没有可执行的编码步骤".to_owned());
        }
        Ok(plan.stages)
    }

    // ---- 分段运行时（引擎车道 6）----

    /// 分段任务开始：计算检查点键/目录、清空步骤/进度，建立运行态并异步读取索引。
    ///
    /// 前置（冲突/功能/本地输入/输出安全）已由 `begin_task`/`reserve_output` 校验；
    /// 此处不生成帧服务器脚本、不创建输出目录/检查点目录（目录在索引或扫描短片判断后
    /// 才创建）；任何键/元数据失败走启动失败（无弹窗摘要、无清理）。
    fn begin_segment_task(
        &mut self,
        index: usize,
        preset: Arc<PresetV6>,
        cleanup: TempCleanup,
    ) -> bool {
        let input = self.tasks[index].input.clone();
        let output = self.tasks[index].output.clone();
        if output.as_os_str().is_empty() {
            self.fail_to_start(index, "未指定输出文件或输出容器，无法开始任务".to_owned());
            return false;
        }
        let programs = self
            .config
            .feature_programs
            .get(self.tasks[index].ffmpeg_feature)
            .clone();
        let input_abs = match path_abs_lexical(&input) {
            Ok(path) => path,
            Err(error) => {
                self.fail_to_start(index, format!("分段检查点键计算失败：{error}"));
                return false;
            }
        };
        let input_meta = match fs::metadata(&input_abs) {
            Ok(meta) => meta,
            Err(error) => {
                self.fail_to_start(index, format!("无法读取输入文件信息：{error}"));
                return false;
            }
        };
        let input_mtime = match input_meta.modified() {
            Ok(time) => unix_time_ns(crate::time::from_std_system_time(time)),
            Err(error) => {
                self.fail_to_start(index, format!("无法读取输入文件修改时间：{error}"));
                return false;
            }
        };
        let output_abs = match path_abs_lexical(&output) {
            Ok(path) => path,
            Err(error) => {
                self.fail_to_start(index, format!("分段检查点键计算失败：{error}"));
                return false;
            }
        };
        // ffmpeg 实际路径与 mtime 参与键；ffprobe 缺失/ffmpeg 缺失不在启动前预检
        // 文件元数据不可读时 mtime 记 0，路径仍参与键。
        let ffmpeg_mtime = fs::metadata(&programs.ffmpeg)
            .ok()
            .and_then(|meta| meta.modified().ok())
            .map(crate::time::from_std_system_time)
            .map(unix_time_ns)
            .unwrap_or(0);
        let input_text = input_abs.to_string_lossy().into_owned();
        let ffmpeg_text = programs.ffmpeg.to_string_lossy().into_owned();
        let key = checkpoint_key(&CheckpointKeyInputs {
            version: 1,
            task_id: self.tasks[index].id.as_str(),
            input_path: &input_text,
            input_size: input_meta.len(),
            input_mtime_utc_ns: input_mtime,
            preset: &preset,
            ffmpeg_path: &ffmpeg_text,
            ffmpeg_mtime_utc_ns: ffmpeg_mtime,
        });
        let folder = checkpoint_dir(&output_abs, &key);
        let index_path = folder.join("index.json");
        let manifest_path = folder.join("video.ffconcat");

        let token = self.tasks[index].begin_execution();
        if !token.is_valid() {
            return false;
        }
        self.tasks[index].log.clear();
        self.tasks[index].steps = Vec::new();
        self.tasks[index].current_step = -1;
        self.tasks[index].progress = Progress::default();
        self.tasks[index].process_id = None;
        self.tasks[index].failure = None;
        if !self.completion_pending {
            self.completion_had_error = false;
        }
        self.completion_pending = true;
        let display_name = self.tasks[index].display_name();
        self.tasks[index]
            .log
            .append_system("", format!("[ffmpegfreeui-rs] 任务开始：{display_name}"));
        let mut runtime = RunningTask {
            token,
            programs: programs.clone(),
            child: None,
            parser: ProgressParser::new(),
            diagnostic: DiagnosticSession::new(),
            cleanup,
            cleanup_candidate: None,
            plan_stages: Vec::new(),
            last_progress_emit: Instant::now(),
            progress_dirty: false,
            last_log_seq: 0,
            last_structure_version: 0,
            last_progress_seq: None,
            segment: Some(SegmentRun::new(programs, folder, index_path, manifest_path)),
        };
        if let Some(segment) = runtime.segment.as_mut() {
            let token = segment.next_wait_token();
            let handle = self
                .config
                .segment_io
                .load_index(&segment.index_path, Arc::clone(&segment.cancel));
            segment.wait = Some(SegmentIoWait::LoadIndex { token, handle });
            segment.action = Some(SegmentAction::LoadIndex);
        }
        let id = self.tasks[index].id.clone();
        self.running.insert(id.clone(), runtime);
        self.notify_updated(&id);
        self.mark_snapshot();
        true
    }

    /// 分段准备/运行失败：写错误日志、清空失败弹窗摘要、标记失败，返回收尾结果。
    fn segment_fail(&mut self, index: usize, message: &str) -> Option<TaskOutcome> {
        let stage_name = self.task_stage_name(index);
        self.tasks[index].log.append_with_category(
            &stage_name,
            format!("[ffmpegfreeui-rs] {message}"),
            LogCategory::Error,
            true,
        );
        self.tasks[index].failure = None;
        self.tasks[index].mark_failed();
        Some(if self.tasks[index].manual_stop {
            TaskOutcome::Stopped
        } else {
            TaskOutcome::Failed
        })
    }

    /// 设置单步分段阶段（步骤列表仅当前子步骤；`current_step=0`）。
    fn segment_spawn_stage(
        &mut self,
        index: usize,
        runtime: &mut RunningTask,
        stage: GeneratedStage,
        display: &str,
        action: SegmentAction,
    ) -> bool {
        if let Some(segment) = runtime.segment.as_mut() {
            segment.action = Some(action);
        }
        runtime.plan_stages = vec![stage];
        let mut step = stage_to_step(&runtime.plan_stages[0]);
        step.display_name = display.to_owned();
        self.tasks[index].steps = vec![step];
        self.tasks[index].current_step = 0;
        self.spawn_current_stage(index, runtime)
    }

    /// 启动最短时长探测（ffprobe 获取时长；stdout 只进累加行）。
    fn start_segment_min_duration_probe(
        &mut self,
        index: usize,
        runtime: &mut RunningTask,
    ) -> bool {
        let stage =
            GeneratedStage::from_command_stage(&probe_duration_command(&self.tasks[index].input));
        if let Some(segment) = runtime.segment.as_mut() {
            segment.begin_duration_probe();
            segment.phase = SegmentPhase::Preparing;
        }
        self.segment_spawn_stage(
            index,
            runtime,
            stage,
            "FFprobe 获取时长",
            SegmentAction::MinDurationProbe,
        )
    }

    /// 启动原片扫描（ffprobe；stdout 只进 `ScanAccumulator`）。
    fn start_segment_scan(&mut self, index: usize, runtime: &mut RunningTask) -> bool {
        let stage = GeneratedStage::from_command_stage(&scan_probe_stage(&self.tasks[index].input));
        if let Some(segment) = runtime.segment.as_mut() {
            segment.begin_scan();
            segment.phase = SegmentPhase::Preparing;
        }
        self.segment_spawn_stage(
            index,
            runtime,
            stage,
            "检查原片帧时间戳",
            SegmentAction::Scan,
        )
    }

    /// 启动第 `segment_index` 段的视频编码（ffmpeg；写入 `writing.mp4`）。
    fn start_segment_encode(
        &mut self,
        index: usize,
        runtime: &mut RunningTask,
        segment_index: usize,
    ) -> bool {
        let Some(preset) = self.tasks[index].preset.clone() else {
            self.segment_fail(index, "任务缺少预设，无法分段编码");
            return false;
        };
        let input = self.tasks[index].input.clone();
        let (folder, span, data) = {
            let Some(segment) = runtime.segment.as_ref() else {
                return false;
            };
            let Some(span) = segment.spans.get(segment_index).cloned() else {
                self.segment_fail(index, "分段布局缺少当前段");
                return false;
            };
            let Some(data) = segment.index.clone() else {
                self.segment_fail(index, "分段索引缺失");
                return false;
            };
            (segment.folder.clone(), span, data)
        };
        let temp = folder.join("writing.mp4");
        let stage = match segment_encode_stage(&preset, &input, &temp, &span, &data) {
            Ok(stage) => GeneratedStage::from_command_stage(&stage),
            Err(error) => {
                self.segment_fail(index, &format!("分段编码命令生成失败：{error}"));
                return false;
            }
        };
        let display = format!(
            "视频分段 {}（帧 {}–{}）",
            segment_index + 1,
            span.first_frame + 1,
            span.last_frame
        );
        if let Some(segment) = runtime.segment.as_mut() {
            segment.active_index = Some(segment_index);
            segment.active_span = Some(span);
            segment.phase = SegmentPhase::Encoding;
        }
        self.segment_spawn_stage(
            index,
            runtime,
            stage,
            &display,
            SegmentAction::EncodeSegment,
        )
    }

    /// 启动临时分段 `writing.mp4` 的结构校验（ffprobe；stdout 只进 `ValidateAccumulator`）。
    fn start_segment_validate(
        &mut self,
        index: usize,
        runtime: &mut RunningTask,
        segment_index: usize,
    ) -> bool {
        let Some(folder) = runtime
            .segment
            .as_ref()
            .map(|segment| segment.folder.clone())
        else {
            return false;
        };
        let temp = folder.join("writing.mp4");
        let stage = GeneratedStage::from_command_stage(&validate_segment_stage(&temp));
        if let Some(segment) = runtime.segment.as_mut() {
            segment.begin_validate();
            segment.phase = SegmentPhase::Encoding;
            segment.active_index = Some(segment_index);
        }
        self.segment_spawn_stage(
            index,
            runtime,
            stage,
            "核对分段帧数和时间戳",
            SegmentAction::ValidateSegment,
        )
    }

    /// 启动合并阶段（普通单次步骤：`合并视频并处理音频`）。
    fn start_segment_merge(&mut self, index: usize, runtime: &mut RunningTask) -> bool {
        let Some(preset) = self.tasks[index].preset.clone() else {
            self.segment_fail(index, "任务缺少预设，无法合并分段");
            return false;
        };
        let input = self.tasks[index].input.clone();
        let output = self.tasks[index].output.clone();
        let Some(manifest_path) = runtime
            .segment
            .as_ref()
            .map(|segment| segment.manifest_path.clone())
        else {
            return false;
        };
        let plan = generate_merge_plan(
            &preset,
            &input,
            &output,
            &manifest_path,
            self.tasks[index].id.as_str(),
        );
        let Some(stage) = plan.stages.first() else {
            self.segment_fail(index, "合并阶段生成失败");
            return false;
        };
        let stage = GeneratedStage::from_command_stage(stage);
        if let Some(segment) = runtime.segment.as_mut() {
            segment.action = Some(SegmentAction::Merge);
            segment.phase = SegmentPhase::Merging;
        }
        self.segment_spawn_stage(
            index,
            runtime,
            stage,
            "合并视频并处理音频",
            SegmentAction::Merge,
        )
    }

    /// 接受索引（加载/扫描成功）：计算布局、设置媒体总时长、短片回退或准备检查点目录。
    fn segment_accept_index(
        &mut self,
        index: usize,
        runtime: &mut RunningTask,
        loaded: SegmentIndex,
    ) -> Option<TaskOutcome> {
        let minutes = self.tasks[index]
            .preset
            .as_deref()
            .map(|preset| preset.video_segment_minutes)
            .unwrap_or(0);
        let min_minutes = self.tasks[index]
            .preset
            .as_deref()
            .map(|preset| preset.video_segment_min_minutes)
            .unwrap_or(0);
        let spans = match layout(&loaded, minutes) {
            Ok(spans) => spans,
            Err(error) => {
                return self.segment_fail(index, &format!("分段布局计算失败：{error}"));
            }
        };
        if let Some(segment) = runtime.segment.as_mut() {
            segment.index = Some(loaded.clone());
            segment.spans = spans;
            segment.next_index = 0;
            segment.merged_count = 0;
            segment.phase = SegmentPhase::Preparing;
        }
        self.tasks[index].media_duration = Some(loaded.duration_seconds);
        let id = self.tasks[index].id.clone();
        self.mark_task_dirty(&id);
        if is_short_input(loaded.duration_seconds, min_minutes) {
            // 短片（加载索引/扫描）：直接回退普通编码；不创建检查点目录、不清理既有目录。
            return self.segment_fallback(index, runtime);
        }
        self.segment_prepare_checkpoint(index, runtime)
    }

    /// 准备检查点：创建目录（含父目录）并记录日志，然后原子保存当前索引（异步）。
    fn segment_prepare_checkpoint(
        &mut self,
        index: usize,
        runtime: &mut RunningTask,
    ) -> Option<TaskOutcome> {
        let folder = runtime
            .segment
            .as_ref()
            .map(|segment| segment.folder.clone())?;
        let folder_ready = runtime
            .segment
            .as_ref()
            .is_some_and(|segment| segment.folder_ready);
        if !folder_ready {
            if let Err(error) = fs::create_dir_all(&folder) {
                let message = format!("创建检查点目录失败：{}（{error}）", folder.display());
                return self.segment_fail(index, &message);
            }
            if let Some(segment) = runtime.segment.as_mut() {
                segment.folder_ready = true;
            }
            let stage_name = self.task_stage_name(index);
            self.tasks[index].log.append_system(
                &stage_name,
                format!("[ffmpegfreeui-rs] 检查点目录：{}", folder.display()),
            );
        }
        let Some(index_value) = runtime
            .segment
            .as_ref()
            .and_then(|segment| segment.index.clone())
        else {
            return self.segment_fail(index, "分段索引无效");
        };
        let bytes = match serde_json::to_vec(&index_value) {
            Ok(bytes) => bytes,
            Err(error) => {
                return self.segment_fail(index, &format!("序列化检查点索引失败：{error}"));
            }
        };
        let segment = runtime.segment.as_mut()?;
        let token = segment.next_wait_token();
        let handle = self.config.segment_io.save_index(
            &segment.index_path,
            bytes,
            Arc::clone(&segment.cancel),
        );
        segment.wait = Some(SegmentIoWait::SaveIndex {
            token,
            next: SaveIndexNext::RunLoop,
            handle,
        });
        segment.action = Some(SegmentAction::SaveIndex);
        None
    }

    /// 段循环：按索引复用/哈希/编码推进；全部完成写清单；进入合并或异步等待。
    fn segment_enter_loop(
        &mut self,
        index: usize,
        runtime: &mut RunningTask,
    ) -> Option<TaskOutcome> {
        let step = {
            let segment = runtime.segment.as_ref()?;
            if segment.next_index >= segment.spans.len() {
                let data = match segment.index.as_ref() {
                    Some(data) => data,
                    None => return self.segment_fail(index, "分段索引无效"),
                };
                SegmentLoopStep::Manifest {
                    path: segment.manifest_path.clone(),
                    text: manifest_text(data, &segment.spans),
                }
            } else {
                let segment_index = segment.next_index;
                let part = segment.folder.join(format!("{segment_index:06}.mp4"));
                let expected = segment
                    .index
                    .as_ref()
                    .and_then(|data| data.checksums.get(segment_index).cloned());
                match expected {
                    Some(_) if part.is_file() => SegmentLoopStep::HashReuse {
                        index: segment_index,
                        part,
                    },
                    Some(_) => SegmentLoopStep::Encode {
                        index: segment_index,
                        truncate: true,
                    },
                    None => SegmentLoopStep::Encode {
                        index: segment_index,
                        truncate: false,
                    },
                }
            }
        };
        match step {
            SegmentLoopStep::Manifest { path, text } => {
                if let Some(segment) = runtime.segment.as_mut() {
                    segment.merged_count = segment.spans.len();
                    let token = segment.next_wait_token();
                    let handle = self.config.segment_io.write_manifest(
                        &path,
                        text.into_bytes(),
                        Arc::clone(&segment.cancel),
                    );
                    segment.wait = Some(SegmentIoWait::WriteManifest { token, handle });
                    segment.action = Some(SegmentAction::WriteManifest);
                }
                None
            }
            SegmentLoopStep::HashReuse {
                index: segment_index,
                part,
            } => {
                let segment = runtime.segment.as_mut()?;
                let token = segment.next_wait_token();
                let handle = self
                    .config
                    .segment_io
                    .hash_file(&part, Arc::clone(&segment.cancel));
                segment.wait = Some(SegmentIoWait::Hash {
                    token,
                    purpose: SegmentHashPurpose::ReuseCheck,
                    index: segment_index,
                    handle,
                });
                segment.action = Some(SegmentAction::HashSegment);
                None
            }
            SegmentLoopStep::Encode {
                index: segment_index,
                truncate,
            } => {
                if truncate
                    && let Some(segment) = runtime.segment.as_mut()
                    && let Some(data) = segment.index.as_mut()
                {
                    data.checksums.truncate(segment_index);
                }
                let started = self.start_segment_encode(index, runtime, segment_index);
                if started {
                    None
                } else {
                    Some(TaskOutcome::Failed)
                }
            }
        }
    }

    /// 轮询后台分段 IO 并推进状态机（引擎在无子进程的 tick 中调用；非阻塞）。
    fn segment_poll_io(&mut self, index: usize, runtime: &mut RunningTask) -> Option<TaskOutcome> {
        if self.tasks[index].is_stop_requested() || self.tasks[index].manual_stop {
            if let Some(segment) = runtime.segment.as_mut() {
                segment.cancel();
                segment.discard_wait();
            }
            self.tasks[index].failure = None;
            return Some(TaskOutcome::Stopped);
        }
        if runtime
            .segment
            .as_ref()
            .is_some_and(SegmentRun::is_cancelled)
        {
            if let Some(segment) = runtime.segment.as_mut() {
                segment.cancel();
                segment.discard_wait();
            }
            self.tasks[index].failure = None;
            return Some(TaskOutcome::Stopped);
        }
        let ready = segment_io_ready(runtime)?;
        if let Some(segment) = runtime.segment.as_mut() {
            segment.wait = None;
        }
        match ready {
            SegmentIoReady::LoadIndex(result) => match result {
                Err(message) => self.segment_fail(index, &format!("读取检查点索引失败：{message}")),
                Ok(None) => {
                    if self.segment_min_positive(index) {
                        let started = self.start_segment_min_duration_probe(index, runtime);
                        if started {
                            None
                        } else {
                            Some(TaskOutcome::Failed)
                        }
                    } else {
                        let started = self.start_segment_scan(index, runtime);
                        if started {
                            None
                        } else {
                            Some(TaskOutcome::Failed)
                        }
                    }
                }
                Ok(Some(bytes)) => match serde_json::from_slice::<SegmentIndex>(&bytes) {
                    Ok(loaded) if index_reusable(&loaded) => {
                        self.segment_accept_index(index, runtime, loaded)
                    }
                    Ok(_) => {
                        self.segment_log_system(
                            index,
                            "[ffmpegfreeui-rs] 缺少有效帧率、时长或校验信息，将重新扫描",
                        );
                        let started = self.start_after_missing_index(index, runtime);
                        if started {
                            None
                        } else {
                            Some(TaskOutcome::Failed)
                        }
                    }
                    Err(_) => {
                        self.segment_log_system(
                            index,
                            "[ffmpegfreeui-rs] 检查点索引损坏，将重新扫描原片",
                        );
                        let started = self.start_after_missing_index(index, runtime);
                        if started {
                            None
                        } else {
                            Some(TaskOutcome::Failed)
                        }
                    }
                },
            },
            SegmentIoReady::SaveIndex { next, result } => {
                if let Err(error) = result {
                    return self.segment_fail(index, &format!("保存检查点索引失败：{error}"));
                }
                match next {
                    SaveIndexNext::RunLoop => self.segment_enter_loop(index, runtime),
                    SaveIndexNext::AfterSegment => {
                        let next_index = runtime
                            .segment
                            .as_ref()
                            .and_then(|segment| segment.active_index)
                            .map(|active| active + 1)
                            .unwrap_or(0);
                        if let Some(segment) = runtime.segment.as_mut() {
                            segment.next_index = next_index;
                            segment.active_index = None;
                            segment.active_span = None;
                        }
                        self.segment_enter_loop(index, runtime)
                    }
                }
            }
            SegmentIoReady::WriteManifest(result) => {
                if let Err(error) = result {
                    return self.segment_fail(index, &format!("写入分段清单失败：{error}"));
                }
                let started = self.start_segment_merge(index, runtime);
                if started {
                    None
                } else {
                    Some(TaskOutcome::Failed)
                }
            }
            SegmentIoReady::Hash {
                purpose,
                index: segment_index,
                result,
            } => match purpose {
                SegmentHashPurpose::ReuseCheck => {
                    let expected = runtime
                        .segment
                        .as_ref()
                        .and_then(|segment| {
                            segment
                                .index
                                .as_ref()
                                .and_then(|data| data.checksums.get(segment_index))
                        })
                        .cloned();
                    let reusable = matches!(
                        (&result, &expected),
                        (Ok(hash), Some(expected))
                            if hash.eq_ignore_ascii_case(expected)
                    );
                    if reusable {
                        let last = runtime
                            .segment
                            .as_ref()
                            .and_then(|segment| segment.spans.get(segment_index))
                            .map(|span| span.last_frame)
                            .unwrap_or(0);
                        self.segment_log_system(
                            index,
                            &format!(
                                "[ffmpegfreeui-rs] 复用检查点 {}，已完成 {} 帧",
                                segment_index + 1,
                                last
                            ),
                        );
                        if let Some(segment) = runtime.segment.as_mut() {
                            segment.next_index = segment_index + 1;
                        }
                        self.segment_enter_loop(index, runtime)
                    } else {
                        if let Some(segment) = runtime.segment.as_mut()
                            && let Some(data) = segment.index.as_mut()
                        {
                            data.checksums.truncate(segment_index);
                        }
                        let started = self.start_segment_encode(index, runtime, segment_index);
                        if started {
                            None
                        } else {
                            Some(TaskOutcome::Failed)
                        }
                    }
                }
                SegmentHashPurpose::PostValidate => match result {
                    Err(error) => self.segment_fail(index, &format!("计算分段哈希失败：{error}")),
                    Ok(hash) => {
                        if let Some(segment) = runtime.segment.as_mut()
                            && let Some(data) = segment.index.as_mut()
                        {
                            data.checksums.truncate(segment_index);
                            data.checksums.push(hash);
                        }
                        let segment = runtime.segment.as_mut()?;
                        let Some(bytes) = segment
                            .index
                            .as_ref()
                            .and_then(|data| serde_json::to_vec(data).ok())
                        else {
                            return self.segment_fail(index, "序列化检查点索引失败");
                        };
                        let token = segment.next_wait_token();
                        let handle = self.config.segment_io.save_index(
                            &segment.index_path,
                            bytes,
                            Arc::clone(&segment.cancel),
                        );
                        segment.wait = Some(SegmentIoWait::SaveIndex {
                            token,
                            next: SaveIndexNext::AfterSegment,
                            handle,
                        });
                        segment.action = Some(SegmentAction::SaveIndex);
                        None
                    }
                },
            },
            SegmentIoReady::FinishScan(result) => match result {
                Err(error) => {
                    if let Some(step) = self.tasks[index].current_step_mut() {
                        step.state = StepState::Error;
                    }
                    self.segment_fail(index, &format!("分段扫描失败：{error}"))
                }
                Ok(loaded) => self.segment_accept_index(index, runtime, loaded),
            },
            SegmentIoReady::FinishValidate {
                index: segment_index,
                frames,
                result,
            } => match result {
                Err(error) => {
                    if let Some(step) = self.tasks[index].current_step_mut() {
                        step.state = StepState::Error;
                    }
                    self.segment_fail(index, &format!("分段校验失败：{error}"))
                }
                Ok(header) => {
                    if let Some(segment) = runtime.segment.as_mut()
                        && let Some(data) = segment.index.as_mut()
                        && data.codec_header.is_none()
                    {
                        data.codec_header = Some(header);
                    }
                    let folder = runtime
                        .segment
                        .as_ref()
                        .map(|segment| segment.folder.clone())?;
                    let temp = folder.join("writing.mp4");
                    let part = folder.join(format!("{segment_index:06}.mp4"));
                    if let Err(error) = atomic_replace(&temp, &part) {
                        return self.segment_fail(
                            index,
                            &format!("保存校验后的分段失败：{}（{error}）", part.display()),
                        );
                    }
                    let _ = frames;
                    let segment = runtime.segment.as_mut()?;
                    let token = segment.next_wait_token();
                    let handle = self
                        .config
                        .segment_io
                        .hash_file(&part, Arc::clone(&segment.cancel));
                    segment.wait = Some(SegmentIoWait::Hash {
                        token,
                        purpose: SegmentHashPurpose::PostValidate,
                        index: segment_index,
                        handle,
                    });
                    segment.action = Some(SegmentAction::HashSegment);
                    None
                }
            },
        }
    }

    /// 启动进程前的分段阶段选择：最短时长探测（min>0）或直接扫描。
    fn start_after_missing_index(&mut self, index: usize, runtime: &mut RunningTask) -> bool {
        if self.segment_min_positive(index) {
            self.start_segment_min_duration_probe(index, runtime)
        } else {
            self.start_segment_scan(index, runtime)
        }
    }

    fn segment_min_positive(&self, index: usize) -> bool {
        self.tasks[index]
            .preset
            .as_deref()
            .is_some_and(|preset| preset.video_segment_min_minutes > 0)
    }

    /// 追加系统日志（分段运行态；阶段名取当前步骤）。
    fn segment_log_system(&mut self, index: usize, message: &str) {
        let stage_name = self.task_stage_name(index);
        self.tasks[index].log.append_system(&stage_name, message);
    }

    /// 短片回退普通编码：清空分段运行态、用现有计划端口重建普通计划并从第 0 步执行。
    ///
    /// 不清理任何既有检查点文件；回退后失败/停止走普通路径（不按分段清理）。
    fn segment_fallback(&mut self, index: usize, runtime: &mut RunningTask) -> Option<TaskOutcome> {
        self.segment_log_system(index, "[ffmpegfreeui-rs] 未达到分段时长要求，改用普通编码");
        if let Some(mut segment) = runtime.segment.take() {
            segment.cancel();
            segment.discard_wait();
        }
        let stage_name = self.task_stage_name(index);
        let stages = match self.build_plan(index, &runtime.programs) {
            Ok(stages) => stages,
            Err(message) => {
                self.tasks[index].log.append(
                    &stage_name,
                    format!("[ffmpegfreeui-rs] {message}"),
                    true,
                );
                self.tasks[index].failure = None;
                self.tasks[index].mark_failed();
                return Some(if self.tasks[index].manual_stop {
                    TaskOutcome::Stopped
                } else {
                    TaskOutcome::Failed
                });
            }
        };
        self.tasks[index].steps = stages.iter().map(stage_to_step).collect();
        self.tasks[index].current_step = 0;
        self.tasks[index].progress = Progress::default();
        self.tasks[index].failure = None;
        register_plan_temp(&mut runtime.cleanup, &stages);
        runtime.plan_stages = stages;
        runtime.cleanup_candidate = None;
        runtime.parser = ProgressParser::new();
        runtime.diagnostic = DiagnosticSession::new();
        if !self.spawn_current_stage(index, runtime) {
            return Some(TaskOutcome::Failed);
        }
        None
    }

    /// 分段成功后清理：只删除本次清单引用的段、清单、索引与空目录；失败记日志不改变完成。
    fn segment_cleanup_success(&mut self, index: usize, runtime: &mut RunningTask) {
        let (folder, count) = {
            let Some(segment) = runtime.segment.as_mut() else {
                return;
            };
            if segment.cleanup_done {
                return;
            }
            segment.cleanup_done = true;
            segment.phase = SegmentPhase::Done;
            (segment.folder.clone(), segment.merged_count)
        };
        let stage_name = self.task_stage_name(index);
        let mut messages: Vec<String> = Vec::new();
        for referenced in 0..count {
            let path = folder.join(format!("{referenced:06}.mp4"));
            if let Err(error) = fs::remove_file(&path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                messages.push(format!(
                    "无法清理分段缓存：删除 {} 失败：{error}",
                    path.display()
                ));
            }
        }
        for name in ["video.ffconcat", "index.json"] {
            let path = folder.join(name);
            if let Err(error) = fs::remove_file(&path)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                messages.push(format!(
                    "无法清理分段缓存：删除 {} 失败：{error}",
                    path.display()
                ));
            }
        }
        if let Err(error) = fs::remove_dir(&folder)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            messages.push(format!(
                "无法清理分段缓存：删除目录 {} 失败：{error}",
                folder.display()
            ));
        }
        for message in messages {
            self.tasks[index]
                .log
                .append_system(&stage_name, format!("[ffmpegfreeui-rs] {message}"));
        }
    }

    /// 分段子进程（探测/扫描/编码/校验）成功退出后的推进；返回 `Some` 表示需收尾。
    fn segment_after_child_success(
        &mut self,
        index: usize,
        runtime: &mut RunningTask,
        action: SegmentAction,
    ) -> Option<TaskOutcome> {
        match action {
            SegmentAction::MinDurationProbe => {
                let lines = runtime
                    .segment
                    .as_ref()
                    .map(|segment| segment.duration_lines.clone())
                    .unwrap_or_default();
                let seconds = parse_probe_duration(&lines);
                if let Some(seconds) = seconds {
                    self.tasks[index].media_duration = Some(seconds);
                    let id = self.tasks[index].id.clone();
                    self.mark_task_dirty(&id);
                    self.segment_log_system(
                        index,
                        &format!("[ffmpegfreeui-rs] 已获取媒体总时长：{seconds:.3}s"),
                    );
                }
                let min_minutes = self.tasks[index]
                    .preset
                    .as_deref()
                    .map(|preset| preset.video_segment_min_minutes)
                    .unwrap_or(0);
                if let Some(seconds) = seconds
                    && is_short_input(seconds, min_minutes)
                {
                    return self.segment_fallback(index, runtime);
                }
                let started = self.start_segment_scan(index, runtime);
                if started {
                    None
                } else {
                    Some(TaskOutcome::Failed)
                }
            }
            SegmentAction::Scan => {
                let Some(accumulator) = runtime
                    .segment
                    .as_mut()
                    .and_then(|segment| segment.scan.take())
                else {
                    return self.segment_fail(index, "扫描输出累加器缺失");
                };
                let segment = runtime.segment.as_mut()?;
                let token = segment.next_wait_token();
                let handle = self
                    .config
                    .segment_io
                    .finish_scan(accumulator, Arc::clone(&segment.cancel));
                segment.wait = Some(SegmentIoWait::FinishScan { token, handle });
                None
            }
            SegmentAction::ValidateSegment => {
                let Some((accumulator, segment_index, frames, data)) =
                    runtime.segment.as_mut().and_then(|segment| {
                        let accumulator = segment.validate.take()?;
                        let segment_index = segment.active_index?;
                        let span = segment.active_span.as_ref()?;
                        let frames = span.last_frame.checked_sub(span.first_frame)?;
                        let data = segment.index.clone()?;
                        Some((accumulator, segment_index, frames, data))
                    })
                else {
                    return self.segment_fail(index, "校验输出累加器缺失");
                };
                let segment = runtime.segment.as_mut()?;
                let token = segment.next_wait_token();
                let handle = self.config.segment_io.finish_validate(
                    accumulator,
                    frames,
                    data,
                    Arc::clone(&segment.cancel),
                );
                segment.wait = Some(SegmentIoWait::FinishValidate {
                    token,
                    index: segment_index,
                    frames,
                    handle,
                });
                None
            }
            SegmentAction::EncodeSegment => {
                let Some(segment_index) = runtime
                    .segment
                    .as_ref()
                    .and_then(|segment| segment.active_index)
                else {
                    return self.segment_fail(index, "当前分段序号缺失");
                };
                let started = self.start_segment_validate(index, runtime, segment_index);
                if started {
                    None
                } else {
                    Some(TaskOutcome::Failed)
                }
            }
            _ => None,
        }
    }

    fn spawn_current_stage(&mut self, index: usize, runtime: &mut RunningTask) -> bool {
        let step_index = self.tasks[index].current_step;
        if step_index < 0 {
            runtime.cleanup_candidate = None;
            return false;
        }
        let Some(stage) = runtime.plan_stages.get(step_index as usize).cloned() else {
            runtime.cleanup_candidate = None;
            return false;
        };
        // 每阶段开始时生成该阶段失败/停止的清理候选（普通单次/二压第二遍且阶段开始
        // 输出不存在时才有候选；探测/二压第一遍等一律无候选）。
        // 分段准备阶段（扫描/编码/校验/哈希/索引/清单）失败或停止不得删除任何输出，
        // 只有合并阶段（普通单次）评估清理候选。
        let segment_action = runtime.segment.as_ref().and_then(|segment| segment.action);
        runtime.cleanup_candidate =
            if runtime.segment.is_some() && segment_action != Some(SegmentAction::Merge) {
                None
            } else {
                cleanup_candidate_for_stage(
                    self.tasks[index].preset.as_deref(),
                    self.config.failed_output_delete,
                    stage.stage,
                    &self.tasks[index].output,
                    &self.tasks[index].input,
                )
            };
        let program = if stage.program.as_os_str().is_empty() {
            if stage.stage == CommandStage::ProbeDuration {
                runtime.programs.ffprobe.clone()
            } else {
                runtime.programs.ffmpeg.clone()
            }
        } else {
            stage.program.clone()
        };
        // argv 已由命令规划按 Windows 规则切分。
        let argv = stage.argv.clone();
        let spec = SpawnSpec {
            program: program.clone(),
            argv: argv.clone(),
            cwd: None,
        };
        match self.config.runner.spawn(spec) {
            Ok(child) => {
                let process_id = child.pid();
                runtime.child = Some(child);
                // 每阶段独立诊断会话：新阶段开始时重置，上一阶段的最佳规则/关键日志/延迟状态
                // 不得串入本阶段。
                runtime.diagnostic = DiagnosticSession::new();
                // 3FUI `process.ProcessorAffinity = GetAffinityMask(...)`（`编码任务_v6.vb:580-587`）：
                // 进程刚启动后立刻绑定处理器核心。绑定必须覆盖整棵进程树（Windows 上 ffmpeg
                // 常经包装器 shim 启动，只绑根进程时真正的编码器仍是全核）。
                // 失败写任务日志 **并输出 stderr**（不能只在 UI 任务日志里，否则 CLI/自动化看不到）。
                if self.config.affinity_cores.is_empty() {
                    // 未配置：不绑定、不写日志（3FUI 同）。
                } else {
                    let cores = self.config.affinity_cores.clone();
                    let outcome = match runtime.child.as_mut() {
                        Some(child) => apply_child_affinity(child.as_mut(), &cores),
                        None => Ok(None),
                    };
                    match outcome {
                        Ok(Some(mask)) => {
                            let stage_name = self.task_stage_name(index);
                            self.tasks[index].log.append_system(
                                &stage_name,
                                format!(
                                    "[ffmpegfreeui-rs] 已绑定处理器核心：{}（实测掩码 {mask:#x}）",
                                    format_affinity_cores(&cores)
                                ),
                            );
                        }
                        Ok(None) => {}
                        Err(error) => {
                            let stage_name = self.task_stage_name(index);
                            let message = format!(
                                "[ffmpegfreeui-rs] 设置处理器核心失败：{error}（任务继续，使用系统默认掩码）"
                            );
                            self.tasks[index]
                                .log
                                .append_system(&stage_name, message.clone());
                            eprintln!("[ffmpegfreeui-rs][警告] {message}");
                        }
                    }
                }
                let display = self.tasks[index]
                    .steps
                    .get(step_index as usize)
                    .map(|step| step.display_name.clone())
                    .unwrap_or_else(|| stage_display_name(stage.stage).to_owned());
                // 分段探测/扫描/校验不重置进度，只更新当前阶段名（stdout 不进进度）；
                // 分段编码：总时长=原片时长、当前=段起点（解析值加 offset，首条前百分比 0）；
                // 合并阶段走普通步骤重置逻辑（总时长=原片、当前=0）。
                let segment_probe_action = matches!(
                    segment_action,
                    Some(
                        SegmentAction::MinDurationProbe
                            | SegmentAction::Scan
                            | SegmentAction::ValidateSegment
                    )
                );
                if segment_probe_action {
                    self.tasks[index].progress.stage = display.clone();
                    runtime.parser.progress_mut().stage = display.clone();
                    runtime.progress_dirty = true;
                } else {
                    let mut parser = ProgressParser::new();
                    parser.set_media_duration_hint(MediaDurationHint::from_seconds(
                        self.tasks[index].media_duration,
                    ));
                    if segment_action == Some(SegmentAction::EncodeSegment) {
                        let offset = runtime
                            .segment
                            .as_ref()
                            .and_then(|segment| segment.active_span.as_ref())
                            .map(|span| span.begin_seconds)
                            .unwrap_or(0.0);
                        parser.set_offset(offset);
                        parser.set_effective_total(self.tasks[index].media_duration.unwrap_or(0.0));
                        parser.progress_mut().stage = display.clone();
                        parser.progress_mut().current_seconds = offset;
                    } else {
                        let clip = self.tasks[index]
                            .preset
                            .as_deref()
                            .map(ClipInfo::from_preset);
                        let total = calculate_effective_total(
                            clip.as_ref(),
                            self.tasks[index].media_duration,
                            self.tasks[index].progress.total_seconds,
                        );
                        parser.set_effective_total(total);
                        parser.progress_mut().stage = display.clone();
                    }
                    self.tasks[index].progress = parser.progress().clone();
                    runtime.parser = parser;
                    runtime.progress_dirty = false;
                    runtime.last_progress_emit = Instant::now();
                }
                let program_display =
                    program_display(&self.config, self.tasks[index].ffmpeg_feature, stage.stage);
                // 显示名可能只是 `ffmpeg`（自动探测）或设置里的路径；实际 spawn 的路径
                // 与显示不同时补一行，避免排查「命令看起来一样却失败」时缺少线索。
                let actual_display =
                    crate::queue::format_process_name(&program.display().to_string());
                if actual_display != program_display {
                    self.tasks[index].log.append_system(
                        &display,
                        format!("[ffmpegfreeui-rs] 实际程序：{actual_display}"),
                    );
                }
                if let Some(step) = self.tasks[index].steps.get_mut(step_index as usize) {
                    step.state = StepState::Running;
                    step.actual_program = program_display.clone();
                    step.actual_args = stage.display.clone();
                }
                self.tasks[index].process_id = Some(process_id);
                // 3FUI 持久化 `恢复进程ID/进程启动时间Utc`：进程一启动就记录身份
                // （starttime + boot_id 防 PID 复用），供退出 Detach 后下次启动判定断开。
                self.record_process_identity(index, process_id);
                self.tasks[index].log.append_system(
                    &display,
                    format!(
                        "[ffmpegfreeui-rs] 执行：{} {}",
                        program_display,
                        stage.display.trim()
                    ),
                );
                self.tasks[index]
                    .log
                    .append_system(&display, format!("[ffmpegfreeui-rs] 开始阶段：{display}"));
                let id = self.tasks[index].id.clone();
                self.notify_updated(&id);
                true
            }
            Err(error) => {
                let display = self.tasks[index]
                    .steps
                    .get(step_index as usize)
                    .map(|step| step.display_name.clone())
                    .unwrap_or_default();
                self.tasks[index].log.append(
                    &display,
                    format!("[ffmpegfreeui-rs] 启动进程失败：{error}"),
                    true,
                );
                if let Some(step) = self.tasks[index].steps.get_mut(step_index as usize) {
                    step.state = StepState::Error;
                }
                self.tasks[index].mark_failed();
                // 启动失败由 app 显示缺失 ffmpeg/ffprobe 引导（不是编码失败退出码弹窗）。
                self.tasks[index].failure = Some(TaskFailureSummary::SpawnFailed);
                false
            }
        }
    }

    // ---- 子进程输出泵 ----

    fn pump_tasks(&mut self) {
        let ids: Vec<TaskId> = self.running.keys().cloned().collect();
        for id in ids {
            self.pump_task(&id);
        }
    }

    fn pump_task(&mut self, id: &TaskId) {
        let Some(mut runtime) = self.running.remove(id) else {
            return;
        };
        let Some(index) = self.find_index(id) else {
            return;
        };
        self.drain_output(index, &mut runtime);
        self.emit_task_events(index, &mut runtime);
        let exit_result = match runtime.child.as_mut() {
            Some(child) => child.try_wait(),
            None => Ok(None),
        };
        match exit_result {
            Ok(None) => {
                if runtime.child.is_none() && runtime.segment.is_some() {
                    match self.segment_poll_io(index, &mut runtime) {
                        Some(outcome) => self.finalize_task(index, runtime, outcome),
                        None => {
                            self.running.insert(id.clone(), runtime);
                        }
                    }
                } else {
                    self.running.insert(id.clone(), runtime);
                }
            }
            Ok(Some(exit)) => {
                // 进程已退出：再排空一次输出，然后处理阶段结束。
                self.drain_output(index, &mut runtime);
                self.emit_task_events(index, &mut runtime);
                self.tasks[index].process_id = None;
                // 进程已退出：释放句柄，避免分段等待后台 IO（无子进程）时下一 tick 再次
                // 观测到同一退出码而重复路由阶段完成。
                runtime.child = None;
                self.complete_stage(index, runtime, exit);
            }
            Err(error) => {
                let stage_name = self.task_stage_name(index);
                self.tasks[index].log.append(
                    &stage_name,
                    format!("[ffmpegfreeui-rs] 等待进程失败：{error}"),
                    true,
                );
                // 等待进程失败属于“其它失败路径”：不产生编码失败/缺失引导弹窗信息。
                self.tasks[index].failure = None;
                self.tasks[index].mark_failed();
                self.finalize_task(index, runtime, TaskOutcome::Failed);
            }
        }
    }

    fn drain_output(&mut self, index: usize, runtime: &mut RunningTask) {
        let mut events: Vec<(bool, LineEvent)> = Vec::new();
        if let Some(child) = runtime.child.as_ref() {
            while let Ok(event) = child.stdout_lines().try_recv() {
                events.push((true, event));
            }
            while let Ok(event) = child.stderr_lines().try_recv() {
                events.push((false, event));
            }
        }
        for (is_stdout, event) in events {
            self.handle_output(index, runtime, is_stdout, event);
        }
    }

    fn handle_output(
        &mut self,
        index: usize,
        runtime: &mut RunningTask,
        is_stdout: bool,
        event: LineEvent,
    ) {
        let text = event.text().to_owned();
        if text.is_empty() {
            return;
        }
        let step_index = self.tasks[index].current_step.max(0) as usize;
        let (stage, display) = match self.tasks[index].steps.get(step_index) {
            Some(step) => (step.stage, step.display_name.clone()),
            None => (CommandStage::NormalSingle, String::new()),
        };
        // 分段探测/扫描/校验：stdout 只喂对应累加器（不写步骤 output_cache、不进日志、
        // 不参与进度解析）；stderr 仍走诊断与日志。普通编码/合并沿用既有路径。
        if let Some(action) = runtime.segment.as_ref().and_then(|segment| segment.action)
            && matches!(
                action,
                SegmentAction::MinDurationProbe
                    | SegmentAction::Scan
                    | SegmentAction::ValidateSegment
            )
        {
            if is_stdout {
                if let Some(segment) = runtime.segment.as_mut() {
                    match action {
                        SegmentAction::MinDurationProbe => segment.duration_lines.push(text),
                        SegmentAction::Scan => {
                            if let Some(accumulator) = segment.scan.as_mut() {
                                accumulator.feed(&text);
                            }
                        }
                        SegmentAction::ValidateSegment => {
                            if let Some(accumulator) = segment.validate.as_mut() {
                                accumulator.feed(&text);
                            }
                        }
                        _ => {}
                    }
                }
                return;
            }
            let diagnostic_error = runtime.diagnostic.accept(&text);
            self.tasks[index]
                .log
                .append_process(&display, text, diagnostic_error);
            return;
        }
        // 3FUI：stdout 全部进输出缓存；stderr 仅非 ffprobe 阶段进缓存。
        if (is_stdout || stage != CommandStage::ProbeDuration)
            && let Some(step) = self.tasks[index].steps.get_mut(step_index)
        {
            step.push_output_line(text.clone());
        }
        // 先判进度行；进度行归进度且不送入诊断；非进度行送入本阶段会话，
        // 以会话的权威结论写入日志（不再由日志层无状态分类器二次猜测）。
        let is_progress = is_progress_line(&text);
        let diagnostic_error = if is_progress {
            false
        } else {
            runtime.diagnostic.accept(&text)
        };
        let recognized = runtime.parser.parse_line(&text);
        // 普通编码/命令行任务也可能从 stderr 的 Duration 行拿到媒体总时长（3FUI 兜底）：
        // 同步给进度解析器，否则百分比会一直为 0（Duration 行之前总时长未知）。
        if self.tasks[index].media_duration.is_none()
            && let Some(seconds) = extract_duration_seconds(&text)
        {
            self.tasks[index].media_duration = Some(seconds);
            let id = self.tasks[index].id.clone();
            self.mark_task_dirty(&id);
            runtime
                .parser
                .set_media_duration_hint(MediaDurationHint::from_seconds(Some(seconds)));
            let clip = self.tasks[index]
                .preset
                .as_deref()
                .map(ClipInfo::from_preset);
            let total = calculate_effective_total(
                clip.as_ref(),
                Some(seconds),
                self.tasks[index].progress.total_seconds,
            );
            runtime.parser.set_effective_total(total);
        }
        if recognized {
            self.tasks[index].progress = runtime.parser.progress().clone();
            runtime.progress_dirty = true;
            // 进度变化只标脏当前任务（3FUI 任务更新请求保存；500ms 合并）。
            let id = self.tasks[index].id.clone();
            self.mark_task_dirty(&id);
        }
        // 原始行原样保留，仅按会话结论决定类别（权威入口不会被无状态分类器改写）。
        self.tasks[index]
            .log
            .append_process(&display, text, diagnostic_error);
    }

    fn emit_task_events(&mut self, index: usize, runtime: &mut RunningTask) {
        // 日志：结构版本变化（清空/裁剪）时发送全量重建快照，否则按序号增量发送。
        let log = &self.tasks[index].log;
        let reset = runtime.last_structure_version != log.structure_version;
        let new_entries: Vec<LogEntry> = if reset {
            log.entries.iter().cloned().collect()
        } else {
            log.entries
                .iter()
                .filter(|entry| entry.seq > runtime.last_log_seq)
                .cloned()
                .collect()
        };
        // 最近进度行独立于日志条目：进度日志保留关闭时 entries 为空，但仍需发送事件更新底行。
        let latest_progress = log.latest_progress().cloned();
        let latest_progress_seq = latest_progress.as_ref().map(|progress| progress.seq);
        let progress_changed = latest_progress_seq != runtime.last_progress_seq;
        if !new_entries.is_empty() || reset || progress_changed {
            if let Some(last) = new_entries.last() {
                runtime.last_log_seq = last.seq;
            }
            let _ = self.event_tx.send(QueueEvent::TaskLog {
                id: self.tasks[index].id.clone(),
                entries: new_entries,
                version: log.version,
                structure_version: log.structure_version,
                reset,
                latest_progress,
            });
            runtime.last_structure_version = log.structure_version;
            runtime.last_progress_seq = latest_progress_seq;
        }
        // 进度：每任务 ≤10Hz。
        if runtime.progress_dirty && runtime.last_progress_emit.elapsed() >= PROGRESS_EVENT_INTERVAL
        {
            runtime.progress_dirty = false;
            runtime.last_progress_emit = Instant::now();
            let _ = self.event_tx.send(QueueEvent::TaskProgress {
                id: self.tasks[index].id.clone(),
                progress: Box::new(self.tasks[index].progress.clone()),
            });
        }
    }

    // ---- 阶段完成 / 任务收尾 ----

    fn complete_stage(&mut self, index: usize, mut runtime: RunningTask, exit: ExitInfo) {
        let dirty_id = self.tasks[index].id.clone();
        self.mark_task_dirty(&dirty_id);
        let step_index = self.tasks[index].current_step.max(0) as usize;
        let (stage, display) = match self.tasks[index].steps.get(step_index) {
            Some(step) => (step.stage, step.display_name.clone()),
            None => (CommandStage::NormalSingle, String::new()),
        };
        if let Some(step) = self.tasks[index].steps.get_mut(step_index) {
            step.exit_code = exit.code;
        }
        // 分段子步骤路由：探测/扫描/校验/编码/合并成功与失败不得落入普通
        // `ProbeDuration` 重建分支；失败不触发普通诊断弹窗/输出清理；手动停止优先。
        if let Some(action) = runtime.segment.as_ref().and_then(|segment| segment.action)
            && matches!(
                action,
                SegmentAction::MinDurationProbe
                    | SegmentAction::Scan
                    | SegmentAction::EncodeSegment
                    | SegmentAction::ValidateSegment
                    | SegmentAction::Merge
            )
        {
            if self.tasks[index].is_stop_requested() || self.tasks[index].manual_stop {
                if let Some(segment) = runtime.segment.as_mut() {
                    segment.cancel();
                    segment.discard_wait();
                }
                if let Some(step) = self.tasks[index].steps.get_mut(step_index) {
                    step.state = StepState::Stopped;
                }
                self.tasks[index].failure = None;
                self.finalize_task(index, runtime, TaskOutcome::Stopped);
                return;
            }
            if action == SegmentAction::Merge {
                if exit.success {
                    if let Some(step) = self.tasks[index].steps.get_mut(step_index) {
                        step.state = StepState::Completed;
                    }
                    self.tasks[index]
                        .log
                        .append_system(&display, format!("[ffmpegfreeui-rs] 完成阶段：{display}"));
                    self.segment_cleanup_success(index, &mut runtime);
                    self.finalize_task(index, runtime, TaskOutcome::Completed);
                    return;
                }
                // 合并失败：走下方普通失败路径（诊断提示/输出清理/保留检查点）。
            } else {
                if !exit.success {
                    if let Some(step) = self.tasks[index].steps.get_mut(step_index) {
                        step.state = StepState::Error;
                    }
                    let code_text = exit
                        .code
                        .map_or_else(|| "未知".to_owned(), |code| code.to_string());
                    let advice = runtime.diagnostic.advice();
                    self.tasks[index].log.append_with_category(
                        &display,
                        format!("[ffmpegfreeui-rs] {display}失败，退出码 {code_text}。{advice}"),
                        LogCategory::Error,
                        true,
                    );
                    self.tasks[index].failure = None;
                    self.tasks[index].mark_failed();
                    let outcome = if self.tasks[index].manual_stop {
                        TaskOutcome::Stopped
                    } else {
                        TaskOutcome::Failed
                    };
                    self.finalize_task(index, runtime, outcome);
                    return;
                }
                if let Some(step) = self.tasks[index].steps.get_mut(step_index) {
                    step.state = StepState::Completed;
                }
                self.tasks[index]
                    .log
                    .append_system(&display, format!("[ffmpegfreeui-rs] 完成阶段：{display}"));
                let outcome = self.segment_after_child_success(index, &mut runtime, action);
                if let Some(outcome) = outcome {
                    self.finalize_task(index, runtime, outcome);
                } else {
                    let id = self.tasks[index].id.clone();
                    self.running.insert(id, runtime);
                }
                return;
            }
        }
        if !exit.success {
            let code_text = exit
                .code
                .map_or_else(|| "未知".to_owned(), |code| code.to_string());
            if let Some(step) = self.tasks[index].steps.get_mut(step_index) {
                step.state = StepState::Error;
            }
            // 上游失败阶段顺序：退出码 → 步骤/任务错误 → 输出清理 →
            // 关键日志（512 截断）→ 处理建议。失败弹窗由 app 按失败摘要触发，引擎不弹 UI。
            self.tasks[index].log.append_with_category(
                &display,
                format!("[ffmpegfreeui-rs] 阶段 {display} 退出码 {code_text}"),
                LogCategory::Error,
                true,
            );
            self.tasks[index].mark_failed();
            // 失败输出清理必须先于关键日志/处理建议写入；清空候选避免 finalize 重复执行。
            self.cleanup_failed_output(index, &runtime, TaskOutcome::Failed);
            runtime.cleanup_candidate = None;
            let key_log = runtime.diagnostic.key_log().map(str::to_owned);
            let advice = runtime.diagnostic.advice();
            if let Some(key_log) = key_log.as_deref() {
                self.tasks[index].log.append_with_category(
                    &display,
                    format!("[ffmpegfreeui-rs] 关键日志：{}", truncate_key_log(key_log)),
                    LogCategory::Error,
                    true,
                );
            }
            self.tasks[index].log.append_with_category(
                &display,
                format!("[ffmpegfreeui-rs] 处理建议：{advice}"),
                LogCategory::Error,
                true,
            );
            self.tasks[index].failure = Some(TaskFailureSummary::StageExit {
                exit_code: exit.code,
                advice,
                key_log,
                stage_display: display.clone(),
                is_probe: stage == CommandStage::ProbeDuration,
            });
            self.finalize_task(index, runtime, TaskOutcome::Failed);
            return;
        }

        if stage == CommandStage::ProbeDuration {
            let duration = parse_probe_duration(&self.tasks[index].steps[step_index].output_cache);
            let Some(seconds) = duration else {
                if let Some(step) = self.tasks[index].steps.get_mut(step_index) {
                    step.state = StepState::Error;
                }
                self.tasks[index].log.append_with_category(
                    &display,
                    "[ffmpegfreeui-rs] ffprobe 未能获取媒体总时长。请确认文件完好；如果素材是直播流或本身没有时长信息，请换用不依赖总时长的预设。",
                    LogCategory::Error,
                    true,
                );
                // ffprobe 空时长：不写关键日志/处理建议、不产生弹窗失败信息。
                self.tasks[index].failure = None;
                self.tasks[index].mark_failed();
                self.finalize_task(index, runtime, TaskOutcome::Failed);
                return;
            };
            if let Some(step) = self.tasks[index].steps.get_mut(step_index) {
                step.state = StepState::Completed;
            }
            self.tasks[index]
                .log
                .append_system(&display, format!("[ffmpegfreeui-rs] 完成阶段：{display}"));
            self.tasks[index].media_duration = Some(seconds);
            self.mark_task_dirty(&dirty_id);
            self.tasks[index].log.append_system(
                &display,
                format!("[ffmpegfreeui-rs] 已获取媒体总时长：{seconds:.3}s"),
            );
            // 重建步骤并从第 0 步重跑（跳过 ffprobe 阶段）。
            if let Err(message) = self.rebuild_after_probe(index, &mut runtime) {
                self.tasks[index].log.append(&display, message, true);
                // 其它失败路径（步骤重建/规划异常）：不产生弹窗失败信息。
                self.tasks[index].failure = None;
                self.tasks[index].mark_failed();
                self.finalize_task(index, runtime, TaskOutcome::Failed);
                return;
            }
            if !self.spawn_current_stage(index, &mut runtime) {
                self.finalize_task(index, runtime, TaskOutcome::Failed);
                return;
            }
            let id = self.tasks[index].id.clone();
            self.running.insert(id, runtime);
            return;
        }

        if let Some(step) = self.tasks[index].steps.get_mut(step_index) {
            step.state = StepState::Completed;
        }
        self.tasks[index]
            .log
            .append_system(&display, format!("[ffmpegfreeui-rs] 完成阶段：{display}"));

        let next = step_index + 1;
        if next < self.tasks[index].steps.len() {
            self.tasks[index].current_step = next as i32;
            if !self.spawn_current_stage(index, &mut runtime) {
                self.finalize_task(index, runtime, TaskOutcome::Failed);
                return;
            }
            let id = self.tasks[index].id.clone();
            self.running.insert(id, runtime);
        } else {
            self.finalize_task(index, runtime, TaskOutcome::Completed);
        }
    }

    fn rebuild_after_probe(
        &mut self,
        index: usize,
        runtime: &mut RunningTask,
    ) -> Result<(), String> {
        let stages = self.build_plan(index, &runtime.programs)?;
        self.tasks[index].steps = stages.iter().map(stage_to_step).collect();
        self.tasks[index].current_step = 0;
        self.tasks[index].progress = Progress::default();
        register_plan_temp(&mut runtime.cleanup, &stages);
        runtime.plan_stages = stages;
        Ok(())
    }

    fn finalize_task(&mut self, index: usize, mut runtime: RunningTask, outcome: TaskOutcome) {
        let id = self.tasks[index].id.clone();
        self.mark_task_dirty(&id);
        // 分段运行态收尾：取消后台 IO 并丢弃等待结果（失败/停止保留检查点；成功已先清理）。
        if let Some(segment) = runtime.segment.as_mut() {
            segment.cancel();
            segment.discard_wait();
        }
        let stage_name = self.task_stage_name(index);
        let was_manual_stop = self.tasks[index].is_stop_requested();
        let schedule_after_completion = self.tasks[index].schedule_after_completion;
        self.tasks[index].process_id = None;
        self.tasks[index].saved_process = None;
        self.tasks[index].disconnected = false;
        if let Some(mut child) = runtime.child.take()
            && matches!(outcome, TaskOutcome::Failed | TaskOutcome::Stopped)
            && let Err(error) = child.terminate_tree(self.config.stop_grace)
        {
            self.tasks[index].log.append(
                &stage_name,
                format!("[ffmpegfreeui-rs] 终止进程树失败：{error}"),
                true,
            );
        }
        let removed = runtime.cleanup.cleanup();
        if removed > 0 {
            self.tasks[index].log.append_system(
                &stage_name,
                format!("[ffmpegfreeui-rs] 已清理 {removed} 个临时产物"),
            );
        }
        if !self.tasks[index].finish_execution(runtime.token) {
            self.tasks[index].log.append_system(
                &stage_name,
                "[ffmpegfreeui-rs] 执行令牌已过期，忽略本次收尾写入",
            );
        }
        match outcome {
            TaskOutcome::Completed => {
                self.tasks[index].failure = None;
                self.tasks[index].mark_completed();
                self.stats.completed += 1;
                self.tasks[index]
                    .log
                    .append_system("", "[ffmpegfreeui-rs] 任务完成");
                // 3FUI `编码任务_v6.vb:845-857` `完成后处理输出时间`。
                let preset = self.tasks[index].preset.clone();
                let input = self.tasks[index].input.clone();
                let output = self.tasks[index].output.clone();
                if let Some(preset) = preset
                    && !output.as_os_str().is_empty()
                    && output.is_file()
                    && let Err(error) =
                        crate::command::output::apply_output_times(&preset, &input, &output)
                {
                    self.tasks[index]
                        .log
                        .append_system("", format!("[ffmpegfreeui-rs] 保留文件时间失败：{error}"));
                }
            }
            TaskOutcome::Failed => {
                self.tasks[index].state = TaskState::Error;
                self.stats.errors += 1;
                // 3FUI `标记任务出错`。
                self.completion_had_error = true;
            }
            TaskOutcome::Stopped => {
                self.tasks[index].failure = None;
                self.tasks[index].state = TaskState::Stopped;
                if runtime.segment.is_some() {
                    self.tasks[index]
                        .log
                        .append_system(&stage_name, "[ffmpegfreeui-rs] 已停止，保留已校验的分段");
                }
            }
        }
        if matches!(outcome, TaskOutcome::Failed | TaskOutcome::Stopped) {
            self.cleanup_failed_output(index, &runtime, outcome);
        }
        // 3FUI 6.6.0 `异步执行任务` 收尾调度：
        // - 停止请求：只继续此前因并发位不足记录的等待清理起点（停止本身不推进队列，
        //   且不受 `完成后自动调度队列` 门控）；
        // - 自然结束：从完成任务位置（`IndexOf(task)`）继续；`完成后自动调度队列=false`
        //   的混流/合并工具任务不触发。
        if let Some(start) = self.take_schedule_start_after_task_end(
            index,
            was_manual_stop,
            schedule_after_completion,
        ) {
            self.request_schedule(start);
        }
        // 收尾阶段新追加的日志（任务完成/已停止/清理信息）也要以增量事件送达 UI。
        let log = &self.tasks[index].log;
        let reset = runtime.last_structure_version != log.structure_version;
        let final_entries: Vec<LogEntry> = if reset {
            log.entries.iter().cloned().collect()
        } else {
            log.entries
                .iter()
                .filter(|entry| entry.seq > runtime.last_log_seq)
                .cloned()
                .collect()
        };
        let latest_progress = log.latest_progress().cloned();
        let latest_progress_seq = latest_progress.as_ref().map(|progress| progress.seq);
        let progress_changed = latest_progress_seq != runtime.last_progress_seq;
        if !final_entries.is_empty() || reset || progress_changed {
            let _ = self.event_tx.send(QueueEvent::TaskLog {
                id: id.clone(),
                entries: final_entries,
                version: log.version,
                structure_version: log.structure_version,
                reset,
                latest_progress,
            });
            runtime.last_progress_seq = latest_progress_seq;
        }
        let _ = self.event_tx.send(QueueEvent::TaskProgress {
            id: id.clone(),
            progress: Box::new(self.tasks[index].progress.clone()),
        });
        let _ = self.event_tx.send(QueueEvent::TaskUpdated(id));
        self.mark_snapshot();
    }

    /// 失败/停止输出清理（3FUI `清理已报废MP4输出`，`编码任务_v6.vb:860-884`）：
    ///
    /// - 清理候选由当前阶段开始时生成（[`Self::spawn_current_stage`]；三态/阶段/预设/输出用法/
    ///   阶段开始不存在/`.mp4`/绝对路径/非输入等条件见 [`cleanup_candidate_for_stage`]）；
    /// - 候选为空或文件已不存在 → 不动作；
    /// - 清理前检查其它任务（执行中/断开进程仍在运行/已完成且使用同一输出）→ 跳过（不删、不记日志）；
    /// - 三态：0=回收站（平台注入实现，不可用时回退永久删除并记录）、1=永久删除、2=什么都不做。
    ///
    /// 决策与副作用在 [`cleanup_failed_output_file`] 里（回收站/永久删除都以闭包注入），
    /// 因此可以在任意平台单测「进回收站 / 回退永久删除 / 不清理」三条路径。
    fn cleanup_failed_output(&mut self, index: usize, runtime: &RunningTask, outcome: TaskOutcome) {
        let action = self.config.failed_output_delete;
        if action == FailedOutputDelete::DoNothing {
            return;
        }
        let Some(candidate) = runtime.cleanup_candidate.clone() else {
            return;
        };
        // 候选为空或文件已不存在 → 不动作。
        if !candidate.is_file() {
            return;
        }
        let current_id = self.tasks[index].id.clone();
        // 其它任务仍在使用同一输出 → 跳过清理（不删、不记清理日志）。
        if other_task_uses_output(&self.tasks, &current_id, &candidate) {
            return;
        }
        let reason = if outcome == TaskOutcome::Stopped {
            "手动停止"
        } else {
            "失败"
        };
        let recycle = self.config.recycle.clone();
        let recycle_ref: Option<&dyn Fn(&Path) -> bool> = recycle
            .as_ref()
            .map(|recycle| recycle.as_ref() as &dyn Fn(&Path) -> bool);
        let cleanup =
            cleanup_failed_output_file(action, reason, &candidate, recycle_ref, &|path| {
                fs::remove_file(path)
            });
        if let Some(message) = cleanup.message {
            self.tasks[index].log.append_system("", message);
        }
    }

    // ---- 恢复 / 断开（3FUI `检查恢复进程` 的 Linux 硬化版）----

    /// 记录当前进程身份(starttime + boot_id + 绝对启动时间)到 `task.saved_process`
    /// （持久化 `恢复进程ID`；绝对启动时间供 v3 `进程启动时间Utc` 使用，平台不支持时为 `None`）。
    fn record_process_identity(&mut self, index: usize, pid: u32) {
        let output_kb = self.tasks[index].progress.size_kb;
        let control = Arc::clone(&self.config.process_control);
        let identity = control.identity(pid);
        let start_time_utc_ms = identity
            .as_ref()
            .and_then(|identity| control.identity_start_utc(identity));
        self.tasks[index].saved_process = identity.map(|identity| RestoredProcess {
            pid,
            start_ticks: identity.start_ticks,
            boot_id: identity.boot_id,
            start_time_utc_ms,
            saved_output_kb: output_kb,
        });
        let id = self.tasks[index].id.clone();
        self.mark_task_dirty(&id);
        // 3FUI `编码任务_v6.vb:579`：进程启动写 PID 后立即保存队列（退出后可按身份恢复断开）。
        if let Err(error) = self.perform_save_now(false) {
            eprintln!("[ffmpegfreeui-rs][警告] 进程启动后保存编码队列失败：{error}");
        }
    }

    /// 校验保存的进程身份是否仍是同一个进程（3FUI `检查恢复进程` 的硬化）：
    /// 平台不支持/进程不存在/身份不完整 → `false`；否则 starttime 与 boot_id 都必须一致。
    ///
    /// 身份校验：
    /// - 内存身份完整（`start_ticks+boot_id`）→ 按 starttime/boot_id 比对（同 boot 硬化）；
    /// - v3 恢复身份（`恢复进程ID` + `进程启动时间Utc`）→ 用平台 `identity_start_utc`
    ///   比对当前进程绝对启动时刻（Unix ms UTC）；
    /// - 两者都缺失/平台无法提供时间 → 判为无法确认（按已停止处理，绝不发信号）。
    fn process_identity_matches(&self, saved: &RestoredProcess) -> bool {
        let control = &self.config.process_control;
        if !control.supported() || saved.pid == 0 {
            return false;
        }
        if saved_identity_complete(saved) {
            let Some(current) = control.identity(saved.pid) else {
                return false;
            };
            return current.start_ticks == saved.start_ticks && current.boot_id == saved.boot_id;
        }
        if let Some(saved_start_utc_ms) = saved.start_time_utc_ms {
            let Some(current) = control.identity(saved.pid) else {
                return false;
            };
            return control.identity_start_utc(&current) == Some(saved_start_utc_ms);
        }
        false
    }

    /// 恢复任务到队列（startup 静默恢复与 [`QueueCommand::RestoreTasks`] 共用）：
    /// 保留原 TaskId/顺序，不触发自动调度；返回判定为「断开」的任务数与
    /// 恢复后状态归一（进程已结束/非运行中清身份）发生变化的任务 ID（需登记待写）。
    ///
    /// 「正在处理/已暂停」任务校验 `saved_process`：存活 → 保留状态 + `disconnected=true`
    /// （断开：进程仍在跑但无法重连输入输出）；不存在/不匹配 → 改「已停止」+ 清 PID。
    /// 3FUI 断开显示用 `恢复输出大小KB`：progress 无数据时用 `saved_output_kb` 回填。
    ///
    /// 输出根强制（`EngineConfig::output_roots` 为 `Some`）：对**所有恢复状态**校验最终输出
    /// （`Task.output` 优先，为空时按预设重算自动命名）；拒绝即置 `Error` + 系统日志并登记
    /// 为已变化（启动恢复需写盘）。存活的 `Running/Paused` 断开任务保留断开标记与进程身份
    /// （不发信号/不杀进程/不改写文件），仅状态置 `Error` 且不可 `Resume` 续写（`resume_task`
    /// 续写前仍会再次校验）；进程已结束的按既有规则转「已停止」；`Stopped/Completed/Error`
    /// 的既有输出同样被校验并置 `Error`，不因根策略保留可能越界的历史输出任务。
    ///
    /// 「`Error` + 存活断开」任务（输出根拒绝后在退出/重启时由
    /// [`Self::persisted_task_snapshot`] 以 `Running` 代理落盘保留身份）再次恢复时，不因
    /// 非 `Running/Paused` 清掉 `saved_process`，而是保留 `Error` 与身份、重新接上断开监控
    /// （可停止/可监控、不发送信号、不续写），避免活进程失联成孤儿。
    fn apply_restored_tasks(&mut self, tasks: Vec<Task>) -> (usize, Vec<TaskId>) {
        let mut disconnected = 0usize;
        let mut changed_ids: Vec<TaskId> = Vec::new();
        for mut task in tasks {
            let id = task.id.clone();
            let mut changed = false;
            // 恢复后的任务不携带运行期失败瞬态（历史错误任务不得在启动时弹窗）。
            task.failure = None;
            let _ = task.log.set_limit(self.config.log_keep);
            let _ = task.log.set_progress_limit(self.config.progress_log_keep);
            if task.state.is_running_like() {
                let saved_process = task.saved_process.clone();
                let alive = saved_process
                    .as_ref()
                    .is_some_and(|process| self.process_identity_matches(process));
                if alive && task.restore_disconnected() {
                    if let Some(process) = saved_process {
                        Self::backfill_saved_output_kb(&mut task, &process);
                    }
                    disconnected += 1;
                } else {
                    // 3FUI `检查恢复进程` 失败：状态改「已停止」、恢复进程ID 清零。
                    task.clear_disconnected();
                    changed = true;
                }
            } else if task.state == TaskState::Error
                && let Some(process) = task.saved_process.clone()
                && self.process_identity_matches(&process)
            {
                // 输出根拒绝的存活断开进程（Error + 可确认存活的 saved_process）：保留 Error
                // 与进程身份，重新接上断开监控（不发信号/不重启/不续写），以便继续监控/停止。
                task.disconnected = true;
                task.executing = true;
                task.stop_requested = false;
                task.manual_stop = false;
                task.process_id = Some(process.pid);
                task.revision = task.revision.wrapping_add(1);
                Self::backfill_saved_output_kb(&mut task, &process);
                disconnected += 1;
            } else {
                // 3FUI：非运行中任务恢复时清 `恢复进程ID`。
                if task.saved_process.is_some() || task.disconnected {
                    changed = true;
                }
                task.saved_process = None;
                task.disconnected = false;
            }
            // Detach 退出时保留的帧服务器脚本：进程已结束/不存在的任务可直接清理；
            // 仍存活（断开）任务的脚本留给运行中进程，待其结束/停止/移除时清理。
            if !task.disconnected {
                let removed = cleanup_task_frameserver_scripts(&task);
                if removed > 0 {
                    task.log.append_system(
                        "",
                        format!("[ffmpegfreeui-rs] 已清理 {removed} 个帧服务器脚本"),
                    );
                }
            }
            self.tasks.push(task);
            let index = self.tasks.len() - 1;
            // 所有恢复状态均校验最终输出（`Unrestricted` 在 helper 内早退、不触碰文件系统）；
            // 拒绝置 Error + 系统日志 + 登记已变化。
            let rejected = self
                .validate_restored_output_roots(&self.tasks[index])
                .err();
            if let Some(message) = rejected {
                self.reject_output_root(index, message);
                changed = true;
            }
            if changed {
                changed_ids.push(id);
            }
        }
        (disconnected, changed_ids)
    }

    /// 3FUI `编码队列持久化_v6.vb:107`：恢复输出大小KB = 保存时进度输出大小KB；
    /// 断开显示「xx KB 断开」用该值（进度无数据时回填，避免显示 0）。
    fn backfill_saved_output_kb(task: &mut Task, process: &RestoredProcess) {
        if task.progress.size_kb == 0 && process.saved_output_kb > 0 {
            task.progress.size_kb = process.saved_output_kb;
            if task.progress.size_text.is_empty() {
                task.progress.size_text = format_size(process.saved_output_kb);
            }
        }
    }

    /// 恢复持久化队列（[`QueueCommand::RestoreTasks`] 命令入口）：恢复期抑制写盘，
    /// 完成后广播 [`QueueEvent::Restored`]（startup 静默恢复走 `startup`）。
    fn restore_tasks(&mut self, tasks: Vec<Task>) {
        // 3FUI `恢复持久化队列`：当前队列已包含要恢复的任务 ID 时报错、不合并。
        if tasks.iter().any(|task| self.find_index(&task.id).is_some()) {
            eprintln!("[ffmpegfreeui-rs][警告] 当前队列中已存在要恢复的任务 ID，已忽略本次恢复");
            return;
        }
        let restored_ids: Vec<TaskId> = tasks.iter().map(|task| task.id.clone()).collect();
        self.restoring = true;
        let restored_count = tasks.len();
        let (disconnected, _changed) = self.apply_restored_tasks(tasks);
        self.restoring = false;
        // 运行时恢复的新任务按入队顺序登记为新增（写入增量时追加到文件末尾）。
        for id in restored_ids {
            self.mark_new_task_dirty(&id);
        }
        let _ = self.event_tx.send(QueueEvent::Restored {
            tasks: restored_count,
            disconnected,
        });
        self.mark_snapshot();
    }

    /// 2s 轮询断开任务（app tick 调用）：进程消失/身份不匹配 → 已停止 + 广播更新。
    ///
    /// 返回本轮是否发生变化（同时发 [`QueueEvent::DisconnectedChecked`] 供 app 写盘）。
    fn poll_disconnected(&mut self) -> bool {
        let mut changed = false;
        let candidates: Vec<(usize, TaskId)> = self
            .tasks
            .iter()
            .enumerate()
            .filter(|(_, task)| task.disconnected)
            .map(|(index, task)| (index, task.id.clone()))
            .collect();
        for (index, id) in candidates {
            let alive = self.tasks[index]
                .saved_process
                .as_ref()
                .is_some_and(|process| self.process_identity_matches(process));
            if alive {
                continue;
            }
            self.tasks[index].clear_disconnected();
            self.cleanup_disconnected_frameserver_scripts(index);
            self.mark_task_dirty(&id);
            self.notify_updated(&id);
            let _ = self
                .event_tx
                .send(QueueEvent::TaskDisconnected { id: id.clone() });
            changed = true;
        }
        if changed {
            // 3FUI 恢复监视器：进程消失/身份不符时**先立即保存队列**，再请求自动调度。
            if let Err(error) = self.perform_save_now(true) {
                eprintln!("[ffmpegfreeui-rs][警告] 恢复监视变化后保存编码队列失败：{error}");
            }
            // 3FUI 恢复监视线程：进程消失后请求一次自动调度（默认起始索引 0）。
            self.request_schedule(0);
            self.mark_snapshot();
        }
        changed
    }

    /// 内部 tick 轮询断开任务（3FUI 恢复监视器 1000ms 首检 / 2000ms 周期）：
    /// 无需 app 侧命令；[`QueueCommand::PollDisconnected`] 保留给测试/外部显式触发。
    fn maybe_poll_disconnected(&mut self) {
        let now = Instant::now();
        if now < self.disconnect_poll_deadline {
            return;
        }
        self.disconnect_poll_deadline = now + self.config.disconnect_poll_interval;
        self.poll_disconnected();
    }

    /// 自动保存调度（3FUI `请求保存队列` 500ms 合并 / 失败 5s 重试）：
    /// 首次请求预约 500ms，已预约期间后续请求**不重置**到期时间；到点后无待写/排序/修复
    /// 不写盘；正在写入时顺延 500ms 再检查。
    fn maybe_flush_queue_save(&mut self) {
        if !self.self_recovery_enabled || self.restoring || self.queue_load_error.is_some() {
            return;
        }
        let Some(deadline) = self.save_deadline else {
            return;
        };
        if Instant::now() < deadline {
            return;
        }
        self.save_deadline = None;
        if self.write_in_flight {
            // 上一笔写入尚未完成：等待 WriteFinished 后继续（不并发发送 BeginWrite）。
            self.save_deadline = Some(Instant::now() + QUEUE_SAVE_DEBOUNCE);
            return;
        }
        if !self.has_pending_save() {
            return;
        }
        self.poll_writer_rebuild();
        if self.writer.is_none() {
            if self.writer_retire.is_some() {
                // 旧 Writer 仍在回收（慢写盘）：待回收完成后由 `poll_writer_rebuild` 重建再保存。
                self.save_deadline = Some(Instant::now() + QUEUE_SAVE_DEBOUNCE);
                return;
            }
            if let Err(error) = self.spawn_replacement_writer() {
                self.save_deadline = Some(Instant::now() + JOURNAL_COMPACT_RETRY);
                eprintln!("[ffmpegfreeui-rs][警告] 重建队列写入线程失败：{error}");
                return;
            }
        }
        let begin = self.take_begin_write(false);
        match self.send_begin_write_and_await_snapshot(begin) {
            Ok(None) => {}
            Ok(Some(finished)) => {
                let _ = self.handle_write_finished(finished, true);
            }
            Err(error) => {
                self.write_in_flight = false;
                self.repair = true;
                self.save_deadline = Some(Instant::now() + JOURNAL_COMPACT_RETRY);
                eprintln!("[ffmpegfreeui-rs][警告] 自动保存编码队列失败：{error}");
            }
        }
    }

    /// 断开任务暂停/恢复：校验 PID 身份后向进程组发 SIGSTOP/SIGCONT（不重接管道）。
    fn control_disconnected_task(&mut self, index: usize, signal: ProcessSignal) {
        let id = self.tasks[index].id.clone();
        let stage_name = self.task_stage_name(index);
        let action = match signal {
            ProcessSignal::Stop => "暂停",
            ProcessSignal::Continue => "恢复",
            _ => "控制",
        };
        let Some(process) = self.tasks[index].saved_process.clone() else {
            self.mark_disconnected_stopped(index);
            return;
        };
        // 身份未知（零身份 PID-only 回退等）：按硬化策略**禁止发信号**，保持断开态等自然结束/用户移除。
        if !saved_identity_usable(&process) {
            self.tasks[index].log.append(
                &stage_name,
                format!("[ffmpegfreeui-rs] {action}失败：{IDENTITY_INCOMPLETE_ERROR}"),
                true,
            );
            self.emit_task_log_snapshot(index);
            self.notify_updated(&id);
            self.mark_snapshot();
            return;
        }
        if !self.process_identity_matches(&process) {
            self.tasks[index].log.append(
                &stage_name,
                format!("[ffmpegfreeui-rs] {action}失败：恢复进程已结束"),
                true,
            );
            self.mark_disconnected_stopped(index);
            self.emit_task_log_snapshot(index);
            return;
        }
        match self
            .config
            .process_control
            .signal_group(process.pid, signal)
        {
            Ok(()) => {
                let state_changed = match signal {
                    ProcessSignal::Stop => {
                        let changed = self.tasks[index].pause();
                        self.tasks[index]
                            .log
                            .append_system(&stage_name, "[ffmpegfreeui-rs] 任务已暂停");
                        changed
                    }
                    ProcessSignal::Continue => {
                        let changed = self.tasks[index].resume();
                        self.tasks[index]
                            .log
                            .append_system(&stage_name, "[ffmpegfreeui-rs] 任务已恢复");
                        changed
                    }
                    _ => false,
                };
                if state_changed {
                    self.mark_task_dirty(&id);
                }
                self.notify_updated(&id);
                self.emit_task_log_snapshot(index);
                self.mark_snapshot();
            }
            Err(error) => {
                self.tasks[index].log.append(
                    &stage_name,
                    format!("[ffmpegfreeui-rs] {action}失败：{error}"),
                    true,
                );
                self.notify_updated(&id);
                self.emit_task_log_snapshot(index);
                self.mark_snapshot();
            }
        }
    }

    /// 断开任务停止：校验 PID 身份后 SIGTERM → 宽限 → SIGKILL 到进程组，然后置「已停止」。
    fn stop_disconnected_task(&mut self, index: usize) {
        let id = self.tasks[index].id.clone();
        let stage_name = self.task_stage_name(index);
        let Some(process) = self.tasks[index].saved_process.clone() else {
            self.mark_disconnected_stopped(index);
            return;
        };
        // 身份未知：禁止发信号（防 PID 复用误杀），保持断开态并记录失败日志。
        if !saved_identity_usable(&process) {
            self.tasks[index].log.append(
                &stage_name,
                format!("[ffmpegfreeui-rs] 停止失败：{IDENTITY_INCOMPLETE_ERROR}"),
                true,
            );
            self.notify_updated(&id);
            self.emit_task_log_snapshot(index);
            self.mark_snapshot();
            return;
        }
        if !self.process_identity_matches(&process) {
            self.mark_disconnected_stopped(index);
            return;
        }
        let control = Arc::clone(&self.config.process_control);
        let signal_result = signal_tree_with_grace(
            control.as_ref(),
            &process,
            self.config.stop_grace,
            |saved| !self.process_identity_matches(saved),
        );
        // 安全语义：终止返回错误且进程身份仍匹配（进程很可能仍在运行）时，不置
        // 「已停止」、不清理帧服务器脚本，保持断开态等待下次停止/轮询自然结束；
        // 否则会误删运行中进程正在使用的 `.avs/.vpy`（不删除仍被使用的文件）。
        if let Err(error) = &signal_result
            && self.process_identity_matches(&process)
        {
            self.tasks[index].log.append(
                &stage_name,
                format!("[ffmpegfreeui-rs] 停止失败（进程仍在运行，保留帧服务器脚本）：{error}"),
                true,
            );
            self.notify_updated(&id);
            self.emit_task_log_snapshot(index);
            self.mark_snapshot();
            return;
        }
        // 3FUI `停止并报告是否停止执行`：先终止恢复进程，再记「正在停止任务」，手动停止置状态。
        self.tasks[index]
            .log
            .append_system(&stage_name, "[ffmpegfreeui-rs] 正在停止任务");
        self.tasks[index].request_stop();
        self.tasks[index].allow_auto_start = false;
        if let Some(step) = self.tasks[index].current_step_mut()
            && step.state == StepState::Running
        {
            step.state = StepState::Stopped;
        }
        self.tasks[index].clear_disconnected();
        self.cleanup_disconnected_frameserver_scripts(index);
        self.mark_task_dirty(&id);
        self.tasks[index]
            .log
            .append_system(&stage_name, "[ffmpegfreeui-rs] 任务已手动停止");
        if let Err(error) = signal_result {
            self.tasks[index].log.append(
                &stage_name,
                format!("[ffmpegfreeui-rs] 停止失败：{error}"),
                true,
            );
        }
        self.notify_updated(&id);
        self.emit_task_log_snapshot(index);
        self.mark_snapshot();
    }

    /// 断开任务进程已消失/身份不匹配：改「已停止」并清 PID（3FUI `检查恢复进程` 失败分支）。
    fn mark_disconnected_stopped(&mut self, index: usize) {
        if !self.tasks[index].disconnected {
            return;
        }
        let id = self.tasks[index].id.clone();
        self.tasks[index].clear_disconnected();
        self.cleanup_disconnected_frameserver_scripts(index);
        self.mark_task_dirty(&id);
        self.notify_updated(&id);
        let _ = self.event_tx.send(QueueEvent::TaskDisconnected { id });
        self.mark_snapshot();
    }

    /// 断开任务结束时清理残留帧服务器脚本（进程消失/停止/移除后不再需要脚本）。
    fn cleanup_disconnected_frameserver_scripts(&mut self, index: usize) {
        let removed = cleanup_task_frameserver_scripts(&self.tasks[index]);
        if removed > 0 {
            self.tasks[index].log.append_system(
                "",
                format!("[ffmpegfreeui-rs] 已清理 {removed} 个帧服务器脚本"),
            );
        }
    }

    // ---- v3 持久化：脏集登记 / 写入线程两阶段协议 / 立即保存 ----

    /// 任务变化登记（结构/状态/进度）：仅在任务仍存在时登记；恢复期由调用方显式登记。
    fn mark_task_dirty(&mut self, id: &TaskId) {
        if !self.self_recovery_enabled || self.restoring || self.find_index(id).is_none() {
            return;
        }
        self.dirty_tasks.insert(id.clone());
        self.request_save();
    }

    /// 新任务入队登记：保留新增顺序（增量回放后队列顺序正确）。
    fn mark_new_task_dirty(&mut self, id: &TaskId) {
        if !self.self_recovery_enabled || self.restoring {
            return;
        }
        if !self.dirty_additions.contains(id) {
            self.dirty_additions.push(id.clone());
        }
        self.dirty_tasks.insert(id.clone());
        self.request_save();
    }

    /// 任务删除登记：保存时队列中已不存在 → 写 `删除`（不存在时读取侧忽略）。
    fn mark_removed_task(&mut self, id: &TaskId) {
        if !self.self_recovery_enabled || self.restoring {
            return;
        }
        self.dirty_tasks.insert(id.clone());
        self.request_save();
    }

    /// 排序变化登记：保存时写完整 `顺序`（不逐个标记任务）。
    fn mark_order_dirty(&mut self) {
        if !self.self_recovery_enabled || self.restoring {
            return;
        }
        self.dirty_order = true;
        self.request_save();
    }

    /// 预约首次保存（500ms）；已预约期间不重置到期时间；暂停保存/恢复期不预约。
    fn request_save(&mut self) {
        if !self.self_recovery_enabled || self.restoring || self.queue_load_error.is_some() {
            return;
        }
        if self.save_deadline.is_none() {
            self.save_deadline = Some(Instant::now() + QUEUE_SAVE_DEBOUNCE);
        }
    }

    fn has_pending_save(&self) -> bool {
        !self.dirty_tasks.is_empty()
            || !self.dirty_additions.is_empty()
            || self.dirty_order
            || self.repair
    }

    /// 把「正在处理/已暂停」或「正在执行」任务加入待写（立即保存/退出刷新运行任务用）。
    fn mark_running_tasks_dirty(&mut self) {
        let ids: Vec<TaskId> = self
            .tasks
            .iter()
            .filter(|task| task.state.is_running_like() || task.is_executing())
            .map(|task| task.id.clone())
            .collect();
        for id in ids {
            self.dirty_tasks.insert(id);
        }
    }

    /// 收集阶段：把当前待写集合打包为 [`BeginWrite`] 并清空本地集合（新变化继续登记）。
    fn take_begin_write(&mut self, refresh_running: bool) -> BeginWrite {
        let queue_len = self.tasks.len();
        let mut additions = Vec::new();
        for id in std::mem::take(&mut self.dirty_additions) {
            if self.tasks.iter().any(|task| task.id == id) {
                additions.push(id.clone());
            }
            // 已作为新增处理；若它在请求前被删除/从未落盘，不需要删除（删除登记另行覆盖）。
            self.dirty_tasks.remove(&id);
        }
        let pending_ids = self.dirty_tasks.take_all();
        let order_changed = std::mem::take(&mut self.dirty_order);
        let repair = std::mem::take(&mut self.repair);
        BeginWrite {
            additions,
            pending_ids,
            order_changed,
            repair,
            queue_len,
            refresh_running,
        }
    }

    /// 回发快照：检查点按当前队列顺序；增量按新增顺序 + 其余待写 ID（缺失即删除），
    /// 排序变化时附当前完整队列顺序。
    fn respond_to_snapshot(&mut self, request: SnapshotRequest) {
        let response = match request.kind {
            WriteKind::Checkpoint => {
                let snapshots = self
                    .tasks
                    .iter()
                    .map(Self::persisted_task_snapshot)
                    .collect();
                SnapshotResponse::new(request.token, snapshots)
            }
            WriteKind::Delta => {
                let mut snapshots = Vec::new();
                let mut deletes = Vec::new();
                let mut seen: HashSet<TaskId> = HashSet::new();
                for id in request.additions {
                    if let Some(index) = self.find_index(&id) {
                        snapshots.push(Self::persisted_task_snapshot(&self.tasks[index]));
                        seen.insert(id);
                    } else {
                        // 新增任务在快照请求前又被删除：按删除处理（读取侧忽略不存在的 ID）。
                        deletes.push(id);
                    }
                }
                for id in request.pending_ids {
                    if seen.contains(&id) {
                        continue;
                    }
                    if let Some(index) = self.find_index(&id) {
                        snapshots.push(Self::persisted_task_snapshot(&self.tasks[index]));
                    } else {
                        deletes.push(id);
                    }
                }
                let order = request
                    .order_changed
                    .then(|| self.tasks.iter().map(|task| task.id.clone()).collect());
                SnapshotResponse::with_changes(request.token, snapshots, deletes, order)
            }
        };
        if let Some(writer) = &self.writer {
            writer.respond(response);
        }
    }

    /// 写盘用任务快照：v3 只为 `Running/Paused` 任务持久化恢复进程身份字段
    /// （`persistence::journal_v3::restored_wire_fields`；该文件不在该实现写作用域）。
    /// 输出根拒绝后仍存活的断开任务在内存中保持 `Error` 展示（可停止/监控、不可续写），
    /// 落盘时以 `Running` 代理状态保留恢复身份；下次恢复经输出根校验会重新置 `Error`。
    /// 这样退出/重启后既不会杀进程，也不会丢失监控身份成为孤儿。
    fn persisted_task_snapshot(task: &Task) -> TaskSnapshot {
        let mut snapshot = TaskSnapshot::from_task(task);
        if task.state == TaskState::Error
            && task.disconnected
            && task.is_executing()
            && task.saved_process.is_some()
        {
            snapshot.state = TaskState::Running;
        }
        snapshot
    }

    fn recv_writer_event(&self) -> Result<JournalWriterEvent, WriterWaitError> {
        let Some(writer) = self.writer.as_ref() else {
            return Err(WriterWaitError::Unavailable);
        };
        match writer.recv_event_timeout(self.config.writer_response_timeout) {
            Ok(event) => Ok(event),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => Err(WriterWaitError::Timeout),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Err(WriterWaitError::Disconnected)
            }
        }
    }

    /// 超时/线程异常后的安全恢复：丢弃当前写入状态，置修复标记，把可能仍在慢写盘的旧 Writer
    /// 交给回收线程 shutdown/join（完成前不启动新 Writer，避免并发写盘），并预约 5s 重试。
    fn retire_writer_and_mark_repair(&mut self) {
        self.write_in_flight = false;
        self.in_flight_token = None;
        self.repair = true;
        if self.self_recovery_enabled && self.save_deadline.is_none() {
            self.save_deadline = Some(Instant::now() + JOURNAL_COMPACT_RETRY);
        }
        let Some(old) = self.writer.take() else {
            if let Err(error) = self.spawn_replacement_writer() {
                eprintln!("[ffmpegfreeui-rs][警告] 重建队列写入线程失败：{error}");
            }
            return;
        };
        match thread::Builder::new()
            .name("ffmpegfreeui-rs-queue-journal-retire".to_owned())
            .spawn(move || {
                old.shutdown();
            }) {
            Ok(handle) => {
                self.writer_retire = Some(handle);
            }
            Err(error) => {
                eprintln!(
                    "[ffmpegfreeui-rs][警告] 启动队列写入线程回收失败（同步等待旧线程退出）：{error}"
                );
                // spawn 失败时闭包被丢弃，旧 JournalWriter 在 Drop 中已 shutdown+join。
                if let Err(error) = self.spawn_replacement_writer() {
                    eprintln!("[ffmpegfreeui-rs][警告] 重建队列写入线程失败：{error}");
                }
            }
        }
    }

    /// 以修复语义启动新的 Writer（下一次写入强制完整检查点，覆盖旧 Writer 留下的任意状态）。
    fn spawn_replacement_writer(&mut self) -> Result<(), String> {
        let path = queue_file_path(&self.config.data);
        let seed = WriterSeed {
            needs_repair: true,
            enabled: self.self_recovery_enabled,
            ..WriterSeed::default()
        };
        match spawn_engine_writer(&self.config, &path, seed) {
            Ok(writer) => {
                self.writer = Some(writer);
                self.repair = true;
                Ok(())
            }
            Err(error) => {
                self.writer = None;
                Err(error)
            }
        }
    }

    /// 主循环每轮检查回收线程：旧 Writer 退出后启动新 Writer 并以修复语义预约保存。
    fn poll_writer_rebuild(&mut self) {
        let ready = self
            .writer_retire
            .as_ref()
            .is_some_and(thread::JoinHandle::is_finished);
        if !ready {
            return;
        }
        if let Some(handle) = self.writer_retire.take() {
            let _ = handle.join();
        }
        if let Err(error) = self.spawn_replacement_writer() {
            eprintln!("[ffmpegfreeui-rs][警告] 重建队列写入线程失败：{error}");
            return;
        }
        if self.self_recovery_enabled && self.save_deadline.is_none() && self.has_pending_save() {
            self.save_deadline = Some(Instant::now() + QUEUE_SAVE_DEBOUNCE);
        }
    }

    /// 确保 Writer 可用：若旧 Writer 仍在回收则等待其退出（期间不能并发写盘）后重建。
    fn wait_for_writer_ready(&mut self) -> Result<(), String> {
        self.poll_writer_rebuild();
        if self.writer.is_some() {
            return Ok(());
        }
        if self.writer_retire.is_some() {
            let wait = self
                .config
                .writer_response_timeout
                .max(WRITER_REBUILD_WAIT_TIMEOUT);
            let deadline = Instant::now() + wait;
            while Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
                self.poll_writer_rebuild();
                if self.writer.is_some() {
                    return Ok(());
                }
            }
            return Err("等待队列写入线程重建超时（旧写入仍在进行）".to_owned());
        }
        self.spawn_replacement_writer()
    }

    /// 发送 `BeginWrite` 并同步等待本笔写入的 `SnapshotRequest` 后立即回发快照。
    ///
    /// 这样从收集待写集合到生成快照之间不处理任何队列命令，保证增量新增/删除/顺序与
    /// 当前队列一致。返回 `Some(WriteFinished)` 仅当 writer 未请求快照即完成
    /// （如已禁用时返回 `SkippedDisabled`）。
    fn send_begin_write_and_await_snapshot(
        &mut self,
        begin: BeginWrite,
    ) -> Result<Option<WriteFinished>, String> {
        let token = match self.writer.as_ref() {
            Some(writer) => writer.begin_write(begin),
            None => return Err(WriterWaitError::Unavailable.message().to_owned()),
        };
        self.write_in_flight = true;
        self.in_flight_token = Some(token);
        loop {
            let event = match self.recv_writer_event() {
                Ok(event) => event,
                Err(error) => {
                    self.retire_writer_and_mark_repair();
                    return Err(error.message().to_owned());
                }
            };
            match event {
                JournalWriterEvent::SnapshotRequest(request) if request.token == token => {
                    self.respond_to_snapshot(request);
                    return Ok(None);
                }
                JournalWriterEvent::WriteFinished(finished) if finished.token == token => {
                    return Ok(Some(finished));
                }
                JournalWriterEvent::SnapshotRequest(request) => {
                    eprintln!(
                        "[ffmpegfreeui-rs][警告] 忽略不匹配的队列快照请求令牌（期望 {token}，实际 {}）",
                        request.token
                    );
                }
                JournalWriterEvent::WriteFinished(finished) => {
                    eprintln!(
                        "[ffmpegfreeui-rs][警告] 忽略不匹配的队列写入完成令牌（期望 {token}，实际 {}）",
                        finished.token
                    );
                }
                _ => {}
            }
        }
    }

    /// 处理一次写入完成：成功清修复；失败置修复标记并 5s 后重试；后台失败记录日志。
    fn handle_write_finished(
        &mut self,
        finished: WriteFinished,
        background: bool,
    ) -> Result<WriteSummary, WriteFailure> {
        if self.in_flight_token != Some(finished.token) {
            let message = format!(
                "队列写入完成令牌不匹配（期望 {:?}，实际 {}）",
                self.in_flight_token, finished.token
            );
            if background {
                eprintln!("[ffmpegfreeui-rs][警告] 忽略过期/不匹配的队列写入完成事件：{message}");
            }
            return Err(WriteFailure {
                message,
                retry_after: JOURNAL_COMPACT_RETRY,
            });
        }
        self.in_flight_token = None;
        self.write_in_flight = false;
        match finished.result {
            Ok(summary) => {
                self.repair = false;
                if self.has_pending_save() {
                    if self.save_deadline.is_none() {
                        self.save_deadline = Some(Instant::now() + QUEUE_SAVE_DEBOUNCE);
                    }
                } else {
                    self.save_deadline = None;
                }
                Ok(summary)
            }
            Err(failure) => {
                self.repair = true;
                self.save_deadline = Some(Instant::now() + JOURNAL_COMPACT_RETRY);
                if background {
                    eprintln!(
                        "[ffmpegfreeui-rs][警告] 自动保存编码队列失败：{}",
                        failure.message
                    );
                }
                Err(failure)
            }
        }
    }

    fn process_writer_event(&mut self, event: JournalWriterEvent, background: bool) {
        match event {
            JournalWriterEvent::SnapshotRequest(request) => {
                if self.in_flight_token == Some(request.token) {
                    self.respond_to_snapshot(request);
                } else {
                    eprintln!(
                        "[ffmpegfreeui-rs][警告] 忽略过期/不匹配的队列快照请求令牌：{}（当前 {:?}）",
                        request.token, self.in_flight_token
                    );
                }
            }
            JournalWriterEvent::WriteFinished(finished) => {
                if self.write_in_flight && self.in_flight_token == Some(finished.token) {
                    let _ = self.handle_write_finished(finished, background);
                } else {
                    eprintln!(
                        "[ffmpegfreeui-rs][警告] 忽略过期/不匹配的队列写入完成事件：令牌 {}（当前 {:?}）",
                        finished.token, self.in_flight_token
                    );
                }
            }
            JournalWriterEvent::Disabled { .. }
            | JournalWriterEvent::Enabled { .. }
            | JournalWriterEvent::ShutdownComplete => {}
        }
    }

    /// 主循环每轮非阻塞处理 writer 事件（`WriteFinished` 等）。
    fn poll_writer_events(&mut self) {
        while let Some(event) = self
            .writer
            .as_ref()
            .and_then(|writer| writer.try_recv_event().ok())
        {
            self.process_writer_event(event, true);
        }
    }

    /// 若上一笔写入仍在进行则阻塞等待完成（期间处理快照请求/完成事件）。
    fn wait_for_in_flight_write(&mut self) -> Result<(), String> {
        while self.write_in_flight {
            let event = match self.recv_writer_event() {
                Ok(event) => event,
                Err(error) => {
                    self.retire_writer_and_mark_repair();
                    return Err(error.message().to_owned());
                }
            };
            self.process_writer_event(event, true);
        }
        Ok(())
    }

    /// 应用自恢复开关（[`QueueCommand::SetSelfRecovery`]）：串行等待在途写入 → 切换 Writer →
    /// 应答 [`QueueEvent::SelfRecoveryApplied`]。关闭失败仍保持关闭（设置已生效）并报告错误。
    fn set_self_recovery(&mut self, enabled: bool) {
        if self.self_recovery_enabled == enabled {
            let _ = self.event_tx.send(QueueEvent::SelfRecoveryApplied {
                enabled,
                error: None,
            });
            self.mark_snapshot();
            return;
        }
        let error = if enabled {
            self.enable_self_recovery().err()
        } else {
            self.disable_self_recovery().err()
        };
        let _ = self
            .event_tx
            .send(QueueEvent::SelfRecoveryApplied { enabled, error });
        self.mark_snapshot();
    }

    /// 关闭自恢复（3FUI `应用自恢复设置(False)`）：
    /// 1) 等待在途写入完成；2) 置开关 false；3) 停保存定时器、清待写/排序/修复；
    /// 4) 清零 Writer 字节计数/预设集合并删除主/备/旧 pending；内存队列与断开监视保留。
    fn disable_self_recovery(&mut self) -> Result<(), String> {
        let mut errors = Vec::new();
        if let Err(error) = self.wait_for_in_flight_write() {
            errors.push(error);
        }
        self.self_recovery_enabled = false;
        self.config.self_recovery_enabled = false;
        self.save_deadline = None;
        self.dirty_tasks.clear();
        self.dirty_additions.clear();
        self.dirty_order = false;
        self.repair = false;
        // 关闭是显式操作：缓存（含之前因归档失败保留的原文件）由 Writer 删除；
        // 清除本会话暂停保存保护，避免重新启用后仍无法重建。
        self.queue_load_error = None;
        if let Err(error) = self.disable_writer_and_delete_caches() {
            errors.push(error);
        }
        // 重建 Writer 走修复语义时可能重新置 repair；禁用状态不保留待修复标记
        // （重新启用时 `enable_self_recovery` 会重新置 true 并写完整检查点）。
        self.repair = false;
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("\n"))
        }
    }

    /// 重新启用自恢复（3FUI `应用自恢复设置(True)`）：
    /// 置修复标志、通知 Writer 重建状态、0ms 预约保存（空队列写空检查点）；序号只增不减。
    fn enable_self_recovery(&mut self) -> Result<(), String> {
        let mut errors = Vec::new();
        if let Err(error) = self.wait_for_in_flight_write() {
            errors.push(error);
        }
        self.self_recovery_enabled = true;
        self.config.self_recovery_enabled = true;
        self.queue_load_error = None;
        self.save_deadline = None;
        self.dirty_tasks.clear();
        self.dirty_additions.clear();
        self.dirty_order = false;
        self.repair = true;
        let ack = match self.wait_for_writer_ready() {
            Ok(()) => match self.writer.as_ref() {
                Some(writer) => {
                    let token = writer.enable();
                    self.await_writer_ack(token, true)
                }
                None => Err(WriterWaitError::Unavailable.message().to_owned()),
            },
            Err(error) => Err(error),
        };
        if let Err(error) = ack {
            errors.push(error);
        }
        // 0ms 预约：主循环下一轮立即收集完整检查点（`repair=true`，空队列也写）。
        self.save_deadline = Some(Instant::now());
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("\n"))
        }
    }

    /// 通知 Writer 禁用并删除自恢复缓存；Writer 不可用时直接删除。
    fn disable_writer_and_delete_caches(&mut self) -> Result<(), String> {
        self.wait_for_writer_ready()?;
        match self.writer.as_ref() {
            Some(writer) => {
                let token = writer.disable();
                self.await_writer_ack(token, false)
            }
            None => self.delete_caches_without_writer(),
        }
    }

    /// 同步等待 Writer 对 Disable/Enable 的应答；期间继续处理快照请求与写入完成事件。
    fn await_writer_ack(&mut self, token: u64, expect_enabled: bool) -> Result<(), String> {
        loop {
            let event = match self.recv_writer_event() {
                Ok(event) => event,
                Err(error) => {
                    self.retire_writer_and_mark_repair();
                    return Err(error.message().to_owned());
                }
            };
            match event {
                JournalWriterEvent::Disabled { token: got, result }
                    if !expect_enabled && got == token =>
                {
                    return result;
                }
                JournalWriterEvent::Enabled { token: got } if expect_enabled && got == token => {
                    return Ok(());
                }
                other => self.process_writer_event(other, true),
            }
        }
    }

    /// Writer 不可用时的兜底删除：主文件、备份、两个历史旧 pending 缓存。
    fn delete_caches_without_writer(&self) -> Result<(), String> {
        let path = queue_file_path(&self.config.data);
        let backup = queue_backup_path(&path);
        let mut failures = Vec::new();
        for target in [&path, &backup] {
            match fs::remove_file(target) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => failures.push(format!("无法删除 {}：{error}", target.display())),
            }
        }
        if let Err(error) = crate::queue::cache::delete_legacy_pending_caches(&self.config.data) {
            failures.push(error);
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("\n"))
        }
    }

    /// 立即保存（退出/立即保存/Detach/恢复监视变化）：刷新运行中任务后同步等待写盘结果。
    ///
    /// 若此时没有待写/排序/修复且无运行中任务，直接返回成功且不写盘（3FUI 语义）。
    fn perform_save_now(&mut self, refresh_running: bool) -> Result<(), String> {
        if !self.self_recovery_enabled {
            return Ok(());
        }
        if let Some(error) = &self.queue_load_error {
            return Err(format!(
                "队列持久化文件损坏且无法归档/读取，已暂停保存（原文件已保留；本会话需重启或手工修复后才能恢复自动保存）：{error}"
            ));
        }
        if self.restoring {
            return Ok(());
        }
        self.poll_writer_rebuild();
        self.wait_for_in_flight_write()?;
        if refresh_running {
            self.mark_running_tasks_dirty();
        }
        if !self.has_pending_save() {
            self.save_deadline = None;
            return Ok(());
        }
        self.save_deadline = None;
        self.wait_for_writer_ready()?;
        let begin = self.take_begin_write(refresh_running);
        if let Some(finished) = self.send_begin_write_and_await_snapshot(begin)? {
            return match self.handle_write_finished(finished, false) {
                Ok(_) => Ok(()),
                Err(failure) => Err(failure.message),
            };
        }
        let expected = self.in_flight_token;
        loop {
            let event = match self.recv_writer_event() {
                Ok(event) => event,
                Err(error) => {
                    self.retire_writer_and_mark_repair();
                    return Err(error.message().to_owned());
                }
            };
            match event {
                JournalWriterEvent::SnapshotRequest(request) => {
                    if expected == Some(request.token) {
                        self.respond_to_snapshot(request);
                    } else {
                        eprintln!(
                            "[ffmpegfreeui-rs][警告] 忽略不匹配的队列快照请求令牌（期望 {:?}，实际 {}）",
                            expected, request.token
                        );
                    }
                }
                JournalWriterEvent::WriteFinished(finished) => {
                    if expected.is_some() && self.in_flight_token == Some(finished.token) {
                        return match self.handle_write_finished(finished, false) {
                            Ok(_) => Ok(()),
                            Err(failure) => Err(failure.message),
                        };
                    }
                    eprintln!(
                        "[ffmpegfreeui-rs][警告] 忽略过期/不匹配的队列写入完成事件：令牌 {}（期望 {:?}）",
                        finished.token, expected
                    );
                }
                _ => {}
            }
        }
    }

    /// 立即保存队列（退出前「立即保存」/Detach；写 `QueueTasks.json` 后应答 [`QueueEvent::QueueSaved`]）。
    fn save_queue_now(&mut self) {
        let path = queue_file_path(&self.config.data);
        let error = self.perform_save_now(true).err();
        let _ = self.event_tx.send(QueueEvent::QueueSaved { path, error });
    }

    // ---- 暂停 / 恢复 / 停止 ----

    fn pause_task(&mut self, id: &TaskId) {
        let Some(index) = self.find_index(id) else {
            return;
        };
        if !self.tasks[index].can_pause() {
            return;
        }
        if self.tasks[index].disconnected {
            self.control_disconnected_task(index, ProcessSignal::Stop);
            return;
        }
        let stage_name = self.task_stage_name(index);
        // 执行中却没有子进程句柄说明状态与运行时不一致：必须留日志，不能静默吞掉
        // 用户点下的「暂停」（静默 return 会让 UI 一直显示「正在处理」）。
        // 先完成借用（running/child），拿到结果后再改 tasks，避免同时借用 self。
        let attempt: Result<u32, String> = match self.running.get_mut(id) {
            None => Err("任务处于执行中但没有运行中的子进程".to_owned()),
            Some(runtime) => match runtime.child.as_mut() {
                None => Err("当前阶段尚未启动子进程".to_owned()),
                Some(child) => {
                    let pid = child.pid();
                    child
                        .suspend()
                        .map(|()| pid)
                        .map_err(|error| format!("进程 {pid} 暂停失败：{error}；任务仍在继续处理"))
                }
            },
        };
        match attempt {
            Ok(_) => {
                self.tasks[index].pause();
                self.tasks[index]
                    .log
                    .append_system(&stage_name, "[ffmpegfreeui-rs] 任务已暂停");
                self.mark_task_dirty(id);
                self.notify_updated(id);
            }
            Err(message) => {
                // 明确日志 + 通知 UI 刷新（状态保持「正在处理」，用户能看到未生效原因）。
                self.tasks[index].log.append(
                    &stage_name,
                    format!("[ffmpegfreeui-rs] 暂停失败：{message}"),
                    true,
                );
                self.notify_updated(id);
            }
        }
    }

    fn resume_task(&mut self, id: &TaskId) {
        let Some(index) = self.find_index(id) else {
            return;
        };
        if !self.tasks[index].can_resume() {
            return;
        }
        // 输出根强制（恢复续写前）：Paused 任务在发送 SIGCONT/恢复子进程前重新校验已确定
        // 的最终输出；拒绝则不续写、不发送信号，走输出根拒绝收尾（不进入失败清理）。
        let rejected = self
            .validate_existing_output_roots(&self.tasks[index])
            .err();
        if let Some(message) = rejected {
            self.reject_output_root(index, message);
            return;
        }
        if self.tasks[index].disconnected {
            self.control_disconnected_task(index, ProcessSignal::Continue);
            return;
        }
        let stage_name = self.task_stage_name(index);
        let attempt: Result<u32, String> = match self.running.get_mut(id) {
            None => Err("任务处于执行中但没有运行中的子进程".to_owned()),
            Some(runtime) => match runtime.child.as_mut() {
                None => Err("当前阶段尚未启动子进程".to_owned()),
                Some(child) => {
                    let pid = child.pid();
                    child
                        .resume()
                        .map(|()| pid)
                        .map_err(|error| format!("进程 {pid} 恢复失败：{error}；任务仍保持已暂停"))
                }
            },
        };
        match attempt {
            Ok(_) => {
                self.tasks[index].resume();
                self.tasks[index]
                    .log
                    .append_system(&stage_name, "[ffmpegfreeui-rs] 任务已恢复");
                self.mark_task_dirty(id);
                self.notify_updated(id);
            }
            Err(message) => {
                self.tasks[index].log.append(
                    &stage_name,
                    format!("[ffmpegfreeui-rs] 恢复失败：{message}"),
                    true,
                );
                self.notify_updated(id);
            }
        }
    }

    fn stop_task(&mut self, id: &TaskId) {
        let Some(index) = self.find_index(id) else {
            return;
        };
        if !self.tasks[index].can_stop() {
            return;
        }
        if self.tasks[index].disconnected {
            self.stop_disconnected_task(index);
            return;
        }
        let stage_name = self.task_stage_name(index);
        // 3FUI `停止并报告是否停止执行`：先记「正在停止任务」再终止/收尾。
        self.tasks[index]
            .log
            .append_system(&stage_name, "[ffmpegfreeui-rs] 正在停止任务");
        let was_executing = self.tasks[index].request_stop();
        // ：手动停止后关闭自动开始，避免被自动调度重新启动。
        self.tasks[index].allow_auto_start = false;
        if let Some(step) = self.tasks[index].current_step_mut()
            && step.state == StepState::Running
        {
            step.state = StepState::Stopped;
        }
        self.tasks[index]
            .log
            .append_system(&stage_name, "[ffmpegfreeui-rs] 任务已手动停止");
        self.mark_task_dirty(id);
        if was_executing && let Some(runtime) = self.running.remove(id) {
            self.finalize_task(index, runtime, TaskOutcome::Stopped);
            return;
        }
        self.notify_updated(id);
        self.mark_snapshot();
    }

    // ---- 事件 / 快照 ----

    fn summaries(&self) -> Vec<TaskSummary> {
        self.tasks
            .iter()
            .map(|task| TaskSummary::from_task(task, &self.config))
            .collect()
    }

    fn mark_snapshot(&mut self) {
        self.snapshot_dirty = true;
    }

    fn flush_events(&mut self) {
        if !self.snapshot_dirty {
            return;
        }
        self.snapshot_dirty = false;
        let _ = self.event_tx.send(QueueEvent::Snapshot(self.summaries()));
        let _ = self.event_tx.send(QueueEvent::QueueChanged);
    }

    fn notify_updated(&self, id: &TaskId) {
        let _ = self.event_tx.send(QueueEvent::TaskUpdated(id.clone()));
    }

    /// 立即把任务当前日志作为**全量重建**事件发给 UI(`reset=true`)。
    ///
    /// 断开任务没有子进程/`running` 泵（不在 `pump_task` 的增量发送链里），其暂停/恢复/停止
    /// 日志必须显式推送；全量重建与 3FUI 日志窗口「版本变化即重建」语义一致（日志量小）。
    fn emit_task_log_snapshot(&self, index: usize) {
        let task = &self.tasks[index];
        let _ = self.event_tx.send(QueueEvent::TaskLog {
            id: task.id.clone(),
            entries: task.log.entries.iter().cloned().collect(),
            version: task.log.version,
            structure_version: task.log.structure_version,
            reset: true,
            latest_progress: task.log.latest_progress().cloned(),
        });
    }

    // ---- 小工具 ----

    fn find_index(&self, id: &TaskId) -> Option<usize> {
        self.tasks.iter().position(|task| &task.id == id)
    }

    fn task_stage_name(&self, index: usize) -> String {
        self.tasks[index]
            .current_step_ref()
            .map(|step| step.display_name.clone())
            .unwrap_or_default()
    }
}

/// `GeneratedStage` → UI/状态机 `Step`。
fn stage_to_step(stage: &GeneratedStage) -> Step {
    let mut step = Step::new(stage.stage, stage.display.clone());
    step.filter_graph = stage.filter_graph.clone();
    step.map_args = stage.map_args.clone();
    step.output_filter_args = stage.output_filter_args.clone();
    step.needs_media_duration = stage.needs_duration;
    step.note = stage.note.clone();
    step
}

/// 帧服务器模板相对路径的基准目录：3FUI 用 `Application.StartupPath`（可执行文件目录）。
///
/// 不再读取任何“工作目录”设置：可执行文件目录 → 当前目录 → `.`（前两者不可用时回退）。
fn frame_server_template_base_dir() -> PathBuf {
    frame_server_template_base_dir_from(
        std::env::current_exe().ok().as_deref(),
        std::env::current_dir().ok().as_deref(),
    )
}

/// 可注入的基准目录计算（测试用）：exe 路径 → 其父目录（非空）；否则 cwd；否则 `.`。
fn frame_server_template_base_dir_from(exe: Option<&Path>, cwd: Option<&Path>) -> PathBuf {
    exe.and_then(Path::parent)
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .or_else(|| cwd.map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// 把任务开始时生成的帧服务器脚本登记到任务级清理器
/// （3FUI `编码任务_v6.vb:541,922-928`：任务结束/失败/停止时删除脚本）。
fn register_frameserver_scripts(
    cleanup: &mut TempCleanup,
    scripts: &[crate::command::frameserver::FrameserverScript],
) {
    for script in scripts {
        cleanup.register_file(script.path.clone());
    }
}

/// 清理单个任务残留的帧服务器脚本（Detach 后下次恢复 / 断开任务结束/停止/移除时）。
///
/// 只删除内容与当前模板渲染结果完全一致的文件（证明是本项目为该任务生成的脚本）；
/// 模板缺失/被修改、文件内容不同（用户文件）一律保留，返回删除数量。
fn cleanup_task_frameserver_scripts(task: &Task) -> usize {
    let Some(preset) = task.preset.as_ref() else {
        return 0;
    };
    let base_dir = frame_server_template_base_dir();
    crate::command::frameserver::cleanup_generated_scripts(
        preset,
        &task.input,
        task.id.as_str(),
        &base_dir,
    )
}

/// 把计划里声明的临时产物登记到任务级清理器。
///
/// 生产计划端口(`platform::engine_adapter`)会把帧服务器脚本放进 `temp_files`；
/// 引擎启动时已按真实生成结果登记同一路径，[`TempCleanup`] 去重后不会重复删除。
fn register_plan_temp(cleanup: &mut TempCleanup, stages: &[GeneratedStage]) {
    for stage in stages {
        for file in &stage.temp_files {
            cleanup.register_file(file.clone());
        }
        for prefix in &stage.temp_prefixes {
            cleanup.register_prefix(prefix.clone());
        }
        for dir in &stage.temp_dirs {
            cleanup.register_dir(dir.clone());
        }
    }
}

/// 保存的进程身份是否完整（pid/starttime/boot_id 三者齐全）。
///
/// 3FUI 只比较 PID 存在性；本项目用 starttime+boot_id 硬化——**身份不完整时禁止发送任何
/// 信号**（旧持久化文件/非 Linux 的 PID-only 回退），避免 PID 复用把无关进程杀掉。
fn saved_identity_complete(saved: &RestoredProcess) -> bool {
    saved.pid > 0 && saved.start_ticks > 0 && !saved.boot_id.is_empty()
}

/// 保存的进程身份是否足以做存活/信号校验：
/// 同 boot 的 `start_ticks+boot_id`，或 v3 持久化的 `进程启动时间Utc`。
fn saved_identity_usable(saved: &RestoredProcess) -> bool {
    saved_identity_complete(saved) || (saved.pid > 0 && saved.start_time_utc_ms.is_some())
}

/// 身份不完整时返回的中文错误（日志/事件用，明确“已阻止发送信号”）。
const IDENTITY_INCOMPLETE_ERROR: &str =
    "恢复进程身份未知（starttime/boot_id 或进程启动时间缺失），已阻止发送信号";

/// 断开任务进程组的「先 SIGTERM → 宽限 → SIGKILL」；`gone` 用于每 20ms 判定进程是否已消失。
fn signal_tree_with_grace(
    control: &dyn ProcessControl,
    process: &RestoredProcess,
    grace: Duration,
    gone: impl Fn(&RestoredProcess) -> bool,
) -> Result<(), ProcessError> {
    if !saved_identity_usable(process) {
        return Err(ProcessError::Operation(
            IDENTITY_INCOMPLETE_ERROR.to_owned(),
        ));
    }
    if gone(process) {
        return Ok(());
    }
    // SIGTERM 失败通常是进程恰好已退出；继续轮询即可（3FUI `Kill(True)` 的直接终止语义）。
    let _ = control.signal_group(process.pid, ProcessSignal::Terminate);
    let deadline = Instant::now() + grace;
    while Instant::now() < deadline {
        if gone(process) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(20));
    }
    if gone(process) {
        return Ok(());
    }
    control.signal_group(process.pid, ProcessSignal::Kill)
}

/// 解析 ffprobe 获取时长阶段的输出：首个可解析为 >0 的数值（3FUI `提取FFprobe时长`）。
fn parse_probe_duration(output_cache: &[String]) -> Option<f64> {
    for line in output_cache {
        if let Ok(value) = line.trim().parse::<f64>()
            && value.is_finite()
            && value > 0.0
        {
            return Some(value);
        }
    }
    // 兜底：ffprobe 输出里带 `Duration: HH:MM:SS` 的情况。
    let text = output_cache.join("\n");
    extract_duration_seconds(&text)
}

// ---------------------------------------------------------------------------
// 单测： 公平调度 + 断开/恢复/Detach（三层测试都放在本文件内以遵守写作用域）
// ---------------------------------------------------------------------------

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::process::CommandExt;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use crate::ffmpeg::{
        ALL_FFMPEG_FEATURES, FeaturePrograms, FeatureProgramsTable, FfmpegFeature,
    };
    use crate::preset::CommandStage;
    use crate::queue::ExecToken;
    use crate::queue::TaskState;

    use super::*;

    // ---------------- 通用测试工具 ----------------

    /// 测试临时目录（Drop 时递归删除）。
    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(tag: &str) -> Self {
            let nanos = SystemTime::now()
                .duration_since(crate::time::UNIX_EPOCH)
                .expect("系统时间早于 UNIX_EPOCH")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "ffmpegfreeui-rs-w32-{tag}-{}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).expect("创建测试临时目录");
            Self { path }
        }

        fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.path).ok();
        }
    }

    /// Unix 目录权限守卫：Drop 时恢复原权限（制造保存/归档失败后保证临时目录可清理）。
    #[cfg(unix)]
    struct PermGuard {
        path: PathBuf,
        original: fs::Permissions,
    }

    #[cfg(unix)]
    impl PermGuard {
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
    impl Drop for PermGuard {
        fn drop(&mut self) {
            fs::set_permissions(&self.path, self.original.clone()).ok();
        }
    }

    fn data(dir: &TempDir) -> DataPaths {
        DataPaths::from_root(dir.path())
    }

    fn empty_lines() -> Receiver<LineEvent> {
        let (tx, rx) = unbounded();
        drop(tx);
        rx
    }

    /// 单阶段假计划：display/argv 带输入文件名，便于断言启动顺序。
    struct FixedPlanner;

    impl PlanProvider for FixedPlanner {
        fn plan(
            &self,
            _preset: &PresetV6,
            input: &Path,
            _output: &Path,
            _media_duration_seconds: Option<f64>,
        ) -> CommandPlan {
            let text = format!("input={}", input.display());
            let mut stage = GeneratedStage::new(CommandStage::NormalSingle, &text);
            stage.program = PathBuf::from("fake-ffmpeg");
            stage.argv = vec![text];
            CommandPlan::new(vec![stage])
        }

        fn probe_duration(&self, _input: &Path) -> GeneratedStage {
            let mut stage = GeneratedStage::new(CommandStage::ProbeDuration, "probe");
            stage.program = PathBuf::from("fake-ffprobe");
            stage.argv = vec!["probe".to_owned()];
            stage
        }
    }

    /// 假子进程：永不退出（只用于调度单元测试，不产生真实进程）。
    struct FakeChild {
        stdout_rx: Receiver<LineEvent>,
        stderr_rx: Receiver<LineEvent>,
    }

    impl ChildHandle for FakeChild {
        fn pid(&self) -> u32 {
            4242
        }
        fn stdout_lines(&self) -> &Receiver<LineEvent> {
            &self.stdout_rx
        }
        fn stderr_lines(&self) -> &Receiver<LineEvent> {
            &self.stderr_rx
        }
        fn try_wait(&mut self) -> Result<Option<ExitInfo>, ProcessError> {
            Ok(None)
        }
        fn wait(&mut self) -> Result<ExitInfo, ProcessError> {
            Ok(ExitInfo::from_code(Some(0)))
        }
        fn suspend(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
        fn resume(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
        fn terminate_tree(&mut self, _grace: Duration) -> Result<(), ProcessError> {
            Ok(())
        }
    }

    /// 记录 spawn 参数的假 runner（调度单元测试）。
    #[derive(Default)]
    struct FakeRunner {
        spawned: Mutex<Vec<Vec<String>>>,
        programs: Mutex<Vec<PathBuf>>,
        cwds: Mutex<Vec<Option<PathBuf>>>,
    }

    impl FakeRunner {
        fn spawned_argv(&self) -> Vec<Vec<String>> {
            self.spawned.lock().expect("spawn 锁").clone()
        }

        /// 按启动顺序记录的可执行文件路径。
        fn spawned_programs(&self) -> Vec<PathBuf> {
            self.programs.lock().expect("program 锁").clone()
        }

        /// 按启动顺序记录的工作目录（`None` = 继承当前目录）。
        fn spawned_cwds(&self) -> Vec<Option<PathBuf>> {
            self.cwds.lock().expect("cwd 锁").clone()
        }

        fn spawn_count(&self) -> usize {
            self.spawned.lock().expect("spawn 锁").len()
        }

        /// 由 argv[0] = `input=<路径>` 提取任务名（对应 auto_task 的输入文件名）。
        fn spawned_names(&self) -> Vec<String> {
            self.spawned_argv()
                .iter()
                .filter_map(|argv| {
                    let arg = argv.first()?;
                    let input = arg.strip_prefix("input=").unwrap_or(arg);
                    Path::new(input)
                        .file_stem()
                        .map(|stem| stem.to_string_lossy().into_owned())
                })
                .collect()
        }
    }

    impl ProcessRunner for FakeRunner {
        fn spawn(&self, spec: SpawnSpec) -> Result<Box<dyn ChildHandle>, ProcessError> {
            self.programs
                .lock()
                .expect("program 锁")
                .push(spec.program.clone());
            self.cwds.lock().expect("cwd 锁").push(spec.cwd.clone());
            self.spawned.lock().expect("spawn 锁").push(spec.argv);
            Ok(Box::new(FakeChild {
                stdout_rx: empty_lines(),
                stderr_rx: empty_lines(),
            }))
        }
    }

    fn fake_engine(
        dir: &TempDir,
        concurrency_setting: u32,
    ) -> (EngineState, Receiver<QueueEvent>, Arc<FakeRunner>) {
        fake_engine_with_control(
            dir,
            concurrency_setting,
            Arc::new(SystemProcessControl::new()),
        )
    }

    fn fake_engine_with_control(
        dir: &TempDir,
        concurrency_setting: u32,
        process_control: Arc<dyn ProcessControl>,
    ) -> (EngineState, Receiver<QueueEvent>, Arc<FakeRunner>) {
        let runner = Arc::new(FakeRunner::default());
        let planner: Arc<dyn PlanProvider> = Arc::new(FixedPlanner);
        let config = EngineConfig::new(runner.clone(), planner, data(dir))
            .with_tick(Duration::from_millis(5))
            .with_concurrency_setting(concurrency_setting)
            .with_process_control(process_control);
        let (tx, rx) = unbounded();
        (EngineState::new(config, tx), rx, runner)
    }

    fn auto_task(dir: &TempDir, name: &str) -> Task {
        let mut task =
            Task::new_preset(dir.path().join(format!("{name}.mp4")), PresetV6::default());
        task.name = name.to_owned();
        task.output = dir.path().join(format!("{name}.mkv"));
        task.allow_auto_start = true;
        task
    }

    /// 构造「已停止但仍在执行（停止清理中）」的任务（3FUI `等待停止清理的任务`）。
    fn stopped_cleaning_task(dir: &TempDir, name: &str) -> (Task, ExecToken) {
        let mut task = auto_task(dir, name);
        let token = task.begin_execution();
        assert!(token.is_valid());
        assert!(task.request_stop());
        assert_eq!(task.state, TaskState::Stopped);
        assert!(task.is_executing());
        (task, token)
    }

    // ---------------- ：公平调度（单元） ----------------

    #[test]
    fn schedule_from_prefers_completion_position_then_wraps() {
        let dir = TempDir::new("sched-priority");
        let (mut state, _rx, runner) = fake_engine(&dir, 2); // 上限 3
        state.tasks = vec![
            auto_task(&dir, "A"),
            auto_task(&dir, "B"),
            auto_task(&dir, "C"),
        ];
        // 3FUI 完成回调从完成任务的下标开始：先 B、C，仍有空位才回绕 A。
        state.schedule_from(1);
        assert_eq!(runner.spawned_names(), vec!["B", "C", "A"]);
        assert_eq!(state.running.len(), 3);
    }

    /// 3FUI 6.6.0：**已停止(Stopped)任务不会被自动启动**。
    ///
    /// 6.6.0 `可自动开始` 收敛为「仅未处理」；已停止任务即使 `allow_auto_start=true`
    /// （旧文件/外部构造）也不会被 reset 重启。本项目 手动停止已清 allow
    /// 本用例覆盖更宽的回归边界。
    #[test]
    fn schedule_from_never_auto_starts_stopped_tasks() {
        let dir = TempDir::new("sched-no-restart");
        let (mut state, _rx, runner) = fake_engine(&dir, 2); // 上限 3
        let mut stopped = auto_task(&dir, "B");
        stopped.state = TaskState::Stopped;
        stopped.allow_auto_start = true;
        state.tasks = vec![auto_task(&dir, "A"), stopped, auto_task(&dir, "C")];
        state.schedule_from(0);
        // 只启动两个未处理任务；已停止的 B 不重置、不启动。
        assert_eq!(runner.spawned_names(), vec!["A", "C"]);
        assert_eq!(state.tasks[1].state, TaskState::Stopped);
        assert!(!state.tasks[1].is_executing());
    }

    /// 3FUI 6.6.0 `等待停止清理后调度起始索引`：并发位满且存在停止清理中任务时
    /// 记录本次扫描起点；该任务收尾（结束执行）后从记录索引继续调度。
    #[test]
    fn waiting_cleanup_start_is_recorded_and_continues_after_stop() {
        let dir = TempDir::new("sched-wait-index");
        let (mut state, _rx, runner) = fake_engine(&dir, 0); // 上限 1
        let mut running = auto_task(&dir, "A");
        let running_token = running.begin_execution();
        assert!(running_token.is_valid());
        let (stopped, stopped_token) = stopped_cleaning_task(&dir, "B");
        state.tasks = vec![running, stopped, auto_task(&dir, "C")];
        // 并发位已满 + 存在停止清理中任务 → 记录扫描起点(6.6.0)。
        state.schedule_from(1);
        assert_eq!(state.waiting_cleanup_start, Some(1));
        assert_eq!(runner.spawn_count(), 0);

        // A 手动停止清理结束（释放并发位）；B 收尾时从记录索引继续调度。
        assert!(state.tasks[0].finish_execution(running_token));
        state.tasks[0].state = TaskState::Stopped;
        assert!(state.tasks[1].finish_execution(stopped_token));
        let start = state
            .take_schedule_start_after_task_end(1, true, true)
            .expect("手动停止应继续记录的等待清理起点");
        assert_eq!(start, 1);
        assert_eq!(state.waiting_cleanup_start, None);
        state.request_schedule(start);
        state.process_schedule_requests();
        assert_eq!(runner.spawned_names(), vec!["C"]);
    }

    #[test]
    fn no_slot_schedule_still_records_waiting_cleanup_from_start() {
        let dir = TempDir::new("sched-noslot");
        let (mut state, _rx, runner) = fake_engine(&dir, 0); // 上限 1
        let (stopped, _token) = stopped_cleaning_task(&dir, "B");
        let mut running = auto_task(&dir, "A");
        let token = running.begin_execution(); // 占槽但未真实 spawn
        assert!(token.is_valid());
        state.tasks = vec![running, stopped, auto_task(&dir, "C")];
        // 无空槽：仍记录本次扫描起始索引，待停止清理结束后续调度。
        state.schedule_from(1);
        assert_eq!(runner.spawn_count(), 0);
        assert_eq!(state.waiting_cleanup_start, Some(1));
        assert_eq!(state.tasks[2].state, TaskState::Pending);
    }

    /// 6.6.0 `异步执行任务` 收尾调度语义：
    /// - 停止本身不推进队列（无记录索引 → 不调度）；
    /// - 停止继续此前记录的等待清理索引，且不受 `完成后自动调度队列` 门控；
    /// - 自然结束从完成任务下标继续；`完成后自动调度队列=false` 不触发。
    #[test]
    fn task_end_schedule_start_follows_6_6_0_semantics() {
        let dir = TempDir::new("sched-end");
        let (mut state, _rx, _runner) = fake_engine(&dir, 2);
        assert_eq!(
            state.take_schedule_start_after_task_end(1, true, true),
            None,
            "停止本身不推进队列"
        );
        state.waiting_cleanup_start = Some(3);
        assert_eq!(
            state.take_schedule_start_after_task_end(1, true, false),
            Some(3),
            "停止继续记录的等待清理索引（不受完成后自动调度门控）"
        );
        assert_eq!(state.waiting_cleanup_start, None);
        assert_eq!(
            state.take_schedule_start_after_task_end(2, false, true),
            Some(2),
            "自然结束从完成位置继续"
        );
        assert_eq!(
            state.take_schedule_start_after_task_end(2, false, false),
            None,
            "完成后自动调度关闭时不触发"
        );
    }

    /// 6.6.0 `重置`：重置后「允许自动启动」受全局自动开始设置约束
    /// （`允许自动启动 = 允许自动启动 AndAlso 自动开始任务选项 = 0`）。
    #[test]
    fn reset_respects_global_auto_start_setting() {
        let dir = TempDir::new("reset-auto-start");
        let (mut state, _rx, _runner) = fake_engine(&dir, 0);
        state.auto_start_enabled = false;
        let mut completed = auto_task(&dir, "完成");
        completed.state = TaskState::Completed;
        let mut stopped = auto_task(&dir, "停止");
        stopped.state = TaskState::Stopped;
        state.tasks = vec![completed, stopped];
        let ids: Vec<TaskId> = state.tasks.iter().map(|task| task.id.clone()).collect();
        state.reset_tasks(&ids);
        assert!(
            state
                .tasks
                .iter()
                .all(|task| task.state == TaskState::Pending)
        );
        assert!(
            state.tasks.iter().all(|task| !task.allow_auto_start),
            "全局自动开始关闭时，重置后允许自动启动必须为 false"
        );

        // 全局自动开始开启时保留任务原有值（true 保持 true）。
        state.auto_start_enabled = true;
        state.tasks = vec![auto_task(&dir, "停止2")];
        state.tasks[0].state = TaskState::Stopped;
        state.tasks[0].allow_auto_start = true;
        let ids: Vec<TaskId> = state.tasks.iter().map(|task| task.id.clone()).collect();
        state.reset_tasks(&ids);
        assert_eq!(state.tasks[0].state, TaskState::Pending);
        assert!(state.tasks[0].allow_auto_start);
    }

    /// 完成提示忙碌判定不再包含「已停止 + 可自动开始」（6.6.0 条件收敛）。
    #[test]
    fn completion_prompt_ignores_stopped_tasks() {
        let dir = TempDir::new("completion-stopped");
        let (mut state, rx, _runner) = fake_engine(&dir, 0);
        let mut completed = auto_task(&dir, "完成");
        completed.state = TaskState::Completed;
        let mut stopped = auto_task(&dir, "停止");
        stopped.state = TaskState::Stopped;
        stopped.allow_auto_start = true;
        state.tasks = vec![completed, stopped];
        state.completion_pending = true;
        state.check_completion_sound();
        assert!(
            rx.try_recv().ok().is_some_and(|event| {
                matches!(event, QueueEvent::BatchCompleted { has_error: false })
            }),
            "只含已完成/已停止任务时必须发出整批完成提示"
        );
    }

    #[test]
    fn paused_task_occupies_concurrency_slot() {
        let dir = TempDir::new("sched-paused");
        let (mut state, _rx, runner) = fake_engine(&dir, 0); // 上限 1
        let mut paused = auto_task(&dir, "A");
        let token = paused.begin_execution();
        assert!(token.is_valid());
        assert!(paused.pause());
        state.tasks = vec![paused, auto_task(&dir, "B")];
        state.schedule_from(0);
        assert_eq!(
            runner.spawn_count(),
            0,
            "暂停任务占并发槽，不得再启动新任务"
        );
        assert_eq!(state.active_slot_count(), 1);
    }

    #[test]
    fn command_line_schedule_flag_follows_3fui_participation() {
        let dir = TempDir::new("sched-flags");
        let (mut state, _rx, _runner) = fake_engine(&dir, 0);
        // 旧 AddCommandLine：`schedule_after_completion` 取 allow_auto_start（3FUI 参与自动调度双字段）。
        state.add_command_line(
            "混流任务".to_owned(),
            PathBuf::new(),
            PathBuf::new(),
            vec![],
            FfmpegFeature::PrimaryEncode,
            false,
            false,
        );
        // 显式变体：允许自动启动但完成后不触发调度。
        state.add_command_line(
            "显式任务".to_owned(),
            PathBuf::new(),
            PathBuf::new(),
            vec![],
            FfmpegFeature::PrimaryEncode,
            true,
            false,
        );
        assert!(
            !state.tasks[0].schedule_after_completion,
            "工具任务（混流/合并）不触发完成后调度"
        );
        assert!(state.tasks[1].allow_auto_start);
        assert!(!state.tasks[1].schedule_after_completion);
        // 默认值：3FUI 未显式设置 = True（Whisper/预设任务参与自动调度）。
        assert!(Task::new_command_line("Whisper", vec![]).schedule_after_completion);
        assert!(Task::new_preset("/videos/a.mp4", PresetV6::default()).schedule_after_completion);
    }

    // ---------------- 真实 sh 子进程 runner / 引擎线程测试工具 ----------------

    /// 测试用真实子进程句柄：进程组控制（SIGSTOP/SIGCONT/SIGTERM→SIGKILL）+ detach。
    struct ShChild {
        child: std::process::Child,
        pid: u32,
        stdout_rx: Receiver<LineEvent>,
        stderr_rx: Receiver<LineEvent>,
        suspended: bool,
        detached: bool,
        terminated: Arc<AtomicUsize>,
        exited: Option<ExitInfo>,
    }

    /// 用系统 `kill` 命令向进程组发信号（core 单测受 `#![forbid(unsafe_code)]` 约束，
    /// 不能直接用 libc；生产实现 `SystemProcessControl` 也走同一路径）。
    fn kill_command(pgid: u32, signal: &str) -> bool {
        std::process::Command::new("kill")
            .arg(format!("-{signal}"))
            .arg("--")
            .arg(format!("-{pgid}"))
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|status| status.success())
            .unwrap_or(false)
    }

    impl ShChild {
        fn sig(&self, signal: &str) -> bool {
            kill_command(self.pid, signal)
        }

        fn mark_exit(&mut self, status: std::process::ExitStatus) {
            if self.exited.is_none() {
                self.exited = Some(ExitInfo {
                    success: status.success(),
                    code: status.code(),
                });
            }
        }
    }

    impl ChildHandle for ShChild {
        fn pid(&self) -> u32 {
            self.pid
        }
        fn stdout_lines(&self) -> &Receiver<LineEvent> {
            &self.stdout_rx
        }
        fn stderr_lines(&self) -> &Receiver<LineEvent> {
            &self.stderr_rx
        }
        fn try_wait(&mut self) -> Result<Option<ExitInfo>, ProcessError> {
            if self.exited.is_some() {
                return Ok(self.exited);
            }
            match self
                .child
                .try_wait()
                .map_err(|error| ProcessError::Wait(error.to_string()))?
            {
                Some(status) => {
                    self.mark_exit(status);
                    Ok(self.exited)
                }
                None => Ok(None),
            }
        }
        fn wait(&mut self) -> Result<ExitInfo, ProcessError> {
            loop {
                if let Some(exit) = self.try_wait()? {
                    return Ok(exit);
                }
                thread::sleep(Duration::from_millis(5));
            }
        }
        fn suspend(&mut self) -> Result<(), ProcessError> {
            if self.sig("STOP") {
                self.suspended = true;
                Ok(())
            } else {
                Err(ProcessError::Operation("SIGSTOP 失败".to_owned()))
            }
        }
        fn resume(&mut self) -> Result<(), ProcessError> {
            if self.sig("CONT") {
                self.suspended = false;
                Ok(())
            } else {
                Err(ProcessError::Operation("SIGCONT 失败".to_owned()))
            }
        }
        fn terminate_tree(&mut self, grace: Duration) -> Result<(), ProcessError> {
            self.terminated.fetch_add(1, Ordering::SeqCst);
            if self.try_wait()?.is_some() {
                return Ok(());
            }
            if self.suspended {
                self.sig("CONT");
                self.suspended = false;
            }
            self.sig("TERM");
            let deadline = Instant::now() + grace;
            while Instant::now() < deadline {
                if self.try_wait()?.is_some() {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(10));
            }
            self.sig("KILL");
            let kill_deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < kill_deadline {
                if self.try_wait()?.is_some() {
                    return Ok(());
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(ProcessError::Operation(format!(
                "进程组 {} 在 SIGKILL 后仍未退出",
                self.pid
            )))
        }
        fn detach(&mut self) -> bool {
            self.detached = true;
            true
        }
    }

    impl Drop for ShChild {
        fn drop(&mut self) {
            // 模拟 platform 的兜底：未 detach 时强制终止进程组。
            if self.exited.is_none() && !self.detached {
                let _ = self.terminate_tree(Duration::from_millis(300));
            }
        }
    }

    /// 真实 `sh -c` 运行器（行为级测试：调度/断开/Detach）。
    #[derive(Default)]
    struct ShRunner {
        spawned: Mutex<Vec<Vec<String>>>,
        pids: Mutex<Vec<u32>>,
        terminated: Arc<AtomicUsize>,
    }

    impl ShRunner {
        fn spawned_argv(&self) -> Vec<Vec<String>> {
            self.spawned.lock().expect("spawn 锁").clone()
        }

        fn spawn_count(&self) -> usize {
            self.spawned.lock().expect("spawn 锁").len()
        }

        fn pids(&self) -> Vec<u32> {
            self.pids.lock().expect("pid 锁").clone()
        }

        fn terminate_count(&self) -> usize {
            self.terminated.load(Ordering::SeqCst)
        }

        /// 启动顺序（脚本里的 `# task-<名称>` 标记）。
        fn spawned_order(&self) -> Vec<String> {
            self.spawned_argv()
                .iter()
                .filter_map(|argv| {
                    let text = argv.join(" ");
                    let index = text.rfind("# task-")? + "# task-".len();
                    Some(
                        text[index..]
                            .split_whitespace()
                            .next()
                            .unwrap_or_default()
                            .to_owned(),
                    )
                })
                .collect()
        }
    }

    impl ProcessRunner for ShRunner {
        fn spawn(&self, spec: SpawnSpec) -> Result<Box<dyn ChildHandle>, ProcessError> {
            let mut command = std::process::Command::new(&spec.program);
            command.args(&spec.argv);
            if let Some(cwd) = &spec.cwd {
                command.current_dir(cwd);
            }
            command
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            command.process_group(0);
            let child = command
                .spawn()
                .map_err(|error| ProcessError::Spawn(format!("{:?}：{error}", spec.program)))?;
            let pid = child.id();
            self.spawned.lock().expect("spawn 锁").push(spec.argv);
            self.pids.lock().expect("pid 锁").push(pid);
            Ok(Box::new(ShChild {
                child,
                pid,
                stdout_rx: empty_lines(),
                stderr_rx: empty_lines(),
                suspended: false,
                detached: false,
                terminated: Arc::clone(&self.terminated),
                exited: None,
            }))
        }
    }

    fn start_engine(
        dir: &TempDir,
        runner: Arc<dyn ProcessRunner>,
        concurrency_setting: u32,
        process_control: Arc<dyn ProcessControl>,
    ) -> (Sender<QueueCommand>, Receiver<QueueEvent>) {
        start_engine_with_poll(
            dir,
            runner,
            concurrency_setting,
            process_control,
            DISCONNECT_POLL_INITIAL_DELAY,
            DISCONNECT_POLL_INTERVAL,
        )
    }

    fn start_engine_with_poll(
        dir: &TempDir,
        runner: Arc<dyn ProcessRunner>,
        concurrency_setting: u32,
        process_control: Arc<dyn ProcessControl>,
        initial_delay: Duration,
        interval: Duration,
    ) -> (Sender<QueueCommand>, Receiver<QueueEvent>) {
        let planner: Arc<dyn PlanProvider> = Arc::new(FixedPlanner);
        let config = EngineConfig::new(runner, planner, data(dir))
            .with_tick(Duration::from_millis(5))
            .with_concurrency_setting(concurrency_setting)
            .with_programs("sh", "sh")
            .with_process_control(process_control)
            .with_disconnect_poll(initial_delay, interval);
        QueueEngine::start(config)
    }

    /// 使用自定义计划端口启动引擎（预设任务 + `sh -c` 假 ffmpeg 用）。
    fn start_engine_with_planner(
        dir: &TempDir,
        runner: Arc<dyn ProcessRunner>,
        planner: Arc<dyn PlanProvider>,
        concurrency_setting: u32,
        process_control: Arc<dyn ProcessControl>,
    ) -> (Sender<QueueCommand>, Receiver<QueueEvent>) {
        let config = EngineConfig::new(runner, planner, data(dir))
            .with_tick(Duration::from_millis(5))
            .with_concurrency_setting(concurrency_setting)
            .with_programs("sh", "sh")
            .with_process_control(process_control);
        QueueEngine::start(config)
    }

    /// shell 假 ffmpeg：用 `sh -c <脚本>` 模拟真实 ffmpeg 的完成/失败/长跑行为。
    struct ShellPlanner {
        script: String,
    }

    impl ShellPlanner {
        fn new(script: impl Into<String>) -> Self {
            Self {
                script: script.into(),
            }
        }
    }

    impl PlanProvider for ShellPlanner {
        fn plan(
            &self,
            _preset: &PresetV6,
            _input: &Path,
            _output: &Path,
            _media_duration_seconds: Option<f64>,
        ) -> CommandPlan {
            let mut stage =
                GeneratedStage::new(CommandStage::NormalSingle, format!("-c {}", self.script));
            // program 留空 → 引擎使用配置的 ffmpeg 路径（测试配置为 `sh`）。
            stage.argv = vec!["-c".to_owned(), self.script.clone()];
            CommandPlan::new(vec![stage])
        }

        fn probe_duration(&self, _input: &Path) -> GeneratedStage {
            let mut stage = GeneratedStage::new(CommandStage::ProbeDuration, "probe");
            stage.program = PathBuf::from("fake-ffprobe");
            stage.argv = vec!["probe".to_owned()];
            stage
        }
    }

    fn write_avs_template(dir: &TempDir) -> PathBuf {
        let template = dir.path().join("template.avs");
        fs::write(&template, "FFVideoSource(\"<FilePath>\")").expect("写 AVS 模板");
        template
    }

    /// 启用 AviSynth 帧服务器的预设（绝对模板路径，任务开始写 `<输入>.<任务ID>.avs`）。
    fn frameserver_preset(template: &Path) -> PresetV6 {
        PresetV6 {
            frameserver_use_avisynth: true,
            frameserver_avs_script: template.to_string_lossy().into_owned(),
            ..PresetV6::default()
        }
    }

    fn add_preset_task(
        tx: &Sender<QueueCommand>,
        name: &str,
        input: &Path,
        output: &Path,
        preset: PresetV6,
    ) {
        tx.send(QueueCommand::AddPreset {
            name: name.to_owned(),
            input: input.to_path_buf(),
            output: output.to_path_buf(),
            output_auto_named: false,
            preset: Box::new(preset),
            allow_auto_start: true,
        })
        .expect("发送 AddPreset");
    }

    /// 添加不自动启动的预设任务（仅入队，便于直接测试移除等管理命令）。
    fn add_preset_task_no_auto(
        tx: &Sender<QueueCommand>,
        name: &str,
        input: &Path,
        output: &Path,
        preset: PresetV6,
    ) {
        tx.send(QueueCommand::AddPreset {
            name: name.to_owned(),
            input: input.to_path_buf(),
            output: output.to_path_buf(),
            output_auto_named: false,
            preset: Box::new(preset),
            allow_auto_start: false,
        })
        .expect("发送 AddPreset(不自动启动)");
    }

    /// 输入目录里本任务生成的 `.avs` 脚本（排除模板本身）。
    fn generated_avs_scripts(dir: &TempDir) -> Vec<PathBuf> {
        let template = dir.path().join("template.avs");
        fs::read_dir(dir.path())
            .expect("读输入目录")
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.extension().is_some_and(|ext| ext == "avs")
                    && path.as_path() != template.as_path()
            })
            .collect()
    }

    /// 等待任务生成帧服务器脚本（先证明生成确实发生，结束时再断言无残留）。
    fn wait_generated_avs(dir: &TempDir, timeout: Duration) -> PathBuf {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(path) = generated_avs_scripts(dir).into_iter().next() {
                return path;
            }
            if Instant::now() >= deadline {
                panic!("等待任务生成的帧服务器脚本超时");
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn queue_file_path(dir: &TempDir) -> PathBuf {
        crate::queue::persistence::queue_file_path(&data(dir))
    }

    /// 用 v3 `JournalWriter` 写一份检查点（测试预置 v3 快照）。
    fn write_v3_snapshots_at(path: &Path, snapshots: &[TaskSnapshot]) {
        let writer = JournalWriter::spawn(path, WriterSeed::default()).expect("启动写入线程");
        writer.begin_write(BeginWrite {
            additions: Vec::new(),
            pending_ids: Vec::new(),
            order_changed: false,
            repair: true,
            queue_len: snapshots.len(),
            refresh_running: false,
        });
        let mut responded = false;
        loop {
            match writer
                .recv_event_timeout(Duration::from_secs(5))
                .expect("等待 writer 事件")
            {
                JournalWriterEvent::SnapshotRequest(request) => {
                    assert_eq!(request.kind, WriteKind::Checkpoint);
                    writer.respond(SnapshotResponse::new(request.token, snapshots.to_vec()));
                    responded = true;
                }
                JournalWriterEvent::WriteFinished(finished) => {
                    finished.result.expect("写入 v3 检查点");
                    break;
                }
                other => panic!("意外的 writer 事件：{other:?}"),
            }
        }
        assert!(responded, "writer 必须请求快照");
        writer.shutdown();
    }

    fn write_v3_checkpoint_at(path: &Path, tasks: &[Task]) {
        let snapshots: Vec<TaskSnapshot> = tasks.iter().map(TaskSnapshot::from_task).collect();
        write_v3_snapshots_at(path, &snapshots);
    }

    fn write_v3_checkpoint(dir: &TempDir, tasks: &[Task]) {
        write_v3_checkpoint_at(&queue_file_path(dir), tasks);
    }

    fn load_saved_tasks(dir: &TempDir) -> Vec<Task> {
        match load_journal(&queue_file_path(dir)) {
            JournalLoad::Loaded(loaded) => loaded.file.to_tasks(),
            _ => Vec::new(),
        }
    }

    /// 驱动写入线程直至在途写入完成（测试确定性等待 500ms/5s 调度到点后的异步写入）。
    fn drive_writer(state: &mut EngineState) {
        while state.write_in_flight {
            let event = state.recv_writer_event().expect("等待 writer 事件");
            state.process_writer_event(event, true);
        }
        state.poll_writer_events();
    }

    /// 目录内坏文件归档(`<file>.corrupt-*`)路径。
    fn find_corrupt_archive(dir: &TempDir) -> Option<PathBuf> {
        let entries = fs::read_dir(dir.path()).ok()?;
        entries
            .flatten()
            .map(|entry| entry.path())
            .find(|path| path.to_string_lossy().contains(".corrupt-"))
    }

    /// 轮询等待文件出现（去抖保存落盘用）。
    fn wait_until_path(path: &Path, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if path.is_file() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        path.is_file()
    }

    fn add_command_task(
        tx: &Sender<QueueCommand>,
        name: &str,
        script: &str,
        allow_auto_start: bool,
        schedule_after_completion: bool,
    ) {
        tx.send(QueueCommand::AddCommandLineTask {
            name: name.to_owned(),
            input: PathBuf::from(format!("/videos/{name}.mp4")),
            output: PathBuf::new(),
            argv: vec!["-c".to_owned(), format!("{script} # task-{name}")],
            feature: FfmpegFeature::PrimaryEncode,
            allow_auto_start,
            schedule_after_completion,
        })
        .expect("发送 AddCommandLineTask");
    }

    fn wait_event<F>(rx: &Receiver<QueueEvent>, timeout: Duration, predicate: F) -> QueueEvent
    where
        F: Fn(&QueueEvent) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                panic!("等待引擎事件超时");
            }
            match rx.recv_timeout(remaining.min(Duration::from_millis(50))) {
                Ok(event) => {
                    if predicate(&event) {
                        return event;
                    }
                }
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => panic!("引擎线程提前退出（等待事件）"),
            }
        }
    }

    fn wait_snapshot<F>(
        rx: &Receiver<QueueEvent>,
        timeout: Duration,
        predicate: F,
    ) -> Vec<TaskSummary>
    where
        F: Fn(&[TaskSummary]) -> bool,
    {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                panic!("等待队列快照超时");
            }
            match rx.recv_timeout(remaining.min(Duration::from_millis(50))) {
                Ok(QueueEvent::Snapshot(tasks)) => {
                    if predicate(&tasks) {
                        return tasks;
                    }
                }
                Ok(_) => {}
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => panic!("引擎线程提前退出（等待快照）"),
            }
        }
    }

    fn recv_for(rx: &Receiver<QueueEvent>, duration: Duration) -> Vec<QueueEvent> {
        let deadline = Instant::now() + duration;
        let mut events = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return events;
            }
            match rx.recv_timeout(remaining.min(Duration::from_millis(50))) {
                Ok(event) => events.push(event),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => return events,
            }
        }
    }

    fn wait_finished(rx: &Receiver<QueueEvent>) {
        let event = wait_event(rx, Duration::from_secs(5), |event| {
            matches!(event, QueueEvent::Finished { .. })
        });
        let QueueEvent::Finished { .. } = event else {
            unreachable!("谓词已限定 Finished")
        };
    }

    fn shutdown(tx: &Sender<QueueCommand>, rx: &Receiver<QueueEvent>) {
        let _ = tx.send(QueueCommand::Shutdown { stop_running: true });
        wait_finished(rx);
    }

    fn task_id(tasks: &[TaskSummary], name: &str) -> TaskId {
        tasks
            .iter()
            .find(|task| task.name == name)
            .unwrap_or_else(|| panic!("找不到任务 {name}"))
            .id
            .clone()
    }

    // ---------------- ：公平调度（引擎线程行为） ----------------

    #[test]
    fn add_from_idle_queue_schedules_from_new_task_index() {
        let dir = TempDir::new("eng-add-idle");
        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(
            &dir,
            runner.clone(),
            0,
            Arc::new(SystemProcessControl::new()),
        );
        // A 不参与自动开始：空闲队列添加不触发调度。
        add_command_task(&tx, "A", "sleep 0.05", false, false);
        wait_snapshot(&rx, Duration::from_secs(3), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Pending
        });
        // B 允许自动开始：空闲队列添加 → 从新任务下标(1)开始调度（A 被回绕跳过）。
        add_command_task(&tx, "B", "sleep 0.05", true, true);
        let tasks = wait_snapshot(&rx, Duration::from_secs(5), |tasks| {
            tasks.len() == 2
                && tasks
                    .iter()
                    .any(|task| task.name == "B" && task.state == TaskState::Completed)
        });
        assert_eq!(
            tasks
                .iter()
                .find(|task| task.name == "A")
                .expect("A 存在")
                .state,
            TaskState::Pending,
            "A 不允许自动开始，回绕扫描也不得启动"
        );
        shutdown(&tx, &rx);
    }

    #[test]
    fn add_task_applies_name_obfuscation_from_config() {
        // 3FUI `应用任务名称混淆` 在入队时套用（`编码队列_v6.vb:279,307`）。
        let dir = TempDir::new("eng-obfuscate");
        let planner: Arc<dyn PlanProvider> = Arc::new(FixedPlanner);
        let mut config = EngineConfig::new(Arc::new(ShRunner::default()), planner, data(&dir))
            .with_tick(Duration::from_millis(5))
            .with_programs("sh", "sh");
        config.task_name_obfuscation = TaskNameObfuscation::Neko;
        let (tx, rx) = QueueEngine::start(config);
        add_command_task(&tx, "ABC", "true", false, false);
        let tasks = wait_snapshot(&rx, Duration::from_secs(3), |tasks| tasks.len() == 1);
        assert_eq!(tasks[0].name, "喵喵喵", "喵化应逐字符替换且不改长度");
        shutdown(&tx, &rx);
    }

    #[test]
    fn add_task_uses_filename_fallback_even_without_obfuscation() {
        // 3FUI `编码队列_v6.vb:279,307`：回退（空名 → 输入文件名 → 命令行任务）在模式判断前
        // 无条件执行；mode=None 时同样不能留空名。
        let dir = TempDir::new("eng-name-fallback");
        let planner: Arc<dyn PlanProvider> = Arc::new(FixedPlanner);
        let config = EngineConfig::new(Arc::new(ShRunner::default()), planner, data(&dir))
            .with_tick(Duration::from_millis(5))
            .with_programs("sh", "sh");
        let (tx, rx) = QueueEngine::start(config);
        tx.send(QueueCommand::AddCommandLineTask {
            name: String::new(),
            input: PathBuf::from("/videos/in.mkv"),
            output: PathBuf::new(),
            argv: vec!["-c".to_owned(), "true".to_owned()],
            feature: FfmpegFeature::PrimaryEncode,
            allow_auto_start: false,
            schedule_after_completion: false,
        })
        .expect("发送 AddCommandLineTask");
        let tasks = wait_snapshot(&rx, Duration::from_secs(3), |tasks| tasks.len() == 1);
        assert_eq!(tasks[0].name, "in.mkv", "空名应回退到输入文件名");

        // 预设任务同样在 mode=None 时回退。
        tx.send(QueueCommand::AddPreset {
            name: String::new(),
            input: PathBuf::from("/videos/preset-input.mkv"),
            output: PathBuf::new(),
            output_auto_named: false,
            preset: Box::new(PresetV6::default()),
            allow_auto_start: false,
        })
        .expect("发送 AddPreset");
        let tasks = wait_snapshot(&rx, Duration::from_secs(3), |tasks| tasks.len() == 2);
        assert_eq!(
            tasks[1].name, "preset-input.mkv",
            "预设空名应回退到输入文件名"
        );
        shutdown(&tx, &rx);
    }

    #[test]
    fn natural_completion_advances_queue_from_completed_index() {
        let dir = TempDir::new("eng-complete");
        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(
            &dir,
            runner.clone(),
            0,
            Arc::new(SystemProcessControl::new()),
        );
        add_command_task(&tx, "A", "sleep 0.15", true, true);
        wait_snapshot(&rx, Duration::from_secs(5), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Running
        });
        // 队列忙时添加 B：不触发补满，B 保持未处理。
        add_command_task(&tx, "B", "sleep 0.05", true, true);
        // A 自然结束 → 从 A 的下标(0)继续调度 → B 启动。
        wait_snapshot(&rx, Duration::from_secs(8), |tasks| {
            tasks.len() == 2 && tasks.iter().all(|task| task.state == TaskState::Completed)
        });
        assert_eq!(runner.spawned_order(), vec!["A", "B"]);
        shutdown(&tx, &rx);
    }

    #[test]
    fn manual_stop_does_not_advance_schedule() {
        let dir = TempDir::new("eng-manual-stop");
        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(
            &dir,
            runner.clone(),
            0,
            Arc::new(SystemProcessControl::new()),
        );
        add_command_task(&tx, "A", "sleep 5", true, true);
        let tasks = wait_snapshot(&rx, Duration::from_secs(5), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Running
        });
        let id = task_id(&tasks, "A");
        // 队列忙时添加 B：不触发；手动停止 A 也不推进队列（3FUI：停止本身不推进）。
        add_command_task(&tx, "B", "sleep 0.05", true, true);
        tx.send(QueueCommand::Stop(vec![id])).expect("发送 Stop");
        wait_snapshot(&rx, Duration::from_secs(5), |tasks| {
            tasks.len() == 2
                && tasks
                    .iter()
                    .any(|task| task.name == "A" && task.state == TaskState::Stopped)
        });
        let events = recv_for(&rx, Duration::from_millis(400));
        let started_b = events.iter().any(|event| match event {
            QueueEvent::Snapshot(tasks) => tasks
                .iter()
                .any(|task| task.name == "B" && task.state == TaskState::Running),
            _ => false,
        });
        assert!(!started_b, "手动停止不得触发队列推进");
        assert_eq!(runner.spawn_count(), 1, "只应启动过 A");
        shutdown(&tx, &rx);
    }

    #[test]
    fn tool_task_does_not_trigger_schedule_after_completion() {
        let dir = TempDir::new("eng-tool-no-sched");
        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(
            &dir,
            runner.clone(),
            0,
            Arc::new(SystemProcessControl::new()),
        );
        // 混流/合并工具任务：手动启动、完成后不触发自动调度。
        add_command_task(&tx, "工具A", "sleep 0.1", false, false);
        let tasks = wait_snapshot(&rx, Duration::from_secs(3), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Pending
        });
        let id = task_id(&tasks, "工具A");
        tx.send(QueueCommand::Start(vec![id])).expect("发送 Start");
        wait_snapshot(&rx, Duration::from_secs(5), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Running
        });
        add_command_task(&tx, "B", "sleep 0.05", true, true);
        let tasks = wait_snapshot(&rx, Duration::from_secs(5), |tasks| {
            tasks.len() == 2
                && tasks
                    .iter()
                    .any(|task| task.name == "工具A" && task.state == TaskState::Completed)
        });
        let b = tasks.iter().find(|task| task.name == "B").expect("B 存在");
        assert_eq!(b.state, TaskState::Pending, "工具任务完成后不得触发补满");
        // 继续收集事件：不得出现 B 运行中的快照。
        let events = recv_for(&rx, Duration::from_millis(400));
        let started_b = events.iter().any(|event| match event {
            QueueEvent::Snapshot(tasks) => tasks
                .iter()
                .any(|task| task.name == "B" && task.state == TaskState::Running),
            _ => false,
        });
        assert!(!started_b, "工具任务完成后不得触发补满");
        assert_eq!(runner.spawn_count(), 1);
        shutdown(&tx, &rx);
    }

    #[test]
    fn whisper_task_triggers_schedule_after_completion() {
        let dir = TempDir::new("eng-whisper-sched");
        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(
            &dir,
            runner.clone(),
            0,
            Arc::new(SystemProcessControl::new()),
        );
        // Whisper：完成后参与自动调度（3FUI 默认 True）；这里手动启动以隔离完成回调。
        add_command_task(&tx, "Whisper", "sleep 0.15", false, true);
        let tasks = wait_snapshot(&rx, Duration::from_secs(3), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Pending
        });
        let id = task_id(&tasks, "Whisper");
        tx.send(QueueCommand::Start(vec![id])).expect("发送 Start");
        wait_snapshot(&rx, Duration::from_secs(5), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Running
        });
        add_command_task(&tx, "B", "sleep 0.05", true, true);
        wait_snapshot(&rx, Duration::from_secs(8), |tasks| {
            tasks.len() == 2 && tasks.iter().all(|task| task.state == TaskState::Completed)
        });
        assert_eq!(runner.spawned_order(), vec!["Whisper", "B"]);
        shutdown(&tx, &rx);
    }

    #[test]
    fn completion_index_priority_and_wrap_start_order() {
        let dir = TempDir::new("eng-priority");
        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(
            &dir,
            runner.clone(),
            2, // 上限 3
            Arc::new(SystemProcessControl::new()),
        );
        add_command_task(&tx, "A", "sleep 0.05", false, true);
        add_command_task(&tx, "B", "sleep 0.1", false, true);
        add_command_task(&tx, "C", "sleep 0.05", false, true);
        let tasks = wait_snapshot(&rx, Duration::from_secs(3), |tasks| tasks.len() == 3);
        // 只放开 A/C 的自动开始（SetTaskAutoStart 不触发调度），手动启动 B（下标 1）。
        for name in ["A", "C"] {
            tx.send(QueueCommand::SetTaskAutoStart {
                id: task_id(&tasks, name),
                enabled: true,
            })
            .expect("发送 SetTaskAutoStart");
        }
        wait_snapshot(&rx, Duration::from_secs(3), |tasks| {
            tasks.len() == 3
                && tasks
                    .iter()
                    .all(|task| !task.allow_auto_start || matches!(task.name.as_str(), "A" | "C"))
                && tasks
                    .iter()
                    .filter(|task| matches!(task.name.as_str(), "A" | "C"))
                    .all(|task| task.allow_auto_start)
        });
        tx.send(QueueCommand::Start(vec![task_id(&tasks, "B")]))
            .expect("发送 Start");
        // B 自然结束 → 从下标 1 先扫到 C，再回绕 [0,1) 启动 A。
        wait_snapshot(&rx, Duration::from_secs(8), |tasks| {
            tasks.len() == 3 && tasks.iter().all(|task| task.state == TaskState::Completed)
        });
        assert_eq!(runner.spawned_order(), vec!["B", "C", "A"]);
        shutdown(&tx, &rx);
    }

    // ---------------- ：恢复 / 断开 / Detach ----------------

    /// 启动一个测试用真实 `sleep` 进程（独立进程组，便于进程组信号测试）。
    fn spawn_sleep() -> std::process::Child {
        let mut command = std::process::Command::new("sleep");
        command
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null());
        command.process_group(0);
        command.spawn().expect("启动 sleep")
    }

    fn proc_state(pid: u32) -> Option<char> {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        let index = stat.rfind(')')?;
        stat[index + 1..].trim_start().chars().next()
    }

    fn pid_alive(pid: u32) -> bool {
        pid != 0 && Path::new(&format!("/proc/{pid}")).exists()
    }

    /// 等待进程表状态进入期望集合（SIGSTOP/SIGCONT 生效有极短延迟，避免并行测试抖动）。
    fn wait_proc_state(pid: u32, expected: &[char], timeout: Duration) -> Option<char> {
        let deadline = Instant::now() + timeout;
        loop {
            let state = proc_state(pid);
            if state.is_some_and(|value| expected.contains(&value)) {
                return state;
            }
            if Instant::now() >= deadline {
                return state;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    /// 构造「运行中/已暂停 + 进程仍在跑」的恢复任务（保留真实进程身份）。
    fn restored_task_from_pid(pid: u32, name: &str, state: TaskState) -> Task {
        let control = SystemProcessControl::new();
        let identity = control.identity(pid).expect("读取真实进程身份");
        let start_time_utc_ms = Some(synthetic_start_utc(&identity));
        let mut task = Task::new_command_line(name, vec!["-c".to_owned(), "sleep 30".to_owned()]);
        task.name = name.to_owned();
        task.state = state;
        task.saved_process = Some(RestoredProcess {
            pid,
            start_ticks: identity.start_ticks,
            boot_id: identity.boot_id,
            start_time_utc_ms,
            saved_output_kb: 128,
        });
        task.saved_elapsed = Duration::from_secs(65);
        task.allow_auto_start = false;
        task
    }

    #[test]
    fn restore_alive_process_marks_disconnected_and_poll_detects_exit() {
        let dir = TempDir::new("restore-alive");
        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(&dir, runner, 0, Arc::new(SystemProcessControl::new()));
        let mut child = spawn_sleep();
        let pid = child.id();
        let task = restored_task_from_pid(pid, "断开任务", TaskState::Running);
        let expected_id = task.id.clone();
        tx.send(QueueCommand::RestoreTasks(vec![task]))
            .expect("发送 RestoreTasks");
        assert_eq!(
            wait_event(&rx, Duration::from_secs(3), |event| {
                matches!(event, QueueEvent::Restored { .. })
            }),
            QueueEvent::Restored {
                tasks: 1,
                disconnected: 1
            }
        );
        let tasks = wait_snapshot(&rx, Duration::from_secs(3), |tasks| {
            tasks.len() == 1 && tasks[0].disconnected
        });
        assert_eq!(tasks[0].id, expected_id, "恢复必须保留原 TaskId");
        assert_eq!(tasks[0].state, TaskState::Running);
        assert_eq!(tasks[0].pid, Some(pid));
        assert_eq!(tasks[0].elapsed, Duration::from_secs(65));

        // 进程存活：轮询无变化。
        tx.send(QueueCommand::PollDisconnected)
            .expect("发送 PollDisconnected");
        assert_eq!(
            wait_event(&rx, Duration::from_secs(3), |event| {
                matches!(event, QueueEvent::DisconnectedChecked { .. })
            }),
            QueueEvent::DisconnectedChecked { changed: false }
        );

        // 进程消失：轮询判定「已停止」并广播更新。
        child.kill().ok();
        child.wait().ok();
        tx.send(QueueCommand::PollDisconnected)
            .expect("发送 PollDisconnected");
        assert_eq!(
            wait_event(&rx, Duration::from_secs(3), |event| {
                matches!(event, QueueEvent::DisconnectedChecked { .. })
            }),
            QueueEvent::DisconnectedChecked { changed: true }
        );
        let tasks = wait_snapshot(&rx, Duration::from_secs(3), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Stopped && !tasks[0].disconnected
        });
        assert_eq!(tasks[0].pid, None, "进程消失后必须清 PID");
        shutdown(&tx, &rx);
    }

    #[test]
    fn restore_dead_or_identity_mismatched_process_marks_stopped() {
        let dir = TempDir::new("restore-dead");
        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(&dir, runner, 0, Arc::new(SystemProcessControl::new()));
        let mut child = spawn_sleep();
        let mut mismatch = restored_task_from_pid(child.id(), "身份不匹配", TaskState::Paused);
        if let Some(saved) = mismatch.saved_process.as_mut() {
            saved.start_ticks = saved.start_ticks.wrapping_add(1);
        }
        let mut dead =
            Task::new_command_line("死进程", vec!["-c".to_owned(), "sleep 30".to_owned()]);
        dead.name = "死进程".to_owned();
        dead.state = TaskState::Running;
        dead.saved_process = Some(RestoredProcess {
            pid: 4_000_000,
            start_ticks: 1,
            boot_id: "unknown-boot".to_owned(),
            start_time_utc_ms: None,
            saved_output_kb: 0,
        });
        dead.allow_auto_start = false;

        tx.send(QueueCommand::RestoreTasks(vec![mismatch, dead]))
            .expect("发送 RestoreTasks");
        assert_eq!(
            wait_event(&rx, Duration::from_secs(3), |event| {
                matches!(event, QueueEvent::Restored { .. })
            }),
            QueueEvent::Restored {
                tasks: 2,
                disconnected: 0
            }
        );
        let tasks = wait_snapshot(&rx, Duration::from_secs(3), |tasks| {
            tasks.len() == 2
                && tasks
                    .iter()
                    .all(|task| task.state == TaskState::Stopped && !task.disconnected)
        });
        assert!(tasks.iter().all(|task| task.pid.is_none()));
        child.kill().ok();
        child.wait().ok();
        shutdown(&tx, &rx);
    }

    #[test]
    fn restore_does_not_auto_start_restored_tasks() {
        let dir = TempDir::new("restore-no-auto");
        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(
            &dir,
            runner.clone(),
            0,
            Arc::new(SystemProcessControl::new()),
        );
        let mut task =
            Task::new_preset(PathBuf::from("/videos/恢复待处理.mp4"), PresetV6::default());
        task.name = "恢复待处理".to_owned();
        task.state = TaskState::Pending;
        task.allow_auto_start = true;
        tx.send(QueueCommand::RestoreTasks(vec![task]))
            .expect("发送 RestoreTasks");
        wait_event(&rx, Duration::from_secs(3), |event| {
            matches!(event, QueueEvent::Restored { .. })
        });
        let events = recv_for(&rx, Duration::from_millis(400));
        assert_eq!(runner.spawn_count(), 0, "恢复不得自动开始任何任务");
        let latest = events
            .iter()
            .rev()
            .find_map(|event| match event {
                QueueEvent::Snapshot(tasks) => Some(tasks.clone()),
                _ => None,
            })
            .expect("收集窗口内应至少有一个快照");
        assert_eq!(latest.len(), 1);
        assert_eq!(latest[0].state, TaskState::Pending);
        shutdown(&tx, &rx);
    }

    #[test]
    fn paused_disconnected_task_pause_resume_sends_stop_and_cont() {
        let dir = TempDir::new("restore-pause-resume");
        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(
            &dir,
            runner.clone(),
            0,
            Arc::new(SystemProcessControl::new()),
        );
        let mut child = spawn_sleep();
        let pid = child.id();
        let task = restored_task_from_pid(pid, "断开暂停", TaskState::Paused);
        let expected_id = task.id.clone();
        tx.send(QueueCommand::RestoreTasks(vec![task]))
            .expect("发送 RestoreTasks");
        wait_event(&rx, Duration::from_secs(3), |event| {
            matches!(
                event,
                QueueEvent::Restored {
                    tasks: 1,
                    disconnected: 1
                }
            )
        });
        let tasks = wait_snapshot(&rx, Duration::from_secs(3), |tasks| {
            tasks.len() == 1 && tasks[0].disconnected && tasks[0].state == TaskState::Paused
        });
        assert_eq!(tasks[0].state, TaskState::Paused);

        // 恢复断开任务 → SIGCONT，状态「正在处理」。
        tx.send(QueueCommand::Resume(vec![expected_id.clone()]))
            .expect("发送 Resume");
        let tasks = wait_snapshot(&rx, Duration::from_secs(3), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Running
        });
        assert!(tasks[0].disconnected);
        assert!(
            matches!(
                wait_proc_state(pid, &['S', 'R'], Duration::from_secs(1)),
                Some('S' | 'R')
            ),
            "恢复后进程应可运行，实际：{:?}",
            proc_state(pid)
        );

        // 暂停断开任务 → SIGSTOP（进程表状态 T）。
        tx.send(QueueCommand::Pause(vec![expected_id.clone()]))
            .expect("发送 Pause");
        wait_snapshot(&rx, Duration::from_secs(3), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Paused
        });
        let state = wait_proc_state(pid, &['T'], Duration::from_secs(1));
        assert_eq!(state, Some('T'), "SIGSTOP 后进程状态应为 T");

        // 再恢复 → SIGCONT。
        tx.send(QueueCommand::Resume(vec![expected_id.clone()]))
            .expect("发送 Resume");
        wait_snapshot(&rx, Duration::from_secs(3), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Running
        });
        assert!(matches!(
            wait_proc_state(pid, &['S', 'R'], Duration::from_secs(1)),
            Some('S' | 'R')
        ));

        // 停止断开任务：SIGTERM → 宽限 → SIGKILL 到进程组，任务置「已停止」。
        tx.send(QueueCommand::Stop(vec![expected_id]))
            .expect("发送 Stop");
        let tasks = wait_snapshot(&rx, Duration::from_secs(5), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Stopped && !tasks[0].disconnected
        });
        assert_eq!(tasks[0].pid, None);
        child.wait().ok(); // 已被 SIGTERM 终止并收尸
        assert!(!pid_alive(pid));
        shutdown(&tx, &rx);
    }

    #[test]
    fn detach_keeps_child_process_alive() {
        let dir = TempDir::new("detach-alive");
        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(
            &dir,
            runner.clone(),
            0,
            Arc::new(SystemProcessControl::new()),
        );
        add_command_task(&tx, "长任务", "sleep 30", true, true);
        wait_snapshot(&rx, Duration::from_secs(5), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Running
        });
        let pids = runner.pids();
        let pid = *pids.first().expect("应启动一个子进程");
        assert!(pid_alive(pid));

        tx.send(QueueCommand::Detach).expect("发送 Detach");
        wait_finished(&rx);
        assert!(
            pid_alive(pid),
            "ShutdownMode::Detach 不得杀死子进程（进程组保持）"
        );
        assert_eq!(
            runner.terminate_count(),
            0,
            "Detach 不得调用 terminate_tree"
        );

        // 清理：SIGKILL 进程组（句柄已被引擎放弃，子进程由测试进程结束时收尸）。
        assert!(kill_command(pid, "KILL"));
    }

    #[test]
    fn detach_default_child_handle_is_not_dropped() {
        /// 记录 Drop 的假子进程（默认 `ChildHandle::detach` 返回 false 的路径）。
        struct ProbeChild {
            dropped: Arc<AtomicBool>,
            stdout_rx: Receiver<LineEvent>,
            stderr_rx: Receiver<LineEvent>,
        }

        impl Drop for ProbeChild {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::SeqCst);
            }
        }

        impl ChildHandle for ProbeChild {
            fn pid(&self) -> u32 {
                777
            }
            fn stdout_lines(&self) -> &Receiver<LineEvent> {
                &self.stdout_rx
            }
            fn stderr_lines(&self) -> &Receiver<LineEvent> {
                &self.stderr_rx
            }
            fn try_wait(&mut self) -> Result<Option<ExitInfo>, ProcessError> {
                Ok(None)
            }
            fn wait(&mut self) -> Result<ExitInfo, ProcessError> {
                Ok(ExitInfo::from_code(Some(0)))
            }
            fn suspend(&mut self) -> Result<(), ProcessError> {
                Ok(())
            }
            fn resume(&mut self) -> Result<(), ProcessError> {
                Ok(())
            }
            fn terminate_tree(&mut self, _grace: Duration) -> Result<(), ProcessError> {
                Ok(())
            }
        }

        struct ProbeRunner {
            dropped: Arc<AtomicBool>,
        }

        impl ProcessRunner for ProbeRunner {
            fn spawn(&self, _spec: SpawnSpec) -> Result<Box<dyn ChildHandle>, ProcessError> {
                Ok(Box::new(ProbeChild {
                    dropped: Arc::clone(&self.dropped),
                    stdout_rx: empty_lines(),
                    stderr_rx: empty_lines(),
                }))
            }
        }

        let dir = TempDir::new("detach-leak");
        let dropped = Arc::new(AtomicBool::new(false));
        let runner = Arc::new(ProbeRunner {
            dropped: Arc::clone(&dropped),
        });
        let (tx, rx) = start_engine(&dir, runner, 0, Arc::new(SystemProcessControl::new()));
        add_command_task(&tx, "假长任务", "sleep 30", true, true);
        wait_snapshot(&rx, Duration::from_secs(5), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Running
        });
        tx.send(QueueCommand::Detach).expect("发送 Detach");
        wait_finished(&rx);
        assert!(
            !dropped.load(Ordering::SeqCst),
            "默认 detach=false 时引擎必须保留句柄不析构，避免 Drop 里的兜底 terminate_tree 杀进程"
        );
    }

    /// 注入 fake `ProcessControl`：验证 PID 身份校验(starttime/boot_id)与信号端口可注入。
    #[derive(Default)]
    struct FakeControl {
        identities: Mutex<HashMap<u32, ProcessIdentity>>,
        start_utc_ms: Mutex<HashMap<u32, i64>>,
        signals: Mutex<Vec<(u32, &'static str)>>,
        /// 注入 `signal_group` 失败（用于验证「终止失败时保留脚本」的安全语义）。
        fail_signals: AtomicBool,
    }

    impl FakeControl {
        fn set_fail_signals(&self, fail: bool) {
            self.fail_signals.store(fail, Ordering::SeqCst);
        }

        fn set_identity(&self, identity: ProcessIdentity) {
            self.identities
                .lock()
                .expect("identity 锁")
                .insert(identity.pid, identity);
        }

        fn set_start_utc_ms(&self, pid: u32, start_time_utc_ms: i64) {
            self.start_utc_ms
                .lock()
                .expect("start_utc 锁")
                .insert(pid, start_time_utc_ms);
        }

        fn signals(&self) -> Vec<(u32, &'static str)> {
            self.signals.lock().expect("signal 锁").clone()
        }

        fn remove_identity(&self, pid: u32) {
            self.identities.lock().expect("identity 锁").remove(&pid);
        }
    }

    impl ProcessControl for FakeControl {
        fn identity(&self, pid: u32) -> Option<ProcessIdentity> {
            self.identities
                .lock()
                .expect("identity 锁")
                .get(&pid)
                .cloned()
        }

        fn identity_start_utc(&self, identity: &ProcessIdentity) -> Option<i64> {
            self.start_utc_ms
                .lock()
                .expect("start_utc 锁")
                .get(&identity.pid)
                .copied()
        }

        fn signal_group(&self, pgid: u32, signal: ProcessSignal) -> Result<(), ProcessError> {
            self.signals
                .lock()
                .expect("signal 锁")
                .push((pgid, signal.name()));
            if self.fail_signals.load(Ordering::SeqCst) {
                return Err(ProcessError::Operation("注入的信号失败".to_owned()));
            }
            // 测试语义：SIGKILL 后进程消失，使停止宽限轮询立即结束。
            if signal == ProcessSignal::Kill {
                self.identities.lock().expect("identity 锁").remove(&pgid);
            }
            Ok(())
        }
    }

    /// 测试用合成启动时间（Unix ms UTC）：由真实身份(start_ticks/pid)稳定推导，贯穿重启测试。
    fn synthetic_start_utc(identity: &ProcessIdentity) -> i64 {
        1_700_000_000_000
            + (identity.start_ticks % 1_000_000) as i64 * 1_000
            + i64::from(identity.pid % 1_000)
    }

    /// 真实进程身份 + 合成绝对启动时间的测试端口（core 的 `SystemProcessControl` 不提供
    /// `identity_start_utc`；平台实现在 app 接线注入，核心测试用本适配器验证 v3 恢复路径）。
    struct TimeIdentityControl {
        inner: SystemProcessControl,
    }

    impl TimeIdentityControl {
        fn new() -> Self {
            Self {
                inner: SystemProcessControl::new(),
            }
        }
    }

    impl ProcessControl for TimeIdentityControl {
        fn identity(&self, pid: u32) -> Option<ProcessIdentity> {
            self.inner.identity(pid)
        }

        fn identity_start_utc(&self, identity: &ProcessIdentity) -> Option<i64> {
            Some(synthetic_start_utc(identity))
        }

        fn signal_group(&self, pgid: u32, signal: ProcessSignal) -> Result<(), ProcessError> {
            self.inner.signal_group(pgid, signal)
        }

        fn supported(&self) -> bool {
            self.inner.supported()
        }

        fn supports_affinity(&self) -> bool {
            self.inner.supports_affinity()
        }
    }

    fn restored_task_with_identity(pid: u32, name: &str, state: TaskState) -> Task {
        let mut task = Task::new_command_line(name, vec!["-c".to_owned(), "sleep 30".to_owned()]);
        task.name = name.to_owned();
        task.state = state;
        task.saved_process = Some(RestoredProcess {
            pid,
            start_ticks: 77,
            boot_id: "test-boot".to_owned(),
            start_time_utc_ms: None,
            saved_output_kb: 0,
        });
        task.saved_elapsed = Duration::from_secs(9);
        task.allow_auto_start = false;
        task
    }

    #[test]
    fn restore_validates_identity_via_injected_process_control() {
        let dir = TempDir::new("restore-fake-control");
        let control = Arc::new(FakeControl::default());
        control.set_identity(ProcessIdentity {
            pid: 9001,
            start_ticks: 77,
            boot_id: "test-boot".to_owned(),
        });
        // 9002 的 identity 存在但 start_ticks 与保存值不一致 → 判为 PID 复用，已停止。
        control.set_identity(ProcessIdentity {
            pid: 9002,
            start_ticks: 78,
            boot_id: "test-boot".to_owned(),
        });
        let alive = restored_task_with_identity(9001, "存活", TaskState::Running);
        let reused = restored_task_with_identity(9002, "PID复用", TaskState::Paused);
        let (tx, rx) = start_engine(&dir, Arc::new(ShRunner::default()), 0, control.clone());
        tx.send(QueueCommand::RestoreTasks(vec![alive, reused]))
            .expect("发送 RestoreTasks");
        assert_eq!(
            wait_event(&rx, Duration::from_secs(3), |event| {
                matches!(event, QueueEvent::Restored { .. })
            }),
            QueueEvent::Restored {
                tasks: 2,
                disconnected: 1
            }
        );
        let tasks = wait_snapshot(&rx, Duration::from_secs(3), |tasks| tasks.len() == 2);
        let alive_summary = tasks
            .iter()
            .find(|task| task.name == "存活")
            .expect("存活存在");
        let reused_summary = tasks
            .iter()
            .find(|task| task.name == "PID复用")
            .expect("PID复用存在");
        assert_eq!(alive_summary.state, TaskState::Running);
        assert!(alive_summary.disconnected);
        assert_eq!(alive_summary.pid, Some(9001));
        assert_eq!(alive_summary.elapsed, Duration::from_secs(9));
        assert_eq!(reused_summary.state, TaskState::Stopped);
        assert!(!reused_summary.disconnected);
        assert_eq!(reused_summary.pid, None);

        // 暂停/恢复断开任务：只发进程组信号(SIGSTOP/SIGCONT)，不重接管道。
        tx.send(QueueCommand::Pause(vec![alive_summary.id.clone()]))
            .expect("发送 Pause");
        wait_snapshot(&rx, Duration::from_secs(3), |tasks| {
            tasks
                .iter()
                .any(|task| task.name == "存活" && task.state == TaskState::Paused)
        });
        tx.send(QueueCommand::Resume(vec![alive_summary.id.clone()]))
            .expect("发送 Resume");
        wait_snapshot(&rx, Duration::from_secs(3), |tasks| {
            tasks
                .iter()
                .any(|task| task.name == "存活" && task.state == TaskState::Running)
        });
        assert_eq!(control.signals(), vec![(9001, "STOP"), (9001, "CONT")]);
        shutdown(&tx, &rx);
    }

    #[test]
    fn disconnected_task_occupies_concurrency_slot() {
        let dir = TempDir::new("disconnected-slot");
        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(
            &dir,
            runner.clone(),
            0, // 上限 1
            Arc::new(SystemProcessControl::new()),
        );
        let mut child = spawn_sleep();
        let pid = child.id();
        let task = restored_task_from_pid(pid, "断开占槽", TaskState::Running);
        let task_id_value = task.id.clone();
        tx.send(QueueCommand::RestoreTasks(vec![task]))
            .expect("发送 RestoreTasks");
        wait_event(&rx, Duration::from_secs(3), |event| {
            matches!(
                event,
                QueueEvent::Restored {
                    tasks: 1,
                    disconnected: 1
                }
            )
        });
        // 断开任务占并发槽：队列不空闲，添加可自动启动任务也不触发调度。
        add_command_task(&tx, "等待任务", "sleep 0.05", true, true);
        let tasks = wait_snapshot(&rx, Duration::from_secs(3), |tasks| tasks.len() == 2);
        let waiting = tasks
            .iter()
            .find(|task| task.name == "等待任务")
            .expect("等待任务存在");
        assert_eq!(waiting.state, TaskState::Pending);
        let events = recv_for(&rx, Duration::from_millis(300));
        assert_eq!(runner.spawn_count(), 0, "断开任务占槽时不得启动新任务");
        drop(events);

        // 停止断开任务（真实 SIGTERM 到进程组）后任务释放槽位。
        tx.send(QueueCommand::Stop(vec![task_id_value]))
            .expect("发送 Stop");
        wait_snapshot(&rx, Duration::from_secs(5), |tasks| {
            tasks
                .iter()
                .any(|task| task.name == "断开占槽" && task.state == TaskState::Stopped)
        });
        child.wait().ok();
        shutdown(&tx, &rx);
    }

    #[test]
    fn tasks_snapshot_and_save_queue_now_use_persistence_api() {
        let dir = TempDir::new("save-queue");
        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(
            &dir,
            runner.clone(),
            0,
            Arc::new(SystemProcessControl::new()),
        );
        add_command_task(&tx, "待保存", "sleep 0.05", false, false);
        wait_snapshot(&rx, Duration::from_secs(3), |tasks| tasks.len() == 1);

        // 全量任务快照（含预设/步骤/保存的进程身份）供 app 持久化。
        tx.send(QueueCommand::RequestTasksSnapshot)
            .expect("发送 RequestTasksSnapshot");
        let event = wait_event(&rx, Duration::from_secs(3), |event| {
            matches!(event, QueueEvent::TasksSnapshot(_))
        });
        let QueueEvent::TasksSnapshot(tasks) = event else {
            unreachable!("谓词已限定 TasksSnapshot")
        };
        assert_eq!(tasks.len(), 1);
        assert_eq!(tasks[0].name, "待保存");

        // 立即保存 → QueueTasks.json 可被 v3 `load_journal` 读回。
        tx.send(QueueCommand::SaveQueueNow)
            .expect("发送 SaveQueueNow");
        let event = wait_event(&rx, Duration::from_secs(3), |event| {
            matches!(event, QueueEvent::QueueSaved { .. })
        });
        let QueueEvent::QueueSaved { path, error } = event else {
            unreachable!("谓词已限定 QueueSaved")
        };
        assert_eq!(error, None, "保存队列不应失败");
        assert_eq!(
            path,
            crate::queue::persistence::queue_file_path(&data(&dir))
        );
        let restored = load_saved_tasks(&dir);
        assert_eq!(restored.len(), 1);
        assert_eq!(restored[0].name, "待保存");
        shutdown(&tx, &rx);
    }

    // ---------------- ：持久化集成（静默恢复/去抖保存/内部轮询/Detach 保存）----------------

    #[test]
    fn startup_restores_queue_file_matrix() {
        let dir = TempDir::new("startup-matrix");
        let mut child = spawn_sleep();
        let pid = child.id();
        let mut pending = Task::new_preset(dir.path().join("pending.mp4"), PresetV6::default());
        pending.name = "待处理".to_owned();
        pending.state = TaskState::Pending;
        pending.allow_auto_start = false;
        let mut completed = Task::new_preset(dir.path().join("completed.mp4"), PresetV6::default());
        completed.name = "已完成".to_owned();
        completed.state = TaskState::Completed;
        let mut failed = Task::new_preset(dir.path().join("failed.mp4"), PresetV6::default());
        failed.name = "错误".to_owned();
        failed.state = TaskState::Error;
        let mut stopped = Task::new_preset(dir.path().join("stopped.mp4"), PresetV6::default());
        stopped.name = "已停止".to_owned();
        stopped.state = TaskState::Stopped;
        let alive = restored_task_from_pid(pid, "运行中存活", TaskState::Running);
        let mut dead =
            Task::new_command_line("运行中已死", vec!["-c".to_owned(), "sleep 1".to_owned()]);
        dead.name = "运行中已死".to_owned();
        dead.state = TaskState::Running;
        dead.saved_process = Some(RestoredProcess {
            pid: 4_000_001,
            start_ticks: 1,
            boot_id: "unknown".to_owned(),
            start_time_utc_ms: None,
            saved_output_kb: 0,
        });
        dead.allow_auto_start = false;
        let mut mismatch = restored_task_from_pid(pid, "启动时间不匹配", TaskState::Paused);
        if let Some(saved) = mismatch.saved_process.as_mut() {
            saved.start_ticks = saved.start_ticks.wrapping_add(1);
            // v3 只持久化进程启动时间；失配必须体现在启动时间上。
            saved.start_time_utc_ms = saved.start_time_utc_ms.map(|ms| ms + 1);
        }
        let expected_ids: Vec<TaskId> = [
            &pending, &completed, &failed, &stopped, &alive, &dead, &mismatch,
        ]
        .iter()
        .map(|task| task.id.clone())
        .collect();
        let tasks = vec![pending, completed, failed, stopped, alive, dead, mismatch];
        write_v3_checkpoint(&dir, &tasks);

        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(
            &dir,
            runner.clone(),
            0,
            Arc::new(TimeIdentityControl::new()),
        );
        assert_eq!(
            wait_event(&rx, Duration::from_secs(3), |event| {
                matches!(event, QueueEvent::Restored { .. })
            }),
            QueueEvent::Restored {
                tasks: 7,
                disconnected: 1
            }
        );
        let summaries = wait_snapshot(&rx, Duration::from_secs(3), |tasks| tasks.len() == 7);
        // 保留原 TaskId（3FUI 恢复不改 GUID）。
        for (index, expected_id) in expected_ids.iter().enumerate() {
            assert_eq!(
                &summaries[index].id, expected_id,
                "第 {index} 个任务 ID 必须保留"
            );
        }
        let by_name = |name: &str| {
            summaries
                .iter()
                .find(|task| task.name == name)
                .unwrap_or_else(|| panic!("缺少任务 {name}"))
                .clone()
        };
        assert_eq!(by_name("待处理").state, TaskState::Pending);
        assert!(!by_name("待处理").allow_auto_start);
        assert_eq!(by_name("已完成").state, TaskState::Completed);
        assert_eq!(by_name("错误").state, TaskState::Error);
        assert_eq!(by_name("已停止").state, TaskState::Stopped);
        let alive_summary = by_name("运行中存活");
        assert_eq!(alive_summary.state, TaskState::Running);
        assert!(alive_summary.disconnected);
        assert_eq!(alive_summary.pid, Some(pid));
        assert_eq!(alive_summary.elapsed, Duration::from_secs(65));
        assert_eq!(by_name("运行中已死").state, TaskState::Stopped);
        assert!(!by_name("运行中已死").disconnected);
        assert_eq!(by_name("启动时间不匹配").state, TaskState::Stopped);
        // 恢复不自动开始/不自动调度。
        let _ = recv_for(&rx, Duration::from_millis(300));
        assert_eq!(runner.spawn_count(), 0, "恢复的任务不得自动开始");
        // 停止时清理真实 sleep 进程（Shutdown StopRunning → 断开任务 SIGTERM 进程组）。
        shutdown(&tx, &rx);
        child.wait().ok();
    }

    #[test]
    fn startup_bad_queue_file_archived_and_can_save_again() {
        let dir = TempDir::new("startup-bad-file");
        let path = queue_file_path(&dir);
        let bad = b"3FUI Queue Journal v3\n{ \"broken\": true } trailing-garbage\n";
        fs::write(&path, bad).expect("写坏队列文件");
        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(
            &dir,
            runner.clone(),
            0,
            Arc::new(SystemProcessControl::new()),
        );
        let event = wait_event(&rx, Duration::from_secs(3), |event| {
            matches!(event, QueueEvent::QueueLoadFailed { .. })
        });
        let QueueEvent::QueueLoadFailed {
            path: event_path,
            error,
        } = event
        else {
            unreachable!("谓词已限定 QueueLoadFailed")
        };
        assert_eq!(event_path, path);
        assert!(
            error.contains("原文件已保留在"),
            "聚合错误需包含归档路径：{error}"
        );
        // 坏文件被归档为 `.corrupt-*`（原始字节保留），主文件位置已释放。
        assert!(!path.is_file(), "坏主文件应已归档移走");
        let archive = find_corrupt_archive(&dir).expect("应存在 .corrupt-* 归档");
        assert_eq!(fs::read(&archive).expect("读取归档"), bad);
        // 归档后可继续保存：添加任务 → 去抖保存重建主文件 + 备份。
        tx.send(QueueCommand::AddCommandLine {
            name: "归档后任务".to_owned(),
            input: PathBuf::new(),
            output: PathBuf::new(),
            argv: vec!["-version".to_owned()],
            feature: FfmpegFeature::PrimaryEncode,
            allow_auto_start: false,
        })
        .expect("发送 AddCommandLine");
        let summaries = wait_snapshot(&rx, Duration::from_secs(3), |tasks| tasks.len() == 1);
        assert_eq!(summaries[0].name, "归档后任务");
        assert!(
            wait_until_path(&path, Duration::from_secs(3)),
            "归档后下次保存应重建主文件"
        );
        // 保存顺序是「主文件 → 备份」；CI 慢盘上主文件刚出现时备份可能尚未 rename 完成，需等待。
        assert!(
            wait_until_path(&queue_backup_path(&path), Duration::from_secs(3)),
            "双写：备份文件也应重建"
        );
        match load_journal(&path) {
            JournalLoad::Loaded(loaded) => {
                let restored = loaded.file.to_tasks();
                assert_eq!(restored.len(), 1);
                assert_eq!(restored[0].name, "归档后任务");
            }
            other => panic!("重建后的主文件应为有效 v3 快照：{other:?}"),
        }
        shutdown(&tx, &rx);
    }

    #[test]
    fn startup_corrupt_main_recovers_from_backup() {
        let dir = TempDir::new("startup-backup-recovery");
        let paths = data(&dir);
        paths.ensure_dirs().expect("创建数据目录");
        let mut task = Task::new_preset(dir.path().join("in.mp4"), PresetV6::default());
        task.name = "备份恢复任务".to_owned();
        task.allow_auto_start = false;
        let path = queue_file_path(&dir);
        write_v3_checkpoint(&dir, std::slice::from_ref(&task));
        assert!(path.is_file());
        let backup = queue_backup_path(&path);
        assert!(backup.is_file());
        let corrupt = "3FUI Queue Journal v3\n{ 主文件损坏\n".as_bytes().to_vec();
        fs::write(&path, &corrupt).expect("损坏主文件");

        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(
            &dir,
            runner.clone(),
            0,
            Arc::new(SystemProcessControl::new()),
        );
        let summaries = wait_snapshot(&rx, Duration::from_secs(3), |tasks| tasks.len() == 1);
        assert_eq!(summaries[0].name, "备份恢复任务");
        // 主文件坏 → 归档；备份保留并可继续提供数据。
        let archive = find_corrupt_archive(&dir).expect("应存在 .corrupt-* 归档");
        assert_eq!(fs::read(&archive).expect("读取归档"), corrupt);
        assert!(backup.is_file());
        assert!(
            wait_until_path(&path, Duration::from_secs(3)),
            "从备份恢复后应重建主文件"
        );
        shutdown(&tx, &rx);
    }

    /// 保存 IO 异常（队列文件只读，增量追加失败）→ `SaveQueueNow` 返回错误应答，不 panic、
    /// 内存队列不变、既有持久化文件不被破坏。
    #[test]
    #[cfg(unix)]
    fn save_failure_does_not_panic_or_mutate_memory_queue() {
        let dir = TempDir::new("save-failure");
        let paths = data(&dir);
        paths.ensure_dirs().expect("创建数据目录");
        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(&dir, runner, 0, Arc::new(SystemProcessControl::new()));
        tx.send(QueueCommand::AddCommandLine {
            name: "内存任务".to_owned(),
            input: PathBuf::new(),
            output: PathBuf::new(),
            argv: vec!["-version".to_owned()],
            feature: FfmpegFeature::PrimaryEncode,
            allow_auto_start: false,
        })
        .expect("发送 AddCommandLine");
        let summaries = wait_snapshot(&rx, Duration::from_secs(3), |tasks| tasks.len() == 1);
        let id = summaries[0].id.clone();
        tx.send(QueueCommand::SaveQueueNow).expect("发送保存");
        let _ = wait_event(&rx, Duration::from_secs(3), |event| {
            matches!(event, QueueEvent::QueueSaved { error: None, .. })
        });
        assert!(queue_file_path(&dir).is_file(), "初始保存应写主文件");

        let queue_path = queue_file_path(&dir);
        let backup_path = queue_backup_path(&queue_path);
        let main_permissions = fs::metadata(&queue_path)
            .expect("主文件元数据")
            .permissions();
        let backup_permissions = fs::metadata(&backup_path)
            .expect("备份元数据")
            .permissions();
        let mut readonly_main = main_permissions.clone();
        readonly_main.set_readonly(true);
        let mut readonly_backup = backup_permissions.clone();
        readonly_backup.set_readonly(true);
        fs::set_permissions(&queue_path, readonly_main).expect("主文件只读");
        fs::set_permissions(&backup_path, readonly_backup).expect("备份只读");
        // 先制造一个待写变化（不涉及名称/ID），使立即保存确实尝试写盘。
        tx.send(QueueCommand::SetTaskAutoStart {
            id: id.clone(),
            enabled: true,
        })
        .expect("发送 SetTaskAutoStart");
        wait_snapshot(&rx, Duration::from_secs(3), |tasks| {
            tasks.len() == 1 && tasks[0].allow_auto_start
        });
        tx.send(QueueCommand::SaveQueueNow).expect("发送保存");
        let failed = wait_event(&rx, Duration::from_secs(3), |event| {
            matches!(event, QueueEvent::QueueSaved { error: Some(_), .. })
        });
        let QueueEvent::QueueSaved {
            error: Some(error), ..
        } = failed
        else {
            unreachable!("谓词已限定保存失败")
        };
        assert!(!error.is_empty(), "保存失败需返回可展示错误");
        fs::set_permissions(&queue_path, main_permissions).expect("恢复主文件权限");
        fs::set_permissions(&backup_path, backup_permissions).expect("恢复备份权限");

        // 内存队列不变：仍为同一任务、同一名称，且既有文件可读回。
        tx.send(QueueCommand::RequestSnapshot).expect("请求快照");
        let summaries = wait_snapshot(&rx, Duration::from_secs(3), |tasks| tasks.len() == 1);
        assert_eq!(summaries[0].id, id);
        assert_eq!(summaries[0].name, "内存任务");
        assert!(
            matches!(
                load_journal(&queue_file_path(&dir)),
                JournalLoad::Loaded(ref loaded) if loaded.file.tasks.len() == 1
            ),
            "保存失败不得破坏既有持久化文件"
        );
        shutdown(&tx, &rx);
    }

    /// 坏 v3 文件**归档失败**（只读目录）→ 本会话暂停保存，
    /// 原文件保留原位；`QueueLoadFailed` 错误文本可展示。
    #[test]
    #[cfg(unix)]
    fn queue_file_archive_failure_pauses_saving() {
        let dir = TempDir::new("archive-failure");
        let path = queue_file_path(&dir);
        let bad = "3FUI Queue Journal v3\n{ 坏队列文件\n";
        fs::write(&path, bad).expect("写坏文件");
        let guard = PermGuard::readonly(dir.path());
        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(&dir, runner, 0, Arc::new(SystemProcessControl::new()));
        let event = wait_event(&rx, Duration::from_secs(3), |event| {
            matches!(event, QueueEvent::QueueLoadFailed { .. })
        });
        let QueueEvent::QueueLoadFailed { error, .. } = event else {
            unreachable!("谓词已限定 QueueLoadFailed")
        };
        assert!(
            error.contains("无法归档"),
            "加载失败错误需说明归档失败：{error}"
        );
        tx.send(QueueCommand::SaveQueueNow).expect("发送保存");
        let saved = wait_event(&rx, Duration::from_secs(3), |event| {
            matches!(event, QueueEvent::QueueSaved { .. })
        });
        let QueueEvent::QueueSaved { error, .. } = saved else {
            unreachable!("谓词已限定 QueueSaved")
        };
        assert!(
            matches!(
                error,
                Some(ref text) if text.contains("暂停保存") && text.contains("原文件已保留")
            ),
            "暂停保存期间应返回明确错误：{error:?}"
        );
        drop(guard);
        assert_eq!(
            fs::read_to_string(&path).expect("原文件必须保留"),
            bad,
            "归档失败不得删除/覆盖原文件"
        );
        shutdown(&tx, &rx);
    }

    /// v3 只持久化 `恢复进程ID`/`进程启动时间Utc`；恢复后的断开任务按
    /// 平台绝对启动时间校验身份，且可正常暂停/停止（不被当成身份缺失禁发信号）。
    #[test]
    fn v3_restored_disconnected_identity_uses_start_time_and_can_stop() {
        let dir = TempDir::new("v3-start-time-stop");
        let control = Arc::new(FakeControl::default());
        let pid = 9300;
        control.set_identity(ProcessIdentity {
            pid,
            start_ticks: 77,
            boot_id: "test-boot".to_owned(),
        });
        control.set_start_utc_ms(pid, 1_700_000_000_123);
        let mut task = restored_task_with_identity(pid, "v3启动时间断开", TaskState::Running);
        if let Some(saved) = task.saved_process.as_mut() {
            saved.start_time_utc_ms = Some(1_700_000_000_123);
        }
        let id = task.id.clone();
        write_v3_checkpoint(&dir, &[task]);
        // v3 文件不包含 start_ticks/boot_id，只保留 pid + 启动时间。
        let JournalLoad::Loaded(loaded) = load_journal(&queue_file_path(&dir)) else {
            panic!("v3 检查点应可读取");
        };
        let stored = &loaded.file.tasks[0].restored.as_ref().expect("恢复字段");
        assert_eq!(stored.pid, pid);
        assert_eq!(stored.start_ticks, 0, "v3 不持久化 start_ticks");
        assert!(stored.boot_id.is_empty(), "v3 不持久化 boot_id");
        assert_eq!(stored.start_time_utc_ms, Some(1_700_000_000_123));

        let (tx, rx) = start_engine_with_poll(
            &dir,
            Arc::new(ShRunner::default()),
            0,
            control.clone(),
            Duration::from_secs(1),
            Duration::from_secs(1),
        );
        assert_eq!(
            wait_event(&rx, Duration::from_secs(3), |event| {
                matches!(event, QueueEvent::Restored { .. })
            }),
            QueueEvent::Restored {
                tasks: 1,
                disconnected: 1
            }
        );
        wait_snapshot(&rx, Duration::from_secs(3), |tasks| {
            tasks.len() == 1 && tasks[0].disconnected && tasks[0].state == TaskState::Running
        });
        tx.send(QueueCommand::Stop(vec![id])).expect("发送 Stop");
        wait_snapshot(&rx, Duration::from_secs(5), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Stopped && !tasks[0].disconnected
        });
        assert!(
            control
                .signals()
                .iter()
                .any(|(pgid, signal)| { *pgid == pid && matches!(*signal, "TERM" | "KILL") }),
            "按启动时间确认的身份应允许向断开任务发送停止信号：{:?}",
            control.signals()
        );
        shutdown(&tx, &rx);
    }

    /// v3 恢复的启动时间与当前进程不符（PID 复用/进程已退出）→ 归一为已停止。
    #[test]
    fn v3_restored_process_with_mismatched_start_time_is_stopped() {
        let dir = TempDir::new("v3-start-time-mismatch");
        let control = Arc::new(FakeControl::default());
        let pid = 9301;
        control.set_identity(ProcessIdentity {
            pid,
            start_ticks: 77,
            boot_id: "test-boot".to_owned(),
        });
        control.set_start_utc_ms(pid, 1_700_000_000_999);
        let mut task = restored_task_with_identity(pid, "v3启动时间失配", TaskState::Paused);
        if let Some(saved) = task.saved_process.as_mut() {
            saved.start_time_utc_ms = Some(1_700_000_000_123);
        }
        write_v3_checkpoint(&dir, &[task]);
        let (tx, rx) = start_engine_with_poll(
            &dir,
            Arc::new(ShRunner::default()),
            0,
            control.clone(),
            Duration::from_secs(1),
            Duration::from_secs(1),
        );
        assert_eq!(
            wait_event(&rx, Duration::from_secs(3), |event| {
                matches!(event, QueueEvent::Restored { .. })
            }),
            QueueEvent::Restored {
                tasks: 1,
                disconnected: 0
            }
        );
        let summaries = wait_snapshot(&rx, Duration::from_secs(3), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Stopped && !tasks[0].disconnected
        });
        assert_eq!(summaries[0].pid, None, "身份失配必须清 PID");
        // 恢复后已结束进程 → 登记待写（测试可直接触发保存并读回已停止状态）。
        tx.send(QueueCommand::SaveQueueNow)
            .expect("发送 SaveQueueNow");
        wait_event(&rx, Duration::from_secs(3), |event| {
            matches!(event, QueueEvent::QueueSaved { error: None, .. })
        });
        let saved = load_saved_tasks(&dir);
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].state, TaskState::Stopped);
        assert!(saved[0].saved_process.is_none());
        shutdown(&tx, &rx);
    }

    #[test]
    fn restore_backfills_disconnected_output_size_kb() {
        let dir = TempDir::new("restore-output-kb");
        let mut child = spawn_sleep();
        let pid = child.id();
        let control = SystemProcessControl::new();
        let identity = control.identity(pid).expect("读取真实进程身份");
        let start_time_utc_ms = Some(synthetic_start_utc(&identity));
        // 手工构造 v3 快照：restored.saved_output_kb 有值、progress 为空（进度无数据场景）。
        let snapshot = crate::queue::persistence::TaskSnapshot {
            id: TaskId::new(),
            name: "断开大小".to_owned(),
            input: PathBuf::from("/videos/断开大小.mp4"),
            state: TaskState::Running,
            allow_auto_start: false,
            saved_elapsed_ms: 1_000,
            restored: Some(RestoredProcess {
                pid,
                start_ticks: identity.start_ticks,
                boot_id: identity.boot_id,
                start_time_utc_ms,
                saved_output_kb: 2_048,
            }),
            ..crate::queue::persistence::TaskSnapshot::default()
        };
        write_v3_snapshots_at(&queue_file_path(&dir), &[snapshot]);

        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(
            &dir,
            runner.clone(),
            0,
            Arc::new(TimeIdentityControl::new()),
        );
        wait_event(&rx, Duration::from_secs(3), |event| {
            matches!(
                event,
                QueueEvent::Restored {
                    tasks: 1,
                    disconnected: 1
                }
            )
        });
        let summaries = wait_snapshot(&rx, Duration::from_secs(3), |tasks| {
            tasks.len() == 1 && tasks[0].disconnected
        });
        assert_eq!(
            summaries[0].progress.size_kb, 2_048,
            "断开大小应回填 progress.size_kb"
        );
        assert!(!summaries[0].progress.size_text.is_empty());
        shutdown(&tx, &rx);
        child.wait().ok();
    }

    /// 500ms 首次预约、后续请求不重置、恢复期抑制；到点才写盘。
    #[test]
    fn queue_save_debounces_500ms_without_reset_and_suppresses_during_restore() {
        let dir = TempDir::new("debounce");
        let (mut state, _rx, _runner) = fake_engine(&dir, 0);
        let task = auto_task(&dir, "A");
        let id = task.id.clone();
        state.tasks.push(task);
        state.mark_new_task_dirty(&id);
        let first_deadline = state.save_deadline.expect("首次登记应预约 500ms");
        assert!(
            first_deadline >= Instant::now() + Duration::from_millis(400),
            "首次预约应为约 500ms 后"
        );
        assert!(
            !queue_file_path(&dir).exists(),
            "未到 500ms 不应写盘（不立即写）"
        );
        std::thread::sleep(Duration::from_millis(20));
        state.tasks[0].name = "A2".to_owned();
        state.mark_task_dirty(&id);
        assert_eq!(
            state.save_deadline,
            Some(first_deadline),
            "已预约期间后续请求不得重置到期时间"
        );
        state.maybe_flush_queue_save();
        assert!(!state.write_in_flight, "未到期的保存不得开始写盘");

        // 到点 → 写一次，并包含合并后的最新名称。
        state.save_deadline = Some(Instant::now() - Duration::from_millis(1));
        state.maybe_flush_queue_save();
        assert!(state.write_in_flight, "到点应开始写入");
        drive_writer(&mut state);
        let saved = load_saved_tasks(&dir);
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].name, "A2");

        // 恢复期抑制写盘（3FUI `正在恢复队列`）：到期也不写，恢复结束后再写。
        let task_b = auto_task(&dir, "B");
        let id_b = task_b.id.clone();
        state.tasks.push(task_b);
        state.mark_new_task_dirty(&id_b);
        let deadline = state.save_deadline.expect("B 应预约保存");
        state.restoring = true;
        state.save_deadline = Some(Instant::now() - Duration::from_millis(1));
        state.maybe_flush_queue_save();
        assert!(
            !state.write_in_flight,
            "恢复期不得开始写盘：deadline={deadline:?}"
        );
        assert_eq!(load_saved_tasks(&dir).len(), 1, "恢复期文件不得变化");
        state.restoring = false;
        state.maybe_flush_queue_save();
        assert!(state.write_in_flight, "恢复结束后到期保存应继续");
        drive_writer(&mut state);
        let saved = load_saved_tasks(&dir);
        assert_eq!(saved.len(), 2, "恢复结束后应写入 A、B");
    }

    /// 写入失败：置修复标记、5s 后重试（期间不提前重试）；权限恢复后整表检查点重建两份。
    #[test]
    fn queue_save_failure_retries_after_5s_and_rebuilds_checkpoint() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new("save-retry");
        let paths = data(&dir);
        paths.ensure_dirs().expect("创建数据目录");
        let (mut state, _rx, _runner) = fake_engine(&dir, 0);
        let task = auto_task(&dir, "重试任务");
        let id = task.id.clone();
        state.tasks.push(task);
        state.mark_new_task_dirty(&id);

        let guard = PermGuard::readonly(dir.path());
        state.save_deadline = Some(Instant::now() - Duration::from_millis(1));
        state.maybe_flush_queue_save();
        assert!(state.write_in_flight);
        drive_writer(&mut state);
        assert!(state.repair, "写失败必须置待修复副本");
        let retry_deadline = state.save_deadline.expect("失败后应预约 5s 重试");
        assert!(
            retry_deadline >= Instant::now() + Duration::from_secs(4),
            "失败后应以 5000ms 重新预约重试"
        );
        assert!(!queue_file_path(&dir).exists(), "只读目录写入应失败");
        // 5s 未到：即使调用调度检查也不提前重试。
        state.maybe_flush_queue_save();
        assert!(!state.write_in_flight, "5s 重试窗口内不得提前重试");
        std::fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755))
            .expect("恢复目录权限");
        drop(guard);
        assert!(!queue_file_path(&dir).exists());
        // 到点重试：修复标记使下一次写入走完整检查点（主备双写）。
        state.save_deadline = Some(Instant::now() - Duration::from_millis(1));
        state.maybe_flush_queue_save();
        assert!(state.write_in_flight);
        drive_writer(&mut state);
        assert!(!state.repair, "重试成功后修复标记应清除");
        let path = queue_file_path(&dir);
        assert!(path.is_file(), "重试成功后主文件应存在");
        assert!(queue_backup_path(&path).is_file(), "检查点必须双写备份");
        match load_journal(&path) {
            JournalLoad::Loaded(loaded) => {
                assert!(!loaded.needs_repair);
                assert_eq!(loaded.file.tasks.len(), 1);
                assert_eq!(loaded.file.tasks[0].name, "重试任务");
            }
            other => panic!("重试后应为有效 v3 检查点：{other:?}"),
        }
    }

    /// 写入事件按令牌匹配：过期/不匹配的 WriteFinished 不得清除在途状态或改写修复标记。
    #[test]
    fn writer_finished_events_are_matched_by_token() {
        let dir = TempDir::new("writer-token-match");
        let (mut state, _rx, _runner) = fake_engine(&dir, 0);
        state.write_in_flight = true;
        state.in_flight_token = Some(7);
        state.repair = false;
        state.save_deadline = None;

        // 直接调用完成处理：令牌不匹配必须被拒绝且不改变在途状态。
        let failure = state
            .handle_write_finished(
                WriteFinished {
                    token: 99,
                    result: Ok(WriteSummary::SkippedDisabled),
                },
                false,
            )
            .expect_err("不匹配令牌必须返回错误");
        assert!(failure.message.contains("令牌不匹配"), "{failure:?}");
        assert!(state.write_in_flight, "不匹配事件不得清除在途标记");
        assert_eq!(state.in_flight_token, Some(7));
        assert!(!state.repair);
        assert!(state.save_deadline.is_none());

        // 主循环事件分发同样忽略不匹配令牌。
        state.process_writer_event(
            JournalWriterEvent::WriteFinished(WriteFinished {
                token: 99,
                result: Ok(WriteSummary::SkippedDisabled),
            }),
            true,
        );
        assert!(state.write_in_flight, "过期事件不得结束当前写入");
        assert_eq!(state.in_flight_token, Some(7));
        assert!(!state.repair);

        // 匹配令牌才完成写入并清除在途状态。
        state.process_writer_event(
            JournalWriterEvent::WriteFinished(WriteFinished {
                token: 7,
                result: Ok(WriteSummary::SkippedDisabled),
            }),
            true,
        );
        assert!(!state.write_in_flight);
        assert!(state.in_flight_token.is_none());
        assert!(!state.repair);
    }

    /// 单次写盘超过超时：及时返回超时错误、按令牌隔离旧事件、回收旧 Writer 后安全重建并
    /// 以完整检查点保存最新队列（不会把旧 WriteFinished 错配给下一次写入）。
    #[test]
    fn writer_timeout_rebuilds_safely_and_next_save_succeeds() {
        use std::sync::atomic::{AtomicU64, Ordering};

        let dir = TempDir::new("writer-timeout-rebuild");
        let data = data(&dir);
        data.ensure_dirs().expect("创建数据目录");
        let delay_ns = Arc::new(AtomicU64::new(150_000_000)); // 首笔写盘 150ms
        let runner = Arc::new(FakeRunner::default());
        let planner: Arc<dyn PlanProvider> = Arc::new(FixedPlanner);
        let mut config = EngineConfig::new(runner, planner, data)
            .with_tick(Duration::from_millis(5))
            .with_writer_response_timeout(Duration::from_millis(50));
        config.writer_test_delay_ns = Arc::clone(&delay_ns);
        let (tx, _rx) = unbounded();
        let mut state = EngineState::new(config, tx);

        let task_a = auto_task(&dir, "超时任务A");
        let id_a = task_a.id.clone();
        state.tasks.push(task_a);
        state.mark_new_task_dirty(&id_a);
        // 启动首笔（慢）写入：快照请求已同步响应，Writer 正在慢写盘。
        state.save_deadline = Some(Instant::now() - Duration::from_millis(1));
        state.maybe_flush_queue_save();
        assert!(state.write_in_flight, "首笔写入应在途");
        let first_token = state.in_flight_token.expect("首笔写入应有令牌");
        assert_eq!(first_token, 1);

        // 在途慢写期间再登记任务 B 并立即保存：等待超过 50ms 超时。
        let task_b = auto_task(&dir, "超时任务B");
        let id_b = task_b.id.clone();
        state.tasks.push(task_b);
        state.mark_new_task_dirty(&id_b);
        let started = Instant::now();
        let error = state
            .perform_save_now(true)
            .expect_err("慢写盘超过超时应返回错误");
        let elapsed = started.elapsed();
        assert!(error.contains("超时"), "错误应说明超时：{error}");
        assert!(
            elapsed < Duration::from_millis(140),
            "超时必须在 50ms 左右及时返回而不阻塞等待旧慢写盘（实际 {elapsed:?}）"
        );
        assert!(!state.write_in_flight, "超时后旧写入不再视为在途");
        assert!(state.in_flight_token.is_none(), "超时后必须清除旧令牌");
        assert!(state.repair, "超时后必须置修复标记（下一次写完整检查点）");
        assert!(
            state.writer.is_none(),
            "旧 Writer 已移出，回收完成前不得启动新 Writer 并发写盘"
        );
        assert!(state.writer_retire.is_some(), "旧 Writer 应交给回收线程");
        // 后续新 Writer 的写盘不再延迟（旧 Writer 已捕获了 150ms 延迟）。
        delay_ns.store(0, Ordering::Relaxed);

        // 首笔 50ms 超时窗口的验证到此结束。重建 Writer、回收旧线程与后续保存改回宽松上限：
        // 新线程调度/写盘在 CI 负载下可能超过 50ms，继续沿用该窗口会把正常保存误判为超时
        // （生产默认为 30s；这里取 5s，既远高于调度抖动，也能在真正卡死时较快暴露回归）。
        state.config.writer_response_timeout = Duration::from_secs(5);

        // 立即再次保存（旧 Writer 仍在回收）：必须等待旧线程退出后重建 Writer 并成功写入
        // 最新队列（A + B）；旧 WriteFinished 发生在旧通道，绝不能错配为本次写入完成。
        state
            .perform_save_now(true)
            .expect("旧写盘回收后应安全重建 Writer 并保存成功");
        assert!(!state.repair, "成功后应清除修复标记");
        assert!(state.writer.is_some(), "重建后的 Writer 应可用");
        assert!(state.writer_retire.is_none(), "回收线程应已结束");
        let saved = load_saved_tasks(&dir);
        let names: Vec<&str> = saved.iter().map(|task| task.name.as_str()).collect();
        assert_eq!(names, vec!["超时任务A", "超时任务B"]);
        match load_journal(&queue_file_path(&dir)) {
            JournalLoad::Loaded(loaded) => assert!(!loaded.needs_repair),
            other => panic!("重建后的队列文件应为有效 v3 检查点：{other:?}"),
        }

        // 新 Writer 继续工作：第三次增量保存仍正常（无遗留 SnapshotRequest/令牌错位）。
        state.tasks[0].name = "超时任务A2".to_owned();
        state.mark_task_dirty(&id_a);
        state
            .perform_save_now(true)
            .expect("重建后的 Writer 后续保存应成功");
        let saved = load_saved_tasks(&dir);
        assert_eq!(saved[0].name, "超时任务A2");
        assert_eq!(saved.len(), 2);
    }

    #[test]
    fn process_start_immediately_saves_queue() {
        let dir = TempDir::new("startup-save-on-spawn");
        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(
            &dir,
            runner.clone(),
            0,
            Arc::new(SystemProcessControl::new()),
        );
        add_command_task(&tx, "立即保存", "sleep 5", true, true);
        let summaries = wait_snapshot(&rx, Duration::from_secs(5), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Running
        });
        // 顺序保证（防 500ms 去抖误通过）：spawn_current_stage 内 record_process_identity 同步
        // 写盘，之后 begin_task 才 mark_snapshot/notify 并发 Running 快照；因此**收到 Running
        // 快照的瞬间**文件必须已存在且含进程身份（靠去抖则此刻不可能存在，最早 500ms 后）。
        assert!(
            queue_file_path(&dir).exists(),
            "收到 Running 快照的瞬间队列文件应已立即写入（不等 500ms 去抖）"
        );
        let saved = load_saved_tasks(&dir);
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].state, TaskState::Running);
        let saved_pid = summaries[0].pid.expect("运行中任务应有 pid");
        assert_eq!(runner.pids(), vec![saved_pid]);
        assert_eq!(
            saved[0].saved_process.as_ref().map(|process| process.pid),
            Some(saved_pid),
            "立即保存的文件必须已带进程身份"
        );
        shutdown(&tx, &rx);
    }

    #[test]
    fn reload_settings_updates_planner_programs_for_later_spawns() {
        // 回归：计划端口在引擎启动时把 ffmpeg/ffprobe 绝对路径写进阶段
        // （platform 的 CorePlanProvider）。设置页运行中改路径后，引擎必须把新路径
        // 同步给计划端口，否则新任务仍会启动旧 ffmpeg（界面/日志显示新路径，
        // 实际仍用 /usr/bin/ffmpeg，HEVC 等解码器缺失）。
        struct StampingPlanner {
            programs: Mutex<(PathBuf, PathBuf)>,
        }

        impl PlanProvider for StampingPlanner {
            fn plan(
                &self,
                _preset: &PresetV6,
                input: &Path,
                _output: &Path,
                _media_duration_seconds: Option<f64>,
            ) -> CommandPlan {
                let (ffmpeg, _) = self.programs.lock().expect("program 锁").clone();
                let mut stage = GeneratedStage::new(
                    CommandStage::NormalSingle,
                    format!("input={}", input.display()),
                );
                stage.program = ffmpeg;
                stage.argv = vec!["true".to_owned()];
                CommandPlan::new(vec![stage])
            }

            fn probe_duration(&self, _input: &Path) -> GeneratedStage {
                let (_, ffprobe) = self.programs.lock().expect("program 锁").clone();
                let mut stage = GeneratedStage::new(CommandStage::ProbeDuration, "probe");
                stage.program = ffprobe;
                stage.argv = vec!["probe".to_owned()];
                stage
            }

            fn update_programs(&self, ffmpeg: &Path, ffprobe: &Path) {
                *self.programs.lock().expect("program 锁") =
                    (ffmpeg.to_path_buf(), ffprobe.to_path_buf());
            }
        }

        let dir = TempDir::new("eng-reload-ffmpeg");
        let runner = Arc::new(FakeRunner::default());
        let planner: Arc<dyn PlanProvider> = Arc::new(StampingPlanner {
            programs: Mutex::new((
                PathBuf::from("/opt/old/ffmpeg"),
                PathBuf::from("/opt/old/ffprobe"),
            )),
        });
        let config = EngineConfig::new(runner.clone(), planner, data(&dir))
            .with_tick(Duration::from_millis(5))
            .with_programs("/opt/old/ffmpeg", "/opt/old/ffprobe");
        let (tx, _rx) = unbounded();
        let mut state = EngineState::new(config, tx);
        state.tasks.push(auto_task(&dir, "A"));
        let id = state.tasks[0].id.clone();

        state.handle_command(QueueCommand::ReloadSettings(Box::new(RuntimeSettings {
            concurrency_setting: 0,
            auto_start: false,
            log_keep: 0,
            progress_log_keep: 0,
            failed_output_delete: FailedOutputDelete::DoNothing,
            feature_programs: FeatureProgramsTable::all_same("/opt/new/ffmpeg", "/opt/new/ffprobe"),
            affinity_cores: Vec::new(),
            task_name_obfuscation: TaskNameObfuscation::None,
        })));
        state.handle_command(QueueCommand::Start(vec![id]));

        assert_eq!(
            runner.spawned_programs(),
            vec![PathBuf::from("/opt/new/ffmpeg")],
            "重载设置后新任务必须启动新 ffmpeg，而不是计划端口固化的旧值"
        );
    }

    #[test]
    fn internal_disconnect_poll_marks_stopped_and_saves() {
        let dir = TempDir::new("internal-poll");
        let control = Arc::new(FakeControl::default());
        // restored_task_with_identity 保存的 start_ticks 为 77。
        control.set_identity(ProcessIdentity {
            pid: 9100,
            start_ticks: 77,
            boot_id: "test-boot".to_owned(),
        });
        let (tx, rx) = start_engine_with_poll(
            &dir,
            Arc::new(ShRunner::default()),
            0,
            control.clone(),
            Duration::from_millis(50),
            Duration::from_millis(100),
        );
        let task = restored_task_with_identity(9100, "断开轮询", TaskState::Running);
        let expected_id = task.id.clone();
        tx.send(QueueCommand::RestoreTasks(vec![task]))
            .expect("发送 RestoreTasks");
        wait_event(&rx, Duration::from_secs(3), |event| {
            matches!(
                event,
                QueueEvent::Restored {
                    tasks: 1,
                    disconnected: 1
                }
            )
        });
        wait_snapshot(&rx, Duration::from_secs(3), |tasks| {
            tasks.len() == 1 && tasks[0].disconnected && tasks[0].state == TaskState::Running
        });
        // 进程消失（fake 身份移除）→ 内部 tick 判定已停止并广播 TaskDisconnected。
        control.remove_identity(9100);
        let event = wait_event(&rx, Duration::from_secs(2), |event| {
            matches!(event, QueueEvent::TaskDisconnected { .. })
        });
        assert_eq!(
            event,
            QueueEvent::TaskDisconnected {
                id: expected_id.clone()
            }
        );
        let summaries = wait_snapshot(&rx, Duration::from_secs(2), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Stopped && !tasks[0].disconnected
        });
        assert_eq!(summaries[0].pid, None);
        // 标脏后 500ms 去抖保存：文件状态应为已停止。
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let saved = load_saved_tasks(&dir);
            if saved.first().map(|task| task.state) == Some(TaskState::Stopped) {
                break;
            }
            if Instant::now() >= deadline {
                panic!("断开任务进程消失后未写盘");
            }
            thread::sleep(Duration::from_millis(20));
        }
        shutdown(&tx, &rx);
    }

    #[test]
    fn detach_saves_queue_with_restored_identity_and_keeps_process() {
        let dir = TempDir::new("detach-save");
        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(
            &dir,
            runner.clone(),
            0,
            Arc::new(TimeIdentityControl::new()),
        );
        add_command_task(&tx, "Detach保存", "sleep 30", true, true);
        wait_snapshot(&rx, Duration::from_secs(5), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Running
        });
        let pid = runner.pids()[0];
        // 等进程启动后的立即保存落盘。
        let deadline = Instant::now() + Duration::from_secs(2);
        while load_saved_tasks(&dir).is_empty() {
            if Instant::now() >= deadline {
                panic!("进程启动后未写盘");
            }
            thread::sleep(Duration::from_millis(20));
        }
        tx.send(QueueCommand::Detach).expect("发送 Detach");
        wait_finished(&rx);
        assert!(pid_alive(pid), "Detach 不得杀死子进程");
        let saved = load_saved_tasks(&dir);
        assert_eq!(saved.len(), 1, "Detach 前必须保存队列");
        assert_eq!(saved[0].name, "Detach保存");
        assert_eq!(
            saved[0].state,
            TaskState::Running,
            "保留运行中状态供下次恢复为断开"
        );
        let identity = saved[0]
            .saved_process
            .as_ref()
            .expect("必须保留恢复进程身份");
        assert_eq!(identity.pid, pid);
        assert!(
            identity.start_time_utc_ms.is_some(),
            "v3 必须保存进程启动时间（防 PID 复用）"
        );
        assert_eq!(identity.start_ticks, 0, "v3 不持久化 start_ticks");
        assert!(identity.boot_id.is_empty(), "v3 不持久化 boot_id");

        // 重启恢复矩阵(E2E)：同一数据目录第二次启动 → 按 PID 身份恢复为「断开」。
        let (tx2, rx2) = start_engine(
            &dir,
            Arc::new(ShRunner::default()),
            0,
            Arc::new(TimeIdentityControl::new()),
        );
        assert_eq!(
            wait_event(&rx2, Duration::from_secs(3), |event| {
                matches!(event, QueueEvent::Restored { .. })
            }),
            QueueEvent::Restored {
                tasks: 1,
                disconnected: 1
            }
        );
        let summaries = wait_snapshot(&rx2, Duration::from_secs(3), |tasks| {
            tasks.len() == 1 && tasks[0].disconnected && tasks[0].state == TaskState::Running
        });
        assert_eq!(summaries[0].pid, Some(pid), "重启后应恢复同一 PID 的断开态");
        tx2.send(QueueCommand::Stop(vec![summaries[0].id.clone()]))
            .expect("发送 Stop");
        wait_snapshot(&rx2, Duration::from_secs(5), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Stopped && !tasks[0].disconnected
        });
        shutdown(&tx2, &rx2);
        // 进程组已被第二次启动的 Stop 用 SIGTERM 终止；此处兜底清理。
        let _ = kill_command(pid, "KILL");
    }

    #[test]
    fn empty_queue_save_writes_empty_checkpoint_instead_of_delete() {
        let dir = TempDir::new("empty-queue-file");
        let (mut state, _rx, _runner) = fake_engine(&dir, 0);
        let task = auto_task(&dir, "A");
        let id = task.id.clone();
        state.tasks.push(task);
        state.mark_new_task_dirty(&id);
        state.save_deadline = Some(Instant::now() - Duration::from_millis(1));
        state.maybe_flush_queue_save();
        drive_writer(&mut state);
        assert_eq!(load_saved_tasks(&dir).len(), 1);

        state.tasks.clear();
        state.mark_removed_task(&id);
        state.save_deadline = Some(Instant::now() - Duration::from_millis(1));
        state.maybe_flush_queue_save();
        drive_writer(&mut state);
        let path = queue_file_path(&dir);
        let backup = queue_backup_path(&path);
        assert!(path.is_file(), "空队列不再删除队列文件");
        assert!(backup.is_file(), "空检查点必须双写备份");
        assert!(!fs::read(&path).expect("读主文件").is_empty());
        assert_eq!(
            fs::read(&path).expect("读主文件"),
            fs::read(&backup).expect("读备份"),
            "空检查点主备内容一致"
        );
        match load_journal(&path) {
            JournalLoad::Loaded(loaded) => {
                assert!(loaded.file.tasks.is_empty(), "空队列任务列表为空");
                assert!(!loaded.needs_repair);
            }
            other => panic!("空检查点应为有效 v3 快照：{other:?}"),
        }
    }

    #[test]
    fn wait_shutdown_saves_queue_file() {
        let dir = TempDir::new("wait-shutdown-save");
        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(
            &dir,
            runner.clone(),
            0,
            Arc::new(SystemProcessControl::new()),
        );
        add_command_task(&tx, "等待退出", "sleep 0.05", false, false);
        wait_snapshot(&rx, Duration::from_secs(3), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Pending
        });
        tx.send(QueueCommand::Shutdown {
            stop_running: false,
        })
        .expect("发送 Shutdown(wait)");
        wait_finished(&rx);
        let saved = load_saved_tasks(&dir);
        assert_eq!(saved.len(), 1, "等待模式退出前应保存队列");
        assert_eq!(saved[0].name, "等待退出");
        assert_eq!(saved[0].state, TaskState::Pending);
    }

    // ---------------- 身份硬化 / 自动开始转变 / 断开日志事件 ----------------

    #[test]
    fn zero_identity_disconnected_commands_do_not_signal() {
        let dir = TempDir::new("zero-identity-signal");
        let control = Arc::new(FakeControl::default());
        // 进程存在：旧实现（PID-only 回退）会发信号；新实现必须因身份不完整拒绝。
        control.set_identity(ProcessIdentity {
            pid: 9001,
            start_ticks: 42,
            boot_id: "test-boot".to_owned(),
        });
        let (mut state, rx, _runner) = fake_engine_with_control(&dir, 0, control.clone());
        let mut task = auto_task(&dir, "零身份");
        task.saved_process = Some(RestoredProcess {
            pid: 9001,
            start_ticks: 0,
            boot_id: String::new(),
            start_time_utc_ms: None,
            saved_output_kb: 0,
        });
        task.state = TaskState::Running;
        assert!(task.restore_disconnected());
        state.tasks = vec![task];

        state.control_disconnected_task(0, ProcessSignal::Stop);
        state.control_disconnected_task(0, ProcessSignal::Continue);
        state.stop_disconnected_task(0);
        assert!(
            control.signals().is_empty(),
            "身份未知（starttime/boot_id 缺失）时禁止发送任何信号"
        );
        let task = &state.tasks[0];
        assert_eq!(task.state, TaskState::Running, "被阻止的停止不得改状态");
        assert!(task.disconnected, "任务保持断开态，等待自然结束/用户移除");
        assert_eq!(task.process_id, Some(9001));
        let log_text = task
            .log
            .entries
            .iter()
            .map(|entry| entry.text.clone())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(log_text.contains("身份未知"), "日志：{log_text}");
        assert!(log_text.contains("已阻止发送信号"), "日志：{log_text}");
        // UI 事件：TaskLog 全量重建 + TaskUpdated（断开任务不在 running 泵中，必须显式推送）。
        let events: Vec<QueueEvent> = rx.try_iter().collect();
        assert!(
            events
                .iter()
                .any(|event| matches!(event, QueueEvent::TaskLog { reset: true, .. })),
            "必须发送 TaskLog 事件"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, QueueEvent::TaskUpdated(_))),
            "必须发送 TaskUpdated 事件"
        );
    }

    #[test]
    fn disconnected_pause_resume_stop_emit_3fui_logs_and_events() {
        let dir = TempDir::new("disconnected-logs");
        let control = Arc::new(FakeControl::default());
        control.set_identity(ProcessIdentity {
            pid: 9200,
            start_ticks: 77,
            boot_id: "test-boot".to_owned(),
        });
        let (mut state, rx, _runner) = fake_engine_with_control(&dir, 0, control.clone());
        state.config.stop_grace = Duration::from_millis(20);
        let mut task = restored_task_with_identity(9200, "断开日志", TaskState::Running);
        assert!(task.restore_disconnected());
        state.tasks = vec![task];

        state.control_disconnected_task(0, ProcessSignal::Stop);
        assert_eq!(state.tasks[0].state, TaskState::Paused);
        state.control_disconnected_task(0, ProcessSignal::Continue);
        assert_eq!(state.tasks[0].state, TaskState::Running);
        state.stop_disconnected_task(0);
        assert_eq!(state.tasks[0].state, TaskState::Stopped);
        assert!(!state.tasks[0].disconnected);
        assert_eq!(
            control.signals(),
            vec![
                (9200, "STOP"),
                (9200, "CONT"),
                (9200, "TERM"),
                (9200, "KILL")
            ]
        );
        let log_text = state.tasks[0]
            .log
            .entries
            .iter()
            .map(|entry| entry.text.clone())
            .collect::<Vec<_>>()
            .join("\n");
        // 3FUI `编码任务_v6.vb` 暂停/停止原文（恢复）+ 停止流程「正在停止任务」。
        for expected in [
            "[ffmpegfreeui-rs] 任务已暂停",
            "[ffmpegfreeui-rs] 任务已恢复",
            "[ffmpegfreeui-rs] 正在停止任务",
            "[ffmpegfreeui-rs] 任务已手动停止",
        ] {
            assert!(
                log_text.contains(expected),
                "缺少日志 {expected}：{log_text}"
            );
        }
        let events: Vec<QueueEvent> = rx.try_iter().collect();
        let task_log_events = events
            .iter()
            .filter(|event| matches!(event, QueueEvent::TaskLog { reset: true, .. }))
            .count();
        assert!(
            task_log_events >= 3,
            "暂停/恢复/停止都应推 TaskLog，实际 {task_log_events}"
        );
        assert!(
            events
                .iter()
                .any(|event| matches!(event, QueueEvent::TaskUpdated(_)))
        );
    }

    #[test]
    fn auto_start_setting_triggers_only_on_off_to_on() {
        let dir = TempDir::new("auto-start-transition");
        let (mut state, _rx, runner) = fake_engine(&dir, 0);
        state.tasks = vec![auto_task(&dir, "A")];
        state.auto_start_enabled = true;
        // true→true：设置重载不补满（3FUI 设置变更不触发；保留旧 app 行为仅限 false→true 转变）。
        state.apply_auto_start_setting(true);
        state.process_schedule_requests();
        assert_eq!(runner.spawn_count(), 0, "true→true 重载不得新增启动");
        assert_eq!(state.tasks[0].state, TaskState::Pending);
        // false→true：触发一次补满。
        state.apply_auto_start_setting(false);
        state.process_schedule_requests();
        assert_eq!(runner.spawn_count(), 0);
        state.apply_auto_start_setting(true);
        state.process_schedule_requests();
        assert_eq!(runner.spawn_count(), 1, "false→true 应触发一次补满");
        assert_eq!(state.tasks[0].state, TaskState::Running);
    }

    /// Issue #10（核心层事件契约）：默认 `progress_log_keep=0` 时进度行不入日志缓冲，
    /// 引擎仍必须通过 `TaskLog.latest_progress` 把最近一条完整原始进度行送给 UI；其后
    /// handler_name 普通日志不覆盖它，日志条目中也不得出现进度行。
    #[test]
    fn task_log_carries_latest_progress_when_progress_logs_disabled() {
        const ISSUE_PROGRESS: &str = "frame= 557 fps=542 q=97.0 size= 768KiB time=00:00:09.99 bitrate= 629.6kbits/s speed=9.72x elapsed=0:00:01.02";
        const HANDLER: &str = "handler_name    :SoundHandler";

        /// 行注入假子进程：由测试通过通道送入真实 FFmpeg 输出行；`exited` 置位后正常退出。
        struct LineChild {
            stdout_rx: Receiver<LineEvent>,
            stderr_rx: Receiver<LineEvent>,
            exited: Arc<AtomicBool>,
        }

        impl ChildHandle for LineChild {
            fn pid(&self) -> u32 {
                4242
            }
            fn stdout_lines(&self) -> &Receiver<LineEvent> {
                &self.stdout_rx
            }
            fn stderr_lines(&self) -> &Receiver<LineEvent> {
                &self.stderr_rx
            }
            fn try_wait(&mut self) -> Result<Option<ExitInfo>, ProcessError> {
                Ok(self
                    .exited
                    .load(Ordering::SeqCst)
                    .then(|| ExitInfo::from_code(Some(0))))
            }
            fn wait(&mut self) -> Result<ExitInfo, ProcessError> {
                Ok(ExitInfo::from_code(Some(0)))
            }
            fn suspend(&mut self) -> Result<(), ProcessError> {
                Ok(())
            }
            fn resume(&mut self) -> Result<(), ProcessError> {
                Ok(())
            }
            fn terminate_tree(&mut self, _grace: Duration) -> Result<(), ProcessError> {
                Ok(())
            }
        }

        struct LineRunner {
            stderr_tx: Mutex<Option<Sender<LineEvent>>>,
            exited: Arc<AtomicBool>,
        }

        impl ProcessRunner for LineRunner {
            fn spawn(&self, _spec: SpawnSpec) -> Result<Box<dyn ChildHandle>, ProcessError> {
                let (tx, rx) = unbounded();
                *self.stderr_tx.lock().expect("line tx 锁") = Some(tx);
                Ok(Box::new(LineChild {
                    stdout_rx: empty_lines(),
                    stderr_rx: rx,
                    exited: Arc::clone(&self.exited),
                }))
            }
        }

        let dir = TempDir::new("progress-event-disabled");
        let exited = Arc::new(AtomicBool::new(false));
        let runner = Arc::new(LineRunner {
            stderr_tx: Mutex::new(None),
            exited: Arc::clone(&exited),
        });
        let planner: Arc<dyn PlanProvider> = Arc::new(FixedPlanner);
        let config = EngineConfig::new(runner.clone(), planner, data(&dir))
            .with_tick(Duration::from_millis(5))
            .with_programs("fake-ffmpeg", "fake-ffprobe");
        assert_eq!(
            config.progress_log_keep, 0,
            "引擎默认关闭进度日志保留（Issue #10 失效条件）"
        );
        let (tx, rx) = QueueEngine::start(config);
        add_command_task(&tx, "进度事件", "ignored", true, true);
        let tasks = wait_snapshot(&rx, Duration::from_secs(5), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Running
        });
        assert_eq!(tasks.len(), 1);
        let stderr_tx = runner
            .stderr_tx
            .lock()
            .expect("line tx 锁")
            .take()
            .expect("spawn 应创建 stderr 通道");

        // 真实进度行：不入日志缓冲，但必须随 TaskLog 事件送达最近进度。
        stderr_tx
            .send(LineEvent::Line(ISSUE_PROGRESS.to_owned()))
            .expect("发送进度行");
        let event = wait_event(&rx, Duration::from_secs(5), |event| {
            matches!(
                event,
                QueueEvent::TaskLog {
                    latest_progress: Some(progress),
                    ..
                } if progress.text == ISSUE_PROGRESS
            )
        });
        let QueueEvent::TaskLog {
            entries,
            latest_progress,
            ..
        } = event
        else {
            unreachable!("谓词已限定 TaskLog");
        };
        let progress = latest_progress.expect("应携带最近进度");
        assert_eq!(progress.text, ISSUE_PROGRESS);
        assert_eq!(progress.stage, "命令行", "进度行所属阶段应为命令行的显示名");
        assert_eq!(progress.seq, 1);
        assert!(
            entries
                .iter()
                .all(|entry| entry.category != crate::queue::log::LogCategory::Progress),
            "progress_log_keep=0 时进度行不得进入日志条目：{entries:?}"
        );

        // 后续 handler_name 普通日志：进入日志条目，但不得覆盖最近进度。
        stderr_tx
            .send(LineEvent::Line(HANDLER.to_owned()))
            .expect("发送 handler_name 行");
        let event = wait_event(&rx, Duration::from_secs(5), |event| {
            matches!(
                event,
                QueueEvent::TaskLog { entries, .. }
                    if entries.iter().any(|entry| entry.text == HANDLER)
            )
        });
        let QueueEvent::TaskLog {
            entries,
            latest_progress,
            ..
        } = event
        else {
            unreachable!("谓词已限定 TaskLog");
        };
        assert!(
            entries.iter().any(|entry| entry.text == HANDLER),
            "handler_name 应作为普通日志送达：{entries:?}"
        );
        assert!(entries.iter().all(|entry| entry.text != ISSUE_PROGRESS));
        let progress = latest_progress.expect("事件仍应携带最近进度");
        assert_eq!(
            progress.text, ISSUE_PROGRESS,
            "后续 handler_name 不得覆盖最近进度"
        );

        drop(stderr_tx);
        exited.store(true, Ordering::SeqCst);
        shutdown(&tx, &rx);
    }

    #[test]
    fn task_name_obfuscation_matches_3fui_semantics() {
        // 默认：原样返回。
        assert_eq!(
            EngineState::apply_task_name_obfuscation("示例任务", TaskNameObfuscation::None),
            "示例任务"
        );
        // 喵化：长度不变、逐字符「喵」（3FUI `混淆字符_喵`；String.Length 按 UTF-16 code unit，
        // 因此 U+10348 代理对算 2 个「喵」）。
        assert_eq!(
            EngineState::apply_task_name_obfuscation("示例任务abc", TaskNameObfuscation::Neko),
            "喵喵喵喵喵喵喵"
        );
        assert_eq!(
            EngineState::apply_task_name_obfuscation("𐍈a", TaskNameObfuscation::Neko),
            "喵喵喵",
            "补充平面字符应按 UTF-16 code unit 计 2"
        );
        // 华强买瓜宇宙：结果必须来自 3FUI 台词表。
        let picked =
            EngineState::apply_task_name_obfuscation("任意名字", TaskNameObfuscation::Huaqiang);
        assert!(
            HUAQIANG_TEST_NAMES.contains(&picked.as_str()),
            "未命中 3FUI 台词表：{picked}"
        );

        // 入队回退：任务名空 → 输入文件名；输入为空 → 命令行任务。
        assert_eq!(
            EngineState::task_name_for_add("", Path::new("/videos/in.mkv"), "命令行任务"),
            "in.mkv"
        );
        assert_eq!(
            EngineState::task_name_for_add("", Path::new(""), "命令行任务"),
            "命令行任务"
        );
        assert_eq!(
            EngineState::task_name_for_add("自定义", Path::new("/videos/in.mkv"), "命令行任务"),
            "自定义"
        );
    }

    /// 与 [`QueueEngine::huaqiang_task_name`] 的 22 条台词逐字一致（测试独立抄一份防止漏项）。
    const HUAQIANG_TEST_NAMES: [&str; 22] = [
        "有一个人前来买瓜",
        "哥们，这瓜多少钱一斤啊",
        "两块钱一斤",
        "这瓜皮子是金子做的还是瓜粒子是金子做的",
        "你瞧瞧现在这哪有瓜啊",
        "这都是大棚的瓜",
        "你嫌贵我还嫌贵呢",
        "你这瓜保熟嘛",
        "我开水果摊的能卖你生瓜蛋子",
        "我问你这瓜保熟嘛",
        "你是故意找茬是不是",
        "你要不要吧",
        "这瓜要熟我肯定要啊",
        "那它要是不熟怎么办啊",
        "要是不熟，我自己吃了它，满意了吧",
        "十五斤三十块",
        "你这哪够十五斤呐，你这秤有问题啊",
        "你TM故意找茬是不是，你到底要不要",
        "吸铁石",
        "这瓜要生的你自己吞进去啊",
        "你TM劈我瓜是吧",
        "萨日朗~",
    ];

    #[test]
    fn engine_config_defaults_disable_affinity_and_obfuscation() {
        // EngineConfig::new 的默认值不得改变既有队列行为（空 affinity / 不混淆）。
        let config = EngineConfig::new(
            Arc::new(ShRunner::default()),
            Arc::new(FixedPlanner),
            data(&TempDir::new("engine-defaults-u4")),
        );
        assert!(config.affinity_cores.is_empty());
        assert_eq!(config.task_name_obfuscation, TaskNameObfuscation::None);
    }

    // ---------------- 帧服务器脚本清理（假 ffmpeg runner） ----------------

    /// 任务正常完成/失败/手动停止后，本任务生成的 avs 脚本必须被删除
    /// （3FUI `编码任务_v6.vb:541,922-928`）。
    #[test]
    fn frameserver_scripts_removed_after_completed_failed_and_stopped() {
        for (tag, script, expected_state) in [
            ("completed", "sleep 0.5; true", TaskState::Completed),
            ("failed", "sleep 0.5; exit 1", TaskState::Error),
            ("stopped", "sleep 30", TaskState::Stopped),
        ] {
            let dir = TempDir::new(&format!("frameserver-{tag}"));
            let template = write_avs_template(&dir);
            let input = dir.path().join("in.mp4");
            fs::write(&input, b"x").expect("写输入");
            let output = dir.path().join("out.mkv");
            let runner = Arc::new(ShRunner::default());
            let planner: Arc<dyn PlanProvider> = Arc::new(ShellPlanner::new(script));
            let (tx, rx) = start_engine_with_planner(
                &dir,
                runner.clone(),
                planner,
                0,
                Arc::new(SystemProcessControl::new()),
            );
            add_preset_task(
                &tx,
                "帧服务器清理",
                &input,
                &output,
                frameserver_preset(&template),
            );
            let tasks = wait_snapshot(&rx, Duration::from_secs(5), |tasks| {
                tasks.len() == 1 && tasks[0].state == TaskState::Running
            });
            // 任务开始即生成脚本（生成发生在 spawn 之前）。
            let script_path = wait_generated_avs(&dir, Duration::from_secs(2));
            assert!(script_path.is_file(), "任务运行期间脚本应存在");
            if expected_state == TaskState::Stopped {
                tx.send(QueueCommand::Stop(vec![tasks[0].id.clone()]))
                    .expect("发送 Stop");
            }
            wait_snapshot(&rx, Duration::from_secs(10), |tasks| {
                tasks.len() == 1 && tasks[0].state == expected_state
            });
            assert!(
                generated_avs_scripts(&dir).is_empty(),
                "{tag}：任务结束后不得残留帧服务器脚本"
            );
            shutdown(&tx, &rx);
            // Stop 已终止进程组；这里兜底清理残留 sleep。
            for pid in runner.pids() {
                let _ = kill_command(pid, "KILL");
            }
        }
    }

    /// 退出 Detach 时运行中任务的帧服务器脚本不得删除（保持 detach 语义）。
    #[test]
    fn detach_keeps_running_frameserver_scripts() {
        let dir = TempDir::new("frameserver-detach");
        let template = write_avs_template(&dir);
        let input = dir.path().join("in.mp4");
        fs::write(&input, b"x").expect("写输入");
        let output = dir.path().join("out.mkv");
        let runner = Arc::new(ShRunner::default());
        let planner: Arc<dyn PlanProvider> = Arc::new(ShellPlanner::new("sleep 30"));
        let (tx, rx) = start_engine_with_planner(
            &dir,
            runner.clone(),
            planner,
            0,
            Arc::new(SystemProcessControl::new()),
        );
        add_preset_task(
            &tx,
            "Detach脚本",
            &input,
            &output,
            frameserver_preset(&template),
        );
        wait_snapshot(&rx, Duration::from_secs(5), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Running
        });
        let script_path = wait_generated_avs(&dir, Duration::from_secs(2));
        tx.send(QueueCommand::Detach).expect("发送 Detach");
        wait_finished(&rx);
        assert!(
            script_path.exists(),
            "Detach 不得删除运行中任务正在使用的帧服务器脚本"
        );
        // 兜底杀掉仍运行的 sleep（ShChild 已 detach/泄漏，不影响本断言）。
        for pid in runner.pids() {
            let _ = kill_command(pid, "KILL");
        }
    }

    /// Detach 后下次恢复：进程已结束的任务按模板内容清理残留脚本；用户文件不受影响。
    #[test]
    fn restore_cleans_leftover_frameserver_scripts_for_stopped_process() {
        let dir = TempDir::new("frameserver-restore");
        let template = write_avs_template(&dir);
        let input = dir.path().join("in.mp4");
        fs::write(&input, b"x").expect("写输入");
        let output = dir.path().join("out.mkv");
        let task_id = TaskId::from_string("restore-script-task");

        // 模拟上次 Detach 留下的脚本：内容与模板渲染一致（本项目生成）。
        let script_path = dir.path().join(format!("in.{task_id}.avs"));
        let expected = crate::command::frameserver::render_script(
            "FFVideoSource(\"<FilePath>\")",
            &input.to_string_lossy(),
        );
        fs::write(&script_path, expected.as_bytes()).expect("写残留脚本");
        // 同目录的用户文件必须保留。
        let user_file = dir.path().join("user.avs");
        fs::write(&user_file, "用户脚本").expect("写用户文件");

        let mut task = Task::new_preset(input.clone(), frameserver_preset(&template));
        task.id = task_id;
        task.output = output;
        task.state = TaskState::Running;
        task.allow_auto_start = false;
        // 保存的进程身份不存在 → 恢复时判定「已停止」并清理脚本。
        task.saved_process = Some(RestoredProcess {
            pid: 999_999,
            start_ticks: 1,
            boot_id: "boot".to_owned(),
            start_time_utc_ms: None,
            saved_output_kb: 0,
        });
        let (tx, rx) = start_engine(
            &dir,
            Arc::new(ShRunner::default()),
            0,
            Arc::new(SystemProcessControl::new()),
        );
        tx.send(QueueCommand::RestoreTasks(vec![task]))
            .expect("发送 RestoreTasks");
        wait_event(&rx, Duration::from_secs(3), |event| {
            matches!(event, QueueEvent::Restored { .. })
        });
        wait_snapshot(&rx, Duration::from_secs(3), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Stopped
        });
        assert!(
            !script_path.exists(),
            "恢复时应清理进程已结束任务的残留帧服务器脚本"
        );
        assert!(user_file.exists(), "用户文件不得删除");
        shutdown(&tx, &rx);
    }

    /// passlog 决策：3FUI 不清理二压 passlog，本项目同样不登记清理（不静默误删）。
    #[test]
    fn second_pass_passlog_is_intentionally_not_cleaned() {
        let dir = TempDir::new("frameserver-passlog");
        let input = dir.path().join("in.mp4");
        fs::write(&input, b"x").expect("写输入");
        let output = dir.path().join("out.mkv");
        let passlog = dir.path().join("ffmpegfreeui-rs-passlog-in-ab12cd0.log");
        let mbtree = dir
            .path()
            .join("ffmpegfreeui-rs-passlog-in-ab12cd0.log.mbtree");
        fs::write(&passlog, b"0").expect("写 passlog");
        fs::write(&mbtree, b"m").expect("写 mbtree");
        let planner: Arc<dyn PlanProvider> = Arc::new(ShellPlanner::new("true"));
        let (tx, rx) = start_engine_with_planner(
            &dir,
            Arc::new(ShRunner::default()),
            planner,
            0,
            Arc::new(SystemProcessControl::new()),
        );
        add_preset_task(&tx, "passlog保留", &input, &output, PresetV6::default());
        wait_snapshot(&rx, Duration::from_secs(10), |tasks| {
            tasks.len() == 1 && tasks[0].state == TaskState::Completed
        });
        assert!(
            passlog.exists() && mbtree.exists(),
            "3FUI 不清理二压 passlog，本项目不得静默误删"
        );
        shutdown(&tx, &rx);
    }

    // ---------------- 帧服务器清理边界加固 ----------------

    /// `TempCleanup` 对 files/prefixes/dirs 去重（计划端口与启动登记会重复登记脚本）。
    #[test]
    fn temp_cleanup_deduplicates_files_prefixes_and_dirs() {
        let dir = TempDir::new("cleanup-dedupe");
        let file = dir.path().join("a.log");
        fs::write(&file, b"a").expect("写文件");
        let prefix = dir.path().join("pass-");
        fs::write(dir.path().join("pass-0.log"), b"0").expect("写前缀文件0");
        fs::write(dir.path().join("pass-1.log"), b"1").expect("写前缀文件1");
        let nested = dir.path().join("nested");
        fs::create_dir_all(&nested).expect("建目录");
        fs::write(nested.join("x"), b"x").expect("写目录内文件");

        let mut cleanup = TempCleanup::new();
        for _ in 0..3 {
            cleanup.register_file(&file);
            cleanup.register_prefix(&prefix);
            cleanup.register_dir(&nested);
        }
        assert_eq!(cleanup.files, vec![file.clone()], "文件登记应去重");
        assert_eq!(cleanup.prefixes, vec![prefix.clone()], "前缀登记应去重");
        assert_eq!(cleanup.dirs, vec![nested.clone()], "目录登记应去重");

        let removed = cleanup.cleanup();
        assert_eq!(removed, 4, "应删除 1 文件 + 1 目录 + 2 前缀文件");
        assert!(!file.exists() && !nested.exists());
        assert!(!dir.path().join("pass-0.log").exists());
        assert!(!dir.path().join("pass-1.log").exists());
        assert_eq!(cleanup.cleanup(), 0, "清理应幂等");
    }

    /// 移除任务时清理其残留帧服务器脚本（3FUI `释放资源`）；
    /// 内容不同的用户文件必须保留（只删本项目生成的内容）。
    #[test]
    fn remove_task_cleans_frameserver_scripts() {
        let dir = TempDir::new("remove-scripts");
        let template = write_avs_template(&dir);
        let input = dir.path().join("in.mp4");
        fs::write(&input, b"x").expect("写输入");
        let output = dir.path().join("out.mkv");
        let (tx, rx) = start_engine(
            &dir,
            Arc::new(ShRunner::default()),
            0,
            Arc::new(SystemProcessControl::new()),
        );

        // 任务1：残留脚本内容与模板渲染一致（本项目生成）→ 移除时删除。
        add_preset_task_no_auto(
            &tx,
            "可清理脚本",
            &input,
            &output,
            frameserver_preset(&template),
        );
        let tasks = wait_snapshot(&rx, Duration::from_secs(3), |tasks| tasks.len() == 1);
        let first_id = tasks[0].id.clone();
        let first_script = dir.path().join(format!("in.{first_id}.avs"));
        let rendered = crate::command::frameserver::render_script(
            "FFVideoSource(\"<FilePath>\")",
            &input.to_string_lossy(),
        );
        fs::write(&first_script, rendered.as_bytes()).expect("写残留脚本");

        // 任务2：派生路径上放用户文件（内容不同）→ 移除时不得删除。
        add_preset_task_no_auto(
            &tx,
            "用户文件任务",
            &input,
            &output,
            frameserver_preset(&template),
        );
        let tasks = wait_snapshot(&rx, Duration::from_secs(3), |tasks| tasks.len() == 2);
        let second_id = task_id(&tasks, "用户文件任务");
        let user_file = dir.path().join(format!("in.{second_id}.avs"));
        fs::write(&user_file, "用户自己的脚本").expect("写用户文件");

        tx.send(QueueCommand::Remove(vec![first_id, second_id]))
            .expect("发送 Remove");
        wait_snapshot(&rx, Duration::from_secs(3), |tasks| tasks.is_empty());
        assert!(!first_script.exists(), "移除任务应删除本项目生成的脚本");
        assert!(user_file.exists(), "内容不同的用户文件不得删除");
        shutdown(&tx, &rx);
    }

    /// 构造「断开任务 + 已存在的帧服务器脚本」（脚本内容按模板渲染，可被清理函数识别）。
    fn disconnected_task_with_leftover_script(
        dir: &TempDir,
        template: &Path,
        id: &TaskId,
        pid: u32,
        start_ticks: u64,
    ) -> (Task, PathBuf) {
        let input = dir.path().join("in.mp4");
        fs::write(&input, b"x").expect("写输入");
        let mut task = Task::new_preset(input.clone(), frameserver_preset(template));
        task.id = id.clone();
        task.name = "断开脚本".to_owned();
        task.output = dir.path().join("out.mkv");
        task.state = TaskState::Running;
        task.allow_auto_start = false;
        task.saved_process = Some(RestoredProcess {
            pid,
            start_ticks,
            boot_id: "test-boot".to_owned(),
            start_time_utc_ms: None,
            saved_output_kb: 0,
        });
        assert!(task.restore_disconnected());
        let script = dir.path().join(format!("in.{id}.avs"));
        let rendered = crate::command::frameserver::render_script(
            "FFVideoSource(\"<FilePath>\")",
            &input.to_string_lossy(),
        );
        fs::write(&script, rendered.as_bytes()).expect("写残留脚本");
        (task, script)
    }

    /// 断开任务停止成功后清理脚本（进程身份校验 + 信号端口用 FakeControl，无需真实进程）。
    #[test]
    fn stop_disconnected_task_cleans_scripts_after_process_stops() {
        let dir = TempDir::new("stop-disconnected-ok");
        let template = write_avs_template(&dir);
        let control = Arc::new(FakeControl::default());
        control.set_identity(ProcessIdentity {
            pid: 9101,
            start_ticks: 11,
            boot_id: "test-boot".to_owned(),
        });
        let (mut state, _rx, _runner) = fake_engine_with_control(&dir, 0, control.clone());
        state.config.stop_grace = Duration::from_millis(20);
        let id = TaskId::from_string("stop-ok-task");
        let (task, script) = disconnected_task_with_leftover_script(&dir, &template, &id, 9101, 11);
        state.tasks = vec![task];

        state.stop_task(&id);
        assert!(!state.tasks[0].disconnected, "进程结束后应置已停止");
        assert_eq!(state.tasks[0].state, TaskState::Stopped);
        assert!(!script.exists(), "进程已结束的任务停止后应清理帧服务器脚本");
    }

    /// 终止返回错误且进程身份仍匹配（进程仍在运行）时保持断开态、
    /// 不清理帧服务器脚本，记录日志等待下次停止/自然结束。
    #[test]
    fn stop_disconnected_keeps_scripts_when_termination_fails_and_process_still_matches() {
        let dir = TempDir::new("stop-disconnected-fail");
        let template = write_avs_template(&dir);
        let control = Arc::new(FakeControl::default());
        control.set_identity(ProcessIdentity {
            pid: 9102,
            start_ticks: 22,
            boot_id: "test-boot".to_owned(),
        });
        control.set_fail_signals(true);
        let (mut state, _rx, _runner) = fake_engine_with_control(&dir, 0, control.clone());
        state.config.stop_grace = Duration::from_millis(20);
        let id = TaskId::from_string("stop-fail-task");
        let (task, script) = disconnected_task_with_leftover_script(&dir, &template, &id, 9102, 22);
        state.tasks = vec![task];

        state.stop_task(&id);
        assert!(
            state.tasks[0].disconnected,
            "终止失败且进程仍在运行时必须保持断开态"
        );
        assert_eq!(state.tasks[0].state, TaskState::Running);
        assert!(script.exists(), "不得删除运行中进程正在使用的帧服务器脚本");
        let log_text = state.tasks[0]
            .log
            .entries
            .iter()
            .map(|entry| entry.text.clone())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            log_text.contains("保留帧服务器脚本"),
            "应记录保留脚本日志：{log_text}"
        );
        assert!(
            control
                .signals()
                .iter()
                .any(|(_, signal)| *signal == "KILL"),
            "必须尝试 SIGKILL 后才能判失败"
        );
    }

    #[test]
    fn task_failure_is_transient_and_maps_to_summary() {
        let dir = TempDir::new("task-failure");
        let config = EngineConfig::new(
            Arc::new(ShRunner::default()),
            Arc::new(FixedPlanner),
            data(&dir),
        );
        let snapshot = Arc::new(PresetV6::default());
        let mut task = Task::new_preset("/videos/失败.mp4", Arc::clone(&snapshot));
        let failure = crate::queue::TaskFailureSummary::StageExit {
            exit_code: Some(1),
            advice: "检查参数".to_owned(),
            key_log: Some("Error while decoding".to_owned()),
            stage_display: "编码".to_owned(),
            is_probe: false,
        };
        task.failure = Some(failure.clone());

        let summary = TaskSummary::from_task(&task, &config);
        assert_eq!(summary.failure, Some(failure.clone()));
        assert!(
            Arc::ptr_eq(summary.preset.as_ref().expect("摘要应保留预设"), &snapshot),
            "TaskSummary 必须共享任务预设 Arc"
        );

        let task_snapshot = crate::queue::persistence::TaskSnapshot::from_task(&task);
        assert!(
            Arc::ptr_eq(
                task_snapshot.preset.as_ref().expect("快照应保留预设"),
                &snapshot
            ),
            "TaskSnapshot 必须共享任务预设 Arc"
        );
        let json = serde_json::to_string(&task_snapshot).expect("序列化快照");
        assert!(!json.contains("failure"), "failure 不得进入持久化快照");
        assert!(!json.contains("检查参数"), "建议文案不得进入持久化快照");
        assert!(!json.contains("Error while decoding"), "关键日志不得持久化");
        assert_eq!(
            task_snapshot.to_task().failure,
            None,
            "恢复后的任务没有瞬态失败信息"
        );

        // 开始执行与重置都会清空瞬态 failure。
        task.failure = Some(failure.clone());
        let token = task.begin_execution();
        assert!(token.is_valid());
        assert_eq!(task.failure, None, "开始执行应清空 failure");
        assert!(task.mark_failed());
        assert!(task.finish_execution(token));
        task.failure = Some(failure.clone());
        task.reset(false);
        assert_eq!(task.failure, None, "重置应清空 failure");
    }

    #[test]
    fn record_process_identity_stores_start_time_utc_ms() {
        let dir = TempDir::new("record-start-utc");
        let control = Arc::new(FakeControl::default());
        control.set_identity(ProcessIdentity {
            pid: 9201,
            start_ticks: 51,
            boot_id: "test-boot".to_owned(),
        });
        control.set_start_utc_ms(9201, 1_700_000_000_123);
        let (mut state, _rx, _runner) = fake_engine_with_control(&dir, 0, control);
        state.tasks = vec![auto_task(&dir, "启动时间")];

        state.record_process_identity(0, 9201);
        let saved = state.tasks[0]
            .saved_process
            .as_ref()
            .expect("应保存进程身份");
        assert_eq!(saved.pid, 9201);
        assert_eq!(saved.start_time_utc_ms, Some(1_700_000_000_123));
    }

    // ---------------- 引擎按功能解析：程序路径 ----------------

    /// 没有工作目录配置：`SpawnSpec.cwd` 必须是 `None`（继承应用当前目录）。
    #[test]
    fn spawn_cwd_is_none() {
        let dir = TempDir::new("spawn-cwd-none");
        let (mut state, _rx, runner) = fake_engine(&dir, 0);
        state.tasks.push(auto_task(&dir, "A"));
        let id = state.tasks[0].id.clone();
        state.handle_command(QueueCommand::Start(vec![id]));
        assert_eq!(runner.spawn_count(), 1, "任务应启动一个阶段");
        assert_eq!(
            runner.spawned_cwds(),
            vec![None],
            "引擎不得再设置子进程工作目录（cwd 必须为 None）"
        );
    }

    /// 帧服务器模板基准：可执行文件所在目录 → 当前目录 → `.`。
    #[test]
    fn frame_server_base_falls_back_from_exe_dir() {
        assert_eq!(
            frame_server_template_base_dir_from(
                Some(Path::new("/opt/ffmpegfreeui/bin/ffmpegfreeui-rs")),
                Some(Path::new("/work")),
            ),
            PathBuf::from("/opt/ffmpegfreeui/bin"),
            "可执行文件目录存在时优先使用"
        );
        assert_eq!(
            frame_server_template_base_dir_from(None, Some(Path::new("/work"))),
            PathBuf::from("/work"),
            "exe 目录不可用时回退当前目录"
        );
        assert_eq!(
            frame_server_template_base_dir_from(
                Some(Path::new("ffmpegfreeui-rs")),
                Some(Path::new("/work")),
            ),
            PathBuf::from("/work"),
            "相对 exe 名没有父目录时回退当前目录"
        );
        assert_eq!(
            frame_server_template_base_dir_from(None, None),
            PathBuf::from("."),
            "exe 目录与当前目录都不可用时回退 `.`"
        );
        // 生产入口不再接受/读取任何工作目录设置。
        let actual = frame_server_template_base_dir();
        let expected = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf))
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        assert_eq!(actual, expected);
    }

    /// `EngineConfig` 用 `FeatureProgramsTable` 取代单一路径/显示名/工作目录字段。
    #[test]
    fn engine_config_uses_feature_programs_table() {
        let dir = TempDir::new("config-feature-table");
        let runner: Arc<dyn ProcessRunner> = Arc::new(FakeRunner::default());
        let planner: Arc<dyn PlanProvider> = Arc::new(FixedPlanner);
        let config = EngineConfig::new(runner.clone(), planner.clone(), data(&dir));
        assert_eq!(
            config.feature_programs,
            FeatureProgramsTable::all_same("ffmpeg", "ffprobe"),
            "默认表为所有功能同一对裸组件名"
        );

        let config = EngineConfig::new(runner.clone(), planner.clone(), data(&dir))
            .with_programs("/opt/all/ffmpeg", "/opt/all/ffprobe");
        for feature in ALL_FFMPEG_FEATURES {
            let programs = config.feature_programs.get(feature);
            assert_eq!(programs.ffmpeg, PathBuf::from("/opt/all/ffmpeg"));
            assert_eq!(programs.ffprobe, PathBuf::from("/opt/all/ffprobe"));
        }

        let mut table = FeatureProgramsTable::all_same("/opt/base/ffmpeg", "/opt/base/ffprobe");
        table.set(
            FfmpegFeature::Quality,
            FeaturePrograms {
                ffmpeg: PathBuf::from("/opt/quality/ffmpeg"),
                ffprobe: PathBuf::from("/opt/quality/ffprobe"),
            },
        );
        let config = EngineConfig::new(runner.clone(), planner.clone(), data(&dir))
            .with_feature_programs(table.clone());
        assert_eq!(config.feature_programs, table);

        let config = EngineConfig::new(runner, planner, data(&dir))
            .with_programs("/opt/all/ffmpeg", "/opt/all/ffprobe")
            .with_feature_programs_for(FfmpegFeature::Mux, "/opt/mux/ffmpeg", "/opt/mux/ffprobe");
        assert_eq!(
            config.feature_programs.get(FfmpegFeature::Mux).ffmpeg,
            PathBuf::from("/opt/mux/ffmpeg")
        );
        assert_eq!(
            config.feature_programs.get(FfmpegFeature::Mux).ffprobe,
            PathBuf::from("/opt/mux/ffprobe")
        );
        assert_eq!(
            config
                .feature_programs
                .get(FfmpegFeature::PrimaryEncode)
                .ffmpeg,
            PathBuf::from("/opt/all/ffmpeg"),
            "仅更新指定功能，其它功能保持原值"
        );
    }

    /// 命令行任务默认主要编码任务；显式功能则使用该功能的路径。
    #[test]
    fn command_line_task_defaults_to_primary() {
        let mut task = Task::new_command_line("命令行", vec!["-version".to_owned()]);
        assert_eq!(
            task.ffmpeg_feature,
            FfmpegFeature::PrimaryEncode,
            "新建命令行任务默认主要编码任务"
        );
        // 旧式 QueueWiring 入口（不带功能）由 app 层测试；引擎侧验证主功能路径映射。
        task.ffmpeg_feature = FfmpegFeature::PrimaryEncode;
        let dir = TempDir::new("command-line-primary");
        let runner = Arc::new(FakeRunner::default());
        let planner: Arc<dyn PlanProvider> = Arc::new(FixedPlanner);
        let table = FeatureProgramsTable::all_same("/opt/primary/ffmpeg", "/opt/primary/ffprobe");
        let config = EngineConfig::new(runner.clone(), planner, data(&dir))
            .with_tick(Duration::from_millis(5))
            .with_feature_programs(table);
        let (tx, _rx) = unbounded();
        let mut state = EngineState::new(config, tx);
        state.tasks.push(task);
        let id = state.tasks[0].id.clone();
        state.handle_command(QueueCommand::Start(vec![id]));
        assert_eq!(
            runner.spawned_programs(),
            vec![PathBuf::from("/opt/primary/ffmpeg")],
            "命令行任务按主要编码任务的 ffmpeg 启动"
        );

        // 显式功能（工具入队）：用该功能自己的 ffmpeg。
        let runner = Arc::new(FakeRunner::default());
        let planner: Arc<dyn PlanProvider> = Arc::new(FixedPlanner);
        let mut table =
            FeatureProgramsTable::all_same("/opt/primary/ffmpeg", "/opt/primary/ffprobe");
        table.set(
            FfmpegFeature::Mux,
            FeaturePrograms {
                ffmpeg: PathBuf::from("/opt/mux/ffmpeg"),
                ffprobe: PathBuf::from("/opt/mux/ffprobe"),
            },
        );
        let config = EngineConfig::new(runner.clone(), planner, data(&dir))
            .with_tick(Duration::from_millis(5))
            .with_feature_programs(table);
        let (tx, _rx) = unbounded();
        let mut state = EngineState::new(config, tx);
        let mut task = Task::new_command_line("混流", vec!["-version".to_owned()]);
        task.ffmpeg_feature = FfmpegFeature::Mux;
        state.tasks.push(task);
        let id = state.tasks[0].id.clone();
        state.handle_command(QueueCommand::Start(vec![id]));
        assert_eq!(
            runner.spawned_programs(),
            vec![PathBuf::from("/opt/mux/ffmpeg")],
            "显式功能的任务使用该功能的 ffmpeg"
        );
    }

    /// 任务开始时按 `task.ffmpeg_feature` 解析一次；ffprobe 成功后重建步骤 & 第二遍仍沿用快照，
    /// 期间设置重载不影响运行中任务；新任务使用新表。
    #[test]
    fn task_start_resolves_feature_paths_once_for_probe_and_second_pass() {
        struct SnapshotPlanner;

        impl PlanProvider for SnapshotPlanner {
            fn plan(
                &self,
                _preset: &PresetV6,
                _input: &Path,
                _output: &Path,
                _media_duration_seconds: Option<f64>,
            ) -> CommandPlan {
                unreachable!("引擎必须调用带功能的计划方法")
            }

            fn plan_with_scripts_for(
                &self,
                _feature: FfmpegFeature,
                _preset: &PresetV6,
                _input: &Path,
                _output: &Path,
                _media_duration_seconds: Option<f64>,
                _script_suffix: &str,
            ) -> CommandPlan {
                // 探针阶段 argv 留空 → 引擎调用 probe_duration_for 并按任务快照填 ffprobe；
                // 编码阶段 program 留空 → 引擎按任务快照填 ffmpeg。
                let probe = GeneratedStage::new(CommandStage::ProbeDuration, "probe");
                let mut encode = GeneratedStage::new(CommandStage::NormalSingle, "encode");
                encode.argv = vec!["encode".to_owned()];
                CommandPlan::new(vec![probe, encode])
            }

            fn probe_duration(&self, _input: &Path) -> GeneratedStage {
                unreachable!("引擎必须调用带功能的计划方法")
            }

            fn probe_duration_for(&self, _feature: FfmpegFeature, _input: &Path) -> GeneratedStage {
                let mut stage = GeneratedStage::new(CommandStage::ProbeDuration, "probe");
                stage.argv = vec!["probe-output".to_owned()];
                stage
            }
        }

        /// 探针子进程立即输出 `5.0` 并退出；编码子进程保持运行（不产生真实进程）。
        struct SnapshotChild {
            stdout_rx: Receiver<LineEvent>,
            stderr_rx: Receiver<LineEvent>,
            exited: bool,
        }

        impl ChildHandle for SnapshotChild {
            fn pid(&self) -> u32 {
                5150
            }
            fn stdout_lines(&self) -> &Receiver<LineEvent> {
                &self.stdout_rx
            }
            fn stderr_lines(&self) -> &Receiver<LineEvent> {
                &self.stderr_rx
            }
            fn try_wait(&mut self) -> Result<Option<ExitInfo>, ProcessError> {
                Ok(self.exited.then(|| ExitInfo::from_code(Some(0))))
            }
            fn wait(&mut self) -> Result<ExitInfo, ProcessError> {
                Ok(ExitInfo::from_code(Some(0)))
            }
            fn suspend(&mut self) -> Result<(), ProcessError> {
                Ok(())
            }
            fn resume(&mut self) -> Result<(), ProcessError> {
                Ok(())
            }
            fn terminate_tree(&mut self, _grace: Duration) -> Result<(), ProcessError> {
                Ok(())
            }
        }

        #[derive(Default)]
        struct SnapshotRunner {
            programs: Mutex<Vec<PathBuf>>,
        }

        impl ProcessRunner for SnapshotRunner {
            fn spawn(&self, spec: SpawnSpec) -> Result<Box<dyn ChildHandle>, ProcessError> {
                self.programs
                    .lock()
                    .expect("program 锁")
                    .push(spec.program.clone());
                let is_probe = spec.argv.iter().any(|arg| arg == "probe-output");
                let (stdout_tx, stdout_rx) = unbounded();
                if is_probe {
                    stdout_tx
                        .send(LineEvent::Line("5.0".to_owned()))
                        .expect("发送探针输出");
                }
                drop(stdout_tx);
                Ok(Box::new(SnapshotChild {
                    stdout_rx,
                    stderr_rx: empty_lines(),
                    exited: is_probe,
                }))
            }
        }

        let dir = TempDir::new("feature-snapshot");
        let input = dir.path().join("in.mp4");
        fs::write(&input, b"x").expect("写输入");
        let runner = Arc::new(SnapshotRunner::default());
        let planner: Arc<dyn PlanProvider> = Arc::new(SnapshotPlanner);
        let old_ffmpeg = PathBuf::from("/opt/old/ffmpeg");
        let old_ffprobe = PathBuf::from("/opt/old/ffprobe");
        let mut table = FeatureProgramsTable::all_same("/opt/other/ffmpeg", "/opt/other/ffprobe");
        table.set(
            FfmpegFeature::Concat,
            FeaturePrograms {
                ffmpeg: old_ffmpeg.clone(),
                ffprobe: old_ffprobe.clone(),
            },
        );
        let mut config = EngineConfig::new(runner.clone(), planner, data(&dir))
            .with_tick(Duration::from_millis(5))
            .with_feature_programs(table)
            .with_concurrency_setting(0);
        config.auto_start = false;
        let (tx, _rx) = unbounded();
        let mut state = EngineState::new(config, tx);
        let mut task = Task::new_preset(&input, PresetV6::default());
        task.name = "快照任务".to_owned();
        task.output = dir.path().join("out.mkv");
        task.ffmpeg_feature = FfmpegFeature::Concat;
        task.media_duration = None;
        task.allow_auto_start = false;
        let id = task.id.clone();
        state.tasks.push(task);

        state.handle_command(QueueCommand::Start(vec![id]));
        assert_eq!(
            runner.programs.lock().expect("program 锁").clone(),
            vec![old_ffprobe.clone()],
            "探针使用任务开始时该功能的 ffprobe"
        );
        // 探针运行期间设置重载为新表（Concat 改为 /opt/new/*）。
        let mut new_table =
            FeatureProgramsTable::all_same("/opt/new-other/ffmpeg", "/opt/new-other/ffprobe");
        new_table.set(
            FfmpegFeature::Concat,
            FeaturePrograms {
                ffmpeg: PathBuf::from("/opt/new/ffmpeg"),
                ffprobe: PathBuf::from("/opt/new/ffprobe"),
            },
        );
        state.handle_command(QueueCommand::ReloadSettings(Box::new(RuntimeSettings {
            concurrency_setting: 0,
            auto_start: false,
            log_keep: 0,
            progress_log_keep: 0,
            failed_output_delete: FailedOutputDelete::DoNothing,
            feature_programs: new_table,
            affinity_cores: Vec::new(),
            task_name_obfuscation: TaskNameObfuscation::None,
        })));

        let deadline = Instant::now() + Duration::from_secs(5);
        while runner.programs.lock().expect("program 锁").len() < 2 {
            state.pump_tasks();
            if Instant::now() >= deadline {
                let log: Vec<&str> = state.tasks[0]
                    .log
                    .entries
                    .iter()
                    .map(|entry| entry.text.as_str())
                    .collect();
                panic!("探针后未重建/启动编码阶段；日志：{log:?}");
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(
            runner.programs.lock().expect("program 锁").clone(),
            vec![old_ffprobe, old_ffmpeg],
            "探针成功后重建步骤与后续阶段必须沿用任务开始时的路径快照（不受重载影响）"
        );
        assert_eq!(state.tasks[0].media_duration, Some(5.0), "探针时长应已解析");
        // 新任务使用重载后的新表。
        let mut new_task = Task::new_preset(&input, PresetV6::default());
        new_task.name = "新任务".to_owned();
        new_task.output = dir.path().join("out2.mkv");
        new_task.ffmpeg_feature = FfmpegFeature::Concat;
        new_task.allow_auto_start = false;
        let new_id = new_task.id.clone();
        state.tasks.push(new_task);
        state.handle_command(QueueCommand::Start(vec![new_id]));
        let programs = runner.programs.lock().expect("program 锁").clone();
        assert_eq!(
            programs.last(),
            Some(&PathBuf::from("/opt/new/ffprobe")),
            "新任务使用重载后的功能表"
        );
    }

    /// 旧 `EngineConfig`/`RuntimeSettings` 单一路径与 `work_dir` 字段/构造器不得残留。
    #[test]
    fn work_dir_removed_from_engine_config() {
        let source = include_str!(concat!(env!("CARGO_MANIFEST_DIR"), "/src/queue/engine.rs"));
        for needle in [
            ["pub ", "work_dir", ":"].concat(),
            ["fn with_", "work_dir"].concat(),
            ["self.config.", "work_dir"].concat(),
            ["pub ffmpeg", ":"].concat(),
            ["pub ffprobe", ":"].concat(),
            ["pub ffmpeg_", "display", ":"].concat(),
            ["pub ffprobe_", "display", ":"].concat(),
            ["config.", "ffmpeg", ".clone()"].concat(),
            ["config.", "ffprobe", ".clone()"].concat(),
        ] {
            assert!(
                !source.contains(&needle),
                "EngineConfig/RuntimeSettings 旧字段或构造器仍存在：{needle}"
            );
        }
        // 帧服务器基准入口不再接收工作目录参数。
        assert!(!source.contains(&["fn frame_server_template_base_dir(", "work_dir"].concat()));
    }

    // ---------------- 共享预设批量、一次发布、一次自动调度 ----------------

    fn batch_specs(paths: &[&str]) -> Vec<BatchPresetSpec> {
        paths
            .iter()
            .map(|input| BatchPresetSpec {
                input: PathBuf::from(input),
            })
            .collect()
    }

    #[test]
    fn batch_add_one_command_one_snapshot_one_schedule() {
        let dir = TempDir::new("batch-one-publish");
        let (mut state, rx, _runner) = fake_engine(&dir, 0);
        let preset = Arc::new(PresetV6::default());
        state.handle_command(QueueCommand::AddPresetBatch {
            specs: batch_specs(&["/videos/a.mp4", "/videos/b.mkv", "/videos/c.mp4"]),
            preset: Arc::clone(&preset),
            allow_auto_start: true,
            request_id: 11,
        });
        assert_eq!(state.tasks.len(), 3, "一次命令创建全部批量任务");
        for task in &state.tasks {
            assert!(
                task.preset
                    .as_ref()
                    .is_some_and(|snapshot| Arc::ptr_eq(snapshot, &preset)),
                "同批任务必须共享同一预设 Arc"
            );
            assert!(task.output.as_os_str().is_empty());
            assert!(!task.output_auto_named);
            assert!(task.schedule_after_completion);
            assert!(task.allow_auto_start);
        }
        assert_eq!(
            state.schedule_requests.len(),
            1,
            "一次批量只请求一次自动调度"
        );
        assert_eq!(state.schedule_requests.front().copied(), Some(0));
        state.flush_events();
        let events: Vec<QueueEvent> = rx.try_iter().collect();
        let snapshots: Vec<&Vec<TaskSummary>> = events
            .iter()
            .filter_map(|event| match event {
                QueueEvent::Snapshot(tasks) => Some(tasks),
                _ => None,
            })
            .collect();
        assert_eq!(
            snapshots.len(),
            1,
            "一次批量命令只发布一次 Snapshot：{events:?}"
        );
        assert_eq!(snapshots[0].len(), 3);
        assert_eq!(
            snapshots[0]
                .iter()
                .filter(|summary| summary
                    .preset
                    .as_ref()
                    .is_some_and(|snapshot| Arc::ptr_eq(snapshot, &preset)))
                .count(),
            3
        );
        // 空批：不建任务、不发布快照、不追加自动调度。
        let before = state.tasks.len();
        state.handle_command(QueueCommand::AddPresetBatch {
            specs: Vec::new(),
            preset,
            allow_auto_start: true,
            request_id: 12,
        });
        assert_eq!(state.tasks.len(), before, "空批不创建任务");
        assert_eq!(state.schedule_requests.len(), 1, "空批不追加调度请求");
        state.flush_events();
        assert!(
            rx.try_iter()
                .all(|event| !matches!(event, QueueEvent::Snapshot(_))),
            "空批不得发布快照"
        );
    }

    #[test]
    fn batch_order_names_and_auto_start() {
        let dir = TempDir::new("batch-order-names");
        let (mut state, _rx, _runner) = fake_engine(&dir, 0);
        let preset = Arc::new(PresetV6::default());
        state.handle_command(QueueCommand::AddPresetBatch {
            specs: batch_specs(&["/videos/first.mp4", "/videos/second.mkv"]),
            preset: Arc::clone(&preset),
            allow_auto_start: true,
            request_id: 1,
        });
        let names: Vec<&str> = state.tasks.iter().map(|task| task.name.as_str()).collect();
        assert_eq!(
            names,
            vec!["first.mp4", "second.mkv"],
            "名称取输入文件名且保持顺序"
        );
        // 名称混淆按引擎配置套用（与单条添加一致）。
        state.config.task_name_obfuscation = TaskNameObfuscation::Neko;
        state.schedule_requests.clear();
        state.handle_command(QueueCommand::AddPresetBatch {
            specs: batch_specs(&["/videos/abc.mp4"]),
            preset: Arc::clone(&preset),
            allow_auto_start: true,
            request_id: 2,
        });
        assert_eq!(
            state.tasks[2].name,
            "喵".repeat("abc.mp4".encode_utf16().count()),
            "批量入队套用名称混淆"
        );
        // 全局自动开始关闭时，批量任务不允许自动开始且不请求调度。
        state.auto_start_enabled = false;
        state.schedule_requests.clear();
        state.handle_command(QueueCommand::AddPresetBatch {
            specs: batch_specs(&["/videos/noauto.mp4"]),
            preset,
            allow_auto_start: true,
            request_id: 3,
        });
        assert!(!state.tasks[3].allow_auto_start);
        assert!(state.schedule_requests.is_empty(), "全局关闭时不请求调度");
        // 命令传入 allow_auto_start=false：任务允许字段为 false 且不请求调度。
        state.auto_start_enabled = true;
        state.handle_command(QueueCommand::AddPresetBatch {
            specs: batch_specs(&["/videos/manual.mp4"]),
            preset: Arc::new(PresetV6::default()),
            allow_auto_start: false,
            request_id: 4,
        });
        assert!(!state.tasks[4].allow_auto_start);
        assert!(state.schedule_requests.is_empty());
    }

    #[test]
    fn auto_schedule_upstream_condition() {
        let dir = TempDir::new("batch-auto-schedule");
        let (mut state, _rx, _runner) = fake_engine(&dir, 0);
        let preset = Arc::new(PresetV6::default());
        // 1) 队列中存在"完成后自动调度队列=true 且进行中"的任务：不请求调度。
        let mut running = auto_task(&dir, "运行中");
        assert!(running.begin_execution().is_valid());
        running.schedule_after_completion = true;
        state.tasks.push(running);
        state.handle_command(QueueCommand::AddPresetBatch {
            specs: batch_specs(&["/videos/new1.mp4"]),
            preset: Arc::clone(&preset),
            allow_auto_start: true,
            request_id: 1,
        });
        assert!(
            state.schedule_requests.is_empty(),
            "存在自动调度型运行任务时不得为新批量请求调度"
        );
        // 2) 运行中的工具任务（完成后不参与自动调度）：新条件仍请求一次调度。
        state.tasks.clear();
        state.schedule_requests.clear();
        let mut tool = auto_task(&dir, "工具任务");
        assert!(tool.begin_execution().is_valid());
        tool.schedule_after_completion = false;
        state.tasks.push(tool);
        state.handle_command(QueueCommand::AddPresetBatch {
            specs: batch_specs(&["/videos/new2.mp4", "/videos/new3.mp4"]),
            preset: Arc::clone(&preset),
            allow_auto_start: true,
            request_id: 2,
        });
        assert_eq!(
            state.schedule_requests.len(),
            1,
            "不存在自动调度型运行任务时请求一次调度（6.6.9 条件）"
        );
        assert_eq!(state.schedule_requests.front().copied(), Some(1));
        // 3) 未运行（未处理）的自动调度型任务不阻止调度。
        state.tasks.clear();
        state.schedule_requests.clear();
        let mut pending = auto_task(&dir, "待处理");
        pending.schedule_after_completion = true;
        state.tasks.push(pending);
        state.handle_command(QueueCommand::AddPresetBatch {
            specs: batch_specs(&["/videos/new4.mp4"]),
            preset,
            allow_auto_start: true,
            request_id: 3,
        });
        assert_eq!(state.schedule_requests.len(), 1);
        // 4) 新增任务全部允许自动开始=false：不请求调度。
        state.tasks.clear();
        state.schedule_requests.clear();
        state.handle_command(QueueCommand::AddPresetBatch {
            specs: batch_specs(&["/videos/new5.mp4"]),
            preset: Arc::new(PresetV6::default()),
            allow_auto_start: false,
            request_id: 4,
        });
        assert!(state.schedule_requests.is_empty());
        // 5) 命令行添加同样走 6.6.9 判定：运行中的非自动调度工具任务不阻止请求调度。
        state.tasks.clear();
        state.schedule_requests.clear();
        let mut tool = auto_task(&dir, "命令行工具");
        assert!(tool.begin_execution().is_valid());
        tool.schedule_after_completion = false;
        state.tasks.push(tool);
        state.handle_command(QueueCommand::AddCommandLineTask {
            name: "命令行任务".to_owned(),
            input: PathBuf::from("/videos/cli.mp4"),
            output: PathBuf::new(),
            argv: vec!["-c".to_owned(), "true".to_owned()],
            feature: FfmpegFeature::PrimaryEncode,
            allow_auto_start: true,
            schedule_after_completion: true,
        });
        assert_eq!(
            state.schedule_requests.len(),
            1,
            "命令行添加也按 6.6.9 条件请求一次调度（旧空闲判定会漏掉）"
        );
        // 6) 运行中的自动调度型任务仍阻止命令行添加触发调度。
        state.tasks.clear();
        state.schedule_requests.clear();
        let mut running = auto_task(&dir, "自动调度运行中");
        assert!(running.begin_execution().is_valid());
        running.schedule_after_completion = true;
        state.tasks.push(running);
        state.handle_command(QueueCommand::AddCommandLineTask {
            name: "命令行任务2".to_owned(),
            input: PathBuf::from("/videos/cli2.mp4"),
            output: PathBuf::new(),
            argv: vec!["-c".to_owned(), "true".to_owned()],
            feature: FfmpegFeature::PrimaryEncode,
            allow_auto_start: true,
            schedule_after_completion: true,
        });
        assert!(state.schedule_requests.is_empty());
    }

    // ---------------- 输出根强制 ----------------

    use crate::preset::AutoNamingOption;
    use crate::queue::log::LogCategory;
    use crate::queue::output_roots::OUTPUT_OUT_OF_ROOT_MESSAGE;

    fn fake_engine_with_roots(
        dir: &TempDir,
        roots: Option<Vec<PathBuf>>,
        concurrency_setting: u32,
    ) -> (EngineState, Receiver<QueueEvent>, Arc<FakeRunner>) {
        fake_engine_with_roots_and_control(
            dir,
            roots,
            concurrency_setting,
            Arc::new(SystemProcessControl::new()),
        )
    }

    fn fake_engine_with_roots_and_control(
        dir: &TempDir,
        roots: Option<Vec<PathBuf>>,
        concurrency_setting: u32,
        process_control: Arc<dyn ProcessControl>,
    ) -> (EngineState, Receiver<QueueEvent>, Arc<FakeRunner>) {
        let runner = Arc::new(FakeRunner::default());
        let planner: Arc<dyn PlanProvider> = Arc::new(FixedPlanner);
        let mut config = EngineConfig::new(runner.clone(), planner, data(dir))
            .with_tick(Duration::from_millis(5))
            .with_concurrency_setting(concurrency_setting)
            .with_process_control(process_control);
        if let Some(roots) = roots {
            config = config.with_output_roots(roots);
        }
        let (tx, rx) = unbounded();
        (EngineState::new(config, tx), rx, runner)
    }

    /// 输出根强制 + 失败清理探针：`Permanently` 下若误入失败清理会删除既有输出文件；
    /// `recycle` 回调若被调用则置位（双通道证明拒绝不进入失败清理）。
    fn root_guard_engine(
        dir: &TempDir,
        root: &Path,
        process_control: Arc<dyn ProcessControl>,
    ) -> (
        EngineState,
        Receiver<QueueEvent>,
        Arc<FakeRunner>,
        Arc<AtomicBool>,
    ) {
        let recycle_called = Arc::new(AtomicBool::new(false));
        let recycle_flag = recycle_called.clone();
        let runner = Arc::new(FakeRunner::default());
        let planner: Arc<dyn PlanProvider> = Arc::new(FixedPlanner);
        let mut config = EngineConfig::new(runner.clone(), planner, data(dir))
            .with_tick(Duration::from_millis(5))
            .with_concurrency_setting(0)
            .with_process_control(process_control)
            .with_output_roots(vec![root.to_path_buf()])
            .with_recycle(Arc::new(move |_path: &Path| {
                recycle_flag.store(true, Ordering::SeqCst);
                true
            }));
        config.failed_output_delete = FailedOutputDelete::Permanently;
        let (tx, rx) = unbounded();
        (EngineState::new(config, tx), rx, runner, recycle_called)
    }

    /// 真实引擎线程 + 输出根 + 假进程控制（验证 Detach 退出/重启后的断开身份保留）。
    fn start_engine_with_roots_and_control(
        dir: &TempDir,
        roots: Vec<PathBuf>,
        process_control: Arc<dyn ProcessControl>,
    ) -> (Sender<QueueCommand>, Receiver<QueueEvent>) {
        let planner: Arc<dyn PlanProvider> = Arc::new(FixedPlanner);
        let mut config = EngineConfig::new(Arc::new(FakeRunner::default()), planner, data(dir))
            .with_tick(Duration::from_millis(5))
            .with_concurrency_setting(0)
            .with_output_roots(roots)
            .with_process_control(process_control);
        config.stop_grace = Duration::from_millis(20);
        QueueEngine::start(config)
    }

    fn roots_fixture(dir: &TempDir) -> (PathBuf, PathBuf) {
        let root = dir.path().join("media");
        let outside = dir.path().join("outside");
        fs::create_dir_all(&root).expect("创建媒体根");
        fs::create_dir_all(&outside).expect("创建根外目录");
        (
            fs::canonicalize(&root).expect("规范化媒体根"),
            fs::canonicalize(&outside).expect("规范化根外目录"),
        )
    }

    fn outside_location_preset(outside: &Path) -> PresetV6 {
        PresetV6 {
            output_container: ".mp4".to_owned(),
            auto_naming_option: AutoNamingOption::Disabled,
            output_location: outside.to_string_lossy().into_owned(),
            runtime_use_output_location: true,
            ..PresetV6::default()
        }
    }

    fn take_events(rx: &Receiver<QueueEvent>) -> Vec<QueueEvent> {
        rx.try_iter().collect()
    }

    fn root_message_contains(task: &Task, expected_path: &Path) -> bool {
        let expected = expected_path.to_string_lossy().into_owned();
        task.log.entries.iter().any(|entry| {
            entry.category == LogCategory::System
                && entry.text.contains(OUTPUT_OUT_OF_ROOT_MESSAGE)
                && entry.text.contains(&expected)
        })
    }

    fn assert_root_logged(task: &Task, expected_path: &Path) {
        assert!(
            root_message_contains(task, expected_path),
            "任务日志必须有系统级输出根拒绝消息（含消息与路径 {expected_path:?}）：{:?}",
            task.log
                .entries
                .iter()
                .map(|entry| (&entry.category, &entry.text))
                .collect::<Vec<_>>()
        );
    }

    fn assert_task_events(events: &[QueueEvent], id: &TaskId, expected_path: &Path) {
        assert!(
            events
                .iter()
                .any(|event| matches!(event, QueueEvent::TaskUpdated(updated) if updated == id)),
            "输出根拒绝必须触发 TaskUpdated（{id}）"
        );
        let expected = expected_path.to_string_lossy().into_owned();
        assert!(
            events.iter().any(|event| match event {
                QueueEvent::TaskLog {
                    id: log_id,
                    entries,
                    ..
                } if log_id == id => entries.iter().any(|entry| {
                    entry.category == LogCategory::System
                        && entry.text.contains(OUTPUT_OUT_OF_ROOT_MESSAGE)
                        && entry.text.contains(&expected)
                }),
                _ => false,
            }),
            "输出根拒绝必须以 TaskLog 快照送达含路径的根消息（{id}）"
        );
    }

    #[test]
    fn batch_with_output_location_outside_roots_creates_error_tasks_and_never_spawns() {
        let dir = TempDir::new("roots-batch");
        let (root, outside) = roots_fixture(&dir);
        let (mut state, rx, runner) = fake_engine_with_roots(&dir, Some(vec![root.clone()]), 0);
        let specs = vec![
            BatchPresetSpec {
                input: root.join("first.mp4"),
            },
            BatchPresetSpec {
                input: root.join("second.mp4"),
            },
        ];
        state.handle_command(QueueCommand::AddPresetBatch {
            specs,
            preset: Arc::new(outside_location_preset(&outside)),
            allow_auto_start: true,
            request_id: 11,
        });
        // 创建期（调度前）即拒绝：任务已 Error、未请求自动调度、未 spawn。
        assert_eq!(runner.spawn_count(), 0, "创建期拒绝不得启动子进程");
        assert_eq!(state.tasks.len(), 2);
        assert!(
            state.schedule_requests.is_empty(),
            "创建期拒绝后不得请求自动调度（拒绝发生在创建期而非调度期）"
        );
        let expected = [outside.join("first.mp4"), outside.join("second.mp4")];
        for (task, path) in state.tasks.iter().zip(expected.iter()) {
            assert_eq!(
                task.state,
                TaskState::Error,
                "创建期即应置 Error，不等待 process_schedule_requests"
            );
            assert!(
                task.output.as_os_str().is_empty(),
                "创建期拒绝不得写入自动命名的根外输出"
            );
            assert_root_logged(task, path);
            assert!(!path.exists(), "拒绝不得写出根外文件：{path:?}");
        }
        state.process_schedule_requests();
        state.check_completion_sound();
        assert_eq!(runner.spawn_count(), 0, "根外输出不得启动子进程");
        let events = take_events(&rx);
        for (task, path) in state.tasks.iter().zip(expected.iter()) {
            assert_task_events(&events, &task.id, path);
        }
        assert!(
            events
                .iter()
                .any(|event| matches!(event, QueueEvent::BatchCompleted { has_error: true })),
            "创建期拒绝必须计入 BatchCompleted 失败"
        );
    }

    #[test]
    fn enqueue_explicit_output_outside_roots_is_rejected_before_spawn() {
        let dir = TempDir::new("roots-explicit");
        let (root, outside) = roots_fixture(&dir);
        let (mut state, rx, runner) = fake_engine_with_roots(&dir, Some(vec![root.clone()]), 0);
        let output = outside.join("clip-out.mp4");
        state.handle_command(QueueCommand::AddPreset {
            name: "clip".to_owned(),
            input: root.join("clip.mp4"),
            output: output.clone(),
            output_auto_named: false,
            preset: Box::new(PresetV6::default()),
            allow_auto_start: false,
        });
        assert_eq!(state.tasks.len(), 1);
        assert_eq!(
            state.tasks[0].state,
            TaskState::Error,
            "allow_auto_start=false 时也必须在入队即拒绝（不等待自动开始）"
        );
        assert_eq!(state.tasks[0].output, output, "拒绝不得改写显式输出路径");
        assert!(state.tasks[0].startup_error().is_some());
        assert_root_logged(&state.tasks[0], &output);
        state.process_schedule_requests();
        state.check_completion_sound();
        assert_eq!(runner.spawn_count(), 0, "根外输出不得启动子进程");
        let events = take_events(&rx);
        assert_task_events(&events, &state.tasks[0].id, &output);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, QueueEvent::BatchCompleted { has_error: true })),
            "Enqueue 拒绝必须计入 BatchCompleted 失败"
        );
        assert!(!output.exists());
    }

    #[test]
    fn restored_task_with_outside_output_is_not_auto_started() {
        let dir = TempDir::new("roots-restore");
        let (root, outside) = roots_fixture(&dir);
        let (mut state, rx, runner) = fake_engine_with_roots(&dir, Some(vec![root.clone()]), 0);
        state.auto_start_enabled = false;
        let output = outside.join("restored-out.mp4");
        let mut task = Task::new_preset(root.join("restored.mp4"), PresetV6::default());
        task.name = "restored".to_owned();
        task.output = output.clone();
        task.allow_auto_start = true;
        let id = task.id.clone();
        state.handle_command(QueueCommand::RestoreTasks(vec![task]));
        assert_eq!(state.tasks.len(), 1);
        assert_eq!(
            state.tasks[0].state,
            TaskState::Error,
            "恢复即拒绝（不等待自动开始）"
        );
        assert_eq!(state.tasks[0].output, output, "拒绝不得改写恢复的输出路径");
        assert_root_logged(&state.tasks[0], &output);
        // 即使之后打开自动开始、请求调度、手动 Start，也不得 spawn。
        state.handle_command(QueueCommand::SetAutoStart(true));
        state.process_schedule_requests();
        state.schedule_from(0);
        state.handle_command(QueueCommand::Start(vec![id.clone()]));
        state.check_completion_sound();
        assert_eq!(
            runner.spawn_count(),
            0,
            "根外输出的恢复任务不得被自动/手动启动"
        );
        assert_eq!(state.tasks[0].state, TaskState::Error);
        let events = take_events(&rx);
        assert!(events.iter().any(|event| matches!(
            event,
            QueueEvent::Restored {
                tasks: 1,
                disconnected: 0
            }
        )));
        assert_task_events(&events, &id, &output);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, QueueEvent::BatchCompleted { has_error: true })),
            "恢复期拒绝必须计入 BatchCompleted 失败"
        );
    }

    #[test]
    fn restore_outside_output_rejection_is_reported_changed_for_save() {
        let dir = TempDir::new("roots-restore-changed");
        let (root, outside) = roots_fixture(&dir);
        let (mut state, _rx, _runner) = fake_engine_with_roots(&dir, Some(vec![root.clone()]), 0);
        let mut task = Task::new_preset(root.join("pending.mp4"), PresetV6::default());
        task.output = outside.join("pending-out.mp4");
        let id = task.id.clone();
        let (disconnected, changed) = state.apply_restored_tasks(vec![task]);
        assert_eq!(disconnected, 0);
        assert!(
            changed.contains(&id),
            "启动恢复拒绝必须登记为已变化以便写盘"
        );
        assert_eq!(state.tasks[0].state, TaskState::Error);
        assert_root_logged(&state.tasks[0], &outside.join("pending-out.mp4"));
    }

    #[test]
    fn auto_start_skips_outside_output_without_spawn() {
        let dir = TempDir::new("roots-autostart");
        let (root, outside) = roots_fixture(&dir);
        let (mut state, rx, runner) = fake_engine_with_roots(&dir, Some(vec![root.clone()]), 0);
        let output = outside.join("auto-out.mp4");
        let mut task = Task::new_preset(root.join("auto.mp4"), PresetV6::default());
        task.name = "auto".to_owned();
        task.output = output.clone();
        task.allow_auto_start = true;
        let id = task.id.clone();
        state.tasks = vec![task];
        state.auto_start_enabled = true;
        state.schedule_from(0);
        assert_eq!(runner.spawn_count(), 0, "自动开始不得 spawn 根外输出任务");
        assert_eq!(state.tasks[0].state, TaskState::Error);
        assert_eq!(state.tasks[0].output, output, "拒绝不得改写显式输出路径");
        assert_root_logged(&state.tasks[0], &output);
        state.check_completion_sound();
        let events = take_events(&rx);
        assert_task_events(&events, &id, &output);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, QueueEvent::BatchCompleted { has_error: true })),
            "自动开始拒绝必须计入 BatchCompleted 失败"
        );
    }

    #[test]
    fn start_command_rejects_outside_output_without_spawn() {
        let dir = TempDir::new("roots-start");
        let (root, outside) = roots_fixture(&dir);
        let (mut state, rx, runner) = fake_engine_with_roots(&dir, Some(vec![root.clone()]), 0);
        let output = outside.join("manual-start.mp4");
        let mut task = Task::new_preset(root.join("manual.mp4"), PresetV6::default());
        task.name = "manual".to_owned();
        task.output = output.clone();
        task.allow_auto_start = false;
        let id = task.id.clone();
        state.tasks = vec![task];
        state.handle_command(QueueCommand::Start(vec![id.clone()]));
        assert_eq!(runner.spawn_count(), 0, "Start 前校验必须拒绝根外输出");
        assert_eq!(state.tasks[0].state, TaskState::Error);
        assert_eq!(state.tasks[0].output, output, "拒绝不得改写显式输出路径");
        assert_root_logged(&state.tasks[0], &output);
        state.check_completion_sound();
        let events = take_events(&rx);
        assert_task_events(&events, &id, &output);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, QueueEvent::BatchCompleted { has_error: true })),
            "Start 拒绝必须计入 BatchCompleted 失败"
        );
    }

    #[test]
    fn auto_named_output_outside_roots_fails_before_spawn() {
        let dir = TempDir::new("roots-autoname");
        let (root, outside) = roots_fixture(&dir);
        let (mut state, rx, runner) = fake_engine_with_roots(&dir, Some(vec![root.clone()]), 0);
        let mut task = Task::new_preset(root.join("named.mp4"), outside_location_preset(&outside));
        task.name = "named".to_owned();
        task.allow_auto_start = true;
        let id = task.id.clone();
        state.tasks = vec![task];
        state.auto_start_enabled = true;
        state.schedule_from(0);
        let expected = outside.join("named.mp4");
        assert_eq!(runner.spawn_count(), 0, "自动命名根外输出不得 spawn");
        assert_eq!(state.tasks[0].state, TaskState::Error);
        assert!(
            state.tasks[0].output.as_os_str().is_empty(),
            "拒绝时不得把根外自动命名路径写回任务"
        );
        assert!(!state.tasks[0].output_auto_named);
        assert_root_logged(&state.tasks[0], &expected);
        assert!(!expected.exists(), "拒绝不得创建根外输出");
        state.check_completion_sound();
        let events = take_events(&rx);
        assert_task_events(&events, &id, &expected);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, QueueEvent::BatchCompleted { has_error: true })),
            "自动命名拒绝必须计入 BatchCompleted 失败"
        );
    }

    #[test]
    fn apply_preset_with_outside_output_location_is_rejected_before_spawn() {
        let dir = TempDir::new("roots-apply");
        let (root, outside) = roots_fixture(&dir);
        let (mut state, rx, runner) = fake_engine_with_roots(&dir, Some(vec![root.clone()]), 0);
        state.auto_start_enabled = false;
        let safe_preset = PresetV6 {
            output_container: ".mp4".to_owned(),
            auto_naming_option: AutoNamingOption::Disabled,
            ..PresetV6::default()
        };
        state.handle_command(QueueCommand::AddPreset {
            name: "apply".to_owned(),
            input: root.join("apply.mp4"),
            output: PathBuf::new(),
            output_auto_named: false,
            preset: Box::new(safe_preset),
            allow_auto_start: false,
        });
        assert_eq!(state.tasks[0].state, TaskState::Pending);
        let id = state.tasks[0].id.clone();
        state.handle_command(QueueCommand::ApplyPreset {
            ids: vec![id.clone()],
            preset: Box::new(outside_location_preset(&outside)),
        });
        state.handle_command(QueueCommand::SetAutoStart(true));
        state.process_schedule_requests();
        let expected = outside.join("apply.mp4");
        assert_eq!(
            runner.spawn_count(),
            0,
            "替换预设后自动开始不得 spawn 根外输出"
        );
        assert_eq!(state.tasks[0].state, TaskState::Error);
        assert_root_logged(&state.tasks[0], &expected);
        assert!(!expected.exists());
        state.check_completion_sound();
        let events = take_events(&rx);
        assert_task_events(&events, &id, &expected);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, QueueEvent::BatchCompleted { has_error: true })),
            "替换预设后的拒绝必须计入 BatchCompleted 失败"
        );
    }

    #[test]
    fn rejected_output_does_not_rewrite_or_delete_existing_file() {
        let dir = TempDir::new("roots-keep-file");
        let (root, outside) = roots_fixture(&dir);
        let output = outside.join("keep.mp4");
        fs::write(&output, b"KEEP").expect("写已存在输出");
        let recycle_called = Arc::new(AtomicBool::new(false));
        let recycle_flag = recycle_called.clone();
        let runner = Arc::new(FakeRunner::default());
        let planner: Arc<dyn PlanProvider> = Arc::new(FixedPlanner);
        let config = EngineConfig::new(runner.clone(), planner, data(&dir))
            .with_tick(Duration::from_millis(5))
            .with_concurrency_setting(0)
            .with_process_control(Arc::new(SystemProcessControl::new()))
            .with_output_roots(vec![root.clone()])
            .with_recycle(Arc::new(move |_path: &Path| {
                recycle_flag.store(true, Ordering::SeqCst);
                true
            }));
        let (tx, rx) = unbounded();
        let mut state = EngineState::new(config, tx);
        state.handle_command(QueueCommand::AddPreset {
            name: "keep".to_owned(),
            input: root.join("in.mp4"),
            output: output.clone(),
            output_auto_named: false,
            preset: Box::new(PresetV6::default()),
            allow_auto_start: true,
        });
        state.process_schedule_requests();
        state.check_completion_sound();
        assert_eq!(runner.spawn_count(), 0);
        assert_eq!(state.tasks[0].state, TaskState::Error);
        assert!(
            !recycle_called.load(Ordering::SeqCst),
            "输出根拒绝不得进入失败清理/回收站"
        );
        assert_eq!(
            fs::read(&output).expect("已存在输出仍可读"),
            b"KEEP",
            "拒绝不得改写或删除已存在输出文件"
        );
        let events = take_events(&rx);
        assert_task_events(&events, &state.tasks[0].id, &output);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, QueueEvent::BatchCompleted { has_error: true })),
            "拒绝必须计入 BatchCompleted 失败"
        );
    }

    #[test]
    fn none_output_roots_keeps_existing_behavior() {
        let dir = TempDir::new("roots-none");
        let (root, outside) = roots_fixture(&dir);
        let (mut state, rx, runner) = fake_engine_with_roots(&dir, None, 9);
        let explicit_output = outside.join("explicit-out.mp4");
        state.handle_command(QueueCommand::AddPreset {
            name: "explicit".to_owned(),
            input: root.join("explicit.mp4"),
            output: explicit_output.clone(),
            output_auto_named: false,
            preset: Box::new(PresetV6::default()),
            allow_auto_start: true,
        });
        state.handle_command(QueueCommand::AddPresetBatch {
            specs: vec![BatchPresetSpec {
                input: root.join("batched.mp4"),
            }],
            preset: Arc::new(outside_location_preset(&outside)),
            allow_auto_start: true,
            request_id: 3,
        });
        state.process_schedule_requests();
        assert_eq!(
            runner.spawn_count(),
            2,
            "None 模式不得因输出位于任何“根”外而拒绝启动"
        );
        assert_eq!(state.tasks.len(), 2);
        assert_eq!(state.tasks[0].state, TaskState::Running);
        assert_eq!(state.tasks[0].output, explicit_output, "显式输出保持不变");
        assert_eq!(state.tasks[1].state, TaskState::Running);
        assert_eq!(state.tasks[1].output, outside.join("batched.mp4"));
        assert!(state.tasks[1].output_auto_named);
        assert!(
            state
                .tasks
                .iter()
                .all(|task| task.state != TaskState::Error)
        );
        let events = take_events(&rx);
        assert!(
            !events.iter().any(|event| match event {
                QueueEvent::TaskLog { entries, .. } => entries
                    .iter()
                    .any(|entry| entry.text.contains(OUTPUT_OUT_OF_ROOT_MESSAGE)),
                _ => false,
            }),
            "None 模式不得产生输出根拒绝日志"
        );
    }

    #[test]
    fn invalid_output_roots_config_fails_closed() {
        let dir = TempDir::new("roots-invalid-config");
        let (root, _outside) = roots_fixture(&dir);
        let missing = dir.path().join("missing-root");
        let (mut state, rx, runner) = fake_engine_with_roots(&dir, Some(vec![missing.clone()]), 0);
        let output = root.join("would-be-allowed.mp4");
        state.handle_command(QueueCommand::AddPreset {
            name: "invalid-config".to_owned(),
            input: root.join("in.mp4"),
            output: output.clone(),
            output_auto_named: false,
            preset: Box::new(PresetV6::default()),
            allow_auto_start: true,
        });
        state.process_schedule_requests();
        state.check_completion_sound();
        assert_eq!(runner.spawn_count(), 0);
        assert_eq!(state.tasks[0].state, TaskState::Error);
        let expected = missing.to_string_lossy().into_owned();
        assert!(
            state.tasks[0].log.entries.iter().any(|entry| {
                entry.category == LogCategory::System
                    && entry.text.contains(OUTPUT_OUT_OF_ROOT_MESSAGE)
                    && entry.text.contains(&expected)
            }),
            "无效输出根配置必须 fail-closed 并在日志中记录根路径"
        );
        assert!(!output.exists());
        let events = take_events(&rx);
        assert_task_events(&events, &state.tasks[0].id, &missing);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, QueueEvent::BatchCompleted { has_error: true })),
            "配置无效的拒绝必须计入 BatchCompleted 失败"
        );
    }

    #[test]
    fn enqueue_dotdot_escape_output_is_rejected_before_spawn() {
        let dir = TempDir::new("roots-dotdot");
        let (root, outside) = roots_fixture(&dir);
        let sub = root.join("sub");
        fs::create_dir_all(&sub).expect("创建子目录");
        let (mut state, rx, runner) = fake_engine_with_roots(&dir, Some(vec![root.clone()]), 0);
        let escape = sub.join("..").join("..").join("outside").join("escape.mp4");
        state.handle_command(QueueCommand::AddPreset {
            name: "escape".to_owned(),
            input: root.join("in.mp4"),
            output: escape.clone(),
            output_auto_named: false,
            preset: Box::new(PresetV6::default()),
            allow_auto_start: true,
        });
        state.process_schedule_requests();
        state.check_completion_sound();
        assert_eq!(runner.spawn_count(), 0);
        assert_eq!(state.tasks[0].state, TaskState::Error);
        assert_eq!(state.tasks[0].output, escape, "拒绝不得改写输出路径");
        assert_root_logged(&state.tasks[0], &escape);
        assert!(!outside.join("escape.mp4").exists());
        let events = take_events(&rx);
        assert_task_events(&events, &state.tasks[0].id, &escape);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, QueueEvent::BatchCompleted { has_error: true })),
            ".. 逃逸拒绝必须计入 BatchCompleted 失败"
        );
    }

    #[test]
    fn enqueue_symlink_parent_outside_roots_is_rejected_before_spawn() {
        use std::os::unix::fs::symlink;

        let dir = TempDir::new("roots-symlink");
        let (root, outside) = roots_fixture(&dir);
        let link = root.join("linked");
        symlink(&outside, &link).expect("创建符号链接");
        let (mut state, rx, runner) = fake_engine_with_roots(&dir, Some(vec![root.clone()]), 0);
        // 显式输出经根内符号链接目录指向根外。
        let explicit = link.join("explicit.mp4");
        state.handle_command(QueueCommand::AddPreset {
            name: "symlink-explicit".to_owned(),
            input: root.join("in.mp4"),
            output: explicit.clone(),
            output_auto_named: false,
            preset: Box::new(PresetV6::default()),
            allow_auto_start: false,
        });
        // 自动命名经根内符号链接输出位置写到根外。
        let auto = link.join("auto.mp4");
        state.handle_command(QueueCommand::AddPresetBatch {
            specs: vec![BatchPresetSpec {
                input: root.join("auto.mp4"),
            }],
            preset: Arc::new(outside_location_preset(&link)),
            allow_auto_start: true,
            request_id: 12,
        });
        state.process_schedule_requests();
        state.check_completion_sound();
        assert_eq!(runner.spawn_count(), 0);
        assert_eq!(state.tasks.len(), 2);
        assert!(
            state
                .tasks
                .iter()
                .all(|task| task.state == TaskState::Error)
        );
        assert_root_logged(&state.tasks[0], &explicit);
        assert_root_logged(&state.tasks[1], &auto);
        assert!(!outside.join("explicit.mp4").exists());
        assert!(!outside.join("auto.mp4").exists());
        let events = take_events(&rx);
        assert_task_events(&events, &state.tasks[0].id, &explicit);
        assert_task_events(&events, &state.tasks[1].id, &auto);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, QueueEvent::BatchCompleted { has_error: true })),
            "符号链接逃逸拒绝必须计入 BatchCompleted 失败"
        );
    }

    #[test]
    fn enqueue_output_with_missing_parent_is_rejected_before_spawn() {
        let dir = TempDir::new("roots-missing-parent");
        let (root, _outside) = roots_fixture(&dir);
        let (mut state, rx, runner) = fake_engine_with_roots(&dir, Some(vec![root.clone()]), 0);
        let output = root.join("does-not-exist").join("out.mp4");
        state.handle_command(QueueCommand::AddPreset {
            name: "missing-parent".to_owned(),
            input: root.join("in.mp4"),
            output: output.clone(),
            output_auto_named: false,
            preset: Box::new(PresetV6::default()),
            allow_auto_start: true,
        });
        state.process_schedule_requests();
        state.check_completion_sound();
        assert_eq!(runner.spawn_count(), 0);
        assert_eq!(state.tasks[0].state, TaskState::Error);
        assert_root_logged(&state.tasks[0], &output);
        assert!(
            !root.join("does-not-exist").exists(),
            "拒绝不得创建缺失的输出目录"
        );
        let events = take_events(&rx);
        assert_task_events(&events, &state.tasks[0].id, &output);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, QueueEvent::BatchCompleted { has_error: true })),
            "缺失父目录拒绝必须计入 BatchCompleted 失败"
        );
    }

    #[test]
    fn mixed_queue_auto_start_skips_outside_output_and_starts_valid_task() {
        let dir = TempDir::new("roots-mixed");
        let (root, outside) = roots_fixture(&dir);
        let (mut state, rx, runner) = fake_engine_with_roots(&dir, Some(vec![root.clone()]), 0);
        let bad_output = outside.join("bad-out.mp4");
        let good_output = root.join("good-out.mp4");
        let mut bad = Task::new_preset(root.join("bad.mp4"), PresetV6::default());
        bad.name = "bad".to_owned();
        bad.output = bad_output.clone();
        bad.allow_auto_start = true;
        let mut good = Task::new_preset(root.join("good.mp4"), PresetV6::default());
        good.name = "good".to_owned();
        good.output = good_output.clone();
        good.allow_auto_start = true;
        let bad_id = bad.id.clone();
        let good_id = good.id.clone();
        state.tasks = vec![bad, good];
        state.auto_start_enabled = true;
        state.schedule_from(0);
        assert_eq!(
            runner.spawn_count(),
            1,
            "越界任务跳过，合法任务继续自动开始"
        );
        assert_eq!(state.tasks[0].state, TaskState::Error);
        assert_eq!(state.tasks[1].state, TaskState::Running);
        assert_eq!(state.tasks[1].output, good_output);
        assert_root_logged(&state.tasks[0], &bad_output);
        assert!(
            !root_message_contains(&state.tasks[1], &good_output),
            "合法任务不得出现输出根拒绝日志"
        );
        let events = take_events(&rx);
        assert_task_events(&events, &bad_id, &bad_output);
        assert!(
            events.iter().any(
                |event| matches!(event, QueueEvent::TaskUpdated(updated) if updated == &good_id)
            ),
            "合法任务应继续启动并触发 TaskUpdated"
        );
    }

    #[test]
    fn restore_rejects_outside_output_for_pending_stopped_completed_and_disconnected_tasks() {
        let dir = TempDir::new("roots-restore-all-states");
        let (root, outside) = roots_fixture(&dir);
        let control = Arc::new(FakeControl::default());
        control.set_identity(ProcessIdentity {
            pid: 9301,
            start_ticks: 77,
            boot_id: "test-boot".to_owned(),
        });
        let (mut state, rx, runner) =
            fake_engine_with_roots_and_control(&dir, Some(vec![root.clone()]), 0, control.clone());
        let make = |name: &str, task_state: TaskState, output: PathBuf| {
            let mut task = Task::new_preset(root.join(format!("{name}.mp4")), PresetV6::default());
            task.name = name.to_owned();
            task.state = task_state;
            task.output = output;
            task
        };
        let pending_output = outside.join("pending.mp4");
        let stopped_output = outside.join("stopped.mp4");
        let completed_output = outside.join("completed.mp4");
        let error_output = outside.join("error.mp4");
        let paused_output = outside.join("paused-alive.mp4");
        let running_output = outside.join("running-alive.mp4");
        let stopped_auto_output = outside.join("stopped-auto.mp4");
        let mut paused = restored_task_with_identity(9301, "paused-alive", TaskState::Paused);
        paused.output = paused_output.clone();
        let mut running = restored_task_with_identity(9301, "running-alive", TaskState::Running);
        running.output = running_output.clone();
        let mut stopped_auto = Task::new_preset(
            root.join("stopped-auto.mp4"),
            outside_location_preset(&outside),
        );
        stopped_auto.name = "stopped-auto".to_owned();
        stopped_auto.state = TaskState::Stopped;
        assert!(
            stopped_auto.output.as_os_str().is_empty(),
            "stopped-auto 应走预设重算而非显式输出"
        );
        let tasks = vec![
            make("pending", TaskState::Pending, pending_output.clone()),
            make("stopped", TaskState::Stopped, stopped_output.clone()),
            make("completed", TaskState::Completed, completed_output.clone()),
            make("error", TaskState::Error, error_output.clone()),
            paused,
            running,
            stopped_auto,
        ];
        let ids: Vec<TaskId> = tasks.iter().map(|task| task.id.clone()).collect();
        state.handle_command(QueueCommand::RestoreTasks(tasks));
        assert_eq!(runner.spawn_count(), 0, "恢复拒绝不得 spawn");
        assert_eq!(state.tasks.len(), 7);
        let expected = [
            pending_output,
            stopped_output,
            completed_output,
            error_output,
            paused_output,
            running_output,
            stopped_auto_output,
        ];
        for (task, path) in state.tasks.iter().zip(expected.iter()) {
            assert_eq!(
                task.state,
                TaskState::Error,
                "恢复状态 {} 必须因根外输出置 Error 并写系统日志",
                task.name
            );
            assert_root_logged(task, path);
            assert!(!path.exists(), "恢复拒绝不得写出文件：{path:?}");
        }
        // 存活的 Running/Paused：保留断开与进程身份（不发送信号/不杀进程），仅状态置 Error。
        for index in [4usize, 5usize] {
            assert!(state.tasks[index].disconnected, "断开标记必须保留");
            assert!(state.tasks[index].is_executing(), "仍占执行位，可停止");
            assert!(state.tasks[index].can_stop(), "仍可由用户停止");
            assert!(
                !state.tasks[index].can_resume(),
                "Error 状态不可经 Resume 续写"
            );
            assert!(state.tasks[index].saved_process.is_some());
        }
        assert!(
            control.signals().is_empty(),
            "恢复拒绝不得发送 SIGCONT/SIGTERM/SIGKILL"
        );
        let events = take_events(&rx);
        for (id, path) in ids.iter().zip(expected.iter()) {
            assert_task_events(&events, id, path);
        }
        assert!(events.iter().any(|event| matches!(
            event,
            QueueEvent::Restored {
                tasks: 7,
                disconnected: 2
            }
        )));
    }

    #[test]
    fn resume_paused_disconnected_task_validates_output_roots_before_continuing() {
        let dir = TempDir::new("roots-resume");
        let (root, outside) = roots_fixture(&dir);
        let control = Arc::new(FakeControl::default());
        control.set_identity(ProcessIdentity {
            pid: 9302,
            start_ticks: 77,
            boot_id: "test-boot".to_owned(),
        });
        let (mut state, rx, runner, recycle) = root_guard_engine(&dir, &root, control.clone());
        let mut paused = restored_task_with_identity(9302, "paused-resume", TaskState::Paused);
        paused.output = root.join("resume-inside.mp4");
        let id = paused.id.clone();
        state.handle_command(QueueCommand::RestoreTasks(vec![paused]));
        assert_eq!(state.tasks.len(), 1);
        assert_eq!(
            state.tasks[0].state,
            TaskState::Paused,
            "根内输出恢复不得被拒绝"
        );
        assert!(state.tasks[0].disconnected);
        assert!(state.tasks[0].can_resume());
        // 续写前输出变为根外（如外部/TOCTOU 变化）：Resume 必须校验并拒绝，不发送 SIGCONT。
        let outside_output = outside.join("resume-outside.mp4");
        fs::write(&outside_output, b"KEEP-RESUME").expect("写已存在输出");
        state.tasks[0].output = outside_output.clone();
        state.handle_command(QueueCommand::Resume(vec![id.clone()]));
        assert_eq!(runner.spawn_count(), 0);
        assert!(
            control.signals().is_empty(),
            "拒绝续写不得发送 SIGCONT/SIGTERM/SIGKILL"
        );
        assert_eq!(state.tasks[0].state, TaskState::Error);
        assert!(
            state.tasks[0].disconnected,
            "拒绝续写不改写断开进程状态/不杀进程"
        );
        assert_eq!(
            fs::read(&outside_output).expect("已存在输出仍可读"),
            b"KEEP-RESUME"
        );
        assert!(
            !recycle.load(Ordering::SeqCst),
            "恢复续写拒绝不得进入失败清理/回收站"
        );
        assert_root_logged(&state.tasks[0], &outside_output);
        let events = take_events(&rx);
        assert_task_events(&events, &id, &outside_output);
    }

    #[test]
    fn start_rejection_does_not_enter_failed_output_cleanup() {
        let dir = TempDir::new("roots-start-cleanup");
        let (root, outside) = roots_fixture(&dir);
        let existing = outside.join("keep-start.mp4");
        fs::write(&existing, b"KEEP-START").expect("写已存在输出");
        let (mut state, rx, runner, recycle) =
            root_guard_engine(&dir, &root, Arc::new(SystemProcessControl::new()));
        let mut task = Task::new_preset(root.join("start-cleanup.mp4"), PresetV6::default());
        task.name = "start-cleanup".to_owned();
        task.output = existing.clone();
        task.allow_auto_start = false;
        let id = task.id.clone();
        state.tasks = vec![task];
        state.handle_command(QueueCommand::Start(vec![id.clone()]));
        state.check_completion_sound();
        assert_eq!(runner.spawn_count(), 0);
        assert_eq!(state.tasks[0].state, TaskState::Error);
        assert!(
            !recycle.load(Ordering::SeqCst),
            "启动前拒绝不得进入失败清理/回收站"
        );
        assert_eq!(
            fs::read(&existing).expect("已存在输出仍可读"),
            b"KEEP-START",
            "启动前拒绝不得删除/改写已存在输出"
        );
        assert_root_logged(&state.tasks[0], &existing);
        let events = take_events(&rx);
        assert_task_events(&events, &id, &existing);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, QueueEvent::BatchCompleted { has_error: true })),
            "启动前拒绝必须计入 BatchCompleted 失败"
        );
    }

    #[test]
    fn restore_rejection_does_not_enter_failed_output_cleanup() {
        let dir = TempDir::new("roots-restore-cleanup");
        let (root, outside) = roots_fixture(&dir);
        let existing = outside.join("keep-restore.mp4");
        fs::write(&existing, b"KEEP-RESTORE").expect("写已存在输出");
        let (mut state, rx, runner, recycle) =
            root_guard_engine(&dir, &root, Arc::new(SystemProcessControl::new()));
        let mut task = Task::new_preset(root.join("restore-cleanup.mp4"), PresetV6::default());
        task.name = "restore-cleanup".to_owned();
        task.state = TaskState::Stopped;
        task.output = existing.clone();
        let id = task.id.clone();
        state.handle_command(QueueCommand::RestoreTasks(vec![task]));
        state.check_completion_sound();
        assert_eq!(runner.spawn_count(), 0);
        assert_eq!(state.tasks[0].state, TaskState::Error);
        assert!(
            !recycle.load(Ordering::SeqCst),
            "恢复拒绝不得进入失败清理/回收站"
        );
        assert_eq!(
            fs::read(&existing).expect("已存在输出仍可读"),
            b"KEEP-RESTORE",
            "恢复拒绝不得删除/改写已存在输出"
        );
        assert_root_logged(&state.tasks[0], &existing);
        let events = take_events(&rx);
        assert_task_events(&events, &id, &existing);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, QueueEvent::BatchCompleted { has_error: true })),
            "恢复拒绝必须计入 BatchCompleted 失败"
        );
    }

    #[test]
    fn auto_start_rejection_does_not_enter_failed_output_cleanup() {
        let dir = TempDir::new("roots-autostart-cleanup");
        let (root, outside) = roots_fixture(&dir);
        let existing = outside.join("keep-auto.mp4");
        fs::write(&existing, b"KEEP-AUTO").expect("写已存在输出");
        let (mut state, rx, runner, recycle) =
            root_guard_engine(&dir, &root, Arc::new(SystemProcessControl::new()));
        let mut task = Task::new_preset(root.join("auto-cleanup.mp4"), PresetV6::default());
        task.name = "auto-cleanup".to_owned();
        task.output = existing.clone();
        task.allow_auto_start = true;
        let id = task.id.clone();
        state.tasks = vec![task];
        state.auto_start_enabled = true;
        state.schedule_from(0);
        state.check_completion_sound();
        assert_eq!(runner.spawn_count(), 0);
        assert_eq!(state.tasks[0].state, TaskState::Error);
        assert!(
            !recycle.load(Ordering::SeqCst),
            "自动开始拒绝不得进入失败清理/回收站"
        );
        assert_eq!(
            fs::read(&existing).expect("已存在输出仍可读"),
            b"KEEP-AUTO",
            "自动开始拒绝不得删除/改写已存在输出"
        );
        assert_root_logged(&state.tasks[0], &existing);
        let events = take_events(&rx);
        assert_task_events(&events, &id, &existing);
        assert!(
            events
                .iter()
                .any(|event| matches!(event, QueueEvent::BatchCompleted { has_error: true })),
            "自动开始拒绝必须计入 BatchCompleted 失败"
        );
    }

    #[test]
    fn rejected_disconnected_process_keeps_identity_on_next_restore_and_stays_monitorable() {
        let dir = TempDir::new("roots-error-process-restore");
        let dir2 = TempDir::new("roots-error-process-restore-2");
        let (root, outside) = roots_fixture(&dir);
        let control = Arc::new(FakeControl::default());
        control.set_identity(ProcessIdentity {
            pid: 9401,
            start_ticks: 77,
            boot_id: "test-boot".to_owned(),
        });
        let (mut state, _rx, _runner) =
            fake_engine_with_roots_and_control(&dir, Some(vec![root.clone()]), 0, control.clone());
        let outside_output = outside.join("paused-error.mp4");
        let mut task = restored_task_with_identity(9401, "paused-error", TaskState::Paused);
        task.output = outside_output.clone();
        let (disconnected, _changed) = state.apply_restored_tasks(vec![task]);
        assert_eq!(disconnected, 1);
        assert_eq!(state.tasks[0].state, TaskState::Error);
        assert!(state.tasks[0].disconnected);
        assert_eq!(
            state.tasks[0]
                .saved_process
                .as_ref()
                .map(|process| process.pid),
            Some(9401)
        );
        assert_eq!(state.tasks[0].process_id, Some(9401));
        // 模拟退出写盘/下次恢复：快照必须保留 Error + 可监控身份。
        let snapshot = TaskSnapshot::from_task(&state.tasks[0]);
        assert_eq!(snapshot.state, TaskState::Error);
        assert_eq!(
            snapshot.restored.as_ref().map(|process| process.pid),
            Some(9401)
        );
        let restored = snapshot.to_task();
        let (mut next, rx, _runner2) =
            fake_engine_with_roots_and_control(&dir2, Some(vec![root.clone()]), 0, control.clone());
        next.handle_command(QueueCommand::RestoreTasks(vec![restored]));
        assert_eq!(next.tasks.len(), 1);
        assert_eq!(next.tasks[0].state, TaskState::Error);
        assert!(
            next.tasks[0].disconnected,
            "下次恢复必须重新接上断开监控，不得丢失存活进程"
        );
        assert!(next.tasks[0].is_executing(), "仍占执行位以便停止/等待");
        assert_eq!(
            next.tasks[0]
                .saved_process
                .as_ref()
                .map(|process| process.pid),
            Some(9401)
        );
        assert_eq!(next.tasks[0].process_id, Some(9401));
        assert!(next.tasks[0].can_stop(), "下次恢复后仍可停止该进程");
        assert!(!next.tasks[0].can_resume(), "Error 状态不可续写");
        assert!(control.signals().is_empty(), "下次恢复不得发送信号/杀进程");
        let events = take_events(&rx);
        assert!(events.iter().any(|event| matches!(
            event,
            QueueEvent::Restored {
                tasks: 1,
                disconnected: 1
            }
        )));
        // 监控：进程消失后轮询判定已停止，身份清空（不遗留孤儿身份）。
        control.remove_identity(9401);
        assert!(next.poll_disconnected());
        assert_eq!(next.tasks[0].state, TaskState::Stopped);
        assert!(!next.tasks[0].disconnected);
        assert!(next.tasks[0].saved_process.is_none());
        assert_eq!(next.tasks[0].process_id, None);
        assert!(control.signals().is_empty(), "监控轮询不得发送信号");
    }

    #[test]
    fn rejected_disconnected_process_survives_detach_and_is_stoppable_after_restart() {
        let dir = TempDir::new("roots-error-process-detach");
        let (root, outside) = roots_fixture(&dir);
        let control = Arc::new(FakeControl::default());
        control.set_identity(ProcessIdentity {
            pid: 9411,
            start_ticks: 77,
            boot_id: "test-boot".to_owned(),
        });
        control.set_identity(ProcessIdentity {
            pid: 9412,
            start_ticks: 77,
            boot_id: "test-boot".to_owned(),
        });
        control.set_start_utc_ms(9411, 1_700_000_000_123);
        control.set_start_utc_ms(9412, 1_700_000_000_123);
        let (tx, rx) =
            start_engine_with_roots_and_control(&dir, vec![root.clone()], control.clone());
        let mut paused = restored_task_with_identity(9411, "paused-error", TaskState::Paused);
        paused.output = outside.join("paused-error.mp4");
        if let Some(saved) = paused.saved_process.as_mut() {
            saved.start_time_utc_ms = Some(1_700_000_000_123);
        }
        let mut running = restored_task_with_identity(9412, "running-error", TaskState::Running);
        running.output = outside.join("running-error.mp4");
        if let Some(saved) = running.saved_process.as_mut() {
            saved.start_time_utc_ms = Some(1_700_000_000_123);
        }
        let running_id = running.id.clone();
        tx.send(QueueCommand::RestoreTasks(vec![paused, running]))
            .expect("发送 RestoreTasks");
        let tasks = wait_snapshot(&rx, Duration::from_secs(3), |tasks| {
            tasks.len() == 2
                && tasks
                    .iter()
                    .all(|task| task.state == TaskState::Error && task.disconnected)
        });
        assert!(tasks.iter().all(|task| task.pid.is_some()));
        assert!(control.signals().is_empty(), "恢复拒绝不得发送信号");
        // 退出 Detach：保存队列（Error + 存活断开身份），不杀/不发信号。
        tx.send(QueueCommand::Detach).expect("发送 Detach");
        wait_finished(&rx);
        assert!(
            control.signals().is_empty(),
            "Detach 退出不得向根拒绝任务发送信号"
        );
        let saved = load_saved_tasks(&dir);
        assert_eq!(saved.len(), 2);
        assert!(
            saved.iter().all(|task| task.state == TaskState::Running),
            "v3 只为 Running/Paused 持久化恢复身份（不改 persistence），落盘以 Running 代理"
        );
        let saved_pids: Vec<u32> = saved
            .iter()
            .filter_map(|task| task.saved_process.as_ref().map(|process| process.pid))
            .collect();
        assert_eq!(
            saved_pids.len(),
            2,
            "退出快照必须保留可监控身份（不得丢失存活进程）"
        );
        // 下次启动恢复：重新接上断开监控（Error 保持、身份保留、不发送信号）。
        let (tx2, rx2) =
            start_engine_with_roots_and_control(&dir, vec![root.clone()], control.clone());
        let tasks2 = wait_snapshot(&rx2, Duration::from_secs(3), |tasks| {
            tasks.len() == 2
                && tasks.iter().all(|task| {
                    task.state == TaskState::Error && task.disconnected && task.pid.is_some()
                })
        });
        assert!(tasks2.iter().any(|task| task.pid == Some(9411)));
        assert!(tasks2.iter().any(|task| task.pid == Some(9412)));
        assert!(
            control.signals().is_empty(),
            "重启恢复不得向根拒绝任务发送信号"
        );
        // 监控：9411 进程消失 → PollDisconnected 判定已停止；9412 仍保留断开监控。
        control.remove_identity(9411);
        tx2.send(QueueCommand::PollDisconnected)
            .expect("发送 PollDisconnected");
        let tasks2 = wait_snapshot(&rx2, Duration::from_secs(3), |tasks| {
            tasks.iter().any(|task| {
                task.name == "paused-error"
                    && task.state == TaskState::Stopped
                    && !task.disconnected
                    && task.pid.is_none()
            }) && tasks.iter().any(|task| {
                task.name == "running-error"
                    && task.state == TaskState::Error
                    && task.disconnected
                    && task.pid == Some(9412)
            })
        });
        assert!(tasks2.iter().any(|task| task.name == "running-error"));
        // 可停：9412 仍存活断开，Stop 发 TERM→KILL 并置已停止。
        tx2.send(QueueCommand::Stop(vec![running_id]))
            .expect("发送 Stop");
        let tasks2 = wait_snapshot(&rx2, Duration::from_secs(5), |tasks| {
            tasks.len() == 2
                && tasks.iter().all(|task| {
                    task.state == TaskState::Stopped && !task.disconnected && task.pid.is_none()
                })
        });
        assert!(tasks2.iter().all(|task| task.state == TaskState::Stopped));
        assert_eq!(
            control.signals(),
            vec![(9412, "TERM"), (9412, "KILL")],
            "Stop 必须终止重启后仍存活的根拒绝进程"
        );
        shutdown(&tx2, &rx2);
    }
}

// ---------------------------------------------------------------------------
// 跨平台单测：处理器核心绑定
//
// 该模块不依赖 `sh`/`/proc`，Windows 上也会执行：验证引擎把核心列表交给子进程端口，
// 并把「进程已退出」静默、真实错误上抛（由引擎写任务日志 + stderr）。
// 平台侧「整树应用 + 回读校验」由 `crates/platform/tests/affinity_windows.rs` 覆盖。
// ---------------------------------------------------------------------------

#[cfg(test)]
mod child_affinity_port_tests {
    use super::{ChildHandle, ExitInfo, LineEvent, apply_child_affinity, format_affinity_cores};
    use super::{ProcessAffinityError, ProcessError};
    use crate::time::Duration;
    use crossbeam_channel::Receiver;
    use std::sync::Mutex;

    /// 记录 set_affinity 调用并可注入结果的假子进程句柄。
    #[derive(Default)]
    struct FakeChild {
        calls: Mutex<Vec<Vec<u32>>>,
        result: Mutex<Option<Result<u64, ProcessAffinityError>>>,
        stdout_rx: Option<Receiver<LineEvent>>,
        stderr_rx: Option<Receiver<LineEvent>>,
    }

    impl FakeChild {
        fn with_result(result: Result<u64, ProcessAffinityError>) -> Self {
            let child = Self::default();
            *child.result.lock().expect("affinity 锁") = Some(result);
            child
        }

        fn calls(&self) -> Vec<Vec<u32>> {
            self.calls.lock().expect("affinity 锁").clone()
        }
    }

    impl ChildHandle for FakeChild {
        fn pid(&self) -> u32 {
            4242
        }
        fn stdout_lines(&self) -> &Receiver<LineEvent> {
            self.stdout_rx.as_ref().expect("stdout 通道")
        }
        fn stderr_lines(&self) -> &Receiver<LineEvent> {
            self.stderr_rx.as_ref().expect("stderr 通道")
        }
        fn try_wait(&mut self) -> Result<Option<ExitInfo>, ProcessError> {
            Ok(None)
        }
        fn wait(&mut self) -> Result<ExitInfo, ProcessError> {
            Ok(ExitInfo::from_code(Some(0)))
        }
        fn suspend(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
        fn resume(&mut self) -> Result<(), ProcessError> {
            Ok(())
        }
        fn terminate_tree(&mut self, _grace: Duration) -> Result<(), ProcessError> {
            Ok(())
        }
        fn set_affinity(&mut self, cores: &[u32]) -> Result<u64, ProcessAffinityError> {
            self.calls.lock().expect("affinity 锁").push(cores.to_vec());
            self.result
                .lock()
                .expect("affinity 锁")
                .clone()
                .unwrap_or(Ok(0xF))
        }
    }

    fn fake_child() -> FakeChild {
        let (tx, rx) = crossbeam_channel::unbounded();
        drop(tx);
        let (tx2, rx2) = crossbeam_channel::unbounded();
        drop(tx2);
        FakeChild {
            stdout_rx: Some(rx),
            stderr_rx: Some(rx2),
            ..FakeChild::default()
        }
    }

    #[test]
    fn affinity_is_forwarded_to_child_handle_with_configured_cores() {
        let mut child = fake_child();
        let mask = apply_child_affinity(&mut child, &[0, 1, 2, 3]).expect("应成功");
        assert_eq!(mask, Some(0xF), "返回实测掩码供日志回读校验");
        assert_eq!(child.calls(), vec![vec![0, 1, 2, 3]]);
    }

    #[test]
    fn affinity_is_noop_without_cores() {
        let mut child = fake_child();
        assert_eq!(apply_child_affinity(&mut child, &[]).unwrap(), None);
        assert!(child.calls().is_empty(), "空核心列表不得调用端口");
    }

    #[test]
    fn affinity_is_silent_for_exited_process_and_reports_other_errors() {
        // 3FUI 只静默 `InvalidOperationException`（进程已退出）。
        let mut gone = FakeChild::with_result(Err(ProcessAffinityError::ProcessGone));
        assert_eq!(apply_child_affinity(&mut gone, &[0]).unwrap(), None);

        let mut failed = FakeChild::with_result(Err(ProcessAffinityError::Other(
            "亲和性未完全生效：期望 0xf，实际 0xffff".to_owned(),
        )));
        let error =
            apply_child_affinity(&mut failed, &[0]).expect_err("真实错误必须上抛给引擎写日志");
        assert!(error.to_string().contains("未完全生效"), "{error}");
    }

    #[test]
    fn affinity_cores_log_text_is_comma_separated() {
        assert_eq!(format_affinity_cores(&[0, 1, 2, 3]), "0,1,2,3");
        assert_eq!(format_affinity_cores(&[]), "");
    }
}

// ---------------------------------------------------------------------------
// 跨平台单测：输出预留
// ---------------------------------------------------------------------------

#[cfg(test)]
mod output_reservation_tests {
    use super::*;
    use crate::preset::{AutoNamingOption, OutputFileParamUsage};
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// 预留/启动失败路径不得启动子进程；被调用即测试失败。
    struct NoSpawnRunner;

    impl ProcessRunner for NoSpawnRunner {
        fn spawn(&self, _spec: SpawnSpec) -> Result<Box<dyn ChildHandle>, ProcessError> {
            panic!("输出预留/启动失败路径不得启动子进程");
        }
    }

    struct MinimalPlanner;

    impl PlanProvider for MinimalPlanner {
        fn plan(
            &self,
            _preset: &PresetV6,
            _input: &Path,
            _output: &Path,
            _media_duration_seconds: Option<f64>,
        ) -> CommandPlan {
            CommandPlan::new(vec![GeneratedStage::new(
                CommandStage::NormalSingle,
                "noop",
            )])
        }

        fn probe_duration(&self, _input: &Path) -> GeneratedStage {
            GeneratedStage::new(CommandStage::ProbeDuration, "probe")
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-reserve-{}-{tag}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("创建测试临时目录");
        dir
    }

    fn engine_for(dir: &Path) -> EngineState {
        let config = EngineConfig::new(
            Arc::new(NoSpawnRunner),
            Arc::new(MinimalPlanner),
            DataPaths::from_root(dir),
        );
        let (tx, _rx) = unbounded();
        EngineState::new(config, tx)
    }

    fn auto_preset() -> PresetV6 {
        PresetV6 {
            output_container: ".mp4".to_owned(),
            auto_naming_option: AutoNamingOption::AppendIncrementNumber,
            ..PresetV6::default()
        }
    }

    fn task_with_output(input: &Path, preset: PresetV6, output: PathBuf) -> Task {
        let mut task = Task::new_preset(input, preset);
        task.output = output;
        task
    }

    fn push_task(state: &mut EngineState, task: Task) -> TaskId {
        let id = task.id.clone();
        state.tasks.push(task);
        id
    }

    #[test]
    fn reserve_output_rejects_output_equal_to_input_without_touching_input() {
        let dir = temp_dir("equals-input");
        let input = dir.join("in.mp4");
        fs::write(&input, b"source").expect("写输入");
        let sub = dir.join("sub");
        fs::create_dir_all(&sub).expect("创建子目录");
        let variant = sub.join("..").join("in.mp4");
        let mut state = engine_for(&dir);
        let id = push_task(
            &mut state,
            task_with_output(&input, PresetV6::default(), variant.clone()),
        );
        assert_eq!(
            state.reserve_output(0),
            Err("输出文件不能与输入文件相同，请修改输出位置或自动命名方式".to_owned())
        );
        assert_eq!(state.tasks[0].output, variant, "拒绝时不得改写任务输出");
        assert_eq!(fs::read(&input).expect("输入仍可读"), b"source");
        assert_eq!(state.tasks[0].state, TaskState::Pending);
        // begin_task 走统一失败收尾：Error + 日志 + 启动准备异常，不启动子进程。
        assert!(!state.begin_task(&id));
        assert_eq!(state.tasks[0].state, TaskState::Error);
        assert_eq!(
            state.tasks[0].startup_error(),
            Some("输出文件不能与输入文件相同，请修改输出位置或自动命名方式")
        );
        assert!(state.tasks[0].log.entries.iter().any(|entry| {
            entry
                .text
                .contains("输出文件不能与输入文件相同，请修改输出位置或自动命名方式")
        }));
        assert_eq!(fs::read(&input).expect("输入未被触碰"), b"source");
        assert_eq!(state.tasks[0].output, variant);

        // 尾分隔符变体：比较键忽略尾部 `/`。
        let trailing = PathBuf::from(format!("{}/", input.display()));
        let mut state = engine_for(&dir);
        push_task(
            &mut state,
            task_with_output(&input, PresetV6::default(), trailing),
        );
        assert!(
            state.reserve_output(0).is_err(),
            "尾分隔符变体仍指向输入文件，必须拒绝"
        );
        assert_eq!(fs::read(&input).expect("输入未被触碰"), b"source");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = dir.join("link");
            symlink(&dir, &link).expect("创建符号链接");
            let symlink_output = link.join("in.mp4");
            let mut state = engine_for(&dir);
            push_task(
                &mut state,
                task_with_output(&input, PresetV6::default(), symlink_output),
            );
            assert!(
                state.reserve_output(0).is_err(),
                "通过符号链接目录指向输入也必须拒绝"
            );
            assert_eq!(fs::read(&input).expect("输入未被触碰"), b"source");
        }
    }

    #[test]
    fn reserve_output_allows_output_equal_to_input_for_custom_or_non_normal() {
        let dir = temp_dir("equals-exceptions");
        let input = dir.join("in.mp4");
        fs::write(&input, b"source").expect("写输入");
        let presets = [
            PresetV6 {
                custom_full_command: "-c copy".to_owned(),
                ..PresetV6::default()
            },
            PresetV6 {
                output_file_param_usage: OutputFileParamUsage::NoAttach,
                ..PresetV6::default()
            },
            PresetV6 {
                output_file_param_usage: OutputFileParamUsage::DeclareDiscardOutput,
                ..PresetV6::default()
            },
        ];
        for preset in presets {
            let mut state = engine_for(&dir);
            push_task(&mut state, task_with_output(&input, preset, input.clone()));
            assert_eq!(state.reserve_output(0), Ok(()));
            assert_eq!(fs::read(&input).expect("输入仍可读"), b"source");
        }
    }

    #[test]
    fn reserve_output_manual_conflict_checks_running_or_executing_tasks_only() {
        let dir = temp_dir("manual-conflict");
        let input = dir.join("in.mp4");
        let other_input = dir.join("other.mp4");
        let output = dir.join("out.mp4");
        let variant = dir.join("sub").join("..").join("out.mp4");
        fs::create_dir_all(dir.join("sub")).expect("创建子目录");
        // 运行中（正在执行）→ 阻止；比较键覆盖 `sub/..` 变体。
        let mut state = engine_for(&dir);
        let mut other = task_with_output(&other_input, PresetV6::default(), variant.clone());
        assert!(other.begin_execution().is_valid());
        push_task(&mut state, other);
        push_task(
            &mut state,
            task_with_output(&input, PresetV6::default(), output.clone()),
        );
        assert_eq!(
            state.reserve_output(1),
            Err(format!(
                "另一个任务正在写入同一输出文件：{}",
                output.display()
            ))
        );
        // 已完成 / 已停止 / 错误 / 待自动开始 → 不阻止手动输出。
        for state_after in ["completed", "stopped", "error", "pending"] {
            let mut state = engine_for(&dir);
            let mut other = task_with_output(&other_input, PresetV6::default(), variant.clone());
            match state_after {
                "completed" => other.state = TaskState::Completed,
                "stopped" => {
                    let token = other.begin_execution();
                    assert!(token.is_valid());
                    assert!(other.request_stop());
                    assert!(other.finish_execution(token));
                }
                "error" => {
                    let token = other.begin_execution();
                    assert!(token.is_valid());
                    assert!(other.mark_failed());
                    assert!(other.finish_execution(token));
                }
                "pending" => {
                    other.allow_auto_start = true;
                }
                _ => unreachable!(),
            }
            push_task(&mut state, other);
            push_task(
                &mut state,
                task_with_output(&input, PresetV6::default(), output.clone()),
            );
            assert_eq!(
                state.reserve_output(1),
                Ok(()),
                "{state_after} 任务不占据运行中的输出"
            );
        }
        // 断开（恢复进程仍在运行）或「已停止但仍执行（停止清理中）」→ 阻止。
        for disconnected in [false, true] {
            let mut state = engine_for(&dir);
            let mut other = task_with_output(&other_input, PresetV6::default(), variant.clone());
            assert!(other.begin_execution().is_valid());
            if disconnected {
                other.executing = false;
                other.disconnected = true;
                other.state = TaskState::Running;
            } else {
                assert!(other.request_stop());
                assert_eq!(other.state, TaskState::Stopped);
                assert!(other.is_executing());
            }
            push_task(&mut state, other);
            push_task(
                &mut state,
                task_with_output(&input, PresetV6::default(), output.clone()),
            );
            assert_eq!(
                state.reserve_output(1),
                Err(format!(
                    "另一个任务正在写入同一输出文件：{}",
                    output.display()
                )),
                "disconnected={disconnected} 必须视为占用输出"
            );
        }
    }

    #[test]
    fn reserve_output_auto_naming_avoids_running_reserved_and_existing_directory() {
        let preset = auto_preset();
        // in~1 运行中、in~2 待自动开始（参与自动调度）、in~3 被目录占用、
        // in~4 待启动但完成后不参与自动调度（不预留）→ 选中 in~4。
        let dir = temp_dir("auto-avoid");
        fs::create_dir_all(dir.join("in~3.mp4")).expect("占用目录");
        let mut state = engine_for(&dir);
        let mut running =
            task_with_output(&dir.join("run.mp4"), preset.clone(), dir.join("in~1.mp4"));
        assert!(running.begin_execution().is_valid());
        push_task(&mut state, running);
        let mut pending_auto =
            task_with_output(&dir.join("p.mp4"), preset.clone(), dir.join("in~2.mp4"));
        pending_auto.allow_auto_start = true;
        pending_auto.schedule_after_completion = true;
        push_task(&mut state, pending_auto);
        let mut pending_non_participating =
            task_with_output(&dir.join("n.mp4"), preset.clone(), dir.join("in~4.mp4"));
        pending_non_participating.allow_auto_start = true;
        pending_non_participating.schedule_after_completion = false;
        push_task(&mut state, pending_non_participating);
        let mut pending_non_auto =
            task_with_output(&dir.join("na.mp4"), preset.clone(), dir.join("in~5.mp4"));
        pending_non_auto.allow_auto_start = false;
        push_task(&mut state, pending_non_auto);
        let index = state.tasks.len();
        push_task(
            &mut state,
            task_with_output(&dir.join("in.mp4"), preset.clone(), PathBuf::new()),
        );
        assert_eq!(state.reserve_output(index), Ok(()));
        assert_eq!(state.tasks[index].output, dir.join("in~4.mp4"));
        assert!(state.tasks[index].output_auto_named);

        // 不可自动开始的待启动任务（in~4）不预留 → 直接选中 in~4。
        let dir2 = temp_dir("auto-avoid-nonauto");
        fs::create_dir_all(dir2.join("in~3.mp4")).expect("占用目录");
        let mut state = engine_for(&dir2);
        let mut running =
            task_with_output(&dir2.join("run.mp4"), preset.clone(), dir2.join("in~1.mp4"));
        assert!(running.begin_execution().is_valid());
        push_task(&mut state, running);
        push_task(
            &mut state,
            task_with_output(&dir2.join("p.mp4"), preset.clone(), dir2.join("in~2.mp4")),
        );
        let mut pending_non_auto =
            task_with_output(&dir2.join("na.mp4"), preset.clone(), dir2.join("in~4.mp4"));
        pending_non_auto.allow_auto_start = false;
        push_task(&mut state, pending_non_auto);
        let index = state.tasks.len();
        push_task(
            &mut state,
            task_with_output(&dir2.join("in.mp4"), preset, PathBuf::new()),
        );
        assert_eq!(state.reserve_output(index), Ok(()));
        assert_eq!(
            state.tasks[index].output,
            dir2.join("in~4.mp4"),
            "不参与自动调度的待启动任务不预留输出"
        );
    }

    #[test]
    fn reserve_output_uses_native_case_rules() {
        let dir = temp_dir("native-case");
        let input = dir.join("in.mp4");
        let other_input = dir.join("other.mp4");
        let out_lower = dir.join("out.mp4");
        let mut state = engine_for(&dir);
        let mut other = task_with_output(&other_input, PresetV6::default(), out_lower);
        assert!(other.begin_execution().is_valid());
        push_task(&mut state, other);
        #[cfg(not(windows))]
        {
            // Unix 大小写敏感：仅大小写不同的输出不是同一文件。
            push_task(
                &mut state,
                task_with_output(&input, PresetV6::default(), dir.join("OUT.MP4")),
            );
            assert_eq!(state.reserve_output(1), Ok(()));
        }
        #[cfg(windows)]
        {
            // Windows 大小写/分隔符不敏感：必须拒绝同一输出的变体。
            for variant in [
                dir.join("OUT.MP4"),
                PathBuf::from(format!("{}/out.mp4", dir.display())),
            ] {
                let mut state = engine_for(&dir);
                let mut other =
                    task_with_output(&other_input, PresetV6::default(), dir.join("out.mp4"));
                assert!(other.begin_execution().is_valid());
                push_task(&mut state, other);
                push_task(
                    &mut state,
                    task_with_output(&input, PresetV6::default(), variant.clone()),
                );
                assert_eq!(
                    state.reserve_output(1),
                    Err(format!(
                        "另一个任务正在写入同一输出文件：{}",
                        variant.display()
                    )),
                    "Windows 变体必须视为同输出：{}",
                    variant.display()
                );
            }
        }
    }

    #[test]
    fn reserve_output_recomputes_auto_named_output_and_keeps_manual_output() {
        let dir = temp_dir("recompute");
        let input = dir.join("in.mp4");
        fs::write(dir.join("in~1.mp4"), b"existing").expect("占用旧自动命名输出");
        let mut state = engine_for(&dir);
        let mut task = task_with_output(&input, auto_preset(), dir.join("in~1.mp4"));
        task.output_auto_named = true;
        push_task(&mut state, task);
        assert_eq!(state.reserve_output(0), Ok(()));
        assert_eq!(
            state.tasks[0].output,
            dir.join("in~2.mp4"),
            "每次启动按当前占用重算自动命名"
        );
        assert!(state.tasks[0].output_auto_named);
        assert!(dir.join("in~1.mp4").is_file());
        // 手动指定输出（非自动命名）即使已存在也保持不变。
        let manual = dir.join("manual.mp4");
        fs::write(&manual, b"manual").expect("写手动输出");
        let mut state = engine_for(&dir);
        push_task(
            &mut state,
            task_with_output(&input, auto_preset(), manual.clone()),
        );
        assert_eq!(state.reserve_output(0), Ok(()));
        assert_eq!(state.tasks[0].output, manual);
        assert!(!state.tasks[0].output_auto_named);
        assert_eq!(fs::read(&manual).expect("手动输出未被触碰"), b"manual");
    }

    #[test]
    fn reserve_output_rejects_missing_container_or_output_only_for_normal_preset_output() {
        let dir = temp_dir("no-container");
        let input = dir.join("in.mp4");
        // 常规输出 + 无完全自己写：空输出/无容器 → 拒绝。
        let mut state = engine_for(&dir);
        push_task(
            &mut state,
            task_with_output(&input, PresetV6::default(), PathBuf::new()),
        );
        assert_eq!(
            state.reserve_output(0),
            Err("未指定输出文件或输出容器，无法开始任务".to_owned())
        );
        assert!(state.tasks[0].output.as_os_str().is_empty());
        assert!(!state.tasks[0].output_auto_named);
        // 非正常输出用法 / 完全自己写 / 无预设（命令行任务）→ 不失败、不预留。
        let mut command_task = Task::new_command_line("命令行任务", vec!["-version".to_owned()]);
        command_task.input = input.clone();
        let allowed = [
            task_with_output(
                &input,
                PresetV6 {
                    output_file_param_usage: OutputFileParamUsage::NoAttach,
                    ..PresetV6::default()
                },
                PathBuf::new(),
            ),
            task_with_output(
                &input,
                PresetV6 {
                    output_file_param_usage: OutputFileParamUsage::DeclareDiscardOutput,
                    ..PresetV6::default()
                },
                PathBuf::new(),
            ),
            task_with_output(
                &input,
                PresetV6 {
                    custom_full_command: "-c copy".to_owned(),
                    ..PresetV6::default()
                },
                PathBuf::new(),
            ),
            command_task,
        ];
        for task in allowed {
            let mut state = engine_for(&dir);
            push_task(&mut state, task);
            assert_eq!(state.reserve_output(0), Ok(()));
            assert!(state.tasks[0].output.as_os_str().is_empty());
            assert!(!state.tasks[0].output_auto_named);
        }
    }

    #[test]
    fn other_task_uses_output_checks_disconnected_and_executing_flags() {
        let dir = temp_dir("other-task-flags");
        let current = TaskId::from_string("current");
        let candidate = dir.join("out.mp4");
        let mut other = task_with_output(&dir.join("in.mp4"), auto_preset(), candidate.clone());
        other.state = TaskState::Stopped;
        other.executing = false;
        other.disconnected = true;
        assert!(
            crate::queue::output_safety::other_task_uses_output(
                std::slice::from_ref(&other),
                &current,
                &candidate
            ),
            "恢复进程仍在运行必须阻止清理"
        );
        other.disconnected = false;
        assert!(!crate::queue::output_safety::other_task_uses_output(
            std::slice::from_ref(&other),
            &current,
            &candidate
        ));
        other.executing = true;
        assert!(
            crate::queue::output_safety::other_task_uses_output(
                std::slice::from_ref(&other),
                &current,
                &candidate
            ),
            "仍在执行的其他任务必须阻止清理"
        );
    }
}

// ---------------------------------------------------------------------------
// 跨平台单测：报废输出清理
//
// 回收站与永久删除都以闭包注入，因此不依赖 Windows 回收站/交互桌面即可验证
// 「进回收站 → 不走永久删除」「回退永久删除」「非 .mp4 不清理」三条路径。
// ---------------------------------------------------------------------------

#[cfg(test)]
mod failed_output_cleanup_tests {
    use super::{FailedOutputDelete, cleanup_failed_output_file};
    use crate::preset::{CommandStage, OutputFileParamUsage, PresetV6};
    use crate::queue::output_safety::cleanup_candidate_for_stage;
    use std::cell::RefCell;
    use std::path::{Path, PathBuf};

    /// 记录调用次数的假端口。
    struct Probes {
        recycle_calls: RefCell<Vec<PathBuf>>,
        remove_calls: RefCell<Vec<PathBuf>>,
    }

    impl Probes {
        fn new() -> Self {
            Self {
                recycle_calls: RefCell::new(Vec::new()),
                remove_calls: RefCell::new(Vec::new()),
            }
        }
    }

    fn output_path() -> PathBuf {
        PathBuf::from("/outputs/报废 输出.mp4")
    }

    #[test]
    fn recycle_success_does_not_fall_back_to_permanent_delete() {
        let probes = Probes::new();
        let path = output_path();
        let recycle = |target: &Path| {
            probes.recycle_calls.borrow_mut().push(target.to_path_buf());
            true
        };
        let remove = |target: &Path| {
            probes.remove_calls.borrow_mut().push(target.to_path_buf());
            Ok(())
        };
        let cleanup = cleanup_failed_output_file(
            FailedOutputDelete::RecycleBin,
            "失败",
            &path,
            Some(&recycle),
            &remove,
        );
        assert_eq!(
            probes.recycle_calls.borrow().len(),
            1,
            "回收站端口必须被调用一次"
        );
        assert_eq!(
            probes.recycle_calls.borrow().first(),
            Some(&path),
            "回收站端口应收到输出路径"
        );
        assert!(
            probes.remove_calls.borrow().is_empty(),
            "回收站成功时不得再走永久删除"
        );
        assert!(!cleanup.permanent_remove_attempted);
        let message = cleanup.message.expect("回收站成功应写日志");
        assert!(message.contains("删除到回收站"), "{message}");
        assert!(
            !message.contains("永久删除"),
            "不应出现永久删除文案：{message}"
        );
    }

    #[test]
    fn recycle_failure_falls_back_to_permanent_delete_with_clear_log() {
        let probes = Probes::new();
        let path = output_path();
        let recycle = |target: &Path| {
            probes.recycle_calls.borrow_mut().push(target.to_path_buf());
            false
        };
        let remove = |target: &Path| {
            probes.remove_calls.borrow_mut().push(target.to_path_buf());
            Ok(())
        };
        let cleanup = cleanup_failed_output_file(
            FailedOutputDelete::RecycleBin,
            "手动停止",
            &path,
            Some(&recycle),
            &remove,
        );
        assert_eq!(
            probes.remove_calls.borrow().len(),
            1,
            "回退时应永久删除一次"
        );
        assert!(cleanup.permanent_remove_attempted);
        let message = cleanup.message.expect("回退应写日志");
        assert!(message.contains("回退永久删除"), "{message}");
        assert!(message.contains("手动停止"), "日志应带清理原因：{message}");
    }

    #[test]
    fn recycle_failure_with_already_removed_file_still_logs_fallback() {
        // 回收站端口返回 false 的典型原因是 shell32 已静默永久删除（无法写 `$Recycle.Bin`）。
        // 回退时文件已不存在不是「删除失败」，日志必须仍是「回退永久删除」。
        let probes = Probes::new();
        let path = output_path();
        let recycle = |target: &Path| {
            probes.recycle_calls.borrow_mut().push(target.to_path_buf());
            false
        };
        let remove = |target: &Path| {
            probes.remove_calls.borrow_mut().push(target.to_path_buf());
            Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "系统找不到指定的文件。",
            ))
        };
        let cleanup = cleanup_failed_output_file(
            FailedOutputDelete::RecycleBin,
            "失败",
            &path,
            Some(&recycle),
            &remove,
        );
        assert_eq!(
            probes.remove_calls.borrow().len(),
            1,
            "回退仍应尝试永久删除"
        );
        assert!(cleanup.permanent_remove_attempted);
        let message = cleanup.message.expect("回退应写日志");
        assert!(message.contains("回退永久删除"), "{message}");
        assert!(
            !message.contains("失败："),
            "文件已被 shell 永久删除时不得记成删除失败：{message}"
        );
    }

    #[test]
    fn permanently_mode_skips_recycle_port() {
        let probes = Probes::new();
        let path = output_path();
        let recycle = |target: &Path| {
            probes.recycle_calls.borrow_mut().push(target.to_path_buf());
            true
        };
        let remove = |target: &Path| {
            probes.remove_calls.borrow_mut().push(target.to_path_buf());
            Ok(())
        };
        let cleanup = cleanup_failed_output_file(
            FailedOutputDelete::Permanently,
            "失败",
            &path,
            Some(&recycle),
            &remove,
        );
        assert!(
            probes.recycle_calls.borrow().is_empty(),
            "永久删除模式不得调用回收站"
        );
        assert_eq!(probes.remove_calls.borrow().len(), 1);
        assert!(
            cleanup
                .message
                .expect("永久删除应写日志")
                .contains("已永久删除")
        );
    }

    #[test]
    fn do_nothing_mode_has_no_side_effects() {
        let probes = Probes::new();
        let path = output_path();
        let recycle = |target: &Path| {
            probes.recycle_calls.borrow_mut().push(target.to_path_buf());
            true
        };
        let remove = |target: &Path| {
            probes.remove_calls.borrow_mut().push(target.to_path_buf());
            Ok(())
        };
        let cleanup = cleanup_failed_output_file(
            FailedOutputDelete::DoNothing,
            "失败",
            &path,
            Some(&recycle),
            &remove,
        );
        assert!(probes.recycle_calls.borrow().is_empty());
        assert!(probes.remove_calls.borrow().is_empty());
        assert_eq!(cleanup.message, None);
    }

    #[test]
    fn non_mp4_output_is_never_cleaned() {
        // 3FUI 只清理 `.mp4`：`.mkv`/`.mov` 等一律不删（对照用例；条件由
        // `cleanup_candidate_for_stage` 统一判定，旧 `should_cleanup_failed_output` 已由阶段候选取代）。
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-cleanup-non-mp4-{}-{}",
            std::process::id(),
            crate::time::SystemTime::now()
                .duration_since(crate::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let input = dir.join("in.mp4");
        let preset = PresetV6 {
            output_file_param_usage: OutputFileParamUsage::Normal,
            custom_full_command: String::new(),
            ..PresetV6::default()
        };
        let candidate = |stage, output: &Path| {
            cleanup_candidate_for_stage(
                Some(&preset),
                FailedOutputDelete::Permanently,
                stage,
                output,
                &input,
            )
        };
        // 非 `.mp4` 在普通单次与二压第二遍都不清理。
        for stage in [CommandStage::NormalSingle, CommandStage::TwoPassSecond] {
            assert_eq!(candidate(stage, &dir.join("out.mkv")), None);
            assert_eq!(candidate(stage, &dir.join("out.mov")), None);
        }
        // 大写 `.MP4` 且阶段开始不存在 → 候选。
        let mp4 = dir.join("out.MP4");
        assert_eq!(
            candidate(CommandStage::NormalSingle, &mp4),
            Some(mp4.clone())
        );
        // 阶段开始已存在 / 等于输入 / 非绝对 → 无候选。
        std::fs::write(&mp4, b"exists").expect("写已存在输出");
        assert_eq!(candidate(CommandStage::NormalSingle, &mp4), None);
        assert_eq!(
            candidate(CommandStage::NormalSingle, &dir.join("same.mp4")),
            Some(dir.join("same.mp4"))
        );
        assert_eq!(
            cleanup_candidate_for_stage(
                Some(&preset),
                FailedOutputDelete::Permanently,
                CommandStage::NormalSingle,
                &dir.join("in.mp4"),
                &input,
            ),
            None,
            "输出==输入不得产生候选"
        );
        assert_eq!(
            candidate(CommandStage::NormalSingle, Path::new("relative.mp4")),
            None
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
