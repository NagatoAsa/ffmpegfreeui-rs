//! 集成工具的命令生成与结果解析（的 core 侧）。
//!
//! 覆盖：混流 `mux`、合并 `concat`、抽流 `extract`、质量评测 `quality`、
//! 比特率可视化 `bitrate`、Whisper 字幕生成 `whisper`。
//! 纯逻辑层：只构造命令参数、解析工具输出，不启动进程（进程由 `ffmpegfreeui_rs_platform`
//! 提供），便于单测与 UI 复用。
//!
//! 命令表示：所有构造器返回 [`ToolCommand`]（可执行程序 + argv + 显示文本 + 输出路径），
//! 其中 `stage` 复用 `crate::preset::GeneratedStage`（3FUI `命令行生成结果` DTO：
//! 阶段/命令行/滤镜图/映射参数/说明…），队列执行时直接用 `program` + `argv`，
//! 日志/复制用 `stage.command_line`。
//!

pub mod bitrate;
pub mod concat;
pub mod extract;
pub mod mux;
pub mod quality;
pub mod whisper;

use std::path::{Path, PathBuf};

use crate::preset::{CommandStage, GeneratedStage};

/// 工具命令使用的可执行程序。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolProgram {
    /// ffmpeg。
    Ffmpeg,
    /// ffprobe。
    Ffprobe,
}

impl ToolProgram {
    /// 可执行文件名（不含路径；实际执行时用用户配置的路径）。
    pub fn executable(self) -> &'static str {
        match self {
            Self::Ffmpeg => "ffmpeg",
            Self::Ffprobe => "ffprobe",
        }
    }
}

/// 工具命令：可执行程序 + 参数列表 + 3FUI 兼容命令生成 DTO。
///
/// `argv` 不含可执行文件名（与 `platform::process::SpawnSpec` 一致），
/// `display()` 是包含可执行文件名的完整可复制命令行。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCommand {
    /// 要执行的程序。
    pub program: ToolProgram,
    /// 参数列表（不含程序名）。
    pub argv: Vec<String>,
    /// 3FUI 兼容的生成结果 DTO（阶段/命令行/说明等）。
    pub stage: GeneratedStage,
    /// 输出文件路径（有的工具不产生文件，如质量评测输出到 null）。
    pub output: Option<PathBuf>,
}

impl ToolCommand {
    /// 构造命令：自动生成 `stage.command_line`（程序名 + 按需加引号的参数）。
    pub fn new(
        program: ToolProgram,
        argv: Vec<String>,
        description: impl Into<String>,
        output: Option<PathBuf>,
    ) -> Self {
        let command_line = format!("{} {}", program.executable(), join_command_line(&argv));
        let stage = GeneratedStage {
            stage: CommandStage::NormalSingle,
            command_line,
            description: description.into(),
            ..GeneratedStage::default()
        };
        Self {
            program,
            argv,
            stage,
            output,
        }
    }

    /// 可复制/显示的完整命令行（含程序名）。
    pub fn display(&self) -> &str {
        &self.stage.command_line
    }

    /// 中文说明（UI/日志用）。
    pub fn description(&self) -> &str {
        &self.stage.description
    }

    /// 输出文件路径（如适用）。
    pub fn output(&self) -> Option<&Path> {
        self.output.as_deref()
    }
}

/// 工具参数构造错误（消息为简体中文、可操作）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ToolError {
    /// 缺少媒体信息（需要先 ffprobe）。
    #[error("缺少媒体信息：{0}（请先运行 ffprobe 探测）")]
    MissingMediaInfo(String),
    /// 流索引不存在。
    #[error("流索引 {index} 不存在（{file} 共 {count} 条流）")]
    StreamNotFound {
        /// 文件路径文本。
        file: String,
        /// 请求的全局流索引。
        index: usize,
        /// 实际流数量。
        count: usize,
    },
    /// 输出容器不支持该操作。
    #[error("输出容器不支持该操作：{0}")]
    ContainerIncompatible(String),
    /// 本机 ffmpeg 缺少某滤镜能力。
    #[error(
        "当前 ffmpeg 缺少 {filter} 滤镜，无法使用{feature}；请安装/升级包含该滤镜的 ffmpeg 后重试"
    )]
    CapabilityMissing {
        /// 滤镜名（如 `whisper`）。
        filter: &'static str,
        /// 功能名（中文）。
        feature: &'static str,
    },
    /// 参数无效。
    #[error("参数无效：{0}")]
    InvalidArgument(String),
    /// 比特率采样点数超过上限（不静默截断）。
    #[error("比特率采样点超过{scope}上限 {limit}（需要 {points} 点）")]
    BitratePointLimitExceeded {
        /// 上限范围描述（如“单文件”“本轮”）。
        scope: &'static str,
        /// 允许的最大点数。
        limit: usize,
        /// 达到/需要的点数。
        points: usize,
    },
    /// 解析工具输出失败。
    #[error("解析工具输出失败：{0}")]
    Parse(String),
}

// ---------------------------------------------------------------------------
// 公共辅助
// ---------------------------------------------------------------------------

/// 按需给参数加引号（无空白/引号/反斜杠时原样；Windows 规则，与 3FUI 显示口径一致）。
pub fn quote_argument(argument: &str) -> String {
    if !argument.is_empty()
        && !argument
            .chars()
            .any(|ch| ch.is_whitespace() || ch == '"' || ch == '\\')
    {
        return argument.to_string();
    }
    let mut result = String::with_capacity(argument.len() + 2);
    result.push('"');
    let mut backslashes = 0usize;
    for ch in argument.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                result.push_str(&"\\".repeat(backslashes * 2 + 1));
                result.push('"');
                backslashes = 0;
            }
            _ => {
                result.push_str(&"\\".repeat(backslashes));
                result.push(ch);
                backslashes = 0;
            }
        }
    }
    result.push_str(&"\\".repeat(backslashes * 2));
    result.push('"');
    result
}

/// 用空格连接 argv（每个参数按 Windows 引号规则重建），用于日志/复制。
pub fn join_command_line(argv: &[String]) -> String {
    argv.iter()
        .map(|argument| quote_argument(argument))
        .collect::<Vec<_>>()
        .join(" ")
}

/// 路径 → 参数字符串（lossy UTF-8，与 3FUI 口径一致）。
pub fn path_arg(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

// ---------------------------------------------------------------------------
// 本地时间（3FUI 任务名 HHmmss / 记录导出时间）
// ---------------------------------------------------------------------------

/// 本地 `HHmmss`（3FUI `$"混流任务 {Now:HHmmss}"`）。
pub fn local_hhmmss(now: crate::time::SystemTime) -> String {
    local_hhmmss_at_offset(now, crate::command::output::local_utc_offset_seconds(now))
}

/// 指定 UTC 偏移（秒）的本地 `HHmmss`。
fn local_hhmmss_at_offset(now: crate::time::SystemTime, offset_seconds: i32) -> String {
    split_local_timestamp(&crate::command::output::format_timestamp_3fui_at_offset(
        now,
        offset_seconds,
    ))
    .map(|(_, time, _)| time.replace([':', '.'], ""))
    .unwrap_or_else(|| "000000".to_string())
}

/// 本地 `yyyy-MM-dd HH:mm:ss`（质量评测记录「导出时间」）。
pub fn local_datetime_text(now: crate::time::SystemTime) -> String {
    local_datetime_text_at_offset(now, crate::command::output::local_utc_offset_seconds(now))
}

/// 指定 UTC 偏移（秒）的本地 `yyyy-MM-dd HH:mm:ss`（纯格式化 helper，便于跨日/跨年/DST 测试）。
fn local_datetime_text_at_offset(now: crate::time::SystemTime, offset_seconds: i32) -> String {
    split_local_timestamp(&crate::command::output::format_timestamp_3fui_at_offset(
        now,
        offset_seconds,
    ))
    .map(|(date, time, _)| format!("{} {}", date.replace('.', "-"), time.replace('.', ":")))
    .unwrap_or_default()
}

/// 本地 `yyyyMMdd_HHmmss`（3FUI 导出文件名 `quality_report_...`）。
pub fn local_compact_datetime_text(now: crate::time::SystemTime) -> String {
    local_compact_datetime_text_at_offset(
        now,
        crate::command::output::local_utc_offset_seconds(now),
    )
}

/// 指定 UTC 偏移（秒）的本地 `yyyyMMdd_HHmmss`（导出文件名纯 helper）。
fn local_compact_datetime_text_at_offset(
    now: crate::time::SystemTime,
    offset_seconds: i32,
) -> String {
    split_local_timestamp(&crate::command::output::format_timestamp_3fui_at_offset(
        now,
        offset_seconds,
    ))
    .map(|(_, _, compact)| compact)
    .unwrap_or_default()
}

/// 工具入队任务名：`{前缀} HHmmss`（3FUI 各工具「混流任务/合并任务 + 当前时间」）。
pub fn tool_task_name(prefix: &str) -> String {
    format!("{prefix} {}", local_hhmmss(crate::time::SystemTime::now()))
}

/// 拆 `_yyyy.MM.dd-HH.mm.ss` → (日期, 时间, `yyyyMMdd_HHmmss`)。
fn split_local_timestamp(timestamp: &str) -> Option<(String, String, String)> {
    let body = timestamp.strip_prefix('_')?;
    let (date, time) = body.split_once('-')?;
    if date.len() != 10 || time.len() != 8 {
        return None;
    }
    let compact = format!("{}_{}", date.replace('.', ""), time.replace('.', ""));
    Some((date.to_string(), time.to_string(), compact))
}

/// 全局流索引 → 同类型内序号（用于 `-map in:v:N` / `-dump_attachment:t:N`）。
pub(crate) fn type_index_of(media: &crate::probe::MediaInfo, global_index: usize) -> Option<usize> {
    let target = media
        .streams
        .iter()
        .find(|stream| stream.index as usize == global_index)?;
    Some(
        media
            .streams
            .iter()
            .take_while(|stream| (stream.index as usize) < global_index)
            .filter(|stream| stream.codec_type == target.codec_type)
            .count(),
    )
}

/// 前缀目录里某个文件名的 stem（抽流输出命名用）。
pub(crate) fn file_stem(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .filter(|stem| !stem.is_empty())
        .unwrap_or_else(|| "输出".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_argument_roundtrips_common_cases() {
        assert_eq!(quote_argument("simple"), "simple");
        assert_eq!(quote_argument("/video/a.mkv"), "/video/a.mkv");
        assert_eq!(quote_argument("带 空格.mkv"), "\"带 空格.mkv\"");
        assert_eq!(quote_argument("a\"b"), "\"a\\\"b\"");
        assert_eq!(quote_argument("C:\\video\\a.mkv"), "\"C:\\video\\a.mkv\"");
        assert_eq!(quote_argument(""), "\"\"");
    }

    #[test]
    fn join_command_line_quotes_only_when_needed() {
        assert_eq!(
            join_command_line(&[
                "-i".to_string(),
                "带 空格.mkv".to_string(),
                "-y".to_string()
            ]),
            "-i \"带 空格.mkv\" -y"
        );
    }

    #[test]
    fn tool_command_builds_stage_display() {
        let command = ToolCommand::new(
            ToolProgram::Ffmpeg,
            vec![
                "-hide_banner".to_string(),
                "-i".to_string(),
                "a b.mkv".to_string(),
            ],
            "测试命令",
            Some(PathBuf::from("/out.mkv")),
        );
        assert!(command.display().starts_with("ffmpeg -hide_banner"));
        assert!(command.display().contains("\"a b.mkv\""));
        assert_eq!(command.description(), "测试命令");
        assert_eq!(command.output(), Some(Path::new("/out.mkv")));
        assert_eq!(command.stage.stage, CommandStage::NormalSingle);
    }

    #[test]
    fn local_timestamp_helpers_match_3fui_formats() {
        let (date, time, compact) =
            split_local_timestamp("_2026.11.21-16.30.05").expect("应可解析");
        assert_eq!(date, "2026.11.21");
        assert_eq!(time, "16.30.05");
        assert_eq!(compact, "20261121_163005");
        assert!(split_local_timestamp("2026.11.21-16.30.05").is_none());
        assert!(split_local_timestamp("_bad").is_none());

        let offset = 8 * 3600;
        let now = crate::time::UNIX_EPOCH + crate::time::Duration::from_secs(1_800_000_000);
        let stamp = crate::command::output::format_timestamp_3fui_at_offset(now, offset);
        assert!(stamp.starts_with('_'));
        assert_eq!(stamp.len(), 20, "timestamp={stamp}");
    }

    #[test]
    fn local_text_helpers_at_offset_handle_day_year_and_leap_boundaries() {
        let new_year_eve =
            crate::time::UNIX_EPOCH + crate::time::Duration::from_secs(1_735_687_800);
        let offset = 8 * 3600;
        assert_eq!(
            local_datetime_text_at_offset(new_year_eve, offset),
            "2025-01-01 07:30:00"
        );
        assert_eq!(
            local_compact_datetime_text_at_offset(new_year_eve, offset),
            "20250101_073000"
        );
        assert_eq!(local_hhmmss_at_offset(new_year_eve, offset), "073000");
        let negative = -5 * 3600;
        assert_eq!(
            local_datetime_text_at_offset(new_year_eve, negative),
            "2024-12-31 18:30:00"
        );
        assert_eq!(
            local_compact_datetime_text_at_offset(new_year_eve, negative),
            "20241231_183000"
        );
        assert_eq!(local_hhmmss_at_offset(new_year_eve, negative), "183000");

        let leap_window = crate::time::UNIX_EPOCH + crate::time::Duration::from_secs(1_709_150_400);
        assert_eq!(
            local_datetime_text_at_offset(leap_window, offset),
            "2024-02-29 04:00:00"
        );
        assert_eq!(
            local_compact_datetime_text_at_offset(leap_window, offset),
            "20240229_040000"
        );
    }

    #[test]
    fn local_text_helpers_at_offset_handle_dst_spring_and_fall_boundaries() {
        let spring_before =
            crate::time::UNIX_EPOCH + crate::time::Duration::from_secs(1_710_053_999);
        let spring_at = crate::time::UNIX_EPOCH + crate::time::Duration::from_secs(1_710_054_000);
        assert_eq!(
            local_datetime_text_at_offset(spring_before, -5 * 3600),
            "2024-03-10 01:59:59"
        );
        assert_eq!(
            local_datetime_text_at_offset(spring_at, -4 * 3600),
            "2024-03-10 03:00:00"
        );
        assert_eq!(
            local_compact_datetime_text_at_offset(spring_at, -4 * 3600),
            "20240310_030000"
        );
        assert_eq!(local_hhmmss_at_offset(spring_at, -4 * 3600), "030000");

        let fall_before = crate::time::UNIX_EPOCH + crate::time::Duration::from_secs(1_730_613_599);
        let fall_at = crate::time::UNIX_EPOCH + crate::time::Duration::from_secs(1_730_613_600);
        assert_eq!(
            local_datetime_text_at_offset(fall_before, -4 * 3600),
            "2024-11-03 01:59:59"
        );
        assert_eq!(
            local_datetime_text_at_offset(fall_at, -5 * 3600),
            "2024-11-03 01:00:00"
        );
        assert_eq!(
            local_compact_datetime_text_at_offset(fall_at, -5 * 3600),
            "20241103_010000"
        );
    }
}
