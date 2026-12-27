//! 编码队列：任务/步骤状态机、进度解析、日志缓冲、单所有者调度引擎与持久化。
//!
//! 本模块实现任务/步骤状态机（含能力矩阵与执行令牌），并承载 [`progress`] 与
//! [`log`] 的公开类型；`engine`/`cache` 由各自子模块实现。
//!
//! 状态机与能力矩阵严格对齐 3FUI `编码任务_v6`（`功能/编码任务_v6.vb`）：
//! - 任务状态：未处理 0 / 正在处理 1 / 已暂停 2 / 已完成 10 / 已停止 20 / 错误 99；
//! - 步骤状态：未处理 0 / 正在处理 1 / 已完成 10 / 已停止 20 / 错误 99；
//! - 无「复制任务/自动重试」，只有「复制命令行 / 重置后手动开始」；
//! - `ExecToken` 复刻 VB 私有字段「执行版本」：旧执行不得写回新执行的状态。
//!
//! 与 3FUI 的已知差异（由队列引擎落实）：手动停止后取消 `allow_auto_start`
//! 不会被自动调度重新启动；本文件保留 3FUI 原始能力公式以便对照。

pub mod cache;
pub mod diagnostics;
pub mod engine;
pub mod log;
pub mod output_roots;
pub mod output_safety;
pub mod persistence;
pub mod progress;
pub mod segment;

pub use diagnostics::{DiagnosticSession, TaskFailureSummary};
pub use output_roots::{OUTPUT_OUT_OF_ROOT_MESSAGE, OutputRootError, OutputRoots};

use crate::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::ffmpeg::FfmpegFeature;
use crate::preset::{CommandStage, PresetV6};
use crate::queue::log::LogBuffer;
use crate::queue::progress::Progress;

/// 声明一个 3FUI 兼容的「数值状态」枚举：
/// 显式数值映射 + 中文名称 + 数字/成员名双兼容 serde（未知数值回退到 `fallback`）。
macro_rules! queue_state_enum {
    (
        $(#[$meta:meta])*
        pub enum $name:ident {
            default: $default:ident,
            fallback: $fallback:ident,
            $(
                $(#[$variant_meta:meta])*
                $variant:ident = $value:literal => $label:literal,
            )+
        }
    ) => {
        $(#[$meta])*
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum $name {
            $(
                $(#[$variant_meta])*
                $variant,
            )+
        }

        impl $name {
            /// 全部取值（能力矩阵/测试遍历用）。
            pub const ALL: &'static [$name] = &[$($name::$variant),+];

            /// 3FUI 数值。
            pub fn as_i32(self) -> i32 {
                match self {
                    $($name::$variant => $value,)+
                }
            }

            /// 由 3FUI 数值恢复；未知数值回退为 `$fallback`（坏缓存不阻塞加载）。
            pub fn from_i32(value: i32) -> Self {
                match value {
                    $($value => $name::$variant,)+
                    _ => $name::$fallback,
                }
            }

            /// 中文名称（UI 显示）。
            pub fn label_zh(self) -> &'static str {
                match self {
                    $($name::$variant => $label,)+
                }
            }

            /// 由成员名/中文名/数字字符串恢复（缓存兼容读取）。
            pub fn from_label(value: &str) -> Option<Self> {
                let trimmed = value.trim();
                if let Ok(number) = trimmed.parse::<i32>() {
                    return Some($name::from_i32(number));
                }
                $(
                    if trimmed.eq_ignore_ascii_case(stringify!($variant)) || trimmed == $label {
                        return Some($name::$variant);
                    }
                )+
                None
            }
        }

        impl Default for $name {
            fn default() -> Self {
                $name::$default
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_i32(self.as_i32())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct StateVisitor;

                impl Visitor<'_> for StateVisitor {
                    type Value = $name;

                    fn expecting(
                        &self,
                        formatter: &mut std::fmt::Formatter<'_>,
                    ) -> std::fmt::Result {
                        formatter.write_str("队列状态值（数字或成员名/中文名）")
                    }

                    fn visit_i64<E: de::Error>(self, value: i64) -> Result<Self::Value, E> {
                        Ok($name::from_i32(value as i32))
                    }

                    fn visit_u64<E: de::Error>(self, value: u64) -> Result<Self::Value, E> {
                        Ok($name::from_i32(value as i32))
                    }

                    fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                        $name::from_label(value)
                            .ok_or_else(|| E::custom(format!("未知{}：{value}", stringify!($name))))
                    }
                }

                deserializer.deserialize_any(StateVisitor)
            }
        }
    };
}

/// 任务 ID（3FUI GUID "N" 格式的 32 位小写十六进制）。
///
/// 实现不引入 `rand` 依赖：时间纳秒 + 进程号 + 进程内原子计数器混合而成，
/// 单实例桌面应用足够唯一；持久化缓存加载时按 3FUI 行为重新生成。
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct TaskId(String);

/// 任务 ID 计数器（保证同一纳秒内多次创建也不重复）。
static TASK_ID_COUNTER: AtomicU64 = AtomicU64::new(0);

impl TaskId {
    /// 生成新任务 ID（32 位小写十六进制，形如 3FUI 的 GUID "N"）。
    pub fn new() -> Self {
        let counter = TASK_ID_COUNTER.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0);
        let pid = u64::from(crate::runtime::process_id());
        let high = nanos ^ counter.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let low = pid.wrapping_mul(0xBF58_476D_1CE4_E5B9).rotate_left(17) ^ counter;
        Self(format!("{high:016x}{low:016x}"))
    }

    /// 由已有字符串恢复（缓存加载/测试用）。
    pub fn from_string(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// 字符串视图。
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for TaskId {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Display for TaskId {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

queue_state_enum! {
    /// 编码任务状态（3FUI `编码任务状态_v6`）。
    pub enum TaskState {
        default: Pending,
        fallback: Error,
        /// 未处理。
        Pending = 0 => "未处理",
        /// 正在处理。
        Running = 1 => "正在处理",
        /// 已暂停。
        Paused = 2 => "已暂停",
        /// 已完成。
        Completed = 10 => "已完成",
        /// 已停止。
        Stopped = 20 => "已停止",
        /// 错误。
        Error = 99 => "错误",
    }
}

impl TaskState {
    /// 是否运行中状态（正在处理/已暂停）。
    pub fn is_running_like(self) -> bool {
        matches!(self, Self::Running | Self::Paused)
    }

    /// 是否终态（已完成/已停止/错误）。
    pub fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Stopped | Self::Error)
    }
}

queue_state_enum! {
    /// 编码步骤状态（3FUI `编码步骤状态_v6`，没有「已暂停」）。
    pub enum StepState {
        default: Pending,
        fallback: Error,
        /// 未处理。
        Pending = 0 => "未处理",
        /// 正在处理。
        Running = 1 => "正在处理",
        /// 已完成。
        Completed = 10 => "已完成",
        /// 已停止。
        Stopped = 20 => "已停止",
        /// 错误。
        Error = 99 => "错误",
    }
}

/// 任务耗时计时器（替代 VB `Stopwatch`；暂停时停止累计）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct TaskTimer {
    accumulated: Duration,
    started_at: Option<Instant>,
}

impl TaskTimer {
    /// 新建（未运行）。
    pub fn new() -> Self {
        Self::default()
    }

    /// 开始计时（已在计时则无操作）。
    pub fn start(&mut self) {
        if self.started_at.is_none() {
            self.started_at = Some(Instant::now());
        }
    }

    /// 暂停计时并累计已运行时长。
    pub fn stop(&mut self) {
        if let Some(started_at) = self.started_at.take() {
            self.accumulated = self.accumulated.saturating_add(started_at.elapsed());
        }
    }

    /// 清零并停止（VB `Stopwatch.Reset`）。
    pub fn reset(&mut self) {
        self.accumulated = Duration::ZERO;
        self.started_at = None;
    }

    /// 清零并立即开始（VB `Stopwatch.Restart`）。
    pub fn restart(&mut self) {
        self.reset();
        self.start();
    }

    /// 是否正在计时。
    pub fn is_running(&self) -> bool {
        self.started_at.is_some()
    }

    /// 累计耗时（运行中时包含当前这一段）。
    pub fn elapsed(&self) -> Duration {
        match self.started_at {
            Some(started_at) => self.accumulated.saturating_add(started_at.elapsed()),
            None => self.accumulated,
        }
    }
}

/// 任务执行令牌（复刻 VB 私有字段「执行版本」）。
///
/// `Task::begin_execution` 成功时返回一个令牌；后续写状态/收尾必须携带该令牌，
/// 过期令牌（旧执行）会被拒绝，避免暂停/停止后重新调度时旧执行覆盖新状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ExecToken(u64);

impl ExecToken {
    /// 无效令牌：`begin_execution` 因状态不允许而失败时返回。
    pub const INVALID: Self = Self(0);

    /// 是否有效。
    pub fn is_valid(self) -> bool {
        self.0 != 0
    }

    /// 执行版本号（0 表示无效）。
    pub fn generation(self) -> u64 {
        self.0
    }
}

/// 3FUI `获取阶段显示名称`。
pub fn stage_display_name(stage: CommandStage) -> &'static str {
    match stage {
        CommandStage::ProbeDuration => "ffprobe 获取时长",
        CommandStage::TwoPassFirst => "二次编码 1/2",
        CommandStage::TwoPassSecond => "二次编码 2/2",
        _ => "编码",
    }
}

/// 3FUI `格式化进程文件名`（`编码队列_v6.vb:838-845`）：
/// 空名回退 `ffmpeg`；含空白且尚未用双引号包住时整体加引号。
pub fn format_process_name(value: &str) -> String {
    let mut name = value.trim();
    if name.is_empty() {
        name = "ffmpeg";
    }
    let already_quoted = name.starts_with('"') && name.ends_with('"');
    if name.chars().any(char::is_whitespace) && !already_quoted {
        format!("\"{name}\"")
    } else {
        name.to_owned()
    }
}

/// 把 argv 拼成命令行显示文本（含空白的参数加双引号；日志/查看参数/复制用）。
pub fn display_argv(argv: &[String]) -> String {
    argv.iter()
        .map(|arg| {
            if arg.chars().any(char::is_whitespace) && !(arg.starts_with('"') && arg.ends_with('"'))
            {
                format!("\"{}\"", arg.replace('"', "\\\""))
            } else {
                arg.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// 编码步骤（3FUI `编码步骤_v6`）。
#[derive(Debug, Clone, PartialEq)]
pub struct Step {
    /// 命令行阶段（3FUI `命令行阶段`：普通单次 / FFprobe 获取时长 / 二压两遍）。
    pub stage: CommandStage,
    /// 显示名称（3FUI `获取阶段显示名称`：编码 / ffprobe 获取时长 / 二次编码 1/2 / 2/2）。
    pub display_name: String,
    /// 命令行显示字符串（3FUI `命令行`；日志/查看参数/复制用）。
    pub command_line: String,
    /// 实际执行文件名（ffmpeg / ffprobe 路径替换后）。
    pub actual_program: String,
    /// 实际执行参数。
    pub actual_args: String,
    /// 滤镜图（传给执行器的附加信息）。
    pub filter_graph: String,
    /// `-map` 参数文本。
    pub map_args: String,
    /// 输出滤镜参数文本。
    pub output_filter_args: String,
    /// 是否需要媒体总时长（剪辑/进度计算用）。
    pub needs_media_duration: bool,
    /// 说明/备注。
    pub note: String,
    /// 步骤状态。
    pub state: StepState,
    /// 输出缓存（ffprobe 等步骤的 stdout；3FUI 上限 2000 行、超出保留最新 1000 行）。
    pub output_cache: Vec<String>,
    /// 进程退出码（执行结束后回填）。
    pub exit_code: Option<i32>,
}

impl Step {
    /// 新建步骤（显示名称由阶段推导）。
    pub fn new(stage: CommandStage, command_line: impl Into<String>) -> Self {
        Self {
            stage,
            display_name: stage_display_name(stage).to_owned(),
            command_line: command_line.into(),
            actual_program: String::new(),
            actual_args: String::new(),
            filter_graph: String::new(),
            map_args: String::new(),
            output_filter_args: String::new(),
            needs_media_duration: false,
            note: String::new(),
            state: StepState::Pending,
            output_cache: Vec::new(),
            exit_code: None,
        }
    }

    /// 追加一行输出缓存（3FUI：超过 2000 行时清掉最旧的，只保留最新 1000 行）。
    pub fn push_output_line(&mut self, line: impl Into<String>) {
        self.output_cache.push(line.into());
        if self.output_cache.len() > 2000 {
            let keep_from = self.output_cache.len() - 1000;
            self.output_cache.drain(..keep_from);
        }
    }

    /// 缓存文本（换行分隔；ffprobe 时长提取用）。
    pub fn output_cache_text(&self) -> String {
        self.output_cache.join("\n")
    }
}

/// 编码任务（3FUI `编码任务_v6` 的可持久化/可展示部分 + 执行控制状态）。
#[derive(Debug, Clone, PartialEq)]
pub struct Task {
    /// 任务 ID。
    pub id: TaskId,
    /// 任务名称（空则用输入文件名展示）。
    pub name: String,
    /// 输入文件路径。
    pub input: PathBuf,
    /// 输出文件路径。
    pub output: PathBuf,
    /// 输出文件是否由自动命名生成（重置时决定是否清空）。
    pub output_auto_named: bool,
    /// 预设（命令行任务为 `None`；同批任务可共享同一不可变快照）。
    pub preset: Option<Arc<PresetV6>>,
    /// 现成命令行（集成工具生成的任务；`argv` 形式）。
    pub command_line: Option<Vec<String>>,
    /// FFmpeg 功能（3FUI `FFmpeg功能`；默认主要编码任务，供按功能解析程序路径）。
    pub ffmpeg_feature: FfmpegFeature,
    /// 任务状态。
    pub state: TaskState,
    /// 编码步骤列表。
    pub steps: Vec<Step>,
    /// 当前步骤索引（-1 = 无当前步骤）。
    pub current_step: i32,
    /// 是否允许自动启动。
    pub allow_auto_start: bool,
    /// 是否被手动停止（3FUI 日志/清理语义用）。
    pub manual_stop: bool,
    /// 完成后是否自动调度队列（3FUI `完成后自动调度队列`，默认 `true`）。
    ///
    /// 集成工具中混流/合并任务为 `false`（3FUI `参与自动调度:=False`），Whisper 保持 `true`。
    pub schedule_after_completion: bool,
    /// 是否为「断开」任务（进程仍在运行但已无法重新接管输入输出；3FUI `恢复进程仍在运行`）。
    pub disconnected: bool,
    /// 断开任务保存的进程身份（恢复时校验 PID 复用；普通任务为 `None`）。
    pub saved_process: Option<engine::RestoredProcess>,
    /// 已保存耗时（3FUI `已保存耗时`；恢复后总耗时 = `saved_elapsed` + `elapsed`）。
    pub saved_elapsed: Duration,
    /// 进度状态。
    pub progress: Progress,
    /// 有界日志缓冲。
    pub log: LogBuffer,
    /// 输入文件大小（字节，0 = 未知）。
    pub input_size: u64,
    /// 媒体总时长（秒，None = 未知）。
    pub media_duration: Option<f64>,
    /// 失败阶段瞬态摘要（3FUI 失败信息；不参与持久化，开始/重置/替换预设时清空）。
    pub failure: Option<TaskFailureSummary>,
    /// 任务耗时（暂停时冻结）。
    pub elapsed: TaskTimer,
    /// 当前子进程 PID（VB `当前进程ID`；无活动进程为 `None`）。
    pub process_id: Option<u32>,
    /// 展示修订号：预设/步骤/输出等影响命令行文本的变化发生时 +1（UI 缓存失效用）。
    pub revision: u64,
    /// 是否正在执行（VB `正在执行标记`）。
    executing: bool,
    /// 是否实际开始过（VB `已实际开始标记`）。
    ever_started: bool,
    /// 本次执行是否收到停止请求（VB `当前执行已请求停止`）。
    stop_requested: bool,
    /// 启动准备异常（输出文件预留失败等；VB `启动准备异常`）。
    startup_error: Option<String>,
    /// 执行版本（VB `执行版本`）。每次 `begin_execution` 成功 +1。
    execution_generation: u64,
}

impl Task {
    /// 基础任务：未处理状态、无预设/命令行。
    fn base() -> Self {
        Self {
            id: TaskId::new(),
            name: String::new(),
            input: PathBuf::new(),
            output: PathBuf::new(),
            output_auto_named: false,
            preset: None,
            command_line: None,
            ffmpeg_feature: FfmpegFeature::PrimaryEncode,
            state: TaskState::Pending,
            steps: Vec::new(),
            current_step: -1,
            allow_auto_start: true,
            manual_stop: false,
            schedule_after_completion: true,
            disconnected: false,
            saved_process: None,
            saved_elapsed: Duration::ZERO,
            progress: Progress::default(),
            log: LogBuffer::default(),
            input_size: 0,
            media_duration: None,
            failure: None,
            elapsed: TaskTimer::default(),
            process_id: None,
            revision: 0,
            executing: false,
            ever_started: false,
            stop_requested: false,
            startup_error: None,
            execution_generation: 0,
        }
    }

    /// 由「输入文件 + 预设」创建任务（输出路径待自动命名计算）。
    ///
    /// 预设参数接受 [`PresetV6`] 或共享的 `Arc<PresetV6>`：批量/同批任务可用
    /// `Arc::clone` 传入同一不可变快照，避免逐任务深拷贝。
    pub fn new_preset(input: impl Into<PathBuf>, preset: impl Into<Arc<PresetV6>>) -> Self {
        let mut task = Self::base();
        task.input = input.into();
        task.preset = Some(preset.into());
        task
    }

    /// 由现成命令行创建任务（集成工具：混流/合并/抽流/质量评测等）。
    pub fn new_command_line(name: impl Into<String>, argv: Vec<String>) -> Self {
        let mut task = Self::base();
        task.name = name.into();
        task.command_line = Some(argv);
        task
    }

    /// 队列显示名称（3FUI：任务名称非空用之，否则输入文件名）。
    pub fn display_name(&self) -> String {
        if !self.name.trim().is_empty() {
            return self.name.clone();
        }
        self.input
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default()
    }

    /// 是否正在执行（VB `正在执行标记`）。
    pub fn is_executing(&self) -> bool {
        self.executing
    }

    /// 是否实际开始过（VB `已实际开始标记`；停止清理结束后会被清零）。
    pub fn has_actually_started(&self) -> bool {
        self.ever_started
    }

    /// 本次执行是否收到停止请求。
    pub fn is_stop_requested(&self) -> bool {
        self.stop_requested
    }

    /// 启动准备异常。
    pub fn startup_error(&self) -> Option<&str> {
        self.startup_error.as_deref()
    }

    /// 设置启动准备异常（输出文件预留失败等）。
    pub fn set_startup_error(&mut self, error: Option<String>) {
        self.startup_error = error;
    }

    // ---- 能力矩阵（严格对齐 3FUI 属性）----

    /// 可移除：非执行中且状态 ∈ {未处理, 已完成, 已停止, 错误}。
    pub fn can_remove(&self) -> bool {
        !self.executing
            && matches!(
                self.state,
                TaskState::Pending | TaskState::Completed | TaskState::Stopped | TaskState::Error
            )
    }

    /// 可重置：非执行中且状态 ∈ {已完成, 已停止, 错误}。
    pub fn can_reset(&self) -> bool {
        !self.executing
            && matches!(
                self.state,
                TaskState::Completed | TaskState::Stopped | TaskState::Error
            )
    }

    /// 可停止：状态 ∈ {正在处理, 已暂停, 错误}（错误态也可停止，与 3FUI 一致）。
    pub fn can_stop(&self) -> bool {
        matches!(
            self.state,
            TaskState::Running | TaskState::Paused | TaskState::Error
        )
    }

    /// 可排序：非执行中且非正在处理/已暂停。
    pub fn can_sort(&self) -> bool {
        !self.executing && !self.state.is_running_like()
    }

    /// 可自动开始（VB `可自动开始`，3FUI 6.5.2 公式：未处理或已停止均可）。
    ///
    /// 注意：引擎自 v0.6.5（3FUI 6.6.0）起**自动调度只接受未处理任务**
    /// （`EngineState::pending_auto_startable`），已停止任务不再被自动重启；本方法保留
    /// 6.5.2 公式以维持状态矩阵契约（`crates/core/tests/queue_state.rs`），引擎不直接
    /// 对已停止任务使用它。
    pub fn can_auto_start(&self) -> bool {
        self.allow_auto_start
            && !self.ever_started
            && !self.executing
            && matches!(self.state, TaskState::Pending | TaskState::Stopped)
    }

    /// 可手动开始（VB `开始执行` 的前置条件：未处理且未在执行）。
    pub fn can_start(&self) -> bool {
        !self.executing && self.state == TaskState::Pending
    }

    /// 可暂停（正在处理且存在执行）。
    pub fn can_pause(&self) -> bool {
        self.executing && self.state == TaskState::Running
    }

    /// 可恢复（已暂停且存在执行）。
    pub fn can_resume(&self) -> bool {
        self.executing && self.state == TaskState::Paused
    }

    // ---- 状态机转换 ----

    /// 开始执行（VB `开始执行`）：仅「未处理且未在执行」时成功。
    ///
    /// 成功时：标记执行中/已实际开始、清停止标记、状态置「正在处理」、执行版本 +1、计时开始，
    /// 返回有效 [`ExecToken`]；否则返回 [`ExecToken::INVALID`] 且不改变任何状态。
    pub fn begin_execution(&mut self) -> ExecToken {
        if self.executing || self.state != TaskState::Pending {
            return ExecToken::INVALID;
        }
        self.executing = true;
        self.ever_started = true;
        self.startup_error = None;
        self.failure = None;
        self.stop_requested = false;
        self.manual_stop = false;
        self.state = TaskState::Running;
        self.execution_generation = self.execution_generation.wrapping_add(1);
        self.revision = self.revision.wrapping_add(1);
        self.elapsed.start();
        ExecToken(self.execution_generation)
    }

    /// 令牌是否仍对应当前执行（VB `是当前执行`）。
    pub fn is_current_execution(&self, token: ExecToken) -> bool {
        self.executing && token.is_valid() && self.execution_generation == token.generation()
    }

    /// 结束执行收尾（VB `结束执行`）：令牌必须仍是当前执行。
    ///
    /// 返回 `true` 表示令牌有效且完成收尾；`false` 表示令牌过期/重复收尾（被拒绝，状态不变）。
    /// 若本次执行收到过停止请求，会清除「已实际开始」标记（3FUI：停止清理结束后允许重新调度；
    /// 本项目的「停止不自动重启」由队列引擎在停止时关闭 `allow_auto_start` 落实）。
    pub fn finish_execution(&mut self, token: ExecToken) -> bool {
        if !self.is_current_execution(token) {
            return false;
        }
        self.executing = false;
        self.elapsed.stop();
        if self.stop_requested {
            self.ever_started = false;
        }
        self.stop_requested = false;
        true
    }

    /// 请求停止（VB `停止并报告是否停止执行`）。
    ///
    /// 返回 `true` 表示停止了一个正在执行的流程（引擎需等待其清理完成）；
    /// `false` 表示仅把非执行中的任务标记为已停止。
    pub fn request_stop(&mut self) -> bool {
        if !self.can_stop() {
            return false;
        }
        let stopped_execution = self.executing;
        if stopped_execution {
            self.stop_requested = true;
        } else {
            self.ever_started = false;
        }
        self.manual_stop = true;
        self.state = TaskState::Stopped;
        self.elapsed.stop();
        stopped_execution
    }

    /// 暂停（状态 正在处理 → 已暂停；进程 SIGSTOP 由 platform 执行）。
    pub fn pause(&mut self) -> bool {
        if !self.can_pause() {
            return false;
        }
        self.state = TaskState::Paused;
        self.elapsed.stop();
        true
    }

    /// 恢复（状态 已暂停 → 正在处理；进程 SIGCONT 由 platform 执行）。
    pub fn resume(&mut self) -> bool {
        if !self.can_resume() {
            return false;
        }
        self.state = TaskState::Running;
        self.elapsed.start();
        true
    }

    /// 阶段循环自然结束：置「已完成」并把进度补到 100%（仅当仍在运行/暂停）。
    pub fn mark_completed(&mut self) -> bool {
        if !self.state.is_running_like() {
            return false;
        }
        self.state = TaskState::Completed;
        self.progress.percent = 1.0;
        self.progress.percent_text = "100%".to_owned();
        true
    }

    /// 执行失败：置「错误」（手动停止时保持「已停止」）。
    pub fn mark_failed(&mut self) -> bool {
        if self.manual_stop {
            return false;
        }
        self.state = TaskState::Error;
        true
    }

    // ---- 断开任务（3FUI `恢复进程仍在运行` 恢复/退出 Detach）----

    /// 恢复为断开任务（进程仍在运行但无法重连输入输出）：
    /// 仅「正在处理/已暂停」且带保存的进程身份时生效，状态保持不变；
    /// 标记执行中（占并发槽/禁止排序移除）并保留身份供暂停/恢复/停止校验。
    pub fn restore_disconnected(&mut self) -> bool {
        if !self.state.is_running_like() {
            return false;
        }
        let Some(process) = self.saved_process.as_ref() else {
            return false;
        };
        self.disconnected = true;
        self.executing = true;
        self.stop_requested = false;
        self.manual_stop = false;
        self.process_id = Some(process.pid);
        self.revision = self.revision.wrapping_add(1);
        true
    }

    /// 清除断开标记与进程身份（3FUI `检查恢复进程` 判定进程消失/断开任务停止后）：
    /// 状态改「已停止」、停止计时、清 PID，允许之后重置/移除/重新调度。
    pub fn clear_disconnected(&mut self) {
        self.disconnected = false;
        self.saved_process = None;
        self.process_id = None;
        self.executing = false;
        self.ever_started = false;
        self.stop_requested = false;
        self.state = TaskState::Stopped;
        self.elapsed.stop();
        self.revision = self.revision.wrapping_add(1);
    }

    /// 总耗时（3FUI `总耗时 = 已保存耗时 + 任务耗时计时器`）。
    pub fn total_elapsed(&self) -> Duration {
        self.saved_elapsed.saturating_add(self.elapsed.elapsed())
    }

    /// 重置（VB `重置`）：仅「可重置」时生效。
    ///
    /// - `keep_output == false`：若输出文件由自动命名生成则清空输出路径与标记；
    /// - 显式指定的输出路径始终保留；
    /// - 清空步骤/日志/进度/媒体时长/计时，状态回到「未处理」。
    ///
    /// 注意：3FUI 6.6.0 `重置` 还会把「允许自动启动」与全局自动开始设置取与
    /// （`允许自动启动 = 允许自动启动 AndAlso 自动开始任务选项 = 0`）；`Task` 无设置上下文，
    /// 该约束由引擎 `reset_tasks` 在调用本方法后应用（回归）。
    ///
    /// 进程、帧服务器缓存等资源由引擎在调用本方法前释放（VB `释放资源`）。
    pub fn reset(&mut self, keep_output: bool) {
        if !self.can_reset() {
            return;
        }
        if !keep_output {
            if self.output_auto_named {
                self.output = PathBuf::new();
            }
            self.output_auto_named = false;
        }
        self.current_step = -1;
        self.manual_stop = false;
        self.ever_started = false;
        self.startup_error = None;
        self.process_id = None;
        self.disconnected = false;
        self.saved_process = None;
        self.saved_elapsed = Duration::ZERO;
        self.failure = None;
        self.log.clear();
        self.steps.clear();
        self.progress = Progress::default();
        self.input_size = 0;
        self.media_duration = None;
        self.elapsed.reset();
        self.revision = self.revision.wrapping_add(1);
        self.state = TaskState::Pending;
    }

    /// 用共享预设快照整体替换任务预设（3FUI `替换预设快照` 语义）。
    ///
    /// 仅在「未处理且未执行」时生效；自动命名输出会被清空以按新预设重算，
    /// 步骤/当前步骤/媒体总时长/进度与瞬态失败信息清空，展示修订号 +1。
    /// 传入的 `Arc` 原样保存（共享快照），不修改或克隆其内容。
    pub fn replace_preset_snapshot(&mut self, preset: Arc<PresetV6>) -> bool {
        if self.executing || self.state != TaskState::Pending {
            return false;
        }
        self.preset = Some(preset);
        if self.output_auto_named {
            self.output = PathBuf::new();
            self.output_auto_named = false;
        }
        self.steps.clear();
        self.current_step = -1;
        self.media_duration = None;
        self.progress = Progress::default();
        self.failure = None;
        self.revision = self.revision.wrapping_add(1);
        true
    }

    /// 用参数面板的新预设覆盖任务（3FUI `修改预设任务核心` 的可修改分支）。
    ///
    /// 仅替换预设快照的 Arc，不清空/改写快照内容；其余语义同
    /// [`Task::replace_preset_snapshot`]。
    pub fn apply_preset(&mut self, preset: Arc<PresetV6>) -> bool {
        self.replace_preset_snapshot(preset)
    }

    /// 当前步骤（越界返回 `None`）。
    pub fn current_step_ref(&self) -> Option<&Step> {
        if self.current_step < 0 {
            return None;
        }
        self.steps.get(self.current_step as usize)
    }

    /// 当前步骤（可变）。
    pub fn current_step_mut(&mut self) -> Option<&mut Step> {
        if self.current_step < 0 {
            return None;
        }
        self.steps.get_mut(self.current_step as usize)
    }
}

// ---- 队列引擎公开接口（在 queue 根导出） ----

pub use engine::{
    BatchPresetSpec, ChildHandle, CommandPlan, CorePlanProvider, EngineConfig, ExitInfo,
    GeneratedStage, LineEvent, PlanProvider, ProcessAffinityError, ProcessControl, ProcessError,
    ProcessIdentity, ProcessRunner, ProcessSignal, QueueCommand, QueueEngine, QueueEvent,
    RecycleFn, RuntimeSettings, SavedProcessIdentity, ShutdownMode, SpawnSpec,
    SystemProcessControl, TaskSummary, TempCleanup, concurrency_limit,
};
pub use persistence::{
    BeginWrite, JOURNAL_COMPACT_MIN_BYTES, JOURNAL_COMPACT_RETRY, JOURNAL_FORMAT_LINE, JournalLoad,
    JournalWriter, JournalWriterCommand, JournalWriterEvent, LoadedJournal, ProgressSnapshot,
    QUEUE_FILE_NAME, QUEUE_SAVE_DEBOUNCE, QueueFile, RestoredProcess, SnapshotRequest,
    SnapshotResponse, StepSnapshot, TaskSnapshot, WriteFailure, WriteFinished, WriteKind,
    WriteSummary, WriterSeed, delete_legacy_pending_caches, legacy_pending_cache_paths,
    load_journal, process_identity, queue_backup_path, queue_file_path,
};
