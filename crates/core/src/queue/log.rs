//! 有界任务日志缓冲。
//!
//! 复刻 3FUI `编码任务_v6` 的日志子系统（`功能/编码任务_v6.vb`：追加日志 / 清空日志 /
//! 裁剪日志缓存 / 筛选日志条目）与 `FFmpeg输出语法高亮器_v6.vb` 的着色 token 规则。
//!
//! 关键语义（§5）：
//! - 进度日志 1000ms 节流，错误日志不节流；
//! - 错误判定委托 `queue::diagnostics` 规则分类器（无状态入口 [`is_error_output`]）；
//! - 引擎进程输出经 [`LogBuffer::append_process`] 写入权威诊断结论，不再被日志层二次猜测；
//! - `version` 每次追加 +1，`structure_version` 在清空/裁剪时 +1（UI 据此增量刷新）；
//! - 非进度日志永不裁剪；进度日志可设独立上限（0 = 关闭，默认关闭），并受总软上限约束；
//! - 最近一条完整进度行独立于「进度日志保留」设置单独记录（[`LogBuffer::latest_progress`]），
//!   即使进度日志关闭/被裁剪，队列卡片底行仍能显示原始进度；
//! - 单行截断：普通行最多 16 KiB 字符、进度行最多 256 字符（UTF-8 边界安全，末尾 `…`）；
//! - 五种显示模式：全部 / 不含进度 / 仅错误 / 当前阶段 / 进度日志。
//!
//! 「进度日志独立上限」对应 3FUI 6.6.2 `每个编码任务的进度日志保留条数`
//! （关闭 / 100 / 200 / 300，默认关闭）；未调用 [`LogBuffer::set_progress_limit`] 时
//! 保持旧的「仅总软上限」行为，兼容既有调用方与测试。

use std::collections::VecDeque;
use std::sync::LazyLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use regex::Regex;

use crate::command::output::local_utc_offset_seconds;
use crate::queue::diagnostics;
use crate::queue::progress::is_progress_line;

/// 进度日志默认节流间隔（3FUI：1000ms）。
pub const DEFAULT_PROGRESS_THROTTLE: Duration = Duration::from_millis(1000);

/// 默认日志保留条数（3FUI 设置索引 1 = 500 行）。
pub const DEFAULT_LOG_LIMIT: usize = 500;

/// 单条**非进度**日志的最大字符数（3FUI `单条日志最大字符数 = 16 * 1024`）。
pub const MAX_LOG_LINE_CHARS: usize = 16 * 1024;

/// 单条**进度**日志的最大字符数（3FUI `单条进度日志最大字符数 = 256`）。
pub const MAX_PROGRESS_LINE_CHARS: usize = 256;

/// 单行高亮最大长度（UTF-16 代码单元，对应上游 `String.Length` 的 16 KiB 守卫）。
pub const MAX_HIGHLIGHT_LINE_UTF16: usize = 16 * 1024;

/// 日志类别（3FUI `编码任务日志类别_v6`：系统=0 / 输出=1 / 进度=2 / 错误=3）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LogCategory {
    /// 系统消息（`[ffmpegfreeui-rs] ...`）。
    System,
    /// 普通输出。
    #[default]
    Output,
    /// 进度输出。
    Progress,
    /// 错误输出。
    Error,
}

impl LogCategory {
    /// 3FUI 数值。
    pub fn as_i32(self) -> i32 {
        match self {
            Self::System => 0,
            Self::Output => 1,
            Self::Progress => 2,
            Self::Error => 3,
        }
    }

    /// 由 3FUI 数值恢复（未知值按「输出」处理，不 panic）。
    pub fn from_i32(value: i32) -> Self {
        match value {
            0 => Self::System,
            2 => Self::Progress,
            3 => Self::Error,
            _ => Self::Output,
        }
    }

    /// 中文名称（UI 显示）。
    pub fn label_zh(self) -> &'static str {
        match self {
            Self::System => "系统",
            Self::Output => "输出",
            Self::Progress => "进度",
            Self::Error => "错误",
        }
    }
}

/// 日志显示模式（3FUI `编码任务日志显示模式_v6`：0/1/2/3/4）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum LogMode {
    /// 全部输出。
    #[default]
    All,
    /// 最新输出不含进度（任务日志窗口默认）。
    NonProgress,
    /// 仅错误信息。
    ErrorsOnly,
    /// 当前阶段输出。
    CurrentStage,
    /// 仅显示进度日志（3FUI 6.6.2 新增第 5 项）。
    Progress,
}

impl LogMode {
    /// 3FUI 数值。
    pub fn as_i32(self) -> i32 {
        match self {
            Self::All => 0,
            Self::NonProgress => 1,
            Self::ErrorsOnly => 2,
            Self::CurrentStage => 3,
            Self::Progress => 4,
        }
    }

    /// 由 3FUI 数值恢复（未知值按「全部输出」处理）。
    pub fn from_i32(value: i32) -> Self {
        match value {
            1 => Self::NonProgress,
            2 => Self::ErrorsOnly,
            3 => Self::CurrentStage,
            4 => Self::Progress,
            _ => Self::All,
        }
    }
}

/// 日志条目（3FUI `编码任务日志条目_v6`）。
#[derive(Debug, Clone, PartialEq)]
pub struct LogEntry {
    /// 递增序号（跨清空保持单调）。
    pub seq: u64,
    /// 记录时间（墙钟）。
    pub time: SystemTime,
    /// 阶段显示名（空字符串表示无阶段）。
    pub stage: String,
    /// 日志文本（单行，不含换行符）。
    pub text: String,
    /// 类别。
    pub category: LogCategory,
    /// 是否错误（诊断分类/强制错误/错误类别）。
    pub is_error: bool,
}

impl LogEntry {
    /// 时间文本 `HH:MM:SS`（本地时区，3FUI `时间 = DateTime.Now`）。
    pub fn time_text(&self) -> String {
        format_wall_time_hms(self.time)
    }
}

/// 最近一条完整原始进度行（独立于进度日志保留设置与日志裁剪；队列卡片底行用）。
///
/// 进度日志保留关闭（`progress_limit = Some(0)`）时进度行不进入 [`LogBuffer::entries`]，
/// 但仍记录在这里；引擎通过 `QueueEvent::TaskLog.latest_progress` 将其送达 UI，
/// 使卡片底行不依赖「进度日志保留条数」设置。
#[derive(Debug, Clone, PartialEq)]
pub struct LatestProgress {
    /// 进度行序号：每接受一条进度行 +1（用于事件侧判断是否有新进度；清空后保持单调）。
    pub seq: u64,
    /// 记录时间（墙钟）。
    pub time: SystemTime,
    /// 阶段显示名（空字符串表示无阶段）。
    pub stage: String,
    /// 完整原始进度行文本（单行，已按进度行上限截断）。
    pub text: String,
}

/// 把 `SystemTime` 格式化为本地时区的 `HH:MM:SS`。
///
/// 3FUI 日志条目时间取 `DateTime.Now`（本地时间，`编码任务_v6.vb:324`）；
/// core 不引入 chrono，偏移量复用 `command::output::local_utc_offset_seconds`。
pub fn format_wall_time_hms(time: SystemTime) -> String {
    format_wall_time_hms_at_offset(time, local_utc_offset_seconds(time))
}

/// 指定 UTC 偏移（秒）的 `HH:MM:SS`（测试/跨时区显示用）。
pub fn format_wall_time_hms_at_offset(time: SystemTime, offset_seconds: i32) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs() as i64)
        .unwrap_or(0);
    let secs_of_day = (secs + i64::from(offset_seconds)).rem_euclid(86_400);
    format!(
        "{:02}:{:02}:{:02}",
        secs_of_day / 3600,
        (secs_of_day % 3600) / 60,
        secs_of_day % 60
    )
}

/// 日志快照（UI 增量刷新用；对应 3FUI `编码任务日志快照_v6`）。
#[derive(Debug, Clone, PartialEq, Default)]
pub struct LogSnapshot {
    /// 筛选后的条目。
    pub entries: Vec<LogEntry>,
    /// 数据版本号（追加时递增）。
    pub version: u64,
    /// 结构版本号（清空/裁剪时递增）。
    pub structure_version: u64,
}

/// 有界任务日志缓冲。
#[derive(Debug, Clone, PartialEq)]
pub struct LogBuffer {
    /// 当前条目（按时间顺序）。
    pub entries: VecDeque<LogEntry>,
    /// 数据版本号：每次成功追加 +1。
    pub version: u64,
    /// 结构版本号：清空或裁剪 +1。
    pub structure_version: u64,
    /// 单调递增序号。
    seq: u64,
    /// 当前进度条目数量（裁剪时只删进度条目）。
    progress_count: usize,
    /// 上次进度日志提交时间（节流用）。
    last_progress_at: Option<Instant>,
    /// 进度日志节流间隔。
    progress_throttle: Duration,
    /// 总条数软上限（0 = 不限）。
    limit: usize,
    /// 进度日志独立上限（`None` = 未设置，仅受总软上限约束；`Some(0)` = 关闭进度日志）。
    progress_limit: Option<usize>,
    /// 最近一条完整原始进度行（独立于进度日志保留设置与裁剪）。
    latest_progress: Option<LatestProgress>,
    /// 进度行序号（仅成功接受的进度行递增，用于事件侧判断是否有新进度）。
    progress_seq: u64,
    /// 最近一次追加的所属阶段（`LogMode::CurrentStage` 使用）。
    current_stage: String,
}

impl Default for LogBuffer {
    fn default() -> Self {
        Self::new(DEFAULT_LOG_LIMIT)
    }
}

impl LogBuffer {
    /// 以指定总条数上限创建（0 = 不限），进度日志节流 1s。
    pub fn new(limit: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            version: 0,
            structure_version: 0,
            seq: 0,
            progress_count: 0,
            last_progress_at: None,
            progress_throttle: DEFAULT_PROGRESS_THROTTLE,
            limit,
            progress_limit: None,
            latest_progress: None,
            progress_seq: 0,
            current_stage: String::new(),
        }
    }

    /// 以总上限 + 进度独立上限创建（0 = 关闭进度日志）；节流 1s。
    pub fn with_limits(limit: usize, progress_limit: usize) -> Self {
        let mut buffer = Self::new(limit);
        buffer.set_progress_limit(progress_limit);
        buffer
    }

    /// 自定义节流间隔创建（测试与后续 UI 设置使用）。
    pub fn with_throttle(limit: usize, progress_throttle: Duration) -> Self {
        Self {
            progress_throttle,
            ..Self::new(limit)
        }
    }

    /// 当前条数。
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// 是否为空。
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// 当前条数上限（0 = 不限）。
    pub fn limit(&self) -> usize {
        self.limit
    }

    /// 进度日志独立上限（`None` = 未设置；`Some(0)` = 关闭）。
    pub fn progress_limit(&self) -> Option<usize> {
        self.progress_limit
    }

    /// 最近一条完整原始进度行（独立于进度日志保留设置与裁剪）。
    ///
    /// 进度日志关闭时进度行不进 `entries`，但这里仍会更新；`clear()` 会清空。
    pub fn latest_progress(&self) -> Option<&LatestProgress> {
        self.latest_progress.as_ref()
    }

    /// 设置进度日志独立上限并立即裁剪；返回结构是否变化（有进度条目被删除）。
    ///
    /// `0` = 关闭进度日志：既有进度行清空，后续进度行不再入缓冲；非进度行不受影响。
    pub fn set_progress_limit(&mut self, progress_limit: usize) -> bool {
        self.progress_limit = Some(progress_limit);
        self.trim()
    }

    /// 进度条目数量。
    pub fn progress_count(&self) -> usize {
        self.progress_count
    }

    /// 最近一次追加所属阶段。
    pub fn current_stage(&self) -> &str {
        &self.current_stage
    }

    /// 设置进度节流间隔。
    pub fn set_progress_throttle(&mut self, progress_throttle: Duration) {
        self.progress_throttle = progress_throttle;
    }

    /// 设置条数上限并立即裁剪；返回是否有条目被删除（结构变化）。
    pub fn set_limit(&mut self, limit: usize) -> bool {
        self.limit = limit;
        self.trim()
    }

    /// 追加一条日志（由文本内容推断类别：诊断分类器命中 → 错误；`[ffmpegfreeui-rs]` 前缀 → 系统；
    /// 进度行 → 进度；其余 → 输出）。
    ///
    /// 进度日志受节流限制；错误日志永不节流。空文本被忽略。
    pub fn append(&mut self, stage: &str, text: impl Into<String>, forced_error: bool) {
        let text = text.into();
        if text.is_empty() {
            return;
        }
        let category = if forced_error || is_error_output(&text) {
            LogCategory::Error
        } else if text.starts_with("[ffmpegfreeui-rs]") {
            LogCategory::System
        } else if is_progress_line(&text) {
            LogCategory::Progress
        } else {
            LogCategory::Output
        };
        let is_error = forced_error || category == LogCategory::Error;
        self.append_classified(stage, text, category, is_error);
    }

    /// 显式指定类别追加（内部系统/错误行等使用）。
    ///
    /// 显式类别不会被无状态分类器再次升级；若文本实际为错误行，调用方必须以
    /// [`LogCategory::Error`] 或 `forced_error` 显式写入。
    pub fn append_with_category(
        &mut self,
        stage: &str,
        text: impl Into<String>,
        category: LogCategory,
        forced_error: bool,
    ) {
        let text = text.into();
        if text.is_empty() {
            return;
        }
        let is_error = forced_error || category == LogCategory::Error;
        let category = if is_error {
            LogCategory::Error
        } else {
            category
        };
        self.append_classified(stage, text, category, is_error);
    }

    /// 引擎进程输出专用入口：接受诊断会话给出的权威错误结论，日志层不再二次猜测。
    ///
    /// 进度行（且结论非错误）归为进度（仍受节流）；否则结论为错误时归为错误；
    /// 其余按系统前缀 / 普通输出归类。空文本被忽略。
    pub fn append_process(&mut self, stage: &str, text: impl Into<String>, diagnostic_error: bool) {
        let text = text.into();
        if text.is_empty() {
            return;
        }
        let category = if is_progress_line(&text) && !diagnostic_error {
            LogCategory::Progress
        } else if diagnostic_error {
            LogCategory::Error
        } else if text.starts_with("[ffmpegfreeui-rs]") {
            LogCategory::System
        } else {
            LogCategory::Output
        };
        let is_error = diagnostic_error || category == LogCategory::Error;
        self.append_classified(stage, text, category, is_error);
    }

    /// 已确定类别与错误标记后的统一写入路径。
    fn append_classified(
        &mut self,
        stage: &str,
        text: String,
        category: LogCategory,
        is_error: bool,
    ) {
        // 进度日志 1s 节流；错误日志不节流（VB：If 类别 = 进度 AndAlso Not isError）。
        if category == LogCategory::Progress && !is_error {
            let now = Instant::now();
            if let Some(last) = self.last_progress_at
                && now.duration_since(last) < self.progress_throttle
            {
                return;
            }
            self.last_progress_at = Some(now);
        }

        // 单行截断（3FUI 16 KiB / 进度 256 字符）：先判类别再按类别选上限。
        let max_chars = if category == LogCategory::Progress {
            MAX_PROGRESS_LINE_CHARS
        } else {
            MAX_LOG_LINE_CHARS
        };
        let text = truncate_log_line(&text, max_chars);
        let time = SystemTime::now();

        // 最近一条完整进度行独立于「进度日志保留」设置记录：即使 progress_limit == Some(0)
        // 也要更新，供引擎通过 TaskLog.latest_progress 送达 UI 作为队列卡片底行。
        if category == LogCategory::Progress {
            self.progress_seq += 1;
            self.latest_progress = Some(LatestProgress {
                seq: self.progress_seq,
                time,
                stage: stage.to_owned(),
                text: text.clone(),
            });
        }

        // 进度日志保留已关闭：不入缓冲，也不递增序号/版本（避免每秒触发全量重建事件）。
        if category == LogCategory::Progress && self.progress_limit == Some(0) {
            return;
        }

        self.seq += 1;
        let entry = LogEntry {
            seq: self.seq,
            time,
            stage: stage.to_owned(),
            text,
            category,
            is_error,
        };
        if category == LogCategory::Progress {
            self.progress_count += 1;
        }
        self.current_stage = stage.to_owned();
        self.entries.push_back(entry);
        self.version += 1;
        self.trim();
    }

    /// 追加系统消息（`[ffmpegfreeui-rs] ...`，不节流）。
    pub fn append_system(&mut self, stage: &str, text: impl Into<String>) {
        self.append_with_category(stage, text, LogCategory::System, false);
    }

    /// 清空日志（数据版本 +1、结构版本 +1；序号保持单调）。
    pub fn clear(&mut self) {
        self.entries.clear();
        self.progress_count = 0;
        self.last_progress_at = None;
        self.latest_progress = None;
        self.version += 1;
        self.structure_version += 1;
    }

    /// 最近一条日志。
    pub fn latest(&self) -> Option<&LogEntry> {
        self.entries.back()
    }

    /// 最近一条非进度日志（队列页底部日志行使用）。
    pub fn latest_non_progress(&self) -> Option<&LogEntry> {
        self.entries
            .iter()
            .rev()
            .find(|entry| entry.category != LogCategory::Progress)
    }

    /// 日志快照（`CurrentStage` 使用最近一次追加所属阶段）。
    pub fn snapshot(&self, mode: LogMode) -> LogSnapshot {
        self.snapshot_for_stage(mode, None)
    }

    /// 日志快照（可显式指定 `CurrentStage` 模式使用的阶段名）。
    pub fn snapshot_for_stage(&self, mode: LogMode, stage: Option<&str>) -> LogSnapshot {
        let entries: Vec<LogEntry> = self
            .entries
            .iter()
            .filter(|entry| match mode {
                LogMode::All => true,
                LogMode::NonProgress => entry.category != LogCategory::Progress,
                LogMode::ErrorsOnly => entry.is_error || entry.category == LogCategory::Error,
                LogMode::Progress => entry.category == LogCategory::Progress,
                LogMode::CurrentStage => {
                    let target = stage
                        .filter(|value| !value.is_empty())
                        .unwrap_or(&self.current_stage);
                    !target.is_empty() && entry.stage == target
                }
            })
            .cloned()
            .collect();
        LogSnapshot {
            entries,
            version: self.version,
            structure_version: self.structure_version,
        }
    }

    /// 按显示模式拼接文本（换行分隔，UI 复制日志用）。
    pub fn text_for(&self, mode: LogMode) -> String {
        self.snapshot(mode)
            .entries
            .iter()
            .map(|entry| entry.text.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// 裁剪到上限：只删除最旧的进度条目，非进度条目永不删除。
    ///
    /// 同时满足两个约束（取需要删除的较大值）：
    /// - 总软上限 `limit`（0 = 不限）；
    /// - 进度独立上限 `progress_limit`（`None` = 未设置；`Some(0)` = 全删）。
    ///
    /// 返回是否有条目被删除（结构版本 +1）。
    fn trim(&mut self) -> bool {
        let progress_excess = match self.progress_limit {
            Some(limit) => self.progress_count.saturating_sub(limit),
            None => 0,
        };
        let total_excess = if self.limit == 0 {
            0
        } else {
            self.entries.len().saturating_sub(self.limit)
        };
        let remove_count = progress_excess.max(total_excess).min(self.progress_count);
        if remove_count == 0 {
            return false;
        }
        let mut removed = 0;
        let mut index = 0;
        while removed < remove_count && index < self.entries.len() {
            if self.entries[index].category == LogCategory::Progress {
                self.entries.remove(index);
                removed += 1;
            } else {
                index += 1;
            }
        }
        if removed == 0 {
            return false;
        }
        self.progress_count -= removed;
        self.structure_version += 1;
        true
    }
}

/// 单行截断：超过 `max_chars` 时保留前 `max_chars - 1` 个字符并追加 `…`。
///
/// 按 Unicode 标量（Rust `char`）截断，天然落在 UTF-8 边界；与 3FUI
/// `限制日志长度` 的 surrogate 检查等价（不会切出半个字符）。
pub(crate) fn truncate_log_line(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let end = text
        .char_indices()
        .nth(max_chars - 1)
        .map_or(text.len(), |(index, _)| index);
    let mut truncated = String::with_capacity(end + '…'.len_utf8());
    truncated.push_str(&text[..end]);
    truncated.push('…');
    truncated
}

/// 是否错误输出（委托诊断分类器；日志分类、仅错误模式与整行高亮的唯一入口）。
pub fn is_error_output(line: &str) -> bool {
    diagnostics::is_error_output(line)
}

/// 是否告警输出（VB 高亮器：包含 `warning` 或 `deprecated` 整行标黄）。
pub fn is_warning_output(line: &str) -> bool {
    contains_ascii_case_insensitive(line, "warning")
        || contains_ascii_case_insensitive(line, "deprecated")
}

/// ASCII 大小写不敏感子串查找（用于高亮片段，避免 Unicode 折叠导致字节偏移错位）。
fn contains_ascii_case_insensitive(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let needle = needle.as_bytes();
    haystack
        .as_bytes()
        .windows(needle.len())
        .any(|window| window.eq_ignore_ascii_case(needle))
}

/// 行级分类（高亮/日志展示用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LineKind {
    /// 空行。
    Empty,
    /// 错误行（整行红）。
    Error,
    /// 告警行（整行黄：warning / deprecated）。
    Warning,
    /// `[ffmpegfreeui-rs]` 系统消息。
    System,
    /// ffmpeg 进度行。
    Progress,
    /// 普通输出。
    Output,
}

/// 着色 token 类型（颜色由 UI 主题决定，core 只给语义）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenKind {
    /// 错误。
    Error,
    /// 告警。
    Warning,
    /// 系统（`[ffmpegfreeui-rs]` / `Press [q] to stop`）。
    System,
    /// `Input #N` 标题。
    Input,
    /// `Output #N` 标题。
    Output,
    /// 流编号 `Stream #0:0`。
    StreamNumber,
    /// 流类型 `Video:` / `Audio:` 等。
    StreamType,
    /// 键名 `Metadata:` / `Duration:` / `  key:`。
    Key,
    /// 数值（时间/进度键值/分辨率/单位）。
    Value,
    /// 格式/编码器名（h264 / aac / yuv420p …）。
    Format,
    /// 引号路径。
    Path,
    /// 命令行选项（`-hide_banner`）。
    Option,
    /// 进度键值对（`time=00:00:01.00`）。
    Progress,
}

/// 着色片段（字节偏移，UTF-8；egui `LayoutJob` 可直接使用）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ColorSpan {
    /// 起始字节偏移。
    pub start: usize,
    /// 字节长度。
    pub len: usize,
    /// 语义类型。
    pub kind: TokenKind,
}

impl ColorSpan {
    /// 结束字节偏移（不含）。
    pub fn end(&self) -> usize {
        self.start + self.len
    }
}

/// 行级分类。
pub fn classify_line(text: &str) -> LineKind {
    if text.trim().is_empty() {
        return LineKind::Empty;
    }
    if is_error_output(text) {
        return LineKind::Error;
    }
    if is_warning_output(text) {
        return LineKind::Warning;
    }
    if text.starts_with("[ffmpegfreeui-rs]") {
        return LineKind::System;
    }
    if is_progress_line(text) {
        return LineKind::Progress;
    }
    LineKind::Output
}

/// 计算语法高亮片段（复刻 VB 高亮器规则，"先到先得"、片段互不重叠、按起始位置排序）。
pub fn highlight_spans(text: &str) -> Vec<ColorSpan> {
    if text.is_empty() {
        return Vec::new();
    }
    // 整行着色优先：错误 → 红（错误判定在长度守卫之前，超长错误行仍整行红色）。
    if is_error_output(text) {
        return vec![ColorSpan {
            start: 0,
            len: text.len(),
            kind: TokenKind::Error,
        }];
    }
    // 超长命令行/调试转储保留完整原文，不生成海量高亮片段（按 UTF-16 代码单元计）。
    if text.encode_utf16().count() > MAX_HIGHLIGHT_LINE_UTF16 {
        return Vec::new();
    }
    // warning/deprecated → 整行黄（位于长度守卫之后，故超长 warning 行不高亮）。
    if is_warning_output(text) {
        return vec![ColorSpan {
            start: 0,
            len: text.len(),
            kind: TokenKind::Warning,
        }];
    }

    let mut spans: Vec<ColorSpan> = Vec::new();

    add_contains(&mut spans, text, "[ffmpegfreeui-rs]", TokenKind::System);
    for captures in INPUT_OUTPUT_RE.captures_iter(text) {
        let Some(title) = captures.get(1) else {
            continue;
        };
        let kind = if title.as_str().eq_ignore_ascii_case("Input") {
            TokenKind::Input
        } else {
            TokenKind::Output
        };
        push_span(&mut spans, title.start(), title.as_str().len(), kind);
    }
    add_contains(&mut spans, text, "Press [q] to stop", TokenKind::System);
    for keyword in [
        "Metadata:",
        "Side data:",
        "Stream mapping:",
        "configuration:",
        "built with",
    ] {
        add_contains(&mut spans, text, keyword, TokenKind::Key);
    }

    add_regex_matches(
        &mut spans,
        text,
        &STREAM_NUMBER_RE,
        TokenKind::StreamNumber,
        0,
    );
    add_regex_matches(&mut spans, text, &STREAM_TYPE_RE, TokenKind::StreamType, 0);
    add_regex_matches(&mut spans, text, &CHAPTER_RE, TokenKind::StreamNumber, 0);
    add_regex_matches(&mut spans, text, &KEY_NAME_RE, TokenKind::Key, 1);
    add_regex_matches(&mut spans, text, &QUOTED_RE, TokenKind::Path, 0);
    add_regex_matches(&mut spans, text, &OPTION_RE, TokenKind::Option, 1);

    if contains_ascii_case_insensitive(text, "Duration:") {
        for keyword in ["Duration:", "start:", "bitrate:"] {
            add_contains(&mut spans, text, keyword, TokenKind::Key);
        }
        add_contains(&mut spans, text, "N/A", TokenKind::Warning);
        add_regex_matches(&mut spans, text, &CLOCK_RE, TokenKind::Value, 0);
    }

    add_regex_matches(&mut spans, text, &PROGRESS_KV_RE, TokenKind::Progress, 0);
    add_regex_matches(&mut spans, text, &RESOLUTION_RE, TokenKind::Value, 0);
    add_regex_matches(&mut spans, text, &VALUE_UNIT_RE, TokenKind::Value, 0);
    add_regex_matches(&mut spans, text, &FORMAT_RE, TokenKind::Format, 0);

    spans
}

/// 添加包含子串的片段（忽略大小写，ASCII 安全）。
fn add_contains(spans: &mut Vec<ColorSpan>, text: &str, needle: &str, kind: TokenKind) {
    if needle.is_empty() {
        return;
    }
    let needle_bytes = needle.as_bytes();
    let mut offset = 0;
    while offset + needle_bytes.len() <= text.len() {
        let window = &text.as_bytes()[offset..offset + needle_bytes.len()];
        if window.eq_ignore_ascii_case(needle_bytes) && text.is_char_boundary(offset) {
            push_span(spans, offset, needle.len(), kind);
        }
        offset += 1;
    }
}

/// 添加正则匹配的片段（`group_index` 为 0 表示整段匹配）。
fn add_regex_matches(
    spans: &mut Vec<ColorSpan>,
    text: &str,
    regex: &Regex,
    kind: TokenKind,
    group_index: usize,
) {
    for captures in regex.captures_iter(text) {
        let matched = if group_index > 0 {
            captures.get(group_index)
        } else {
            captures.get(0)
        };
        if let Some(matched) = matched {
            let start = matched.start();
            if text.is_char_boundary(start) {
                push_span(spans, start, matched.as_str().len(), kind);
            }
        }
    }
}

/// 添加不重叠片段（VB `添加片段`：与已有片段重叠则跳过，"先到先得"）。
///
/// 片段始终按起始位置有序保存（等价于旧实现先追加、末尾全局排序），
/// 此处按起始位置二分定位后只检查前后相邻片段，避免密集片段时的最坏 O(n²) 重叠检查。
fn push_span(spans: &mut Vec<ColorSpan>, start: usize, len: usize, kind: TokenKind) {
    if len == 0 || start > usize::MAX - len {
        return;
    }
    let end = start + len;
    let index = spans.partition_point(|existing| existing.start < start);
    if index > 0 && spans[index - 1].end() > start {
        return;
    }
    if spans
        .get(index)
        .is_some_and(|existing| existing.start < end)
    {
        return;
    }
    spans.insert(index, ColorSpan { start, len, kind });
}

/// `^\s*(Input|Output)\s+#\d+`（VB `输入输出标题正则`；group 1 = Input/Output）。
static INPUT_OUTPUT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)^\s*(Input|Output)\s+#\d+").expect("Input/Output 正则必须有效")
});

/// `\bStream\s+#\d+:\d+(?:\[[^\]]+\])?(?:\([^)]+\))?`（VB `流编号正则`，括号已配平）。
static STREAM_NUMBER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bStream\s+#\d+:\d+(?:\[[^\]]+\])?(?:\([^)]+\))?").expect("流编号正则必须有效")
});

/// `\b(Video|Audio|Subtitle|Data|Attachment):`（VB `流类型正则`）。
static STREAM_TYPE_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(Video|Audio|Subtitle|Data|Attachment):").expect("流类型正则必须有效")
});

/// `\b(Chapter|Program)\s+#\d+(?::\d+)?`（VB `章节正则`）。
static CHAPTER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(Chapter|Program)\s+#\d+(?::\d+)?").expect("章节正则必须有效")
});

/// `^\s{2,}([A-Za-z0-9_.-][A-Za-z0-9_. -]*):`（VB `键名正则`；group 1 = 键名，无尾部 `\s*`）。
static KEY_NAME_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^\s{2,}([A-Za-z0-9_.-][A-Za-z0-9_. -]*):").expect("键名正则必须有效")
});

/// `'[^']*'|"[^"]*"`（VB `引号内容正则`）。
static QUOTED_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"'[^']*'|"[^"]*""#).expect("引号内容正则必须有效"));

/// 命令行选项（VB `命令选项正则` 的 lookbehind 版改为 `(?:^|\s)` 捕获组，regex crate 不支持 lookbehind）。
static OPTION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|\s)(-{1,2}[A-Za-z0-9][A-Za-z0-9_.:-]*)").expect("命令选项正则必须有效")
});

/// `\b\d{1,2}:\d{2}:\d{2}(?:\.\d+)?\b`（VB `时间正则`）。
static CLOCK_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\b\d{1,2}:\d{2}:\d{2}(?:\.\d+)?\b").expect("时间正则必须有效"));

/// 进度键值对（VB `进度键值正则`）。
static PROGRESS_KV_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(frame|fps|q|size|time|bitrate|speed|dup|drop|total_size|out_time(?:_ms|_us)?|progress)\s*=\s*\S+",
    )
    .expect("进度键值正则必须有效")
});

/// 分辨率（VB `分辨率正则`）。
static RESOLUTION_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b\d{2,5}x\d{2,5}\b(?:\s*\[[^\]]+\])?").expect("分辨率正则必须有效")
});

/// 数值 + 单位（VB `数值单位正则`，原样）。
static VALUE_UNIT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b\d+(?:\.\d+)?\s*(?:k|m|g|t)?(?:b/s|bit/s|bits/s|hz|fps|tbr|tbn|tb|x|s|ms)\b|\b\d+(?:\.\d+)?\s*(?:k|m|g|t)?i?b\b",
    )
    .expect("数值单位正则必须有效")
});

/// 格式/编码器/像素格式名（VB `格式正则`，原样）。
static FORMAT_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:h264|hevc|av1|vp9|vp8|mpeg[124]?|aac|ac3|eac3|opus|vorbis|flac|mp3|pcm_[a-z0-9_]+|png|mjpeg|jpeg|jpegxl|jxl|webp|gif|ass|ssa|subrip|mov_text|yuvj?\d{3,4}p\d*|nv12|p010le|p016le|rgb24|bgr24|rgba|bgra|pal8|fltp|s16p?|s32p?|s64p?|u8p?|dblp?|mono|stereo|5\.1|7\.1|bt\d{3,4}|smpte\d{3}m?)\b(?:\([^)]*\))?",
    )
    .expect("格式正则必须有效")
});

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    /// 3FUI `编码任务_v6.vb:324` 用 `DateTime.Now`（本地时间），不能按 UTC 显示。
    #[test]
    fn wall_time_uses_local_offset() {
        // 2026-01-02 03:04:05 UTC。
        let time = UNIX_EPOCH + Duration::from_secs(1_767_323_045);
        assert_eq!(format_wall_time_hms_at_offset(time, 0), "03:04:05");
        // UTC+8 → 11:04:05。
        assert_eq!(format_wall_time_hms_at_offset(time, 8 * 3600), "11:04:05");
        // 负偏移跨日回绕。
        assert_eq!(
            format_wall_time_hms_at_offset(time, -(5 * 3600 + 4 * 60 + 5)),
            "22:00:00"
        );
    }

    #[test]
    fn progress_limit_is_independent_and_zero_disables_retention() {
        let mut buffer = LogBuffer::with_throttle(0, Duration::ZERO);
        // 未设置独立上限时保持旧行为（只受总软上限约束）。
        assert_eq!(buffer.progress_limit(), None);
        for index in 0..4 {
            buffer.append("编码", format!("frame={index}"), false);
        }
        assert_eq!(buffer.progress_count(), 4);

        // 独立上限 2：只保留最新两条进度行。
        assert!(buffer.set_progress_limit(2));
        assert_eq!(buffer.progress_count(), 2);
        assert_eq!(buffer.snapshot(LogMode::Progress).entries.len(), 2);
        assert_eq!(
            buffer
                .snapshot(LogMode::Progress)
                .entries
                .iter()
                .map(|entry| entry.text.as_str())
                .collect::<Vec<_>>(),
            vec!["frame=2", "frame=3"]
        );
        buffer.append("编码", "frame=4", false);
        assert_eq!(buffer.progress_count(), 2);

        // 总软上限仍然只裁剪进度行，非进度行永不删除（总上限 3 = 1 系统 + 2 进度）。
        let mut buffer = LogBuffer::with_throttle(3, Duration::ZERO);
        buffer.set_progress_limit(100);
        buffer.append("编码", "系统消息", false);
        for index in 0..4 {
            buffer.append("编码", format!("frame={index}"), false);
        }
        assert_eq!(buffer.progress_count(), 2);
        assert_eq!(buffer.snapshot(LogMode::All).entries.len(), 3);
        assert_eq!(buffer.snapshot(LogMode::NonProgress).entries.len(), 1);

        // 0 = 关闭：已有进度行清空，后续进度行不入缓冲且不递增版本。
        let mut buffer = LogBuffer::with_throttle(0, Duration::ZERO);
        buffer.set_progress_limit(100);
        for index in 0..3 {
            buffer.append("编码", format!("frame={index}"), false);
        }
        assert_eq!(buffer.progress_count(), 3);
        assert!(buffer.set_progress_limit(0));
        assert_eq!(buffer.progress_count(), 0);
        assert!(
            !buffer.set_progress_limit(0),
            "没有进度行可删时不应报告结构变化"
        );
        let version = buffer.version;
        buffer.append("编码", "frame=99", false);
        assert_eq!(buffer.progress_count(), 0);
        assert_eq!(buffer.snapshot(LogMode::Progress).entries.len(), 0);
        assert_eq!(buffer.version, version, "关闭时进度行不应递增版本");
        // 非进度行不受「关闭」影响。
        buffer.append("编码", "输出行", false);
        assert_eq!(buffer.snapshot(LogMode::NonProgress).entries.len(), 1);
    }

    #[test]
    fn log_mode_progress_filters_only_progress_entries() {
        let mut buffer = LogBuffer::with_throttle(0, Duration::ZERO);
        buffer.append("编码", "frame=1", false);
        buffer.append("编码", "普通输出", false);
        buffer.append("编码", "Invalid argument", false);
        let progress = buffer.snapshot(LogMode::Progress);
        assert_eq!(progress.entries.len(), 1);
        assert_eq!(progress.entries[0].text, "frame=1");
        assert_eq!(LogMode::Progress.as_i32(), 4);
        assert_eq!(LogMode::from_i32(4), LogMode::Progress);
        assert_eq!(LogMode::from_i32(99), LogMode::All);
    }

    #[test]
    fn log_lines_are_truncated_by_chars_at_utf8_boundaries() {
        // 普通行 16 KiB：多字节字符也不会切出半个 UTF-8 字符。
        let long = "中".repeat(MAX_LOG_LINE_CHARS + 10);
        let mut buffer = LogBuffer::with_throttle(0, Duration::ZERO);
        buffer.append("编码", long, false);
        let text = &buffer.latest().expect("应有日志").text;
        assert_eq!(text.chars().count(), MAX_LOG_LINE_CHARS);
        assert!(text.ends_with('…'));
        assert!(std::str::from_utf8(text.as_bytes()).is_ok());

        // 进度行 256 字符上限（含省略号）。
        let progress_line = format!("frame={}", "中".repeat(MAX_PROGRESS_LINE_CHARS));
        buffer.append("编码", progress_line, false);
        let text = &buffer.latest().expect("应有进度日志").text;
        assert_eq!(text.chars().count(), MAX_PROGRESS_LINE_CHARS);
        assert!(text.ends_with('…'));

        // 恰好等于上限时不截断、不追加省略号。
        let exact = "a".repeat(MAX_PROGRESS_LINE_CHARS);
        let mut buffer = LogBuffer::with_throttle(0, Duration::ZERO);
        buffer.append("编码", exact.clone(), false);
        assert_eq!(buffer.latest().expect("应有日志").text, exact);

        // 截断函数直接覆盖空/极短上限的边界。
        assert_eq!(truncate_log_line("abc", 3), "abc");
        assert_eq!(truncate_log_line("abcd", 3), "ab…");
        assert_eq!(truncate_log_line("中文字", 2), "中…");
        assert_eq!(truncate_log_line("abc", 0), "");
    }

    /// Issue #10 根因：进度日志保留关闭（默认 `progress_log_keep=0`）时进度行不入 `entries`，
    /// 但最近一条完整原始进度行必须单独记录，且不被其后的 handler_name/普通日志/错误行覆盖。
    #[test]
    fn latest_progress_is_recorded_when_progress_logs_disabled() {
        const ISSUE_PROGRESS: &str = "frame= 557 fps=542 q=97.0 size= 768KiB time=00:00:09.99 bitrate= 629.6kbits/s speed=9.72x elapsed=0:00:01.02";
        const HANDLER: &str = "handler_name    :SoundHandler";
        let mut buffer = LogBuffer::with_throttle(DEFAULT_LOG_LIMIT, Duration::ZERO);
        buffer.set_progress_limit(0);
        assert!(buffer.latest_progress().is_none());

        buffer.append("编码", ISSUE_PROGRESS, false);
        // 进度日志保留关闭：进度行不入缓冲、不递增版本/序号（日志窗口行为不变）。
        assert!(buffer.entries.is_empty());
        assert_eq!(buffer.version, 0);
        assert_eq!(buffer.progress_count(), 0);
        let progress = buffer
            .latest_progress()
            .expect("关闭保留时仍应记录最近进度");
        assert_eq!(progress.text, ISSUE_PROGRESS);
        assert_eq!(progress.stage, "编码");
        assert_eq!(progress.seq, 1);

        // 后续 handler_name/普通日志不覆盖最近进度。
        buffer.append("编码", HANDLER, false);
        assert_eq!(buffer.len(), 1);
        assert_eq!(buffer.latest().expect("日志").text, HANDLER);
        assert_eq!(
            buffer.latest_progress().expect("进度").text,
            ISSUE_PROGRESS,
            "后续普通日志不得覆盖最近进度"
        );

        // 新进度更新记录（节流为 0），仍不进入日志缓冲。
        let next = "frame= 900 fps= 600 q=95.0 size= 1024KiB time=00:00:15.00 bitrate= 812.4kbits/s speed=11.25x elapsed=0:00:01.30";
        buffer.append("编码", next, false);
        let progress = buffer.latest_progress().expect("进度");
        assert_eq!(progress.text, next);
        assert_eq!(progress.seq, 2);
        assert_eq!(buffer.entries.len(), 1);
        assert_eq!(buffer.version, 1, "仅 handler_name 递增过版本");

        // 形似进度的错误行仍归为错误：不得覆盖最近进度。
        buffer.append("编码", "Error while decoding frame= 10 fps=25", false);
        assert!(buffer.latest().expect("日志").is_error);
        assert_eq!(buffer.latest_progress().expect("进度").text, next);
        assert_eq!(buffer.latest_progress().expect("进度").seq, 2);

        // 清空：日志与最近进度一起清空，新的进度重新记录（序号保持单调）。
        buffer.clear();
        assert!(buffer.latest_progress().is_none());
        buffer.append("编码", ISSUE_PROGRESS, false);
        let progress = buffer.latest_progress().expect("进度");
        assert_eq!(progress.text, ISSUE_PROGRESS);
        assert_eq!(progress.seq, 3);
    }

    /// 最近进度独立于进度日志裁剪：进度上限调小/关闭、总软上限裁剪都不得丢失底行记录。
    #[test]
    fn latest_progress_survives_progress_log_trimming_and_total_limit() {
        const P1: &str =
            "frame= 1 fps=25 q=23.0 size=1kB time=00:00:01.00 bitrate=1.0kbits/s speed=1x";
        const P2: &str =
            "frame= 2 fps=25 q=23.0 size=2kB time=00:00:02.00 bitrate=1.0kbits/s speed=1x";
        const P3: &str =
            "frame= 3 fps=25 q=23.0 size=3kB time=00:00:03.00 bitrate=1.0kbits/s speed=1x";

        // 独立上限 2：只保留最新两条进度日志，最近进度为最后一条。
        let mut buffer = LogBuffer::with_throttle(DEFAULT_LOG_LIMIT, Duration::ZERO);
        buffer.set_progress_limit(2);
        buffer.append("编码", P1, false);
        buffer.append("编码", P2, false);
        buffer.append("编码", P3, false);
        assert_eq!(buffer.progress_count(), 2);
        assert_eq!(buffer.latest_progress().expect("进度").text, P3);
        // 运行中把进度日志保留改为 0：已有进度条目被裁掉，卡片底行记录仍保留。
        assert!(buffer.set_progress_limit(0));
        assert_eq!(buffer.progress_count(), 0);
        assert_eq!(buffer.snapshot(LogMode::Progress).entries.len(), 0);
        assert_eq!(buffer.latest_progress().expect("进度").text, P3);

        // 总软上限裁剪进度条目：最近进度仍保留。
        let mut buffer = LogBuffer::with_throttle(2, Duration::ZERO);
        buffer.set_progress_limit(100);
        for index in 0..4 {
            buffer.append(
                "编码",
                format!("frame= {index} fps=25 time=00:00:01.00 speed=1x"),
                false,
            );
        }
        assert_eq!(buffer.progress_count(), 2);
        assert_eq!(
            buffer.latest_progress().expect("进度").text,
            "frame= 3 fps=25 time=00:00:01.00 speed=1x"
        );
    }

    /// 进度行节流同时作用于最近进度记录：节流窗口内不更新，窗口外更新。
    #[test]
    fn latest_progress_follows_progress_throttle() {
        const P1: &str = "frame= 1 fps=25 time=00:00:01.00 speed=1x";
        const P2: &str = "frame= 2 fps=25 time=00:00:02.00 speed=1x";
        const P3: &str = "frame= 3 fps=25 time=00:00:03.00 speed=1x";
        let mut buffer = LogBuffer::with_throttle(DEFAULT_LOG_LIMIT, Duration::from_millis(50));
        buffer.set_progress_limit(0);
        buffer.append("编码", P1, false);
        assert_eq!(buffer.latest_progress().expect("进度").text, P1);
        buffer.append("编码", P2, false);
        let progress = buffer.latest_progress().expect("进度");
        assert_eq!(progress.text, P1, "节流窗口内的进度行应被丢弃");
        assert_eq!(progress.seq, 1);
        std::thread::sleep(Duration::from_millis(60));
        buffer.append("编码", P3, false);
        let progress = buffer.latest_progress().expect("进度");
        assert_eq!(progress.text, P3);
        assert_eq!(progress.seq, 2);
    }

    /// 关闭进度日志保留时，最近进度行仍按进度行的 256 字符上限截断（不切坏 UTF-8）。
    #[test]
    fn latest_progress_truncates_long_progress_line_when_logs_disabled() {
        let mut buffer = LogBuffer::with_throttle(DEFAULT_LOG_LIMIT, Duration::ZERO);
        buffer.set_progress_limit(0);
        let progress_line = format!("frame={}", "中".repeat(MAX_PROGRESS_LINE_CHARS));
        buffer.append("编码", progress_line, false);
        let progress = buffer.latest_progress().expect("进度");
        assert_eq!(progress.text.chars().count(), MAX_PROGRESS_LINE_CHARS);
        assert!(progress.text.ends_with('…'));
        assert!(std::str::from_utf8(progress.text.as_bytes()).is_ok());
        assert!(buffer.entries.is_empty());
    }
}
