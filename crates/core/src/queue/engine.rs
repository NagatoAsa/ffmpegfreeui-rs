//! 队列调度引擎：单所有者线程 + 跨 beam-channel 命令/事件。
//!
//! 设计要点（§2/§6/§7/§9）：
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
//!   失败输出只在「本任务本次创建」时按配置删除；
//! - 公平调度：自动调度带起始索引，先 `[start,N)` 后回绕 `[0,start)`，遇「允许自动启动+
//!   已停止+停止清理中」任务停住并记录，完成回调按 `IndexOf(task)` 续调度（3FUI 编码队列_v6.vb:591-695）；
//! - 队列持久化：启动静默恢复 `QueueTasks.json`（无新文件时迁移旧
//!   `QueuePendingTasks_v6.json`）；结构/状态/进度变化 500ms 去抖写盘([`QUEUE_SAVE_DEBOUNCE`])、
//!   进程启动写 PID 后立即保存、退出/Detach 前立即保存；坏文件保留原文件并发
//!   [`QueueEvent::QueueLoadFailed`]，不阻塞启动（3FUI 编码队列持久化_v6.vb）；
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

use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use serde::{Deserialize, Serialize};

use crate::preset::{CommandStage, PresetV6};
use crate::queue::cache;
use crate::queue::log::{LatestProgress, LogBuffer, LogEntry};
use crate::queue::progress::{
    ClipInfo, MediaDurationHint, Progress, ProgressParser, calculate_effective_total,
    extract_duration_seconds, format_size,
};
use crate::queue::{ExecToken, Step, StepState, Task, TaskId, TaskState, stage_display_name};
use crate::settings::{DataPaths, FailedOutputDelete, TaskNameObfuscation};

/// 进度事件节流间隔（每任务 ≤10Hz）。
pub const PROGRESS_EVENT_INTERVAL: Duration = Duration::from_millis(100);

/// 队列持久化写盘去抖周期（3FUI `请求保存队列` 的 `Timer.Change(500, ...)`）。
pub const QUEUE_SAVE_DEBOUNCE: Duration = Duration::from_millis(500);

/// 断开任务内部轮询周期（3FUI 恢复监视器 `New Timer(..., 2000)`，持久化_v6.vb:199）。
pub const DISCONNECT_POLL_INTERVAL: Duration = Duration::from_secs(2);

/// 断开任务内部轮询首检延迟（3FUI 恢复监视器首次 `1000`ms，持久化_v6.vb:199）。
pub const DISCONNECT_POLL_INITIAL_DELAY: Duration = Duration::from_secs(1);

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
    /// 保存时输出大小（KB；3FUI `恢复输出大小KB`）。
    pub saved_output_kb: u64,
}

/// [`RestoredProcess`] 的别名（对外文档/任务书用名，同一类型）。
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

    /// 运行时更新 ffmpeg/ffprobe 路径（设置热重载）。
    ///
    /// 默认实现忽略：固定/测试计划端口通常把可执行文件路径写死在阶段里；
    /// 生产计划端口（platform 的 `CorePlanProvider`）必须实现，否则设置页修改
    /// 路径后新任务仍会启动旧 ffmpeg（而界面/日志显示新路径）。
    fn update_programs(&self, _ffmpeg: &Path, _ffprobe: &Path) {}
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
    /// ffmpeg 可执行文件。
    pub ffmpeg: PathBuf,
    /// ffprobe 可执行文件。
    pub ffprobe: PathBuf,
    /// ffmpeg 进程显示名（3FUI `获取FFmpeg进程文件名`）。
    pub ffmpeg_display: String,
    /// ffprobe 进程显示名。
    pub ffprobe_display: String,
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
    pub preset: Option<PresetV6>,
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
                .map(|step| step_command_text(step, config))
                .collect(),
            preset: task.preset.clone(),
            command_line_args: task.command_line.clone(),
        }
    }
}

/// 单个步骤的实际执行命令行文本（3FUI `获取步骤执行命令行`）。
///
/// 步骤已实际启动（`实际执行文件名` 非空）时用实际进程名 + 实际参数；
/// 尚未启动按当前设置的进程名生成。
fn step_command_text(step: &Step, config: &EngineConfig) -> String {
    if !step.actual_program.trim().is_empty() {
        let program = crate::queue::format_process_name(&step.actual_program);
        let args = step.actual_args.trim();
        return if args.is_empty() {
            program
        } else {
            format!("{program} {args}")
        };
    }
    let (program, args) = actual_command_parts(config, step.stage, &step.command_line);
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
    stage: CommandStage,
    display: &str,
) -> (String, String) {
    (program_display(config, stage), display.to_owned())
}

/// 阶段对应的进程显示名（3FUI `获取FFmpeg进程文件名` / `获取FFprobe进程文件名`）。
fn program_display(config: &EngineConfig, stage: CommandStage) -> String {
    let program = if stage == CommandStage::ProbeDuration {
        config.ffprobe_display.as_str()
    } else {
        config.ffmpeg_display.as_str()
    };
    crate::queue::format_process_name(program)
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
    /// 断开任务的进程已消失（状态改「已停止」+ 清 PID）：UI 立即刷新该行。
    TaskDisconnected {
        /// 任务 ID。
        id: TaskId,
    },
    /// 队列持久化文件加载失败（坏 JSON/版本不符）。
    ///
    /// 3FUI `恢复持久化队列` 抛 `InvalidDataException` 由 UI 弹窗；
    /// 引擎**保留原文件、不阻塞启动**，由 app 决定如何提示（不静默清洗）。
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
    /// ffmpeg 可执行文件。
    pub ffmpeg: PathBuf,
    /// ffprobe 可执行文件。
    pub ffprobe: PathBuf,
    /// 子进程工作目录（`None` 继承当前目录）。
    pub work_dir: Option<PathBuf>,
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
    /// ffmpeg 进程显示名（3FUI 设置里的进程文件名，空则回退 `ffmpeg`）。
    pub ffmpeg_display: String,
    /// ffprobe 进程显示名。
    pub ffprobe_display: String,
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
            ffmpeg: PathBuf::from("ffmpeg"),
            ffprobe: PathBuf::from("ffprobe"),
            work_dir: None,
            tick: Duration::from_millis(50),
            concurrency_setting: 0,
            auto_start: true,
            log_keep: 500,
            progress_log_keep: 0,
            stop_grace: Duration::from_secs(2),
            failed_output_delete: FailedOutputDelete::RecycleBin,
            ffmpeg_display: "ffmpeg".to_owned(),
            ffprobe_display: "ffprobe".to_owned(),
            affinity_cores: Vec::new(),
            task_name_obfuscation: TaskNameObfuscation::None,
            process_control: Arc::new(SystemProcessControl::new()),
            recycle: None,
            disconnect_poll_initial_delay: DISCONNECT_POLL_INITIAL_DELAY,
            disconnect_poll_interval: DISCONNECT_POLL_INTERVAL,
        }
    }

    /// 缩短/调整断开任务内部轮询（测试用；生产保持 3FUI 的 1000/2000ms）。
    pub fn with_disconnect_poll(mut self, initial_delay: Duration, interval: Duration) -> Self {
        self.disconnect_poll_initial_delay = initial_delay;
        self.disconnect_poll_interval = interval;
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

    /// 设置 ffmpeg/ffprobe 路径。
    pub fn with_programs(
        mut self,
        ffmpeg: impl Into<PathBuf>,
        ffprobe: impl Into<PathBuf>,
    ) -> Self {
        self.ffmpeg = ffmpeg.into();
        self.ffprobe = ffprobe.into();
        self
    }

    /// 设置并发设置原始值。
    pub fn with_concurrency_setting(mut self, setting: u32) -> Self {
        self.concurrency_setting = setting;
        self
    }

    /// 设置工作目录。
    pub fn with_work_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.work_dir = Some(dir.into());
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

#[derive(Debug, Default, Clone, Copy)]
struct RunStats {
    completed: usize,
    errors: usize,
}

/// 运行中任务的引擎私有上下文。
struct RunningTask {
    token: ExecToken,
    child: Option<Box<dyn ChildHandle>>,
    parser: ProgressParser,
    cleanup: TempCleanup,
    output_preexisted: bool,
    plan_stages: Vec<GeneratedStage>,
    last_progress_emit: Instant,
    progress_dirty: bool,
    last_log_seq: u64,
    /// 上次发送日志时的结构版本（变化时发送全量重建快照）。
    last_structure_version: u64,
    /// 上次发送的最近进度行序号（`None` = 尚未发送/当前无进度行）。
    last_progress_seq: Option<u64>,
}

struct EngineState {
    config: EngineConfig,
    event_tx: Sender<QueueEvent>,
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
    /// 队列是否有未写盘的变化（结构/状态/进度；500ms 去抖保存用）。
    queue_dirty: bool,
    /// 上次成功/尝试写盘时间（3FUI 500ms 去抖）。
    last_queue_save: Instant,
    /// 恢复期抑制写盘/自动调度（3FUI `正在恢复队列`）。
    restoring: bool,
    /// 断开任务内部轮询的下次到期时间（3FUI 恢复监视器 1000/2000ms）。
    disconnect_poll_deadline: Instant,
    /// 持久化文件加载失败（坏 JSON/版本不符）：保留原文件，禁止自动覆盖/删除，
    /// 自动保存跳过并等待人工处理（可用 [`QueueEvent::QueueLoadFailed`] 提示）。
    queue_load_error: Option<String>,
    /// 旧未处理任务缓存必须保留（迁移失败/坏旧缓存/合法空新文件）：
    /// 退出时**不得**用空队列覆盖旧缓存，也不得无条件删除（重要）。
    legacy_cache_keep: bool,
}

/// 报废输出清理的判定：空路径/非本次创建/等于输入/非 `.mp4`/文件不存在 → 不清理。
///
/// `output_is_file` 由调用方传入（生产为 `Path::is_file()`），便于纯函数单测。
fn should_cleanup_failed_output(
    output: &Path,
    input: &Path,
    output_preexisted: bool,
    output_is_file: bool,
) -> bool {
    !output_preexisted
        && !output.as_os_str().is_empty()
        && output_is_file
        && output != input
        && output
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("mp4"))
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

/// 视频预设未写输出容器时的回退容器（与 3FUI 面板「输出容器」默认一致）。
pub const DEFAULT_VIDEO_OUTPUT_CONTAINER: &str = ".mp4";

/// 计算输出路径；视频预设未写容器时用面板默认容器 `.mp4` 再算一次。
///
/// 3FUI 内置「仅包含视频参数」类预设（`x264 最终压制 8bit 兼容` 等）**不写**输出容器，
/// 由面板的「输出容器」下拉框提供（默认 `.mp4`）。命令行启动参数（`-i + --preset-file`）
/// 没有面板，历史实现因此算出空输出路径 → ffmpeg 以空参数结束 → 任务立即失败。
/// 这里通过「带默认容器的预设副本再算一次」复用全部自动命名/去重规则，
/// 返回 `(路径, 使用的回退容器)`，由调用方写日志说明规则。
fn compute_output_path_with_video_fallback(
    preset: &crate::preset::PresetV6,
    input: &Path,
    reserved: &HashSet<PathBuf>,
    now: SystemTime,
) -> (PathBuf, Option<&'static str>) {
    let path = crate::command::output::compute_output_path(preset, input, reserved, now);
    if !path.as_os_str().is_empty() {
        return (path, None);
    }
    let is_video = matches!(
        preset.video_encoder_type,
        crate::preset::VideoEncoderType::Video
    );
    if !is_video || !preset.output_container.trim().is_empty() {
        return (path, None);
    }
    let mut fallback = preset.clone();
    fallback.output_container = DEFAULT_VIDEO_OUTPUT_CONTAINER.to_owned();
    let fallback_path =
        crate::command::output::compute_output_path(&fallback, input, reserved, now);
    if fallback_path.as_os_str().is_empty() {
        (fallback_path, None)
    } else {
        (fallback_path, Some(DEFAULT_VIDEO_OUTPUT_CONTAINER))
    }
}

impl EngineState {
    fn new(config: EngineConfig, event_tx: Sender<QueueEvent>) -> Self {
        let auto_start_enabled = config.auto_start;
        let disconnect_poll_initial_delay = config.disconnect_poll_initial_delay;
        Self {
            config,
            event_tx,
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
            queue_dirty: false,
            last_queue_save: Instant::now(),
            restoring: false,
            disconnect_poll_deadline: Instant::now() + disconnect_poll_initial_delay,
            queue_load_error: None,
            legacy_cache_keep: false,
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
            // 500ms 去抖保存（结构/状态/进度脏标记；恢复期抑制）。
            self.maybe_flush_queue_save();
            self.flush_events();
            if self.shutdown.is_some() && self.running.is_empty() {
                break;
            }
        }
        self.finish();
    }

    /// 启动静默恢复（3FUI `FormMain_v6_Shown → 恢复持久化队列`）：
    ///
    /// - `QueueTasks.json` 存在 → 逐项恢复（保留 TaskId，不自动开始/调度；Running/Paused
    ///   按 PID 身份判定断开/已停止），成功后删除旧未处理任务缓存(3FUI :204)；
    /// - 无新文件 → 迁移旧 `QueuePendingTasks_v6.json`(3FUI :120,:209-213)后删旧文件；
    /// - 坏 JSON/版本不符 → **保留原文件**、发 [`QueueEvent::QueueLoadFailed`]、不阻塞启动，
    ///   且本会话禁止自动写盘（避免覆盖用户数据）。
    fn startup(&mut self) {
        self.restoring = true;
        let mut restored_event: Option<(usize, usize)> = None;
        let mut migrated = false;
        let legacy_cache_path = cache::cache_file_path(&self.config.data);
        match crate::queue::persistence::load_queue(&self.config.data) {
            Ok(Some(file)) => {
                let tasks = file.to_tasks();
                let count = tasks.len();
                if count > 0 {
                    let disconnected = self.apply_restored_tasks(tasks);
                    restored_event = Some((count, disconnected));
                    // 3FUI `恢复持久化队列` 末尾：删除旧未处理任务缓存（新文件已确认有效）。
                    if let Err(error) = cache::delete_pending(&self.config.data) {
                        eprintln!("[ffmpegfreeui-rs][警告] 删除旧未处理任务缓存失败：{error}");
                    }
                } else {
                    // 合法空队列文件：3FUI 恢复结果 Count=0 提前返回 → 不迁移、不删旧缓存。
                    // 这里仍发 Restored{0,0} 供 app 状态同步；旧缓存标记保留（退出时不动）。
                    self.legacy_cache_keep = legacy_cache_path.is_file();
                    restored_event = Some((0, 0));
                }
            }
            Ok(None) => {
                migrated = self.migrate_legacy_pending_cache();
            }
            Err(error) => {
                let path = crate::queue::persistence::queue_file_path(&self.config.data);
                // 坏文件已归档为 `.corrupt-*`(`Archived`)时，原数据已保留、目录可重写，
                // 因此**不**设置 `queue_load_error`（否则本会话永远不再保存）；下次去抖/退出保存
                // 会重建主文件 + 备份。归档失败(`Corrupt`)或 IO 错误则保留原文件且暂停保存。
                let recoverable =
                    matches!(error, crate::queue::persistence::PersistError::Archived(_));
                if recoverable {
                    eprintln!(
                        "[ffmpegfreeui-rs][警告] 恢复编码队列失败（坏文件已归档，稍后将重建）：{error}"
                    );
                } else {
                    eprintln!(
                        "[ffmpegfreeui-rs][警告] 恢复编码队列失败（已保留原文件、本会话暂停保存）：{error}"
                    );
                    self.queue_load_error = Some(error.to_string());
                }
                // 新文件损坏/归档：旧未处理缓存同样不得在退出时被删除/覆盖（保留用户数据）。
                self.legacy_cache_keep = legacy_cache_path.is_file();
                let _ = self.event_tx.send(QueueEvent::QueueLoadFailed {
                    path,
                    error: error.to_string(),
                });
            }
        }
        self.restoring = false;
        self.queue_dirty = true;
        if let Some((tasks, disconnected)) = restored_event {
            let _ = self.event_tx.send(QueueEvent::Restored {
                tasks,
                disconnected,
            });
        }
        // 3FUI 迁移旧缓存是「立即保存」：**先写新 QueueTasks.json 成功，再删旧缓存**；
        // 写失败则保留旧缓存并报错（防“先删后写失败丢数据”）。
        if migrated {
            match self.flush_queue_save() {
                Ok(()) => {
                    if let Err(error) = cache::delete_pending(&self.config.data) {
                        eprintln!("[ffmpegfreeui-rs][警告] 删除旧未处理任务缓存失败：{error}");
                    }
                }
                Err(error) => {
                    self.legacy_cache_keep = true;
                    let path = crate::queue::persistence::queue_file_path(&self.config.data);
                    eprintln!(
                        "[ffmpegfreeui-rs][警告] 迁移旧缓存后写入新队列失败（已保留旧缓存）：{error}"
                    );
                    let _ = self.event_tx.send(QueueEvent::QueueSaveFailed {
                        path,
                        error: format!(
                            "迁移旧未处理任务缓存后写入队列失败（旧缓存已保留）：{error}"
                        ),
                    });
                }
            }
        }
        // 3FUI 启动恢复不自动开始任何任务：这里不请求自动调度。
        self.mark_snapshot();
        self.flush_events();
    }

    /// 迁移旧 `QueuePendingTasks_v6.json`（3FUI `迁移旧未处理任务缓存`）：
    /// 转换成新格式任务列表并加入队列，返回是否发生迁移。
    ///
    /// **删除旧缓存不在本函数内**：调用方(`startup`)先写新 `QueueTasks.json` 成功后再删，
    /// 写失败保留旧缓存并置 `legacy_cache_keep`。坏旧缓存/版本不符同样保留原文件。
    fn migrate_legacy_pending_cache(&mut self) -> bool {
        let cache_data =
            match crate::queue::persistence::load_legacy_pending_cache(&self.config.data) {
                Ok(Some(cache)) => cache,
                Ok(None) => return false,
                Err(error) => {
                    // 旧缓存坏/版本不符：保留旧文件（退出也不得删/覆盖），不阻塞启动。
                    self.legacy_cache_keep = true;
                    let path = cache::cache_file_path(&self.config.data);
                    eprintln!(
                        "[ffmpegfreeui-rs][警告] 旧未处理任务缓存迁移失败（已保留）：{error}"
                    );
                    let _ = self.event_tx.send(QueueEvent::QueueLoadFailed {
                        path,
                        error: format!(
                            "旧未处理任务缓存损坏或版本不受支持（已保留原文件）：{error}"
                        ),
                    });
                    return false;
                }
            };
        let file = crate::queue::persistence::migrate_from_pending_cache(&cache_data);
        let tasks = file.to_tasks();
        if tasks.is_empty() {
            // 旧缓存合法但无任务：3FUI 迁移后保存空快照（删除新文件）并删旧缓存。
            if let Err(error) = cache::delete_pending(&self.config.data) {
                eprintln!("[ffmpegfreeui-rs][警告] 删除旧未处理任务缓存失败：{error}");
            }
            return false;
        }
        self.apply_restored_tasks(tasks);
        true
    }

    fn finish(&mut self) {
        // 退出语义（3FUI「保留未执行/清除全部」的引擎侧映射）：
        // - WaitRunning（等待运行中的任务完成）：保存未处理任务缓存；
        // - StopRunning（立即停止并退出）/ Detach：删除旧缓存（起由持久化文件接管）。
        if self.legacy_cache_keep {
            // 迁移失败/坏旧缓存/新文件损坏：旧 `QueuePendingTasks_v6.json` 必须原样保留，
            // 既不能用空队列覆盖（Wait 模式 save_pending），也不能无条件删除(Stop/Detach)。
        } else {
            match self.shutdown {
                Some(ShutdownMode::WaitRunning) => {
                    match cache::save_pending(&self.config.data, &self.tasks) {
                        Ok(0) => {
                            if let Err(error) = cache::delete_pending(&self.config.data) {
                                eprintln!(
                                    "[ffmpegfreeui-rs][警告] 删除未处理任务缓存失败：{error}"
                                );
                            }
                        }
                        Ok(_saved) => {}
                        Err(error) => {
                            eprintln!("[ffmpegfreeui-rs][警告] 保存未处理任务缓存失败：{error}");
                        }
                    }
                }
                Some(ShutdownMode::StopRunning | ShutdownMode::Detach) | None => {
                    if let Err(error) = cache::delete_pending(&self.config.data) {
                        eprintln!("[ffmpegfreeui-rs][警告] 删除未处理任务缓存失败：{error}");
                    }
                }
            }
        }
        // 退出前立即保存队列（3FUI `FormClosing → 立即保存队列`）
        // Detach 已在 `begin_detach` 保存（此处幂等；坏文件时保留原文件不覆盖）。
        self.queue_dirty = true;
        if let Err(error) = self.flush_queue_save() {
            eprintln!("[ffmpegfreeui-rs][警告] 退出前保存编码队列失败：{error}");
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
            QueueCommand::AddCommandLine {
                name,
                input,
                output,
                argv,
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
                    allow_auto_start,
                    schedule_after_completion,
                );
            }
            QueueCommand::AddCommandLineTask {
                name,
                input,
                output,
                argv,
                allow_auto_start,
                schedule_after_completion,
            } => self.add_command_line(
                name,
                input,
                output,
                argv,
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
                        }
                    }
                }
                self.mark_snapshot();
            }
            QueueCommand::Rename { id, name } => {
                if let Some(index) = self.find_index(&id) {
                    // 3FUI 标签编辑：原样写回（空名允许，展示回退输入文件名）。
                    self.tasks[index].name = name;
                    self.notify_updated(&id);
                    self.mark_snapshot();
                }
            }
            QueueCommand::SetTaskAutoStart { id, enabled } => {
                if let Some(index) = self.find_index(&id) {
                    self.tasks[index].allow_auto_start = enabled;
                    self.notify_updated(&id);
                    self.mark_snapshot();
                }
            }
            QueueCommand::ApplyPreset { ids, preset } => {
                let mut changed = false;
                for id in ids {
                    if let Some(index) = self.find_index(&id)
                        && self.tasks[index].apply_preset((*preset).clone())
                    {
                        changed = true;
                    }
                }
                if changed {
                    self.mark_snapshot();
                }
            }
            QueueCommand::ReloadSettings(settings) => self.reload_settings(*settings),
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
        for task in &mut self.tasks {
            // 3FUI 6.6.0 `应用自动开始任务设置`：只批量应用到**未处理**任务
            //（已停止任务不再自动启动，改字段无意义且会误导 UI）。
            if task.state == TaskState::Pending {
                task.allow_auto_start = enabled;
            }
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
        // 空路径保留现有可执行文件（设置页清空时回退自动探测需重启引擎）。
        if !settings.ffmpeg.as_os_str().is_empty() {
            self.config.ffmpeg = settings.ffmpeg;
        }
        if !settings.ffprobe.as_os_str().is_empty() {
            self.config.ffprobe = settings.ffprobe;
        }
        self.config.ffmpeg_display = settings.ffmpeg_display;
        self.config.ffprobe_display = settings.ffprobe_display;
        // 计划端口可能在启动时把路径写死进阶段；把当前路径同步给它，
        // 保证之后启动的任务用新 ffmpeg（见 `PlanProvider::update_programs`）。
        self.config
            .planner
            .update_programs(&self.config.ffmpeg, &self.config.ffprobe);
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
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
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
        // 3FUI：只有「空闲队列首次添加可自动启动任务」才触发自动调度（从新任务下标开始）。
        let idle = self.active_slot_count() == 0;
        // 3FUI `编码队列_v6.vb:279`：先做「空名 → 输入文件名」回退，再按模式套混淆。
        let name = Self::task_name_for_add(&name, &input, "");
        let name = Self::apply_task_name_obfuscation(&name, self.config.task_name_obfuscation);
        let mut task = Task::new_preset(input, preset);
        task.name = name;
        task.output = output;
        task.output_auto_named = output_auto_named;
        task.allow_auto_start = self.auto_start_enabled && allow_auto_start;
        task.schedule_after_completion = true;
        task.log = LogBuffer::new(self.config.log_keep);
        task.log.set_progress_limit(self.config.progress_log_keep);
        let start_index = self.tasks.len();
        self.tasks.push(task);
        if idle && allow_auto_start {
            self.request_schedule(start_index);
        }
        self.mark_snapshot();
    }

    fn add_command_line(
        &mut self,
        name: String,
        input: PathBuf,
        output: PathBuf,
        argv: Vec<String>,
        allow_auto_start: bool,
        schedule_after_completion: bool,
    ) {
        // 3FUI：只有「空闲队列首次添加可自动启动任务」才触发自动调度（从新任务下标开始）。
        let idle = self.active_slot_count() == 0;
        // 3FUI `编码队列_v6.vb:307`：先做「空名 → 输入文件名 → 命令行任务」回退，再套混淆；
        // 模式为「默认」时也必须执行回退（此前 mode=None 分支会跳过，导致空任务名）。
        let name = Self::task_name_for_add(&name, &input, "命令行任务");
        let name = Self::apply_task_name_obfuscation(&name, self.config.task_name_obfuscation);
        let mut task = Task::new_command_line(name, argv);
        task.input = input;
        task.output = output;
        task.allow_auto_start = self.auto_start_enabled && allow_auto_start;
        task.schedule_after_completion = schedule_after_completion;
        task.log = LogBuffer::new(self.config.log_keep);
        task.log.set_progress_limit(self.config.progress_log_keep);
        let start_index = self.tasks.len();
        self.tasks.push(task);
        if idle && allow_auto_start {
            self.request_schedule(start_index);
        }
        self.mark_snapshot();
    }

    fn remove_tasks(&mut self, ids: &[TaskId]) {
        // 3FUI `释放资源`（`编码任务_v6.vb:878`，移除任务调用）删除帧服务器脚本；
        // 这里同样只删内容与模板渲染一致的文件（用户文件不受影响）。
        for task in self.tasks.iter() {
            if ids.contains(&task.id) && task.can_remove() {
                let _ = cleanup_task_frameserver_scripts(&self.config, task);
            }
        }
        let mut changed = false;
        self.tasks.retain(|task| {
            let should_remove = ids.contains(&task.id) && task.can_remove();
            if should_remove {
                changed = true;
            }
            !should_remove
        });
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
            for task in &mut self.tasks {
                if task.state == TaskState::Pending {
                    task.allow_auto_start = false;
                }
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
        // 3FUI `FormClosing → 立即保存队列`：Detach 前立即保存（保留运行中状态的 restored 身份，
        // 下次启动按 PID starttime+boot_id 恢复为断开）；非法文件时不覆盖原文件。
        self.queue_dirty = true;
        if let Err(error) = self.flush_queue_save() {
            eprintln!("[ffmpegfreeui-rs][警告] Detach 前保存编码队列失败：{error}");
        }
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

    fn begin_task(&mut self, id: &TaskId) -> bool {
        let Some(index) = self.find_index(id) else {
            return false;
        };
        if !self.tasks[index].can_start() {
            return false;
        }
        // 任务级临时产物登记器提前创建：帧服务器脚本在任务开始时写出，任何后续启动失败
        // （生成失败/计划生成失败/执行令牌失效）都必须回滚，不能留下脚本残留。
        let mut cleanup = TempCleanup::new();
        if let Ok(metadata) = fs::metadata(&self.tasks[index].input) {
            self.tasks[index].input_size = metadata.len();
        }
        if self.tasks[index].output.as_os_str().is_empty() {
            self.try_compute_output(index);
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
            let base_dir = frame_server_template_base_dir(&self.config.work_dir);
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
        let output_preexisted =
            !self.tasks[index].output.as_os_str().is_empty() && self.tasks[index].output.is_file();
        let plan_stages = match self.build_plan(index) {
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
            child: None,
            parser: ProgressParser::new(),
            cleanup,
            output_preexisted,
            plan_stages,
            last_progress_emit: Instant::now(),
            progress_dirty: false,
            last_log_seq: 0,
            last_structure_version: 0,
            last_progress_seq: None,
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
        self.tasks[index].log.append("", message, true);
        self.tasks[index].state = TaskState::Error;
        self.stats.errors += 1;
        self.completion_had_error = true;
        let id = self.tasks[index].id.clone();
        self.notify_updated(&id);
        self.mark_snapshot();
    }

    fn try_compute_output(&mut self, index: usize) {
        let Some(preset) = self.tasks[index].preset.as_ref() else {
            return;
        };
        let input = self.tasks[index].input.clone();
        let reserved: HashSet<PathBuf> = self
            .tasks
            .iter()
            .enumerate()
            .filter(|(other, _)| *other != index)
            .map(|(_, task)| task.output.clone())
            .filter(|path| !path.as_os_str().is_empty())
            .collect();
        // 3FUI `编码队列_v6.vb:772-783`：非「正常使用」返回空路径，不是错误。
        let (path, fallback_container) =
            compute_output_path_with_video_fallback(preset, &input, &reserved, SystemTime::now());
        if !path.as_os_str().is_empty() {
            self.tasks[index].output = path;
            self.tasks[index].output_auto_named = true;
            if let Some(container) = fallback_container {
                // 输出自动命名规则必须可见（空输出会导致 ffmpeg 立即失败）。
                let message = format!(
                    "[ffmpegfreeui-rs] 预设未指定输出容器，已按默认容器 {container} 自动命名输出：{}",
                    self.tasks[index].output.display()
                );
                self.tasks[index].log.append_system("", message.clone());
                eprintln!("{message}");
            }
        }
    }

    fn build_plan(&self, index: usize) -> Result<Vec<GeneratedStage>, String> {
        let task = &self.tasks[index];
        if let Some(argv) = &task.command_line {
            // 3FUI 命令行任务只有一个「命令行」步骤（`编码任务_v6.vb:515-521`）。
            let mut stage =
                GeneratedStage::new(CommandStage::NormalSingle, crate::queue::display_argv(argv));
            stage.program = self.config.ffmpeg.clone();
            stage.argv = argv.clone();
            return Ok(vec![stage]);
        }
        let Some(preset) = task.preset.as_ref() else {
            return Err("任务缺少预设与命令行，无法生成执行计划".to_owned());
        };
        // 输出为空：仅「正常使用输出文件」才必须拒绝（ffmpeg 会以空参数结尾立即失败）。
        // 3FUI 的「不附加输出 / 声明丢弃输出」允许空路径，plan 会按对应语义生成命令。
        if task.output.as_os_str().is_empty()
            && preset.output_file_param_usage == crate::preset::OutputFileParamUsage::Normal
        {
            return Err(
                "输出路径为空：请检查预设的输出容器/命名规则，或在队列中手动指定输出文件"
                    .to_owned(),
            );
        }
        let mut plan = self.config.planner.plan_with_scripts(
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
                let generated = self.config.planner.probe_duration(&task.input);
                stage.program = generated.program;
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

    fn spawn_current_stage(&mut self, index: usize, runtime: &mut RunningTask) -> bool {
        let step_index = self.tasks[index].current_step;
        if step_index < 0 {
            return false;
        }
        let Some(stage) = runtime.plan_stages.get(step_index as usize).cloned() else {
            return false;
        };
        let program = if stage.program.as_os_str().is_empty() {
            if stage.stage == CommandStage::ProbeDuration {
                self.config.ffprobe.clone()
            } else {
                self.config.ffmpeg.clone()
            }
        } else {
            stage.program.clone()
        };
        // argv 已由命令规划按 Windows 规则切分。
        let argv = stage.argv.clone();
        let spec = SpawnSpec {
            program: program.clone(),
            argv: argv.clone(),
            cwd: self.config.work_dir.clone(),
        };
        match self.config.runner.spawn(spec) {
            Ok(child) => {
                let process_id = child.pid();
                runtime.child = Some(child);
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
                let mut parser = ProgressParser::new();
                parser.set_media_duration_hint(MediaDurationHint::from_seconds(
                    self.tasks[index].media_duration,
                ));
                let clip = self.tasks[index].preset.as_ref().map(ClipInfo::from_preset);
                let total = calculate_effective_total(
                    clip.as_ref(),
                    self.tasks[index].media_duration,
                    self.tasks[index].progress.total_seconds,
                );
                parser.set_effective_total(total);
                parser.progress_mut().stage = display.clone();
                self.tasks[index].progress = parser.progress().clone();
                runtime.parser = parser;
                runtime.progress_dirty = false;
                runtime.last_progress_emit = Instant::now();
                let program_display = program_display(&self.config, stage.stage);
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
                self.running.insert(id.clone(), runtime);
            }
            Ok(Some(exit)) => {
                // 进程已退出：再排空一次输出，然后处理阶段结束。
                self.drain_output(index, &mut runtime);
                self.emit_task_events(index, &mut runtime);
                self.tasks[index].process_id = None;
                self.complete_stage(index, runtime, exit);
            }
            Err(error) => {
                let stage_name = self.task_stage_name(index);
                self.tasks[index].log.append(
                    &stage_name,
                    format!("[ffmpegfreeui-rs] 等待进程失败：{error}"),
                    true,
                );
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
        // 3FUI：stdout 全部进输出缓存；stderr 仅非 ffprobe 阶段进缓存。
        if (is_stdout || stage != CommandStage::ProbeDuration)
            && let Some(step) = self.tasks[index].steps.get_mut(step_index)
        {
            step.push_output_line(text.clone());
        }
        let recognized = runtime.parser.parse_line(&text);
        // 普通编码/命令行任务也可能从 stderr 的 Duration 行拿到媒体总时长（3FUI 兜底）：
        // 同步给进度解析器，否则百分比会一直为 0（Duration 行之前总时长未知）。
        if self.tasks[index].media_duration.is_none()
            && let Some(seconds) = extract_duration_seconds(&text)
        {
            self.tasks[index].media_duration = Some(seconds);
            self.queue_dirty = true;
            runtime
                .parser
                .set_media_duration_hint(MediaDurationHint::from_seconds(Some(seconds)));
            let clip = self.tasks[index].preset.as_ref().map(ClipInfo::from_preset);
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
            // 进度变化标脏（3FUI 任务更新会请求保存；500ms 去抖合并）。
            self.queue_dirty = true;
        }
        // 日志分类（错误关键字/`[ffmpegfreeui-rs]`/进度行）由 LogBuffer 内部完成。
        self.tasks[index].log.append(&display, text, false);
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
        let step_index = self.tasks[index].current_step.max(0) as usize;
        let (stage, display) = match self.tasks[index].steps.get(step_index) {
            Some(step) => (step.stage, step.display_name.clone()),
            None => (CommandStage::NormalSingle, String::new()),
        };
        if let Some(step) = self.tasks[index].steps.get_mut(step_index) {
            step.exit_code = exit.code;
        }
        if !exit.success {
            let code_text = exit
                .code
                .map_or_else(|| "未知".to_owned(), |code| code.to_string());
            if let Some(step) = self.tasks[index].steps.get_mut(step_index) {
                step.state = StepState::Error;
            }
            self.tasks[index].log.append(
                &display,
                format!("[ffmpegfreeui-rs] 阶段 {display} 退出码 {code_text}"),
                true,
            );
            self.tasks[index].mark_failed();
            self.finalize_task(index, runtime, TaskOutcome::Failed);
            return;
        }

        if let Some(step) = self.tasks[index].steps.get_mut(step_index) {
            step.state = StepState::Completed;
        }
        self.tasks[index]
            .log
            .append_system(&display, format!("[ffmpegfreeui-rs] 完成阶段：{display}"));

        if stage == CommandStage::ProbeDuration {
            let duration = parse_probe_duration(&self.tasks[index].steps[step_index].output_cache);
            let Some(seconds) = duration else {
                self.tasks[index].log.append(
                    &display,
                    "[ffmpegfreeui-rs] ffprobe 未能获取媒体总时长",
                    true,
                );
                self.tasks[index].mark_failed();
                self.finalize_task(index, runtime, TaskOutcome::Failed);
                return;
            };
            self.tasks[index].media_duration = Some(seconds);
            self.queue_dirty = true;
            self.tasks[index].log.append_system(
                &display,
                format!("[ffmpegfreeui-rs] 已获取媒体总时长：{seconds:.3}s"),
            );
            // 重建步骤并从第 0 步重跑（跳过 ffprobe 阶段）。
            if let Err(message) = self.rebuild_after_probe(index, &mut runtime) {
                self.tasks[index].log.append(&display, message, true);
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
        let stages = self.build_plan(index)?;
        self.tasks[index].steps = stages.iter().map(stage_to_step).collect();
        self.tasks[index].current_step = 0;
        self.tasks[index].progress = Progress::default();
        register_plan_temp(&mut runtime.cleanup, &stages);
        runtime.plan_stages = stages;
        Ok(())
    }

    fn finalize_task(&mut self, index: usize, mut runtime: RunningTask, outcome: TaskOutcome) {
        let id = self.tasks[index].id.clone();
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
                self.tasks[index].state = TaskState::Stopped;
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
    /// - 只处理 `.mp4`（忽略大小写）；
    /// - 输出等于输入时不动；
    /// - 三态：0=回收站（平台注入实现，不可用时回退永久删除并记录）、1=永久删除、2=什么都不做；
    /// - 附加保护：只删除本任务本次创建的输出。
    ///
    /// 决策与副作用在 [`cleanup_failed_output_file`] 里（回收站/永久删除都以闭包注入），
    /// 因此可以在任意平台单测「进回收站 / 回退永久删除 / 不清理」三条路径。
    fn cleanup_failed_output(&mut self, index: usize, runtime: &RunningTask, outcome: TaskOutcome) {
        let action = self.config.failed_output_delete;
        if action == FailedOutputDelete::DoNothing || runtime.output_preexisted {
            return;
        }
        let output = self.tasks[index].output.clone();
        let input = self.tasks[index].input.clone();
        if !should_cleanup_failed_output(
            &output,
            &input,
            runtime.output_preexisted,
            output.is_file(),
        ) {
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
        let cleanup = cleanup_failed_output_file(action, reason, &output, recycle_ref, &|path| {
            fs::remove_file(path)
        });
        if let Some(message) = cleanup.message {
            self.tasks[index].log.append_system("", message);
        }
    }

    // ---- 恢复 / 断开（3FUI `检查恢复进程` 的 Linux 硬化版）----

    /// 记录当前进程身份(starttime + boot_id)到 `task.saved_process`（持久化 `恢复进程ID`）。
    fn record_process_identity(&mut self, index: usize, pid: u32) {
        let output_kb = self.tasks[index].progress.size_kb;
        self.tasks[index].saved_process =
            self.config
                .process_control
                .identity(pid)
                .map(|identity| RestoredProcess {
                    pid,
                    start_ticks: identity.start_ticks,
                    boot_id: identity.boot_id,
                    saved_output_kb: output_kb,
                });
        self.queue_dirty = true;
        // 3FUI `编码任务_v6.vb:579`：进程启动写 PID 后立即保存队列（退出后可按身份恢复断开）。
        self.last_queue_save = Instant::now();
        if let Err(error) = self.flush_queue_save() {
            eprintln!("[ffmpegfreeui-rs][警告] 进程启动后保存编码队列失败：{error}");
        }
    }

    /// 校验保存的进程身份是否仍是同一个进程（3FUI `检查恢复进程` 的硬化）：
    /// 平台不支持/进程不存在/身份不完整 → `false`；否则 starttime 与 boot_id 都必须一致。
    ///
    /// 身份不完整（`start_ticks==0` 或 boot_id 空，来自旧数据/非 Linux 的 PID-only 回退）
    /// 一律按「无法确认」处理，绝不用于发信号或判定断开（防 PID 复用误杀）。
    fn process_identity_matches(&self, saved: &RestoredProcess) -> bool {
        if !self.config.process_control.supported() || !saved_identity_complete(saved) {
            return false;
        }
        let Some(current) = self.config.process_control.identity(saved.pid) else {
            return false;
        };
        current.start_ticks == saved.start_ticks && current.boot_id == saved.boot_id
    }

    /// 恢复任务到队列（startup 静默恢复与 [`QueueCommand::RestoreTasks`] 共用）：
    /// 保留原 TaskId/顺序，不触发自动调度；返回判定为「断开」的任务数。
    ///
    /// 「正在处理/已暂停」任务校验 `saved_process`：存活 → 保留状态 + `disconnected=true`
    /// （断开：进程仍在跑但无法重连输入输出）；不存在/不匹配 → 改「已停止」+ 清 PID。
    /// 3FUI 断开显示用 `恢复输出大小KB`：progress 无数据时用 `saved_output_kb` 回填。
    fn apply_restored_tasks(&mut self, tasks: Vec<Task>) -> usize {
        let mut disconnected = 0usize;
        for mut task in tasks {
            let _ = task.log.set_limit(self.config.log_keep);
            let _ = task.log.set_progress_limit(self.config.progress_log_keep);
            if task.state.is_running_like() {
                let saved_process = task.saved_process.clone();
                let alive = saved_process
                    .as_ref()
                    .is_some_and(|process| self.process_identity_matches(process));
                if alive && task.restore_disconnected() {
                    if let Some(process) = saved_process {
                        // 3FUI `编码队列持久化_v6.vb:107`：恢复输出大小KB = 保存时进度输出大小KB；
                        // 断开显示「xx KB 断开」用该值（进度无数据时回填，避免显示 0）。
                        if task.progress.size_kb == 0 && process.saved_output_kb > 0 {
                            task.progress.size_kb = process.saved_output_kb;
                            if task.progress.size_text.is_empty() {
                                task.progress.size_text = format_size(process.saved_output_kb);
                            }
                        }
                    }
                    disconnected += 1;
                } else {
                    // 3FUI `检查恢复进程` 失败：状态改「已停止」、恢复进程ID 清零。
                    task.clear_disconnected();
                }
            } else {
                // 3FUI：非运行中任务恢复时清 `恢复进程ID`。
                task.saved_process = None;
                task.disconnected = false;
            }
            // Detach 退出时保留的帧服务器脚本：进程已结束/不存在的任务可直接清理；
            // 仍存活（断开）任务的脚本留给运行中进程，待其结束/停止/移除时清理。
            if !task.disconnected {
                let removed = cleanup_task_frameserver_scripts(&self.config, &task);
                if removed > 0 {
                    task.log.append_system(
                        "",
                        format!("[ffmpegfreeui-rs] 已清理 {removed} 个帧服务器脚本"),
                    );
                }
            }
            self.tasks.push(task);
        }
        self.queue_dirty = true;
        disconnected
    }

    /// 恢复持久化队列（[`QueueCommand::RestoreTasks`] 命令入口）：恢复期抑制写盘，
    /// 完成后广播 [`QueueEvent::Restored`]（startup 静默恢复走 `startup`）。
    fn restore_tasks(&mut self, tasks: Vec<Task>) {
        self.restoring = true;
        let restored_count = tasks.len();
        let disconnected = self.apply_restored_tasks(tasks);
        self.restoring = false;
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
            self.notify_updated(&id);
            let _ = self
                .event_tx
                .send(QueueEvent::TaskDisconnected { id: id.clone() });
            changed = true;
        }
        if changed {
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

    /// 500ms 去抖保存（3FUI `请求保存队列`）：结构/状态/进度脏标记 + 恢复期抑制。
    fn maybe_flush_queue_save(&mut self) {
        if self.restoring || !self.queue_dirty || self.queue_load_error.is_some() {
            return;
        }
        if self.last_queue_save.elapsed() < QUEUE_SAVE_DEBOUNCE {
            return;
        }
        self.last_queue_save = Instant::now();
        if let Err(error) = self.flush_queue_save() {
            eprintln!("[ffmpegfreeui-rs][警告] 保存编码队列失败：{error}");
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
        if !saved_identity_complete(&process) {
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
                match signal {
                    ProcessSignal::Stop => {
                        self.tasks[index].pause();
                        self.tasks[index]
                            .log
                            .append_system(&stage_name, "[ffmpegfreeui-rs] 任务已暂停");
                    }
                    ProcessSignal::Continue => {
                        self.tasks[index].resume();
                        self.tasks[index]
                            .log
                            .append_system(&stage_name, "[ffmpegfreeui-rs] 任务已恢复");
                    }
                    _ => {}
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
        if !saved_identity_complete(&process) {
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
        self.notify_updated(&id);
        let _ = self.event_tx.send(QueueEvent::TaskDisconnected { id });
        self.mark_snapshot();
    }

    /// 断开任务结束时清理残留帧服务器脚本（进程消失/停止/移除后不再需要脚本）。
    fn cleanup_disconnected_frameserver_scripts(&mut self, index: usize) {
        let removed = cleanup_task_frameserver_scripts(&self.config, &self.tasks[index]);
        if removed > 0 {
            self.tasks[index].log.append_system(
                "",
                format!("[ffmpegfreeui-rs] 已清理 {removed} 个帧服务器脚本"),
            );
        }
    }

    /// 立即保存队列（退出前「立即保存」；写 `QueueTasks.json` 后应答 [`QueueEvent::QueueSaved`]）。
    fn save_queue_now(&mut self) {
        let path = crate::queue::persistence::queue_file_path(&self.config.data);
        self.queue_dirty = true;
        let error = self.flush_queue_save().err();
        let _ = self.event_tx.send(QueueEvent::QueueSaved { path, error });
    }

    /// 立即写盘（500ms 去抖保存/恢复后保存/退出前保存的统一落点）。
    fn flush_queue_save(&mut self) -> Result<(), String> {
        // 坏文件/版本不符：保留原文件，禁止自动覆盖/删除（本会话暂停保存，需重启/手工修复）。
        if let Some(error) = &self.queue_load_error {
            return Err(format!(
                "队列持久化文件损坏或版本不受支持，已暂停保存（原文件已保留；本会话需重启或手工修复后才能恢复自动保存）：{error}"
            ));
        }
        // 恢复期抑制写盘；无变化不重复写（500ms 去抖用 `queue_dirty` 判定）。
        if self.restoring || !self.queue_dirty {
            return Ok(());
        }
        match crate::queue::persistence::save_queue(&self.config.data, &self.tasks) {
            Ok(()) => {
                self.queue_dirty = false;
                Ok(())
            }
            Err(error) => Err(error.to_string()),
        }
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
        // 队列结构/状态变化标脏（500ms 去抖保存的骨架；进度/日志不标脏）。
        self.queue_dirty = true;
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
fn frame_server_template_base_dir(work_dir: &Option<PathBuf>) -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
        .or_else(|| work_dir.clone())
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
fn cleanup_task_frameserver_scripts(config: &EngineConfig, task: &Task) -> usize {
    let Some(preset) = task.preset.as_ref() else {
        return 0;
    };
    let base_dir = frame_server_template_base_dir(&config.work_dir);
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

/// 身份不完整时返回的中文错误（日志/事件用，明确“已阻止发送信号”）。
const IDENTITY_INCOMPLETE_ERROR: &str =
    "恢复进程身份未知（starttime/boot_id 缺失），已阻止发送信号";

/// 断开任务进程组的「先 SIGTERM → 宽限 → SIGKILL」；`gone` 用于每 20ms 判定进程是否已消失。
fn signal_tree_with_grace(
    control: &dyn ProcessControl,
    process: &RestoredProcess,
    grace: Duration,
    gone: impl Fn(&RestoredProcess) -> bool,
) -> Result<(), ProcessError> {
    if !saved_identity_complete(process) {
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
                .duration_since(std::time::UNIX_EPOCH)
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
    }

    impl FakeRunner {
        fn spawned_argv(&self) -> Vec<Vec<String>> {
            self.spawned.lock().expect("spawn 锁").clone()
        }

        /// 按启动顺序记录的可执行文件路径。
        fn spawned_programs(&self) -> Vec<PathBuf> {
            self.programs.lock().expect("program 锁").clone()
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
            false,
            false,
        );
        // 显式变体：允许自动启动但完成后不触发调度。
        state.add_command_line(
            "显式任务".to_owned(),
            PathBuf::new(),
            PathBuf::new(),
            vec![],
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

    fn load_saved_tasks(dir: &TempDir) -> Vec<Task> {
        crate::queue::persistence::load_queue(&data(dir))
            .expect("读取队列持久化文件")
            .map(|file| file.to_tasks())
            .unwrap_or_default()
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
        let identity = SystemProcessControl::new()
            .identity(pid)
            .expect("读取真实进程身份");
        let mut task = Task::new_command_line(name, vec!["-c".to_owned(), "sleep 30".to_owned()]);
        task.name = name.to_owned();
        task.state = state;
        task.saved_process = Some(RestoredProcess {
            pid,
            start_ticks: identity.start_ticks,
            boot_id: identity.boot_id,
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

    fn restored_task_with_identity(pid: u32, name: &str, state: TaskState) -> Task {
        let mut task = Task::new_command_line(name, vec!["-c".to_owned(), "sleep 30".to_owned()]);
        task.name = name.to_owned();
        task.state = state;
        task.saved_process = Some(RestoredProcess {
            pid,
            start_ticks: 77,
            boot_id: "test-boot".to_owned(),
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

        // 立即保存 → QueueTasks.json 可被 `load_queue` 读回。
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
        let file = crate::queue::persistence::load_queue(&data(&dir))
            .expect("读取队列持久化文件")
            .expect("队列持久化文件应存在");
        let restored = file.to_tasks();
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
            saved_output_kb: 0,
        });
        dead.allow_auto_start = false;
        let mut mismatch = restored_task_from_pid(pid, "启动时间不匹配", TaskState::Paused);
        if let Some(saved) = mismatch.saved_process.as_mut() {
            saved.start_ticks = saved.start_ticks.wrapping_add(1);
        }
        let expected_ids: Vec<TaskId> = [
            &pending, &completed, &failed, &stopped, &alive, &dead, &mismatch,
        ]
        .iter()
        .map(|task| task.id.clone())
        .collect();
        let tasks = vec![pending, completed, failed, stopped, alive, dead, mismatch];
        crate::queue::persistence::save_queue(&data(&dir), &tasks).expect("写队列持久化文件");

        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(
            &dir,
            runner.clone(),
            0,
            Arc::new(SystemProcessControl::new()),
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
        let bad = b"{ \"version\": 2, \"tasks\": [] } trailing-garbage";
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
            wait_until_path(
                &crate::queue::persistence::queue_backup_path(&path),
                Duration::from_secs(3)
            ),
            "双写：备份文件也应重建"
        );
        let loaded = crate::queue::persistence::load_queue(&data(&dir))
            .expect("读取重建后的队列文件")
            .expect("主文件存在");
        assert_eq!(loaded.tasks.len(), 1);
        shutdown(&tx, &rx);
    }

    #[test]
    fn startup_corrupt_main_recovers_from_backup() {
        let dir = TempDir::new("startup-backup-recovery");
        let paths = data(&dir);
        paths.ensure_dirs().expect("创建数据目录");
        let mut task = Task::new_preset(dir.path().join("in.mp4"), PresetV6::default());
        task.name = "备份恢复任务".to_owned();
        let path = queue_file_path(&dir);
        crate::queue::persistence::save_queue(&paths, std::slice::from_ref(&task))
            .expect("写主文件+备份");
        assert!(path.is_file());
        let backup = crate::queue::persistence::queue_backup_path(&path);
        assert!(backup.is_file());
        fs::write(&path, "{ 主文件损坏".as_bytes()).expect("损坏主文件");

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
        assert!(!path.is_file());
        assert!(find_corrupt_archive(&dir).is_some());
        assert!(backup.is_file());
        shutdown(&tx, &rx);
    }

    /// 保存 IO 异常（只读数据目录）→ `SaveQueueNow` 返回错误应答，不 panic、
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

        let guard = PermGuard::readonly(dir.path());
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
        drop(guard);

        // 内存队列不变：仍为同一任务、同一名称，且既有文件可读回。
        tx.send(QueueCommand::RequestSnapshot).expect("请求快照");
        let summaries = wait_snapshot(&rx, Duration::from_secs(3), |tasks| tasks.len() == 1);
        assert_eq!(summaries[0].id, id);
        assert_eq!(summaries[0].name, "内存任务");
        assert!(
            crate::queue::persistence::load_queue(&paths)
                .expect("读取持久化文件")
                .is_some(),
            "保存失败不得破坏既有持久化文件"
        );
        shutdown(&tx, &rx);
    }

    /// 坏文件**归档失败**（只读目录）→ `PersistError::Corrupt` → 本会话暂停保存，
    /// 原文件保留原位；`QueueLoadFailed` 错误文本可展示。
    #[test]
    #[cfg(unix)]
    fn queue_file_archive_failure_pauses_saving() {
        let dir = TempDir::new("archive-failure");
        let path = queue_file_path(&dir);
        let bad = "{ 坏队列文件";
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
            error.contains("暂停保存"),
            "归档失败需提示本会话暂停保存：{error}"
        );
        tx.send(QueueCommand::SaveQueueNow).expect("发送保存");
        let saved = wait_event(&rx, Duration::from_secs(3), |event| {
            matches!(event, QueueEvent::QueueSaved { .. })
        });
        let QueueEvent::QueueSaved { error, .. } = saved else {
            unreachable!("谓词已限定 QueueSaved")
        };
        assert!(
            matches!(error, Some(ref text) if text.contains("暂停保存")),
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

    #[test]
    fn startup_migrates_legacy_pending_cache() {
        let dir = TempDir::new("startup-migrate");
        let paths = data(&dir);
        paths.ensure_dirs().expect("创建数据目录");
        let mut legacy = Task::new_preset(dir.path().join("legacy.mp4"), PresetV6::default());
        legacy.name = "旧缓存任务".to_owned();
        let original_id = legacy.id.clone();
        cache::save_pending(&paths, std::slice::from_ref(&legacy)).expect("写旧缓存");
        let old_cache_path = cache::cache_file_path(&paths);
        assert!(old_cache_path.is_file());

        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(
            &dir,
            runner.clone(),
            0,
            Arc::new(SystemProcessControl::new()),
        );
        let summaries = wait_snapshot(&rx, Duration::from_secs(3), |tasks| tasks.len() == 1);
        assert_eq!(summaries[0].name, "旧缓存任务");
        assert_eq!(summaries[0].state, TaskState::Pending);
        assert!(!summaries[0].allow_auto_start);
        // 迁移：新格式立即写盘、旧缓存删除、旧缓存任务获得新 TaskId（3FUI 加载语义）。
        assert!(
            queue_file_path(&dir).is_file(),
            "迁移后应写 QueueTasks.json"
        );
        assert!(!old_cache_path.is_file(), "迁移后应删除旧缓存文件");
        let saved = load_saved_tasks(&dir);
        assert_eq!(saved.len(), 1);
        assert_eq!(saved[0].name, "旧缓存任务");
        assert!(!saved[0].allow_auto_start);
        assert_ne!(saved[0].id, original_id, "旧缓存迁移按 3FUI 重新生成 ID");
        shutdown(&tx, &rx);
    }

    #[test]
    fn restore_backfills_disconnected_output_size_kb() {
        let dir = TempDir::new("restore-output-kb");
        let mut child = spawn_sleep();
        let pid = child.id();
        let identity = SystemProcessControl::new()
            .identity(pid)
            .expect("读取真实进程身份");
        // 手工构造持久化文件：restored.saved_output_kb 有值、progress 为空（旧文件/手改场景）。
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
                saved_output_kb: 2_048,
            }),
            ..crate::queue::persistence::TaskSnapshot::default()
        };
        let file = crate::queue::persistence::QueueFile::new(vec![snapshot]);
        crate::queue::persistence::save(&queue_file_path(&dir), &file).expect("写队列文件");

        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(
            &dir,
            runner.clone(),
            0,
            Arc::new(SystemProcessControl::new()),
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

    #[test]
    fn queue_save_debounces_and_suppresses_during_restore() {
        let dir = TempDir::new("debounce");
        let (mut state, _rx, _runner) = fake_engine(&dir, 0);
        let stale = Instant::now() - QUEUE_SAVE_DEBOUNCE - Duration::from_millis(5);
        state.tasks = vec![auto_task(&dir, "A")];
        state.queue_dirty = true;
        state.last_queue_save = Instant::now();
        state.maybe_flush_queue_save();
        assert!(!queue_file_path(&dir).exists(), "未到 500ms 去抖不应写盘");
        state.last_queue_save = stale;
        state.maybe_flush_queue_save();
        assert_eq!(load_saved_tasks(&dir).len(), 1, "到点应写第一次");
        // 紧接着再脏：去抖窗口内不写，合并到下一次。
        state.tasks.push(auto_task(&dir, "B"));
        state.queue_dirty = true;
        state.last_queue_save = Instant::now();
        state.maybe_flush_queue_save();
        assert_eq!(load_saved_tasks(&dir).len(), 1, "去抖窗口内应合并");
        state.last_queue_save = stale;
        state.maybe_flush_queue_save();
        assert_eq!(load_saved_tasks(&dir).len(), 2, "到点应合并写 2 条");
        // 恢复期抑制写盘（3FUI `正在恢复队列`）。
        state.tasks.push(auto_task(&dir, "C"));
        state.queue_dirty = true;
        state.restoring = true;
        state.last_queue_save = stale;
        state.maybe_flush_queue_save();
        assert_eq!(load_saved_tasks(&dir).len(), 2, "恢复期不得写盘");
        state.restoring = false;
        state.last_queue_save = stale;
        state.maybe_flush_queue_save();
        assert_eq!(load_saved_tasks(&dir).len(), 3);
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
            ffmpeg: PathBuf::from("/opt/new/ffmpeg"),
            ffprobe: PathBuf::from("/opt/new/ffprobe"),
            ffmpeg_display: "/opt/new/ffmpeg".to_owned(),
            ffprobe_display: "/opt/new/ffprobe".to_owned(),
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
            Arc::new(SystemProcessControl::new()),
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
        assert!(identity.start_ticks > 0, "必须保存 starttime 防 PID 复用");
        assert!(!identity.boot_id.is_empty(), "必须保存 boot_id");

        // 重启恢复矩阵(E2E)：同一数据目录第二次启动 → 按 PID 身份恢复为「断开」。
        let (tx2, rx2) = start_engine(
            &dir,
            Arc::new(ShRunner::default()),
            0,
            Arc::new(SystemProcessControl::new()),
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
    fn empty_queue_file_deleted_on_save() {
        let dir = TempDir::new("empty-queue-file");
        let path = queue_file_path(&dir);
        fs::write(&path, br#"{"version":1,"saved_at_utc":"","tasks":[]}"#).expect("写空队列文件");
        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(
            &dir,
            runner.clone(),
            0,
            Arc::new(SystemProcessControl::new()),
        );
        wait_snapshot(&rx, Duration::from_secs(3), |tasks| tasks.is_empty());
        // 保存时刻即删除：内部 500ms 去抖保存空队列时删除文件（不必等退出）。
        let deadline = Instant::now() + Duration::from_secs(3);
        while path.exists() {
            if Instant::now() >= deadline {
                panic!("空队列文件未在保存时刻被删除（不能只靠退出清理）");
            }
            thread::sleep(Duration::from_millis(20));
        }
        shutdown(&tx, &rx);
        assert!(!path.exists(), "空队列保存应删除 QueueTasks.json");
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

    // ---------------- 旧缓存保留 / 空队列文件 / 迁移写失败 ----------------

    /// 坏旧未处理缓存：迁移失败必须保留原文件，Wait/Stop 退出都不得删除或覆写。
    #[test]
    fn startup_bad_legacy_cache_preserved_on_wait_and_stop_shutdown() {
        let dir = TempDir::new("bad-legacy-cache");
        let paths = data(&dir);
        paths.ensure_dirs().expect("创建数据目录");
        let legacy_path = cache::cache_file_path(&paths);
        let bad = b"{ not a legacy pending cache";
        fs::write(&legacy_path, bad).expect("写坏旧缓存");

        // Wait 退出：旧缓存必须原样保留（不得用空队列覆盖/删除）。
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
        assert_eq!(event_path, legacy_path, "错误事件应指向旧缓存文件");
        assert!(error.contains("旧未处理任务缓存"), "错误信息：{error}");
        tx.send(QueueCommand::Shutdown {
            stop_running: false,
        })
        .expect("发送 Shutdown(wait)");
        wait_finished(&rx);
        assert_eq!(
            fs::read(&legacy_path).expect("Wait 退出后旧缓存应保留"),
            bad
        );

        // StopRunning 退出：同样不得无条件删除旧缓存（重启后再走一次坏旧缓存路径）。
        let (tx2, rx2) = start_engine(
            &dir,
            Arc::new(ShRunner::default()),
            0,
            Arc::new(SystemProcessControl::new()),
        );
        wait_event(&rx2, Duration::from_secs(3), |event| {
            matches!(event, QueueEvent::QueueLoadFailed { .. })
        });
        tx2.send(QueueCommand::Shutdown { stop_running: true })
            .expect("发送 Shutdown(stop)");
        wait_finished(&rx2);
        assert_eq!(
            fs::read(&legacy_path).expect("Stop 退出后旧缓存应保留"),
            bad
        );
        assert!(
            !queue_file_path(&dir).exists(),
            "坏旧缓存不应产生空的新队列文件"
        );
    }

    /// 合法空 `tasks:[]` 的新队列文件：3FUI 恢复 Count=0 提前返回 → 不迁移、不删旧缓存，发 Restored{0,0}。
    #[test]
    fn startup_empty_queue_file_keeps_legacy_cache() {
        let dir = TempDir::new("empty-new-file-legacy");
        let paths = data(&dir);
        paths.ensure_dirs().expect("创建数据目录");
        let mut legacy_task =
            Task::new_preset(dir.path().join("legacy-keep.mp4"), PresetV6::default());
        legacy_task.name = "旧缓存保留".to_owned();
        cache::save_pending(&paths, std::slice::from_ref(&legacy_task)).expect("写旧缓存");
        let legacy_path = cache::cache_file_path(&paths);
        let legacy_bytes = fs::read(&legacy_path).expect("读旧缓存");
        // 合法空新文件。
        fs::write(
            queue_file_path(&dir),
            br#"{"version":1,"saved_at_utc":"","tasks":[]}"#,
        )
        .expect("写合法空队列文件");

        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(
            &dir,
            runner.clone(),
            0,
            Arc::new(SystemProcessControl::new()),
        );
        assert_eq!(
            wait_event(&rx, Duration::from_secs(3), |event| {
                matches!(event, QueueEvent::Restored { .. })
            }),
            QueueEvent::Restored {
                tasks: 0,
                disconnected: 0
            }
        );
        let summaries = wait_snapshot(&rx, Duration::from_secs(3), |tasks| tasks.is_empty());
        assert!(summaries.is_empty(), "不得迁移旧缓存任务");
        tx.send(QueueCommand::Shutdown {
            stop_running: false,
        })
        .expect("发送 Shutdown(wait)");
        wait_finished(&rx);
        assert_eq!(
            fs::read(&legacy_path).expect("Wait 退出后旧缓存应保留"),
            legacy_bytes,
            "合法空新文件不得触发迁移/删除旧缓存"
        );
    }

    /// 迁移后写新队列失败（只读目录注入）：旧缓存保留 + QueueSaveFailed 事件，不产生新文件。
    #[test]
    fn startup_migration_write_failure_preserves_legacy_cache() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new("migration-write-fail");
        let paths = data(&dir);
        paths.ensure_dirs().expect("创建数据目录");
        let mut legacy_task = Task::new_preset(
            dir.path().join("legacy-write-fail.mp4"),
            PresetV6::default(),
        );
        legacy_task.name = "迁移写失败".to_owned();
        cache::save_pending(&paths, std::slice::from_ref(&legacy_task)).expect("写旧缓存");
        let legacy_path = cache::cache_file_path(&paths);
        let legacy_bytes = fs::read(&legacy_path).expect("读旧缓存");
        // 根目录只读 → 迁移写 QueueTasks.json 必然失败（不依赖序列化注入）。
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o555)).expect("设置只读目录");

        let runner = Arc::new(ShRunner::default());
        let (tx, rx) = start_engine(
            &dir,
            runner.clone(),
            0,
            Arc::new(SystemProcessControl::new()),
        );
        let event = wait_event(&rx, Duration::from_secs(5), |event| {
            matches!(event, QueueEvent::QueueSaveFailed { .. })
        });
        let QueueEvent::QueueSaveFailed { path, error } = event else {
            unreachable!("谓词已限定 QueueSaveFailed")
        };
        assert_eq!(path, queue_file_path(&dir));
        assert!(error.contains("旧缓存已保留"), "错误信息：{error}");
        tx.send(QueueCommand::Shutdown {
            stop_running: false,
        })
        .expect("发送 Shutdown(wait)");
        wait_finished(&rx);
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).expect("恢复目录权限");
        assert_eq!(
            fs::read(&legacy_path).expect("写失败后旧缓存应保留"),
            legacy_bytes
        );
        assert!(
            !queue_file_path(&dir).exists(),
            "迁移写失败不得产生新队列文件"
        );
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
    use crossbeam_channel::Receiver;
    use std::sync::Mutex;
    use std::time::Duration;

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
// 跨平台单测：启动预设任务的输出回退
// ---------------------------------------------------------------------------

#[cfg(test)]
mod output_fallback_tests {
    use super::{DEFAULT_VIDEO_OUTPUT_CONTAINER, compute_output_path_with_video_fallback};
    use crate::preset::{AutoNamingOption, PresetV6, VideoEncoderType};
    use std::collections::HashSet;
    use std::path::PathBuf;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    fn preset() -> PresetV6 {
        PresetV6 {
            video_encoder_type: VideoEncoderType::Video,
            auto_naming_option: AutoNamingOption::Disabled,
            ..PresetV6::default()
        }
    }

    fn fixed_now() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_589_702_400)
    }

    #[test]
    fn video_preset_without_container_falls_back_to_default_mp4() {
        // 3FUI「仅包含视频参数」预设不写容器：命令行启动任务必须回退到面板默认容器，
        // 否则空输出会让 ffmpeg 立即失败（journal `"output":""`）。
        let input = PathBuf::from("/videos/素材 一.mkv");
        let reserved = HashSet::new();
        let (path, container) =
            compute_output_path_with_video_fallback(&preset(), &input, &reserved, fixed_now());
        assert_eq!(container, Some(DEFAULT_VIDEO_OUTPUT_CONTAINER));
        assert!(!path.as_os_str().is_empty(), "视频预设不得算出空输出路径");
        assert_eq!(path.extension().and_then(|ext| ext.to_str()), Some("mp4"));
        assert_eq!(path.parent(), input.parent(), "默认落在输入目录");
    }

    #[test]
    fn explicit_container_or_non_video_keeps_original_semantics() {
        let input = PathBuf::from("/videos/in.mkv");
        let reserved = HashSet::new();

        // 已显式指定容器：不回退、不改写。
        let mut with_container = preset();
        with_container.output_container = ".mkv".to_owned();
        let (path, container) = compute_output_path_with_video_fallback(
            &with_container,
            &input,
            &reserved,
            fixed_now(),
        );
        assert_eq!(container, None);
        assert_eq!(path.extension().and_then(|ext| ext.to_str()), Some("mkv"));

        // 非视频预设（图片/未选择）：保持 3FUI 语义，返回空路径由调用方报可执行错误。
        let mut image = preset();
        image.video_encoder_type = VideoEncoderType::Image;
        let (path, container) =
            compute_output_path_with_video_fallback(&image, &input, &reserved, fixed_now());
        assert_eq!(container, None);
        assert!(path.as_os_str().is_empty());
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
    use super::{FailedOutputDelete, cleanup_failed_output_file, should_cleanup_failed_output};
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
        // 3FUI 只清理 `.mp4`：`.mkv`/`.mov` 等一律不删（对照用例）。
        let input = PathBuf::from("/outputs/in.mp4");
        assert!(!should_cleanup_failed_output(
            &PathBuf::from("/outputs/out.mkv"),
            &input,
            false,
            true
        ));
        assert!(should_cleanup_failed_output(
            &PathBuf::from("/outputs/out.MP4"),
            &input,
            false,
            true
        ));
        // 本次之前就存在 / 等于输入 / 文件不存在 → 不清理。
        let mp4 = PathBuf::from("/outputs/out.mp4");
        assert!(!should_cleanup_failed_output(&mp4, &input, true, true));
        assert!(!should_cleanup_failed_output(&mp4, &mp4, false, true));
        assert!(!should_cleanup_failed_output(&mp4, &input, false, false));
    }
}
