//! 编码队列 journal v3（`3FUI Queue Journal v3`）读写与独立写入线程。
//!
//! 格式（`<数据目录>/QueueTasks.json`，UTF-8 无 BOM，LF）：
//! 1. 首行 ASCII 标识 [`JOURNAL_FORMAT_LINE`]（`3FUI Queue Journal v3`）；
//! 2. 未压缩检查点头紧凑 JSON：`{"序号":N,"任务数":M,"预设数据表":{...}}`；
//! 3. `base64(gzip(任务快照数组 JSON))` 一行（数量必须等于 `任务数`）；
//! 4. 之后每行一条 `base64(gzip(增量 JSON))`；行尾 LF 为提交标记。
//!
//! 行为对齐 3FUI 6.6.9+ v3 队列格式：中文键/成员名枚举、空值省略、
//! 预设内容 SHA-256 大写 hex 表去重、500ms 合并、4 MiB/检查点阈值、主备双写、
//! 尾截断忽略、损坏归档 `.corrupt-<32hex>`、旧格式不读不归档。
//! 本模块只处理 DTO/读写/写入线程；引擎恢复语义（PID 校验、断开归一、旧 pending 清理时机等）
//! 由引擎集成负责。

use crate::time::{Duration, SystemTime, UNIX_EPOCH};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvError, RecvTimeoutError, Sender, TryRecvError};
use std::thread::JoinHandle;

use flate2::Compression;
use flate2::read::MultiGzDecoder;
use flate2::write::GzEncoder;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::ffmpeg::FfmpegFeature;
use crate::preset::{CommandStage, PresetV6};
use crate::queue::cache::CACHE_FILE_NAME;
use crate::queue::engine::RestoredProcess;
use crate::queue::{StepState, TaskId, TaskState};

use super::{
    JOURNAL_COMPACT_MIN_BYTES, ProgressSnapshot, QUEUE_FILE_VERSION, QueueFile, StepSnapshot,
    TaskSnapshot, append_journal_line, civil_from_days, parse_ffmpeg_feature_wire,
    queue_backup_path, remove_file, strip_utf8_bom_bytes, sync_parent_dir, write_atomic,
};

/// v3 journal 首行格式标识（3FUI `队列日志标识`）。
pub const JOURNAL_FORMAT_LINE: &str = "3FUI Queue Journal v3";

/// 队列自动保存合并间隔（3FUI `保存间隔毫秒 = 500`）。
pub const QUEUE_SAVE_DEBOUNCE: Duration = Duration::from_millis(500);

/// 写入失败后的重试间隔（3FUI `请求保存队列核心(延迟毫秒:=5000)`）。
pub const JOURNAL_COMPACT_RETRY: Duration = Duration::from_secs(5);

/// 加载队列后的逻辑状态（尚未做引擎侧进程/自动启动归一）。
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedJournal {
    /// 逻辑快照（任务已恢复预设内容，顺序即队列顺序）。
    pub file: QueueFile,
    /// 最后一条有效记录序号。
    pub seq: u64,
    /// 检查点字节数（仅 `!needs_repair` 时有效，否则为 0）。
    pub checkpoint_bytes: u64,
    /// 自检查点以来累计增量字节数（仅 `!needs_repair` 时有效，否则为 0）。
    pub increment_bytes: u64,
    /// 已保存预设 ID 集合（最终预设表的全部键，包含未被任务引用的旧预设）。
    pub saved_preset_ids: HashSet<String>,
    /// 需要下次保存时整表重建主备（尾截断、备份缺失/长度不符、从备份恢复等）。
    pub needs_repair: bool,
    /// 仅诊断用：主/备读取或归档时收集的错误（有可用快照时不触发弹窗）。
    pub read_errors: Vec<String>,
}

/// 读取结果：无快照（缺失或非 v3 首行）、有效快照、或失败（无可用快照且有读取错误）。
#[derive(Debug, Clone, PartialEq)]
pub enum JournalLoad {
    /// 文件缺失或首行不是 v3：不报错、不归档、不修改文件。
    MissingOrUnsupported,
    /// 成功恢复出快照（可能为空检查点；可能 `needs_repair`）。
    Loaded(LoadedJournal),
    /// 无可用快照且有读取/归档错误；`dialog_message` 为聚合错误（UI 追加标题/前缀）。
    Failed {
        /// 聚合错误文本（每条错误可能附带“原文件已保留在 …” / “无法归档 …”）。
        dialog_message: String,
        /// 是否有损坏文件归档失败（原文件仍在原位；调用方应保留暂停自动保存保护）。
        archive_failed: bool,
    },
}

// ---------------------------------------------------------------------------
// 低层编码工具：RFC 4648 base64 / gzip / SHA-256 / TimeSpan / DateTime
// ---------------------------------------------------------------------------

/// 标准 RFC 4648 base64 编码（`=` 填充、无换行）。
fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
        let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
        let value = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((value >> 18) & 63) as usize] as char);
        out.push(TABLE[((value >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((value >> 6) & 63) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(value & 63) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// 严格 base64 解码（RFC 4648 带填充、无换行；拒绝非法字符/长度/填充/非规范尾位）。
fn base64_decode(text: &str) -> Result<Vec<u8>, String> {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return Err("base64 长度不是 4 的倍数".to_owned());
    }
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    let chunk_count = bytes.len() / 4;
    for (index, chunk) in bytes.chunks(4).enumerate() {
        let is_last = index + 1 == chunk_count;
        let padded = if chunk[3] == b'=' {
            if chunk[2] == b'=' { 2 } else { 1 }
        } else {
            0
        };
        if padded > 0 && !is_last {
            return Err("base64 填充只能出现在末尾".to_owned());
        }
        let data_len = 4 - padded;
        let mut values = [0u32; 4];
        for (position, byte) in chunk.iter().enumerate() {
            if position < data_len {
                values[position] = match byte {
                    b'A'..=b'Z' => u32::from(byte - b'A'),
                    b'a'..=b'z' => u32::from(byte - b'a' + 26),
                    b'0'..=b'9' => u32::from(byte - b'0' + 52),
                    b'+' => 62,
                    b'/' => 63,
                    other => {
                        return Err(format!("base64 含非法字符：{:?}", char::from(*other)));
                    }
                };
            } else if *byte != b'=' {
                return Err("base64 填充位置非法".to_owned());
            }
        }
        if padded == 2 && values[1] & 0x0f != 0 {
            return Err("base64 非规范尾位".to_owned());
        }
        if padded == 1 && values[2] & 0x03 != 0 {
            return Err("base64 非规范尾位".to_owned());
        }
        let acc = (values[0] << 18) | (values[1] << 12) | (values[2] << 6) | values[3];
        out.push((acc >> 16) as u8);
        if padded < 2 {
            out.push((acc >> 8) as u8);
        }
        if padded == 0 {
            out.push(acc as u8);
        }
    }
    Ok(out)
}

/// gzip 压缩（Optimal / level 6，纯 Rust 后端）。
fn gzip_compress(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::new(6));
    encoder
        .write_all(data)
        .map_err(|error| format!("gzip 压缩失败：{error}"))?;
    encoder
        .finish()
        .map_err(|error| format!("gzip 压缩完成失败：{error}"))
}

/// 序列化紧凑 JSON → gzip → base64 行（不含换行）。
fn encode_compressed_line<T: Serialize>(value: &T) -> Result<String, String> {
    let json = serde_json::to_vec(value).map_err(|error| format!("JSON 序列化失败：{error}"))?;
    Ok(base64_encode(&gzip_compress(&json)?))
}

/// base64 行 → gzip 解压（兼容多成员/任意 header）→ JSON 反序列化。
fn decode_compressed_line<T: DeserializeOwned>(line: &[u8]) -> Result<T, String> {
    let text = std::str::from_utf8(line).map_err(|error| format!("行不是有效 UTF-8：{error}"))?;
    let compressed = base64_decode(text)?;
    let mut decoder = MultiGzDecoder::new(&compressed[..]);
    let mut json = Vec::new();
    decoder
        .read_to_end(&mut json)
        .map_err(|error| format!("gzip 解压失败：{error}"))?;
    serde_json::from_slice(&json).map_err(|error| format!("JSON 解析失败：{error}"))
}

/// 预设内容 SHA-256（大写 64 位 hex；序列化使用 `PresetV6` 的紧凑 JSON）。
fn preset_content_hash(preset: &PresetV6) -> Result<String, String> {
    let bytes = serde_json::to_vec(preset).map_err(|error| format!("预设序列化失败：{error}"))?;
    let digest = Sha256::digest(&bytes);
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(out, "{byte:02X}");
    }
    Ok(out)
}

/// 秒 → f64 秒（保留 100ns tick 精度）。
fn ticks_from_seconds(seconds: f64) -> i64 {
    if !seconds.is_finite() || seconds <= 0.0 {
        0
    } else {
        let value = seconds * 10_000_000.0;
        if value >= i64::MAX as f64 {
            i64::MAX
        } else {
            value.round() as i64
        }
    }
}

/// 规范化 .NET TimeSpan "c" 文本：`[-][d.]hh:mm:ss[.fffffff]`。
fn format_timespan_ticks(ticks: i64) -> String {
    let negative = ticks < 0;
    let abs = ticks.unsigned_abs();
    const TICKS_PER_SECOND: u64 = 10_000_000;
    const TICKS_PER_MINUTE: u64 = 60 * TICKS_PER_SECOND;
    const TICKS_PER_HOUR: u64 = 60 * TICKS_PER_MINUTE;
    const TICKS_PER_DAY: u64 = 24 * TICKS_PER_HOUR;
    let days = abs / TICKS_PER_DAY;
    let rem = abs % TICKS_PER_DAY;
    let hours = rem / TICKS_PER_HOUR;
    let rem = rem % TICKS_PER_HOUR;
    let minutes = rem / TICKS_PER_MINUTE;
    let rem = rem % TICKS_PER_MINUTE;
    let seconds = rem / TICKS_PER_SECOND;
    let fraction = rem % TICKS_PER_SECOND;
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if days > 0 {
        out.push_str(&format!("{days}."));
    }
    out.push_str(&format!("{hours:02}:{minutes:02}:{seconds:02}"));
    if fraction != 0 {
        out.push_str(&format!(".{fraction:07}"));
    }
    out
}

/// 解析 .NET TimeSpan 文本（支持 `[-][d.]hh:mm:ss[.fffffff]`，兼容多种小数位）。
fn parse_timespan_ticks(text: &str) -> Result<i64, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("TimeSpan 为空".to_owned());
    }
    let (negative, rest) = match trimmed.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    let parts: Vec<&str> = rest.split(':').collect();
    if parts.len() != 3 {
        return Err(format!("TimeSpan 格式非法：{text}"));
    }
    let (days, hours_text) = match parts[0].split_once('.') {
        Some((days, hours)) => (
            days.parse::<u64>()
                .map_err(|_| format!("TimeSpan 天数非法：{text}"))?,
            hours,
        ),
        None => (0, parts[0]),
    };
    let hours = parse_two_digits(hours_text, 23, text)?;
    let minutes = parse_two_digits(parts[1], 59, text)?;
    let (seconds_text, fraction_text) = match parts[2].split_once('.') {
        Some((seconds, fraction)) => (seconds, Some(fraction)),
        None => (parts[2], None),
    };
    let seconds = parse_two_digits(seconds_text, 59, text)?;
    if fraction_text.is_some_and(|fraction| fraction.is_empty()) {
        return Err(format!("TimeSpan 小数非法：{text}"));
    }
    let fraction = match fraction_text {
        Some(fraction) => {
            if fraction.len() > 9 || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
                return Err(format!("TimeSpan 小数非法：{text}"));
            }
            let mut scaled = String::new();
            for byte in fraction.bytes().take(7) {
                scaled.push(char::from(byte));
            }
            while scaled.len() < 7 {
                scaled.push('0');
            }
            scaled
                .parse::<u64>()
                .map_err(|_| format!("TimeSpan 小数非法：{text}"))?
        }
        None => 0,
    };
    let total_seconds = days
        .checked_mul(86_400)
        .and_then(|value| value.checked_add(u64::from(hours) * 3_600))
        .and_then(|value| value.checked_add(u64::from(minutes) * 60))
        .and_then(|value| value.checked_add(u64::from(seconds)))
        .ok_or_else(|| format!("TimeSpan 溢出：{text}"))?;
    let ticks = total_seconds
        .checked_mul(10_000_000)
        .and_then(|value| value.checked_add(fraction))
        .ok_or_else(|| format!("TimeSpan 溢出：{text}"))?;
    if ticks > i64::MAX as u64 {
        return Err(format!("TimeSpan 溢出：{text}"));
    }
    let ticks = ticks as i64;
    Ok(if negative { -ticks } else { ticks })
}

/// 解析两位字段（hh/mm/ss），并校验上界。
fn parse_two_digits(text: &str, max: u32, original: &str) -> Result<u32, String> {
    if text.is_empty() || text.len() > 2 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return Err(format!("TimeSpan 字段非法：{original}"));
    }
    let value = text
        .parse::<u32>()
        .map_err(|_| format!("TimeSpan 字段非法：{original}"))?;
    if value > max {
        return Err(format!("TimeSpan 字段越界：{original}"));
    }
    Ok(value)
}

/// 进度秒 → 规范 TimeSpan 文本（负数/非有限按 0）。
fn progress_seconds_to_timespan(seconds: f64) -> String {
    format_timespan_ticks(ticks_from_seconds(seconds))
}

/// 进度 TimeSpan 文本 → 秒（非法/负数按 0，不使队列失败）。
fn timespan_to_progress_seconds(text: &str) -> f64 {
    match parse_timespan_ticks(text) {
        Ok(ticks) if ticks > 0 => ticks as f64 / 10_000_000.0,
        _ => 0.0,
    }
}

/// Unix 毫秒 UTC → ISO 8601 往返文本（UTC 以 `Z` 结束；小数位为 7 位并去除尾随 0）。
fn format_datetime_utc_ms(ms: i64) -> String {
    let total_seconds = ms.div_euclid(1000);
    let millis = ms.rem_euclid(1000);
    let days = total_seconds.div_euclid(86_400);
    let second_of_day = total_seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = second_of_day / 3_600;
    let minute = (second_of_day % 3_600) / 60;
    let second = second_of_day % 60;
    let mut out = format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}");
    if millis != 0 {
        let mut fraction = format!("{:07}", millis * 10_000);
        while fraction.ends_with('0') {
            fraction.pop();
        }
        out.push('.');
        out.push_str(&fraction);
    }
    out.push('Z');
    out
}

/// 由公历日期求 1970-01-01 起的天数（Howard Hinnant `days_from_civil`）。
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = (i64::from(month) + 9) % 12;
    let day_of_year = (153 * month_prime + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

fn days_in_month(year: i64, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 {
                29
            } else {
                28
            }
        }
        _ => 0,
    }
}

/// 解析 .NET DateTime ISO 8601 文本为 Unix 毫秒 UTC；`DateTime.MinValue` 返回 `None`。
fn parse_datetime_to_utc_ms(text: &str) -> Result<Option<i64>, String> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Err("DateTime 为空".to_owned());
    }
    let Some((date_part, time_and_zone)) =
        trimmed.split_once('T').or_else(|| trimmed.split_once('t'))
    else {
        return Err(format!("DateTime 缺少时间分隔符：{text}"));
    };
    let date_fields: Vec<&str> = date_part.split('-').collect();
    if date_fields.len() != 3 {
        return Err(format!("DateTime 日期非法：{text}"));
    }
    let year = parse_datetime_number(date_fields[0], 1, 4, text)?;
    let month = parse_datetime_number(date_fields[1], 1, 2, text)? as u32;
    let day = parse_datetime_number(date_fields[2], 1, 2, text)? as u32;
    if !(1..=12).contains(&month) || day == 0 || day > days_in_month(year, month) {
        return Err(format!("DateTime 日期越界：{text}"));
    }
    // 拆分时区偏移：`Z`、`+hh:mm`、`-hh:mm`（也接受 `+hhmm`/`-hhmm`）。
    let (time_part, offset_seconds) = if let Some(rest) = time_and_zone
        .strip_suffix('Z')
        .or_else(|| time_and_zone.strip_suffix('z'))
    {
        (rest, 0i64)
    } else if let Some(index) = time_and_zone.rfind(['+', '-']) {
        let (time, zone) = time_and_zone.split_at(index);
        let sign = if zone.starts_with('-') { -1i64 } else { 1i64 };
        let digits = zone[1..].replace(':', "");
        if digits.len() != 4 || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(format!("DateTime 时区非法：{text}"));
        }
        let zone_hours = digits[..2]
            .parse::<i64>()
            .map_err(|_| format!("DateTime 时区非法：{text}"))?;
        let zone_minutes = digits[2..]
            .parse::<i64>()
            .map_err(|_| format!("DateTime 时区非法：{text}"))?;
        if zone_hours > 23 || zone_minutes > 59 {
            return Err(format!("DateTime 时区越界：{text}"));
        }
        let offset = sign * (zone_hours * 3_600 + zone_minutes * 60);
        (time, offset)
    } else {
        (time_and_zone, 0i64)
    };
    let time_fields: Vec<&str> = time_part.split(':').collect();
    if time_fields.len() != 3 {
        return Err(format!("DateTime 时间非法：{text}"));
    }
    let hour = parse_datetime_number(time_fields[0], 1, 2, text)?;
    let minute = parse_datetime_number(time_fields[1], 1, 2, text)?;
    let (seconds_text, fraction_text) = match time_fields[2].split_once('.') {
        Some((seconds, fraction)) => (seconds, Some(fraction)),
        None => (time_fields[2], None),
    };
    let second = parse_datetime_number(seconds_text, 1, 2, text)?;
    if hour > 23 || minute > 59 || second > 59 {
        return Err(format!("DateTime 时间越界：{text}"));
    }
    let millis = match fraction_text {
        Some(fraction) => {
            if fraction.is_empty()
                || fraction.len() > 9
                || !fraction.bytes().all(|byte| byte.is_ascii_digit())
            {
                return Err(format!("DateTime 小数非法：{text}"));
            }
            let mut digits = String::new();
            for byte in fraction.bytes().take(3) {
                digits.push(char::from(byte));
            }
            while digits.len() < 3 {
                digits.push('0');
            }
            digits
                .parse::<i64>()
                .map_err(|_| format!("DateTime 小数非法：{text}"))?
        }
        None => 0,
    };
    // DateTime.MinValue = 0001-01-01T00:00:00(.0000000)（带 Z 也视为默认值）。
    if year == 1 && month == 1 && day == 1 && hour == 0 && minute == 0 && second == 0 && millis == 0
    {
        return Ok(None);
    }
    let days = days_from_civil(year, month, day);
    let unix_seconds = days
        .checked_mul(86_400)
        .and_then(|value| value.checked_add(hour * 3_600 + minute * 60 + second))
        .and_then(|value| value.checked_sub(offset_seconds))
        .ok_or_else(|| format!("DateTime 溢出：{text}"))?;
    let millis_total = unix_seconds
        .checked_mul(1000)
        .and_then(|value| value.checked_add(millis))
        .ok_or_else(|| format!("DateTime 溢出：{text}"))?;
    Ok(Some(millis_total))
}

fn parse_datetime_number(
    text: &str,
    min_len: usize,
    max_len: usize,
    original: &str,
) -> Result<i64, String> {
    if text.len() < min_len
        || text.len() > max_len
        || !text.bytes().all(|byte| byte.is_ascii_digit())
    {
        return Err(format!("DateTime 数字字段非法：{original}"));
    }
    text.parse::<i64>()
        .map_err(|_| format!("DateTime 数字字段非法：{original}"))
}

fn default_datetime_text() -> String {
    "0001-01-01T00:00:00".to_owned()
}

fn default_timespan_text() -> String {
    "00:00:00".to_owned()
}

/// 媒体总时长（秒）→ 3FUI `0.###` invariant 字符串；非有限/负数返回 `None`。
fn format_media_duration(seconds: f64) -> Option<String> {
    if !seconds.is_finite() || seconds < 0.0 {
        return None;
    }
    let mut text = format!("{seconds:.3}");
    while text.ends_with('0') {
        text.pop();
    }
    if text.ends_with('.') {
        text.pop();
    }
    if text.is_empty() || text == "-0" {
        text = "0".to_owned();
    }
    Some(text)
}

/// 3FUI `媒体总时长` 字符串 → 秒；空/非法/负数回退 `None`。
fn parse_media_duration(text: &str) -> Option<f64> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return None;
    }
    match trimmed.parse::<f64>() {
        Ok(value) if value.is_finite() && value >= 0.0 => Some(value),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// 命令 argv ↔ 3FUI `命令行` 字符串（标准 Windows 命令行引号规则）
// ---------------------------------------------------------------------------

fn argv_to_command_line(argv: &[String]) -> String {
    let mut out = String::new();
    for (index, arg) in argv.iter().enumerate() {
        if index > 0 {
            out.push(' ');
        }
        append_quoted_arg(&mut out, arg);
    }
    out
}

fn append_quoted_arg(out: &mut String, arg: &str) {
    let needs_quotes = arg.is_empty() || arg.chars().any(|ch| ch.is_whitespace() || ch == '"');
    if !needs_quotes {
        out.push_str(arg);
        return;
    }
    out.push('"');
    let mut backslashes = 0usize;
    for ch in arg.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                for _ in 0..(backslashes * 2 + 1) {
                    out.push('\\');
                }
                out.push('"');
                backslashes = 0;
            }
            other => {
                for _ in 0..backslashes {
                    out.push('\\');
                }
                backslashes = 0;
                out.push(other);
            }
        }
    }
    for _ in 0..(backslashes * 2) {
        out.push('\\');
    }
    out.push('"');
}

/// 解析 3FUI `命令行` 字符串为 argv；空白/空串返回 `None`。
fn command_line_to_argv(text: &str) -> Option<Vec<String>> {
    if text.trim().is_empty() {
        return None;
    }
    let mut tokens = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;
    let mut started = false;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => {
                let mut count = 1usize;
                while chars.peek() == Some(&'\\') {
                    chars.next();
                    count += 1;
                }
                if chars.peek() == Some(&'"') {
                    chars.next();
                    for _ in 0..(count / 2) {
                        current.push('\\');
                    }
                    if count % 2 == 1 {
                        current.push('"');
                    } else {
                        in_quotes = !in_quotes;
                    }
                    started = true;
                } else {
                    for _ in 0..count {
                        current.push('\\');
                    }
                    started = true;
                }
            }
            '"' => {
                in_quotes = !in_quotes;
                started = true;
            }
            ch if ch.is_whitespace() && !in_quotes => {
                if started {
                    tokens.push(std::mem::take(&mut current));
                    started = false;
                }
            }
            other => {
                current.push(other);
                started = true;
            }
        }
    }
    if started || in_quotes {
        tokens.push(current);
    }
    if tokens.is_empty() {
        None
    } else {
        Some(tokens)
    }
}

// ---------------------------------------------------------------------------
// wire 类型（中文键/顺序/成员名枚举/空值省略）
// ---------------------------------------------------------------------------

fn default_true() -> bool {
    true
}

fn default_current_step() -> i32 {
    -1
}

fn default_task_state() -> TaskState {
    TaskState::Pending
}

fn default_step_state() -> StepState {
    StepState::Pending
}

fn default_command_stage() -> CommandStage {
    CommandStage::NormalSingle
}

fn default_ffmpeg_feature() -> FfmpegFeature {
    FfmpegFeature::PrimaryEncode
}

fn de_null_default<'de, D, T>(deserializer: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de> + Default,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

/// 任务状态成员名/数值 → `TaskState`（非法值报错；仅接受 Chinese 成员名与已知数值）。
fn task_state_from_value(value: &Value) -> Option<TaskState> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            if let Ok(number) = trimmed.parse::<i32>() {
                return TaskState::ALL
                    .iter()
                    .copied()
                    .find(|state| state.as_i32() == number);
            }
            TaskState::ALL
                .iter()
                .copied()
                .find(|state| state.label_zh() == trimmed)
        }
        Value::Number(number) => {
            let number = number.as_i64()?;
            let number = i32::try_from(number).ok()?;
            TaskState::ALL
                .iter()
                .copied()
                .find(|state| state.as_i32() == number)
        }
        _ => None,
    }
}

fn step_state_from_value(value: &Value) -> Option<StepState> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            if let Ok(number) = trimmed.parse::<i32>() {
                return StepState::ALL
                    .iter()
                    .copied()
                    .find(|state| state.as_i32() == number);
            }
            StepState::ALL
                .iter()
                .copied()
                .find(|state| state.label_zh() == trimmed)
        }
        Value::Number(number) => {
            let number = number.as_i64()?;
            let number = i32::try_from(number).ok()?;
            StepState::ALL
                .iter()
                .copied()
                .find(|state| state.as_i32() == number)
        }
        _ => None,
    }
}

mod wire_task_state {
    use super::*;

    pub(super) fn serialize<S: serde::Serializer>(
        state: &TaskState,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(state.label_zh())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<TaskState, D::Error> {
        let value = Value::deserialize(deserializer)?;
        task_state_from_value(&value)
            .ok_or_else(|| serde::de::Error::custom(format!("无效的任务状态：{value}")))
    }
}

mod wire_step_state {
    use super::*;

    pub(super) fn serialize<S: serde::Serializer>(
        state: &StepState,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(state.label_zh())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<StepState, D::Error> {
        let value = Value::deserialize(deserializer)?;
        step_state_from_value(&value)
            .ok_or_else(|| serde::de::Error::custom(format!("无效的步骤状态：{value}")))
    }
}

mod wire_command_stage {
    use super::*;

    pub(super) fn serialize<S: serde::Serializer>(
        stage: &CommandStage,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match stage {
            CommandStage::Unknown(value) => serializer.serialize_i32(*value),
            known => serializer.serialize_str(known.as_3fui_name()),
        }
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<CommandStage, D::Error> {
        let value = Value::deserialize(deserializer)?;
        let stage = match &value {
            Value::String(text) => {
                let trimmed = text.trim();
                if let Ok(number) = trimmed.parse::<i32>() {
                    CommandStage::from_i32(number)
                } else {
                    let stage = CommandStage::from_3fui_name(trimmed);
                    if stage.is_unknown() {
                        return Err(serde::de::Error::custom(format!(
                            "无效的命令行阶段：{text}"
                        )));
                    }
                    stage
                }
            }
            Value::Number(number) => {
                let number = number
                    .as_i64()
                    .and_then(|number| i32::try_from(number).ok())
                    .ok_or_else(|| serde::de::Error::custom("无效的命令行阶段数值"))?;
                CommandStage::from_i32(number)
            }
            _ => return Err(serde::de::Error::custom("无效的命令行阶段")),
        };
        Ok(stage)
    }
}

mod wire_ffmpeg_feature {
    use super::*;

    pub(super) fn serialize<S: serde::Serializer>(
        feature: &FfmpegFeature,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(feature.to_3fui_name())
    }

    pub(super) fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<FfmpegFeature, D::Error> {
        let value = Value::deserialize(deserializer)?;
        Ok(parse_ffmpeg_feature_wire(&value))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalV3Step {
    #[serde(
        rename = "阶段",
        default = "default_command_stage",
        with = "wire_command_stage"
    )]
    stage: CommandStage,
    #[serde(rename = "显示名称", default, deserialize_with = "de_null_default")]
    display_name: String,
    #[serde(rename = "命令行", default, deserialize_with = "de_null_default")]
    command_line: String,
    #[serde(rename = "滤镜图", default, deserialize_with = "de_null_default")]
    filter_graph: String,
    #[serde(rename = "映射参数", default, deserialize_with = "de_null_default")]
    map_args: String,
    #[serde(rename = "输出滤镜参数", default, deserialize_with = "de_null_default")]
    output_filter_args: String,
    #[serde(rename = "需要媒体总时长", default)]
    needs_media_duration: bool,
    #[serde(rename = "说明", default, deserialize_with = "de_null_default")]
    note: String,
    #[serde(
        rename = "状态",
        default = "default_step_state",
        with = "wire_step_state"
    )]
    state: StepState,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalV3Progress {
    #[serde(rename = "当前阶段", default, deserialize_with = "de_null_default")]
    stage: String,
    #[serde(rename = "总时长", default = "default_timespan_text")]
    total: String,
    #[serde(rename = "当前时间", default = "default_timespan_text")]
    current: String,
    #[serde(rename = "百分比", default)]
    percent: f64,
    #[serde(rename = "进度文本", default, deserialize_with = "de_null_default")]
    percent_text: String,
    #[serde(rename = "效率文本", default, deserialize_with = "de_null_default")]
    speed_text: String,
    #[serde(rename = "输出大小文本", default, deserialize_with = "de_null_default")]
    size_text: String,
    #[serde(rename = "输出大小KB", default)]
    size_kb: u64,
    #[serde(rename = "质量文本", default, deserialize_with = "de_null_default")]
    quality_text: String,
    #[serde(rename = "比特率文本", default, deserialize_with = "de_null_default")]
    bitrate_text: String,
    #[serde(rename = "时间文本", default, deserialize_with = "de_null_default")]
    time_text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct JournalV3Task {
    #[serde(rename = "ID", default)]
    id: Option<String>,
    #[serde(rename = "任务名称", default, skip_serializing_if = "Option::is_none")]
    name: Option<String>,
    #[serde(rename = "输入文件", default, skip_serializing_if = "Option::is_none")]
    input: Option<String>,
    #[serde(rename = "输出文件", default, skip_serializing_if = "Option::is_none")]
    output: Option<String>,
    #[serde(rename = "输出文件由自动命名生成", default)]
    output_auto_named: bool,
    #[serde(rename = "预设ID", default, skip_serializing_if = "Option::is_none")]
    preset_id: Option<String>,
    #[serde(rename = "命令行", default, skip_serializing_if = "Option::is_none")]
    command_line: Option<String>,
    #[serde(
        rename = "状态",
        default = "default_task_state",
        with = "wire_task_state"
    )]
    state: TaskState,
    #[serde(
        rename = "FFmpeg功能",
        default = "default_ffmpeg_feature",
        with = "wire_ffmpeg_feature"
    )]
    ffmpeg_feature: FfmpegFeature,
    #[serde(rename = "完成后自动调度队列", default = "default_true")]
    schedule_after_completion: bool,
    #[serde(rename = "步骤", default, skip_serializing_if = "Option::is_none")]
    steps: Option<Vec<Option<JournalV3Step>>>,
    #[serde(rename = "当前步骤索引", default = "default_current_step")]
    current_step: i32,
    #[serde(rename = "允许自动启动", default)]
    allow_auto_start: bool,
    #[serde(rename = "手动停止", default)]
    manual_stop: bool,
    #[serde(rename = "进度", default, skip_serializing_if = "Option::is_none")]
    progress: Option<JournalV3Progress>,
    #[serde(rename = "输入文件大小", default)]
    input_size: u64,
    #[serde(
        rename = "媒体总时长",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    media_duration: Option<String>,
    #[serde(
        rename = "AviSynthCachePath",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    avisynth_cache_path: Option<String>,
    #[serde(
        rename = "VapourSynthCachePath",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    vapour_synth_cache_path: Option<String>,
    #[serde(rename = "恢复进程ID", default)]
    restored_pid: i32,
    #[serde(rename = "进程启动时间Utc", default = "default_datetime_text")]
    start_time_utc: String,
    #[serde(rename = "已保存耗时", default = "default_timespan_text")]
    saved_elapsed: String,
    #[serde(rename = "恢复输出大小KB", default)]
    restored_output_kb: u64,
}

#[derive(Debug, Serialize)]
struct JournalV3HeaderOut {
    #[serde(rename = "序号")]
    seq: u64,
    #[serde(rename = "任务数")]
    task_count: usize,
    #[serde(rename = "预设数据表")]
    preset_table: BTreeMap<String, PresetV6>,
}

#[derive(Debug, Deserialize)]
struct JournalV3HeaderIn {
    #[serde(rename = "序号")]
    seq: Option<u64>,
    #[serde(rename = "任务数")]
    task_count: Option<i64>,
    #[serde(rename = "预设数据表")]
    preset_table: Option<BTreeMap<String, Option<PresetV6>>>,
}

#[derive(Debug, Serialize)]
struct JournalV3IncrementOut {
    #[serde(rename = "序号")]
    seq: u64,
    #[serde(rename = "更新")]
    updates: Vec<JournalV3Task>,
    #[serde(rename = "预设数据表")]
    preset_table: BTreeMap<String, PresetV6>,
    #[serde(rename = "删除", skip_serializing_if = "Vec::is_empty")]
    deletes: Vec<String>,
    #[serde(rename = "顺序", skip_serializing_if = "Option::is_none")]
    order: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
struct JournalV3IncrementIn {
    #[serde(rename = "序号")]
    seq: Option<u64>,
    #[serde(rename = "更新")]
    updates: Option<Vec<Option<JournalV3Task>>>,
    #[serde(rename = "预设数据表")]
    preset_table: Option<BTreeMap<String, Option<PresetV6>>>,
    #[serde(rename = "删除")]
    deletes: Option<Vec<Option<String>>>,
    #[serde(rename = "顺序")]
    order: Option<Vec<Option<String>>>,
}

// ---------------------------------------------------------------------------
// 逻辑快照 ↔ wire 转换
// ---------------------------------------------------------------------------

fn non_empty(text: &str) -> Option<String> {
    if text.is_empty() {
        None
    } else {
        Some(text.to_owned())
    }
}

fn path_to_wire(path: &Path) -> Result<Option<String>, String> {
    if path.as_os_str().is_empty() {
        return Ok(None);
    }
    let text = path
        .to_str()
        .ok_or_else(|| format!("队列任务路径不是有效 UTF-8：{}", path.display()))?;
    Ok(Some(text.to_owned()))
}

fn combined_size_text(size_text: &str, estimate_text: &str) -> String {
    if estimate_text.is_empty() {
        size_text.to_owned()
    } else if size_text.is_empty() {
        estimate_text.to_owned()
    } else {
        format!("{size_text} - {estimate_text}")
    }
}

fn has_recoverable_progress(progress: &ProgressSnapshot) -> bool {
    let size_display = combined_size_text(&progress.size_text, &progress.estimate_text);
    !(progress.stage.is_empty()
        && progress.total_seconds == 0.0
        && progress.current_seconds == 0.0
        && progress.percent == 0.0
        && progress.percent_text.is_empty()
        && progress.speed_text.is_empty()
        && size_display.is_empty()
        && progress.size_kb == 0
        && progress.quality.is_empty()
        && progress.bitrate_text.is_empty()
        && progress.eta_text.is_empty())
}

fn step_to_wire(step: &StepSnapshot) -> JournalV3Step {
    JournalV3Step {
        stage: step.stage,
        display_name: step.display_name.clone(),
        command_line: step.command_line.clone(),
        filter_graph: step.filter_graph.clone(),
        map_args: step.map_args.clone(),
        output_filter_args: step.output_filter_args.clone(),
        needs_media_duration: step.needs_media_duration,
        note: step.note.clone(),
        state: step.state,
    }
}

fn step_from_wire(step: JournalV3Step) -> StepSnapshot {
    StepSnapshot {
        stage: step.stage,
        display_name: step.display_name,
        command_line: step.command_line,
        actual_program: String::new(),
        actual_args: String::new(),
        filter_graph: step.filter_graph,
        map_args: step.map_args,
        output_filter_args: step.output_filter_args,
        needs_media_duration: step.needs_media_duration,
        note: step.note,
        state: step.state,
    }
}

fn progress_to_wire(progress: &ProgressSnapshot) -> JournalV3Progress {
    JournalV3Progress {
        stage: progress.stage.clone(),
        total: progress_seconds_to_timespan(progress.total_seconds),
        current: progress_seconds_to_timespan(progress.current_seconds),
        percent: if progress.percent.is_finite() {
            progress.percent
        } else {
            0.0
        },
        percent_text: progress.percent_text.clone(),
        speed_text: progress.speed_text.clone(),
        size_text: combined_size_text(&progress.size_text, &progress.estimate_text),
        size_kb: progress.size_kb,
        quality_text: progress.quality.clone(),
        bitrate_text: progress.bitrate_text.clone(),
        time_text: progress.eta_text.clone(),
    }
}

fn progress_from_wire(progress: JournalV3Progress) -> ProgressSnapshot {
    ProgressSnapshot {
        stage: progress.stage,
        total_seconds: timespan_to_progress_seconds(&progress.total),
        current_seconds: timespan_to_progress_seconds(&progress.current),
        percent: progress.percent,
        percent_text: progress.percent_text,
        speed: 0.0,
        speed_text: progress.speed_text,
        eta_text: progress.time_text,
        size_kb: progress.size_kb,
        size_text: progress.size_text,
        estimate_text: String::new(),
        quality: progress.quality_text,
        bitrate: 0.0,
        bitrate_text: progress.bitrate_text,
        finished: false,
    }
}

/// 运行中/暂停任务的恢复进程三字段（其余状态写 0/默认值）。
fn restored_wire_fields(snapshot: &TaskSnapshot) -> (i32, String, u64) {
    let active = matches!(snapshot.state, TaskState::Running | TaskState::Paused);
    let (pid, start_time, saved_kb) = match (&snapshot.restored, active) {
        (Some(restored), true) => (
            i32::try_from(restored.pid).unwrap_or(i32::MAX),
            restored
                .start_time_utc_ms
                .map(format_datetime_utc_ms)
                .unwrap_or_else(default_datetime_text),
            restored.saved_output_kb,
        ),
        _ => (0, default_datetime_text(), 0),
    };
    let output_kb = if active {
        if snapshot.progress.size_kb != 0 {
            snapshot.progress.size_kb
        } else {
            saved_kb
        }
    } else {
        0
    };
    (pid, start_time, output_kb)
}

fn snapshot_to_wire(
    snapshot: &TaskSnapshot,
    preset_id: Option<String>,
) -> Result<JournalV3Task, String> {
    let steps = if snapshot.steps.is_empty() {
        None
    } else {
        Some(
            snapshot
                .steps
                .iter()
                .map(|step| Some(step_to_wire(step)))
                .collect(),
        )
    };
    let progress = if matches!(snapshot.state, TaskState::Running | TaskState::Paused)
        && has_recoverable_progress(&snapshot.progress)
    {
        Some(progress_to_wire(&snapshot.progress))
    } else {
        None
    };
    let command_line = snapshot
        .command_line
        .as_deref()
        .filter(|argv| !argv.is_empty())
        .map(argv_to_command_line)
        .filter(|text| !text.is_empty());
    let (restored_pid, start_time_utc, restored_output_kb) = restored_wire_fields(snapshot);
    Ok(JournalV3Task {
        id: Some(snapshot.id.as_str().to_owned()),
        name: non_empty(&snapshot.name),
        input: path_to_wire(&snapshot.input)?,
        output: path_to_wire(&snapshot.output)?,
        output_auto_named: snapshot.output_auto_named,
        preset_id,
        command_line,
        state: snapshot.state,
        ffmpeg_feature: snapshot.ffmpeg_feature,
        schedule_after_completion: snapshot.schedule_after_completion,
        steps,
        current_step: snapshot.current_step,
        allow_auto_start: snapshot.allow_auto_start,
        manual_stop: snapshot.manual_stop,
        progress,
        input_size: snapshot.input_size,
        media_duration: snapshot.media_duration.and_then(format_media_duration),
        avisynth_cache_path: non_empty(&snapshot.avisynth_cache_path),
        vapour_synth_cache_path: non_empty(&snapshot.vapoursynth_cache_path),
        restored_pid,
        start_time_utc,
        saved_elapsed: format_timespan_ticks(
            i64::try_from(snapshot.saved_elapsed_ms)
                .unwrap_or(i64::MAX)
                .saturating_mul(10_000),
        ),
        restored_output_kb,
    })
}

/// 校验任务快照的必填/结构约束，返回任务 ID。
fn validate_task_wire(task: &JournalV3Task) -> Result<String, String> {
    let id = task.id.clone().unwrap_or_default();
    if id.trim().is_empty() {
        return Err("队列持久化文件包含无效任务：任务 ID 为空".to_owned());
    }
    if let Some(steps) = &task.steps
        && steps.iter().any(Option::is_none)
    {
        return Err("队列持久化文件包含无效任务：步骤列表包含空元素".to_owned());
    }
    Ok(id)
}

fn convert_task_wire(
    task: JournalV3Task,
    id: String,
    preset: Option<Arc<PresetV6>>,
) -> Result<TaskSnapshot, String> {
    let start_time_utc_ms = parse_datetime_to_utc_ms(&task.start_time_utc)
        .map_err(|error| format!("队列持久化文件包含无效任务：{error}"))?;
    let saved_ticks = parse_timespan_ticks(&task.saved_elapsed)
        .map_err(|error| format!("队列持久化文件包含无效任务：{error}"))?;
    let saved_elapsed_ms = saved_ticks.max(0) as u64 / 10_000;
    let restored =
        if task.restored_pid > 0 || start_time_utc_ms.is_some() || task.restored_output_kb > 0 {
            Some(RestoredProcess {
                pid: u32::try_from(task.restored_pid.max(0)).unwrap_or(0),
                start_ticks: 0,
                boot_id: String::new(),
                start_time_utc_ms,
                saved_output_kb: task.restored_output_kb,
            })
        } else {
            None
        };
    let steps = task
        .steps
        .map(|steps| steps.into_iter().flatten().map(step_from_wire).collect())
        .unwrap_or_default();
    let command_line = task.command_line.as_deref().and_then(command_line_to_argv);
    let progress = task.progress.map(progress_from_wire).unwrap_or_default();
    Ok(TaskSnapshot {
        id: TaskId::from_string(id),
        name: task.name.unwrap_or_default(),
        input: PathBuf::from(task.input.unwrap_or_default()),
        output: PathBuf::from(task.output.unwrap_or_default()),
        output_auto_named: task.output_auto_named,
        preset,
        command_line,
        ffmpeg_feature: task.ffmpeg_feature,
        state: task.state,
        schedule_after_completion: task.schedule_after_completion,
        steps,
        current_step: task.current_step,
        allow_auto_start: task.allow_auto_start,
        manual_stop: task.manual_stop,
        progress,
        input_size: task.input_size,
        media_duration: task
            .media_duration
            .as_deref()
            .and_then(parse_media_duration),
        avisynth_cache_path: task.avisynth_cache_path.unwrap_or_default(),
        vapoursynth_cache_path: task.vapour_synth_cache_path.unwrap_or_default(),
        saved_elapsed_ms,
        restored,
    })
}

// ---------------------------------------------------------------------------
// 预设表（检查点头/增量合并 + 恢复 Arc 去重）
// ---------------------------------------------------------------------------

struct PresetTable {
    entries: BTreeMap<String, Option<PresetV6>>,
    resolved: HashMap<String, Arc<PresetV6>>,
}

impl PresetTable {
    fn from_header(entries: BTreeMap<String, Option<PresetV6>>) -> Self {
        Self {
            entries,
            resolved: HashMap::new(),
        }
    }

    fn merge_increment(
        &mut self,
        entries: BTreeMap<String, Option<PresetV6>>,
    ) -> Result<(), String> {
        for (key, value) in entries {
            if key.trim().is_empty() || value.is_none() {
                return Err("队列增量包含无效预设项".to_owned());
            }
            self.entries.insert(key.clone(), value);
            self.resolved.remove(&key);
        }
        Ok(())
    }

    fn resolve(&mut self, preset_id: Option<&str>) -> Result<Option<Arc<PresetV6>>, String> {
        let Some(raw) = preset_id else {
            return Ok(None);
        };
        if raw.trim().is_empty() {
            return Ok(None);
        }
        if let Some(cached) = self.resolved.get(raw) {
            return Ok(Some(Arc::clone(cached)));
        }
        match self.entries.get(raw) {
            Some(Some(preset)) => {
                let arc = Arc::new(preset.clone());
                self.resolved.insert(raw.to_owned(), Arc::clone(&arc));
                Ok(Some(arc))
            }
            _ => Err(format!("队列任务引用了不存在的预设：{raw}")),
        }
    }

    fn key_set(&self) -> HashSet<String> {
        self.entries.keys().cloned().collect()
    }
}

// ---------------------------------------------------------------------------
// 写出：检查点 / 增量
// ---------------------------------------------------------------------------

fn preset_id_for(
    preset: &Arc<PresetV6>,
    cache: &mut HashMap<usize, String>,
    table: &mut BTreeMap<String, PresetV6>,
    saved: Option<&HashSet<String>>,
) -> Result<String, String> {
    let pointer = Arc::as_ptr(preset) as usize;
    let hash = match cache.get(&pointer) {
        Some(hash) => hash.clone(),
        None => {
            let hash = preset_content_hash(preset)?;
            cache.insert(pointer, hash.clone());
            hash
        }
    };
    let should_insert = match saved {
        None => true,
        Some(saved) => !saved.contains(&hash),
    };
    if should_insert && !table.contains_key(&hash) {
        table.insert(hash.clone(), preset.as_ref().clone());
    }
    Ok(hash)
}

fn build_checkpoint_bytes(
    tasks: &[TaskSnapshot],
    seq: u64,
) -> Result<(Vec<u8>, HashSet<String>), String> {
    let mut table: BTreeMap<String, PresetV6> = BTreeMap::new();
    let mut hash_cache: HashMap<usize, String> = HashMap::new();
    let mut wire_tasks = Vec::with_capacity(tasks.len());
    for task in tasks {
        let preset_id = match &task.preset {
            Some(preset) => Some(preset_id_for(preset, &mut hash_cache, &mut table, None)?),
            None => None,
        };
        wire_tasks.push(snapshot_to_wire(task, preset_id)?);
    }
    let header = JournalV3HeaderOut {
        seq,
        task_count: wire_tasks.len(),
        preset_table: table,
    };
    let header_json =
        serde_json::to_vec(&header).map_err(|error| format!("检查点头序列化失败：{error}"))?;
    let tasks_line = encode_compressed_line(&wire_tasks)?;
    let keys = header.preset_table.keys().cloned().collect();
    let mut bytes = Vec::new();
    bytes.extend_from_slice(JOURNAL_FORMAT_LINE.as_bytes());
    bytes.push(b'\n');
    bytes.extend_from_slice(&header_json);
    bytes.push(b'\n');
    bytes.extend_from_slice(tasks_line.as_bytes());
    bytes.push(b'\n');
    Ok((bytes, keys))
}

fn build_increment_line(
    seq: u64,
    snapshots: &[TaskSnapshot],
    deletes: &[TaskId],
    order: Option<&[TaskId]>,
    saved: &HashSet<String>,
) -> Result<(String, HashSet<String>), String> {
    let mut table: BTreeMap<String, PresetV6> = BTreeMap::new();
    let mut hash_cache: HashMap<usize, String> = HashMap::new();
    let mut wire_tasks = Vec::with_capacity(snapshots.len());
    for task in snapshots {
        let preset_id = match &task.preset {
            Some(preset) => Some(preset_id_for(
                preset,
                &mut hash_cache,
                &mut table,
                Some(saved),
            )?),
            None => None,
        };
        wire_tasks.push(snapshot_to_wire(task, preset_id)?);
    }
    let increment = JournalV3IncrementOut {
        seq,
        updates: wire_tasks,
        preset_table: table,
        deletes: deletes.iter().map(|id| id.as_str().to_owned()).collect(),
        order: order.map(|ids| ids.iter().map(|id| id.as_str().to_owned()).collect()),
    };
    let line = encode_compressed_line(&increment)?;
    let keys = increment.preset_table.keys().cloned().collect();
    Ok((line, keys))
}

fn write_checkpoint_to_disk(
    path: &Path,
    backup: &Path,
    tasks: &[TaskSnapshot],
    seq: u64,
) -> Result<(u64, HashSet<String>), String> {
    let (bytes, keys) = build_checkpoint_bytes(tasks, seq)?;
    let len = bytes.len() as u64;
    write_atomic(path, &bytes).map_err(|error| format!("写入队列检查点失败：{error}"))?;
    write_atomic(backup, &bytes).map_err(|error| format!("写入队列备份检查点失败：{error}"))?;
    Ok((len, keys))
}

// ---------------------------------------------------------------------------
// 读取：单文件解析 / 主备选择 / 归档
// ---------------------------------------------------------------------------

/// 按 `\n` 切分（去掉行尾 `\r`），返回 `(行字节, 是否有 LF 提交标记)`。
fn split_lines(bytes: &[u8]) -> Vec<(&[u8], bool)> {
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

struct ParsedV3File {
    tasks: Vec<TaskSnapshot>,
    seq: u64,
    saved_preset_ids: HashSet<String>,
    increment_bytes: u64,
    needs_repair: bool,
    file_len: u64,
}

enum FileRead {
    Missing,
    Unsupported,
    Valid(ParsedV3File),
    Invalid(String),
    ReadError(String),
}

fn parse_v3_lines(
    lines: &[(&[u8], bool)],
    tail_complete: bool,
) -> Result<(Vec<TaskSnapshot>, u64, HashSet<String>, u64), String> {
    let Some((header_line, _)) = lines.get(1) else {
        return Err("队列检查点无效：缺少检查点头".to_owned());
    };
    let header: JournalV3HeaderIn = serde_json::from_slice(header_line)
        .map_err(|error| format!("队列检查点无效：检查点头 JSON 解析失败：{error}"))?;
    let Some(seq) = header.seq else {
        return Err("队列检查点无效：缺少序号".to_owned());
    };
    if seq == 0 || seq > i64::MAX as u64 {
        return Err("队列检查点无效：序号非法".to_owned());
    }
    let Some(task_count_raw) = header.task_count else {
        return Err("队列检查点无效：缺少任务数".to_owned());
    };
    if !(0..=i64::from(i32::MAX)).contains(&task_count_raw) {
        return Err("队列检查点无效：任务数非法".to_owned());
    }
    let task_count = task_count_raw as usize;
    let Some(header_table) = header.preset_table else {
        return Err("队列检查点无效：缺少预设数据表".to_owned());
    };
    let mut table = PresetTable::from_header(header_table);

    let Some((checkpoint_line, _)) = lines.get(2) else {
        return Err("队列检查点未写完".to_owned());
    };
    if checkpoint_line
        .iter()
        .all(|byte| byte.is_ascii_whitespace())
    {
        return Err("队列检查点未写完".to_owned());
    }
    let checkpoint_wire: Option<Vec<Option<JournalV3Task>>> =
        decode_compressed_line(checkpoint_line)
            .map_err(|error| format!("队列检查点任务行无效：{error}"))?;
    let Some(checkpoint_wire) = checkpoint_wire else {
        return Err("队列检查点任务数不符".to_owned());
    };
    if checkpoint_wire.len() != task_count {
        return Err(format!(
            "队列检查点任务数不符：头声明 {task_count}，实际 {}",
            checkpoint_wire.len()
        ));
    }
    if !tail_complete && lines.len() == 3 {
        return Err("队列检查点未写完".to_owned());
    }

    let mut tasks: Vec<TaskSnapshot> = Vec::with_capacity(checkpoint_wire.len());
    let mut seen: HashSet<String> = HashSet::with_capacity(checkpoint_wire.len());
    for item in checkpoint_wire {
        let Some(item) = item else {
            return Err("队列持久化文件包含无效任务".to_owned());
        };
        let id = validate_task_wire(&item)?;
        if !seen.insert(id.clone()) {
            return Err(format!("队列检查点包含重复任务 ID：{id}"));
        }
        let preset = table.resolve(item.preset_id.as_deref())?;
        tasks.push(convert_task_wire(item, id, preset)?);
    }

    let mut sequence = seq;
    let mut increment_bytes: u64 = 0;
    let increment_lines = &lines[3..];
    let increment_count = increment_lines.len();
    for (index, (line, _)) in increment_lines.iter().enumerate() {
        if !tail_complete && index + 1 == increment_count {
            // 无 LF 提交标记的尾行：忽略（即便 base64/JSON 完整）。
            break;
        }
        let raw: JournalV3IncrementIn =
            decode_compressed_line(line).map_err(|error| format!("队列增量行无效：{error}"))?;
        let JournalV3IncrementIn {
            seq: delta_seq,
            updates,
            preset_table,
            deletes,
            order,
        } = raw;
        let Some(delta_seq) = delta_seq else {
            return Err("队列增量无效：缺少序号".to_owned());
        };
        let expected = sequence
            .checked_add(1)
            .ok_or_else(|| "队列增量序号溢出".to_owned())?;
        if delta_seq != expected {
            return Err(format!(
                "队列增量序号不连续：期望 {expected}，实际 {delta_seq}"
            ));
        }
        let Some(delta_table) = preset_table else {
            return Err("队列增量无效：缺少预设数据表".to_owned());
        };
        table.merge_increment(delta_table)?;
        if let Some(deletes) = deletes {
            for raw_id in deletes {
                let Some(id) = raw_id else {
                    return Err("队列增量包含无效删除项".to_owned());
                };
                if id.trim().is_empty() {
                    return Err("队列增量包含无效删除项".to_owned());
                }
                if let Some(position) = tasks.iter().position(|task| task.id.as_str() == id) {
                    tasks.remove(position);
                }
            }
        }
        if let Some(updates) = updates {
            for update in updates {
                let Some(update) = update else {
                    return Err("队列持久化文件包含无效任务".to_owned());
                };
                let id = validate_task_wire(&update)?;
                let preset = table.resolve(update.preset_id.as_deref())?;
                let snapshot = convert_task_wire(update, id.clone(), preset)?;
                match tasks.iter().position(|task| task.id.as_str() == id) {
                    Some(position) => tasks[position] = snapshot,
                    None => tasks.push(snapshot),
                }
            }
        }
        if let Some(order) = order {
            if order.len() != tasks.len() {
                return Err(format!(
                    "队列增量的任务顺序无效：顺序 {} 项，任务 {} 项",
                    order.len(),
                    tasks.len()
                ));
            }
            let mut seen_order: HashSet<&str> = HashSet::with_capacity(order.len());
            let mut reordered: Vec<TaskSnapshot> = Vec::with_capacity(tasks.len());
            for raw_id in &order {
                let Some(id) = raw_id.as_deref() else {
                    return Err("队列增量的任务顺序无效：含空 ID".to_owned());
                };
                if id.trim().is_empty() {
                    return Err("队列增量的任务顺序无效：含空 ID".to_owned());
                }
                if !seen_order.insert(id) {
                    return Err(format!("队列增量的任务顺序无效：重复 ID {id}"));
                }
                let Some(position) = tasks.iter().position(|task| task.id.as_str() == id) else {
                    return Err(format!("队列增量的任务顺序无效：未知 ID {id}"));
                };
                reordered.push(tasks[position].clone());
            }
            if reordered.len() != tasks.len() {
                return Err("队列增量的任务顺序无效".to_owned());
            }
            tasks = reordered;
        }
        sequence = delta_seq;
        increment_bytes = increment_bytes.saturating_add(line.len() as u64 + 1);
    }
    Ok((tasks, sequence, table.key_set(), increment_bytes))
}

fn read_v3_file(path: &Path) -> FileRead {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == ErrorKind::NotFound => return FileRead::Missing,
        Err(error) => {
            return FileRead::ReadError(format!("无法读取 {}：{error}", path.display()));
        }
    };
    let file_len = bytes.len() as u64;
    if bytes.is_empty() {
        return FileRead::Invalid("队列文件为空".to_owned());
    }
    let tail_complete = bytes.last() == Some(&b'\n');
    let body = strip_utf8_bom_bytes(&bytes);
    if body.is_empty() {
        return FileRead::Unsupported;
    }
    let lines = split_lines(body);
    let Some((marker, _)) = lines.first() else {
        return FileRead::Unsupported;
    };
    if *marker != JOURNAL_FORMAT_LINE.as_bytes() {
        return FileRead::Unsupported;
    }
    match parse_v3_lines(&lines, tail_complete) {
        Ok((tasks, seq, saved_preset_ids, increment_bytes)) => FileRead::Valid(ParsedV3File {
            tasks,
            seq,
            saved_preset_ids,
            increment_bytes,
            needs_repair: !tail_complete,
            file_len,
        }),
        Err(reason) => FileRead::Invalid(reason),
    }
}

/// 生成唯一 32 位小写 hex 损坏归档后缀（时间/进程/计数器，不引入 uuid 依赖）。
fn archive_hex_suffix() -> String {
    static ARCHIVE_COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let sequence = ARCHIVE_COUNTER.fetch_add(1, Ordering::Relaxed) as u32;
    format!(
        "{nanos:016x}{:08x}{sequence:08x}",
        crate::runtime::process_id()
    )
}

fn unique_archive_path(path: &Path) -> PathBuf {
    for _ in 0..16 {
        let mut os = path.as_os_str().to_os_string();
        os.push(format!(".corrupt-{}", archive_hex_suffix()));
        let candidate = PathBuf::from(os);
        if !candidate.exists() {
            return candidate;
        }
    }
    let mut os = path.as_os_str().to_os_string();
    os.push(format!(".corrupt-{}", archive_hex_suffix()));
    PathBuf::from(os)
}

fn record_archive_attempt(
    path: &Path,
    reason: &str,
    errors: &mut Vec<String>,
    archive_failed: &mut bool,
) {
    let archive = unique_archive_path(path);
    match fs::rename(path, &archive) {
        Ok(()) => {
            if let Some(parent) = archive.parent() {
                sync_parent_dir(parent);
            }
            errors.push(format!("{reason}\n原文件已保留在 {}", archive.display()));
        }
        Err(error) => {
            *archive_failed = true;
            errors.push(format!("{reason}\n无法归档 {}：{error}", path.display()));
        }
    }
}

/// 两个历史旧 pending 缓存位置：`<root>/QueuePendingTasks_v6.json` 与
/// `<root>/Cache/QueuePendingTasks_v6.json`。
pub fn legacy_pending_cache_paths(queue_path: &Path) -> [PathBuf; 2] {
    let root = queue_path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    [
        root.join(CACHE_FILE_NAME),
        root.join("Cache").join(CACHE_FILE_NAME),
    ]
}

/// 删除两个历史旧 pending 缓存（不存在视为成功）；返回聚合错误（若有）。
pub fn delete_legacy_pending_caches(queue_path: &Path) -> Result<(), String> {
    let mut failures = Vec::new();
    for path in legacy_pending_cache_paths(queue_path) {
        match fs::remove_file(&path) {
            Ok(()) => {
                if let Some(parent) = path.parent() {
                    sync_parent_dir(parent);
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => failures.push(format!("无法删除 {}：{error}", path.display())),
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        Err(failures.join("\n"))
    }
}

/// 读取 v3 队列 journal：主文件优先，按上游条件尝试备份并归档损坏文件。
///
/// 绝不读取/迁移旧 v1/v2 journal、旧全量 JSON、旧 pending 缓存；首行不是
/// [`JOURNAL_FORMAT_LINE`] 的文件原样保留并返回 [`JournalLoad::MissingOrUnsupported`]。
pub fn load_journal(path: &Path) -> JournalLoad {
    let backup = queue_backup_path(path);
    let mut errors: Vec<String> = Vec::new();
    let mut archive_failed = false;

    let main_outcome = read_v3_file(path);
    let main_len = fs::metadata(path)
        .ok()
        .filter(|metadata| metadata.is_file())
        .map(|metadata| metadata.len());
    let mut needs_repair = false;
    let mut main_snapshot: Option<ParsedV3File> = None;
    match main_outcome {
        FileRead::Missing | FileRead::Unsupported => {}
        FileRead::Valid(file) => {
            needs_repair = file.needs_repair;
            main_snapshot = Some(file);
        }
        FileRead::Invalid(reason) => {
            record_archive_attempt(path, &reason, &mut errors, &mut archive_failed);
        }
        FileRead::ReadError(message) => errors.push(message),
    }
    let backup_len = fs::metadata(&backup)
        .ok()
        .filter(|metadata| metadata.is_file())
        .map(|metadata| metadata.len());
    let should_try_backup =
        main_snapshot.is_none() || needs_repair || backup_len.is_none() || main_len != backup_len;
    let mut chosen = main_snapshot;
    if should_try_backup {
        let backup_outcome = read_v3_file(&backup);
        let mut backup_snapshot: Option<ParsedV3File> = None;
        match backup_outcome {
            FileRead::Missing | FileRead::Unsupported => {}
            FileRead::Valid(file) => backup_snapshot = Some(file),
            FileRead::Invalid(reason) => {
                record_archive_attempt(&backup, &reason, &mut errors, &mut archive_failed);
            }
            FileRead::ReadError(message) => errors.push(message),
        }
        if let Some(backup_file) = backup_snapshot {
            let adopt = match &chosen {
                None => true,
                Some(main_file) => backup_file.seq > main_file.seq,
            };
            if adopt {
                chosen = Some(backup_file);
            }
        }
        if chosen.is_some() {
            needs_repair = true;
        }
    }
    let Some(chosen) = chosen else {
        if errors.is_empty() {
            return JournalLoad::MissingOrUnsupported;
        }
        return JournalLoad::Failed {
            dialog_message: errors.join("\n"),
            archive_failed,
        };
    };
    let (checkpoint_bytes, increment_bytes, needs_repair) = if needs_repair {
        (0, 0, true)
    } else {
        let increment_bytes = chosen.increment_bytes;
        let checkpoint_bytes = chosen.file_len.saturating_sub(increment_bytes);
        if checkpoint_bytes == 0 {
            (0, 0, true)
        } else {
            (checkpoint_bytes, increment_bytes, false)
        }
    };
    let file = QueueFile {
        version: QUEUE_FILE_VERSION,
        saved_at_utc: String::new(),
        tasks: chosen.tasks,
    };
    JournalLoad::Loaded(LoadedJournal {
        file,
        seq: chosen.seq,
        checkpoint_bytes,
        increment_bytes,
        saved_preset_ids: chosen.saved_preset_ids,
        needs_repair,
        read_errors: errors,
    })
}

// ---------------------------------------------------------------------------
// JournalWriter：独立线程 + 两阶段协议
// ---------------------------------------------------------------------------

/// 引擎在保存时收集的待写增量（交给 writer 决策检查点/增量）。
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct BeginWrite {
    /// 待写新增任务 ID（按入队顺序）。
    pub additions: Vec<TaskId>,
    /// 其余待写任务 ID（含已删除任务 ID）。
    pub pending_ids: Vec<TaskId>,
    /// 队列顺序是否变化（增量需写完整 `顺序`）。
    pub order_changed: bool,
    /// 引擎侧待修复副本（来自加载修复/归档失败恢复等）。
    pub repair: bool,
    /// 当前队列任务数（空队列触发空检查点）。
    pub queue_len: usize,
    /// 是否刷新运行中/暂停任务（引擎在收集前加入待写；writer 不需使用）。
    pub refresh_running: bool,
}

/// 写入类型：完整检查点或追加增量。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteKind {
    /// 完整检查点（主备原子替换）。
    Checkpoint,
    /// 增量（主备追加）。
    Delta,
}

/// writer 完成决策后向引擎请求快照。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SnapshotRequest {
    /// 本次写入令牌（与响应/完成事件匹配）。
    pub token: u64,
    /// 本次写入类型。
    pub kind: WriteKind,
    /// 增量需更新的新增任务 ID（按入队顺序；检查点为空）。
    pub additions: Vec<TaskId>,
    /// 增量需更新的其余任务 ID（含删除；检查点为空）。
    pub pending_ids: Vec<TaskId>,
    /// 增量是否需要完整队列顺序（检查点为 `false`）。
    pub order_changed: bool,
}

/// 引擎对 [`SnapshotRequest`] 的响应（引擎事件循环内轻量收集）。
#[derive(Debug, Clone, PartialEq)]
pub struct SnapshotResponse {
    /// 对应请求令牌。
    pub token: u64,
    /// 快照列表：检查点按当前队列顺序；增量按新增顺序 + 其余待写顺序。
    pub snapshots: Vec<TaskSnapshot>,
    /// 增量删除的任务 ID（队列中已缺失的待写 ID）。
    pub deletes: Vec<TaskId>,
    /// 增量顺序变化时的完整队列 ID 顺序。
    pub order: Option<Vec<TaskId>>,
}

impl SnapshotResponse {
    /// 检查点/无删除无重排的增量响应。
    pub fn new(token: u64, snapshots: Vec<TaskSnapshot>) -> Self {
        Self {
            token,
            snapshots,
            deletes: Vec::new(),
            order: None,
        }
    }

    /// 带删除/重排的增量响应。
    pub fn with_changes(
        token: u64,
        snapshots: Vec<TaskSnapshot>,
        deletes: Vec<TaskId>,
        order: Option<Vec<TaskId>>,
    ) -> Self {
        Self {
            token,
            snapshots,
            deletes,
            order,
        }
    }
}

/// 成功写入的结果摘要。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteSummary {
    /// 已写入（`seq`/字节计数为写入后的 writer 状态）。
    Written {
        /// 写入类型。
        kind: WriteKind,
        /// 本次使用的序号。
        seq: u64,
        /// 当前检查点字节数。
        checkpoint_bytes: u64,
        /// 当前累计增量字节数。
        increment_bytes: u64,
    },
    /// 自恢复已禁用，跳过写入（不触碰文件）。
    SkippedDisabled,
}

/// 写入失败信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteFailure {
    /// 错误文本（含路径/原因，供日志/立即保存返回）。
    pub message: String,
    /// 建议的下次重试等待时间（固定 [`JOURNAL_COMPACT_RETRY`]）。
    pub retry_after: Duration,
}

/// writer 完成一次写入尝试的事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteFinished {
    /// 对应写入令牌。
    pub token: u64,
    /// 写入结果。
    pub result: Result<WriteSummary, WriteFailure>,
}

/// 引擎发给 writer 的命令（协议消息）。
#[derive(Debug, Clone, PartialEq)]
pub enum JournalWriterCommand {
    /// 请求保存（writer 决定检查点/增量并发 [`JournalWriterEvent::SnapshotRequest`]）。
    BeginWrite {
        /// 本次写入令牌（由 [`JournalWriter::begin_write`] 分配，事件必须回带同一令牌）。
        token: u64,
        /// 收集阶段打包的待写增量。
        begin: BeginWrite,
    },
    /// 对快照请求的响应。
    SnapshotResponse(SnapshotResponse),
    /// 禁用自恢复：完成在途写入后清状态、删除主/备/旧 pending 缓存并停写。
    Disable {
        /// 应答令牌（对应 [`JournalWriterEvent::Disabled`]）。
        token: u64,
    },
    /// 重新启用自恢复：重置状态，使下一次写入走完整检查点。
    Enable {
        /// 应答令牌（对应 [`JournalWriterEvent::Enabled`]）。
        token: u64,
    },
    /// 关闭 writer 线程（完成当前消息队列后退出）。
    Shutdown,
}

/// writer 发给引擎的事件。
#[derive(Debug, Clone, PartialEq)]
pub enum JournalWriterEvent {
    /// 请求引擎提供任务快照。
    SnapshotRequest(SnapshotRequest),
    /// 一次写入尝试结束（成功/失败）。
    WriteFinished(WriteFinished),
    /// 禁用完成（清理状态/文件结果）。
    Disabled {
        /// 对应 [`JournalWriterCommand::Disable`] 的令牌。
        token: u64,
        /// 删除文件的结果（失败时返回聚合错误）。
        result: Result<(), String>,
    },
    /// 已重新启用。
    Enabled {
        /// 对应 [`JournalWriterCommand::Enable`] 的令牌。
        token: u64,
    },
    /// 线程已退出（收到 `Shutdown` 后发出）。
    ShutdownComplete,
}

/// writer 初始状态（由 [`load_journal`] 结果或默认值构造）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriterSeed {
    /// 最后一条有效记录序号。
    pub seq: u64,
    /// 检查点字节数（0 表示下一次写入走检查点）。
    pub checkpoint_bytes: u64,
    /// 累计增量字节数。
    pub increment_bytes: u64,
    /// 已保存预设 ID 集合。
    pub saved_preset_ids: HashSet<String>,
    /// 是否需要修复（下次写入强制完整检查点）。
    pub needs_repair: bool,
    /// 是否启用自恢复（默认 `true`）。
    pub enabled: bool,
}

impl Default for WriterSeed {
    fn default() -> Self {
        Self {
            seq: 0,
            checkpoint_bytes: 0,
            increment_bytes: 0,
            saved_preset_ids: HashSet::new(),
            needs_repair: false,
            enabled: true,
        }
    }
}

impl WriterSeed {
    /// 由加载结果初始化 writer 状态（启用状态默认开启）。
    pub fn from_loaded(loaded: &LoadedJournal) -> Self {
        Self {
            seq: loaded.seq,
            checkpoint_bytes: loaded.checkpoint_bytes,
            increment_bytes: loaded.increment_bytes,
            saved_preset_ids: loaded.saved_preset_ids.clone(),
            needs_repair: loaded.needs_repair,
            enabled: true,
        }
    }
}

/// 写入类型决策（检查点/增量）。
///
/// 修复、检查点字节数为 0、空队列或增量字节数 ≥ max(4 MiB, 检查点字节数)
/// 时写完整检查点，否则追加增量。
fn decide_write_kind(
    repair: bool,
    internal_repair: bool,
    checkpoint_bytes: u64,
    increment_bytes: u64,
    queue_len: usize,
) -> WriteKind {
    if repair
        || internal_repair
        || checkpoint_bytes == 0
        || queue_len == 0
        || increment_bytes >= checkpoint_bytes.max(JOURNAL_COMPACT_MIN_BYTES)
    {
        WriteKind::Checkpoint
    } else {
        WriteKind::Delta
    }
}

/// 独立队列写入线程句柄。
///
/// 所有压缩/哈希/序列化/磁盘 IO 均在本线程完成；引擎通过命令/事件两阶段协议交互。
/// `Drop` 会发送 `Shutdown` 并 join，避免线程泄漏。
pub struct JournalWriter {
    commands: Sender<JournalWriterCommand>,
    events: Receiver<JournalWriterEvent>,
    next_ack_token: AtomicU64,
    next_write_token: AtomicU64,
    join: Option<JoinHandle<()>>,
    shut_down: bool,
}

impl JournalWriter {
    /// 启动独立写入线程（不进行磁盘 IO；状态由 `seed` 给出）。
    pub fn spawn(path: impl Into<PathBuf>, seed: WriterSeed) -> Result<Self, String> {
        Self::spawn_inner(path.into(), seed, None)
    }

    /// 测试专用：启动写入线程并在每次真正写盘前按共享原子值延迟（可控制超时/慢写盘场景）。
    #[cfg(test)]
    pub(crate) fn spawn_with_test_delay(
        path: impl Into<PathBuf>,
        seed: WriterSeed,
        delay_ns: Arc<AtomicU64>,
    ) -> Result<Self, String> {
        Self::spawn_inner(path.into(), seed, Some(delay_ns))
    }

    fn spawn_inner(
        path: PathBuf,
        seed: WriterSeed,
        test_delay_ns: Option<Arc<AtomicU64>>,
    ) -> Result<Self, String> {
        let backup = queue_backup_path(&path);
        let (command_tx, command_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let join = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-queue-journal-writer".to_owned())
            .spawn(move || {
                let mut worker = WriterWorker::new(path, backup, seed, event_tx, test_delay_ns);
                worker.run(&command_rx);
            })
            .map_err(|error| format!("启动队列写入线程失败：{error}"))?;
        Ok(Self {
            commands: command_tx,
            events: event_rx,
            next_ack_token: AtomicU64::new(1),
            next_write_token: AtomicU64::new(1),
            join: Some(join),
            shut_down: false,
        })
    }

    /// 发送保存请求（`BeginWrite`），返回本次写入令牌。
    ///
    /// 引擎必须核对随后收到的 `SnapshotRequest.token` 与 `WriteFinished.token` 均等于该令牌
    /// （防止超时/重建后的迟到事件错配到另一笔写入）。
    pub fn begin_write(&self, begin: BeginWrite) -> u64 {
        let token = self.next_write_token.fetch_add(1, Ordering::Relaxed);
        let _ = self
            .commands
            .send(JournalWriterCommand::BeginWrite { token, begin });
        token
    }

    /// 直接发送协议命令（测试/高级用法）。
    pub fn send_command(&self, command: JournalWriterCommand) {
        let _ = self.commands.send(command);
    }

    /// 发送快照响应（`SnapshotResponse`）。
    pub fn respond(&self, response: SnapshotResponse) {
        let _ = self
            .commands
            .send(JournalWriterCommand::SnapshotResponse(response));
    }

    /// 发送禁用命令，返回应答令牌（等待 [`JournalWriterEvent::Disabled`]）。
    pub fn disable(&self) -> u64 {
        let token = self.next_ack_token.fetch_add(1, Ordering::Relaxed);
        let _ = self.commands.send(JournalWriterCommand::Disable { token });
        token
    }

    /// 发送启用命令，返回应答令牌（等待 [`JournalWriterEvent::Enabled`]）。
    pub fn enable(&self) -> u64 {
        let token = self.next_ack_token.fetch_add(1, Ordering::Relaxed);
        let _ = self.commands.send(JournalWriterCommand::Enable { token });
        token
    }

    /// 非阻塞读取一个事件。
    pub fn try_recv_event(&self) -> Result<JournalWriterEvent, TryRecvError> {
        self.events.try_recv()
    }

    /// 阻塞读取一个事件。
    pub fn recv_event(&self) -> Result<JournalWriterEvent, RecvError> {
        self.events.recv()
    }

    /// 带超时读取一个事件（立即保存/测试用）。
    pub fn recv_event_timeout(
        &self,
        timeout: Duration,
    ) -> Result<JournalWriterEvent, RecvTimeoutError> {
        self.events.recv_timeout(timeout)
    }

    /// 关闭 writer 线程并等待退出（幂等）。
    pub fn shutdown(mut self) {
        self.send_shutdown_and_join();
    }

    fn send_shutdown_and_join(&mut self) {
        if self.shut_down {
            return;
        }
        self.shut_down = true;
        let _ = self.commands.send(JournalWriterCommand::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for JournalWriter {
    fn drop(&mut self) {
        self.send_shutdown_and_join();
    }
}

struct WriterWorker {
    path: PathBuf,
    backup: PathBuf,
    seq: u64,
    checkpoint_bytes: u64,
    increment_bytes: u64,
    saved_preset_ids: HashSet<String>,
    repair: bool,
    enabled: bool,
    test_delay_ns: Option<Arc<AtomicU64>>,
    deferred: VecDeque<JournalWriterCommand>,
    events: Sender<JournalWriterEvent>,
}

impl WriterWorker {
    fn new(
        path: PathBuf,
        backup: PathBuf,
        seed: WriterSeed,
        events: Sender<JournalWriterEvent>,
        test_delay_ns: Option<Arc<AtomicU64>>,
    ) -> Self {
        Self {
            path,
            backup,
            seq: seed.seq,
            checkpoint_bytes: seed.checkpoint_bytes,
            increment_bytes: seed.increment_bytes,
            saved_preset_ids: seed.saved_preset_ids,
            repair: seed.needs_repair,
            enabled: seed.enabled,
            test_delay_ns,
            deferred: VecDeque::new(),
            events,
        }
    }

    fn run(&mut self, commands: &Receiver<JournalWriterCommand>) {
        loop {
            let command = match self.deferred.pop_front() {
                Some(command) => command,
                None => match commands.recv() {
                    Ok(command) => command,
                    Err(_) => break,
                },
            };
            let stop = match command {
                JournalWriterCommand::BeginWrite { token, begin } => {
                    self.handle_begin_write(commands, token, begin)
                }
                JournalWriterCommand::SnapshotResponse(_) => false,
                JournalWriterCommand::Disable { token } => {
                    let result = self.disable();
                    let _ = self
                        .events
                        .send(JournalWriterEvent::Disabled { token, result });
                    false
                }
                JournalWriterCommand::Enable { token } => {
                    self.enable();
                    let _ = self.events.send(JournalWriterEvent::Enabled { token });
                    false
                }
                JournalWriterCommand::Shutdown => true,
            };
            if stop {
                break;
            }
        }
        let _ = self.events.send(JournalWriterEvent::ShutdownComplete);
    }

    /// 处理保存请求；返回 `true` 表示收到 `Shutdown` 并在途取消，线程应退出。
    fn handle_begin_write(
        &mut self,
        commands: &Receiver<JournalWriterCommand>,
        token: u64,
        begin: BeginWrite,
    ) -> bool {
        if !self.enabled {
            let _ = self
                .events
                .send(JournalWriterEvent::WriteFinished(WriteFinished {
                    token,
                    result: Ok(WriteSummary::SkippedDisabled),
                }));
            return false;
        }
        let kind = decide_write_kind(
            begin.repair,
            self.repair,
            self.checkpoint_bytes,
            self.increment_bytes,
            begin.queue_len,
        );
        let seq = match self.seq.checked_add(1) {
            Some(seq) => seq,
            None => {
                self.repair = true;
                let _ = self
                    .events
                    .send(JournalWriterEvent::WriteFinished(WriteFinished {
                        token,
                        result: Err(WriteFailure {
                            message: "队列写入序号已耗尽".to_owned(),
                            retry_after: JOURNAL_COMPACT_RETRY,
                        }),
                    }));
                return false;
            }
        };
        // 即使稍后写入失败，下次也必须使用更大的序号。
        self.seq = seq;
        let request = SnapshotRequest {
            token,
            kind,
            additions: if kind == WriteKind::Delta {
                begin.additions.clone()
            } else {
                Vec::new()
            },
            pending_ids: if kind == WriteKind::Delta {
                begin.pending_ids.clone()
            } else {
                Vec::new()
            },
            order_changed: kind == WriteKind::Delta && begin.order_changed,
        };
        let _ = self
            .events
            .send(JournalWriterEvent::SnapshotRequest(request));
        let response = loop {
            match commands.recv() {
                Ok(JournalWriterCommand::SnapshotResponse(response)) if response.token == token => {
                    break response;
                }
                Ok(JournalWriterCommand::SnapshotResponse(_)) => {}
                Ok(JournalWriterCommand::Shutdown) => return true,
                Ok(other) => self.deferred.push_back(other),
                Err(_) => return true,
            }
        };
        // 测试注入：可控慢写盘（共享原子值在每次写盘前读取，可在首笔超时后清零）。
        if let Some(delay_ns) = &self.test_delay_ns {
            let delay = Duration::from_nanos(delay_ns.load(Ordering::Relaxed));
            if !delay.is_zero() {
                std::thread::sleep(delay);
            }
        }
        let outcome = match kind {
            WriteKind::Checkpoint => self.write_checkpoint(seq, &response.snapshots),
            WriteKind::Delta => self.write_delta(seq, &response),
        };
        match outcome {
            Ok(summary) => {
                self.repair = false;
                let _ = self
                    .events
                    .send(JournalWriterEvent::WriteFinished(WriteFinished {
                        token,
                        result: Ok(summary),
                    }));
            }
            Err(message) => {
                self.repair = true;
                let _ = self
                    .events
                    .send(JournalWriterEvent::WriteFinished(WriteFinished {
                        token,
                        result: Err(WriteFailure {
                            message,
                            retry_after: JOURNAL_COMPACT_RETRY,
                        }),
                    }));
            }
        }
        false
    }

    fn write_checkpoint(
        &mut self,
        seq: u64,
        snapshots: &[TaskSnapshot],
    ) -> Result<WriteSummary, String> {
        let (len, keys) = write_checkpoint_to_disk(&self.path, &self.backup, snapshots, seq)?;
        self.checkpoint_bytes = len;
        self.increment_bytes = 0;
        self.saved_preset_ids = keys;
        Ok(WriteSummary::Written {
            kind: WriteKind::Checkpoint,
            seq,
            checkpoint_bytes: self.checkpoint_bytes,
            increment_bytes: self.increment_bytes,
        })
    }

    fn write_delta(
        &mut self,
        seq: u64,
        response: &SnapshotResponse,
    ) -> Result<WriteSummary, String> {
        let (line, keys) = build_increment_line(
            seq,
            &response.snapshots,
            &response.deletes,
            response.order.as_deref(),
            &self.saved_preset_ids,
        )?;
        let mut bytes = line.into_bytes();
        bytes.push(b'\n');
        append_journal_line(&self.path, &bytes)
            .map_err(|error| format!("追加队列增量失败：{error}"))?;
        append_journal_line(&self.backup, &bytes)
            .map_err(|error| format!("追加队列备份增量失败：{error}"))?;
        self.increment_bytes = self.increment_bytes.saturating_add(bytes.len() as u64);
        self.saved_preset_ids.extend(keys);
        Ok(WriteSummary::Written {
            kind: WriteKind::Delta,
            seq,
            checkpoint_bytes: self.checkpoint_bytes,
            increment_bytes: self.increment_bytes,
        })
    }

    fn disable(&mut self) -> Result<(), String> {
        self.enabled = false;
        // 序号只增不减：禁用/重新启用都不重置 seq，避免旧副本按更大序号被选中。
        self.checkpoint_bytes = 0;
        self.increment_bytes = 0;
        self.saved_preset_ids.clear();
        self.repair = false;
        let mut failures = Vec::new();
        for target in [&self.path, &self.backup] {
            if let Err(error) = remove_file(target) {
                failures.push(error.to_string());
            }
        }
        if let Err(error) = delete_legacy_pending_caches(&self.path) {
            failures.push(error);
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures.join("\n"))
        }
    }

    fn enable(&mut self) {
        self.enabled = true;
        // 保留 seq（只增不减）；重置字节状态并置修复标志，使下一次保存重建完整检查点。
        self.checkpoint_bytes = 0;
        self.increment_bytes = 0;
        self.saved_preset_ids.clear();
        self.repair = true;
    }
}

#[cfg(all(test, unix))]
mod tests {
    #![allow(clippy::field_reassign_with_default)]

    use crate::time::Duration;
    use std::collections::HashSet;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    use sha2::{Digest, Sha256};

    use super::*;
    use crate::ffmpeg::FfmpegFeature;
    use crate::preset::{CommandStage, PresetV6};
    use crate::queue::cache::CACHE_FILE_NAME;
    use crate::queue::engine::RestoredProcess;
    use crate::queue::persistence::{
        JOURNAL_COMPACT_MIN_BYTES, ProgressSnapshot, QUEUE_FILE_NAME, StepSnapshot, TaskSnapshot,
        queue_backup_path,
    };
    use crate::queue::{StepState, TaskId, TaskState};

    // ---- 测试工具 ----

    struct TestDir {
        path: PathBuf,
    }

    impl TestDir {
        fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let path = std::env::temp_dir().join(format!(
                "ffmpegfreeui-rs-j3-{}-{}-{}",
                crate::runtime::process_id(),
                tag,
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(&path).expect("创建测试目录");
            Self { path }
        }

        fn queue(&self) -> PathBuf {
            self.path.join(QUEUE_FILE_NAME)
        }

        fn backup(&self) -> PathBuf {
            queue_backup_path(&self.queue())
        }

        fn pending_root(&self) -> PathBuf {
            self.path.join(CACHE_FILE_NAME)
        }

        fn pending_cache(&self) -> PathBuf {
            self.path.join("Cache").join(CACHE_FILE_NAME)
        }

        fn entries(&self) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(&self.path)
                .expect("读取测试目录")
                .map(|entry| {
                    entry
                        .expect("目录项")
                        .file_name()
                        .to_string_lossy()
                        .into_owned()
                })
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.path);
        }
    }

    /// 临时权限守卫：Drop 时恢复原权限（测试非 root 运行，用于制造写/读失败）。
    struct PermissionGuard {
        path: PathBuf,
        original: fs::Permissions,
    }

    impl PermissionGuard {
        fn dir_readonly(path: &Path) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let original = fs::metadata(path).expect("读取目录权限").permissions();
            let mut mode = original.clone();
            mode.set_mode(0o555);
            fs::set_permissions(path, mode).expect("设置只读目录");
            Self {
                path: path.to_path_buf(),
                original,
            }
        }

        fn file_unreadable(path: &Path) -> Self {
            use std::os::unix::fs::PermissionsExt;
            let original = fs::metadata(path).expect("读取文件权限").permissions();
            let mut mode = original.clone();
            mode.set_mode(0o000);
            fs::set_permissions(path, mode).expect("设置不可读文件");
            Self {
                path: path.to_path_buf(),
                original,
            }
        }
    }

    impl Drop for PermissionGuard {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.path, self.original.clone());
        }
    }

    /// 独立 base64 编码（测试构造原始行，不复用被测实现）。
    fn b64_encode(data: &[u8]) -> String {
        const TABLE: &[u8; 64] =
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut out = String::new();
        for chunk in data.chunks(3) {
            let b0 = u32::from(chunk[0]);
            let b1 = u32::from(*chunk.get(1).unwrap_or(&0));
            let b2 = u32::from(*chunk.get(2).unwrap_or(&0));
            let value = (b0 << 16) | (b1 << 8) | b2;
            out.push(TABLE[((value >> 18) & 63) as usize] as char);
            out.push(TABLE[((value >> 12) & 63) as usize] as char);
            out.push(if chunk.len() > 1 {
                TABLE[((value >> 6) & 63) as usize] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[(value & 63) as usize] as char
            } else {
                '='
            });
        }
        out
    }

    /// 独立 base64 解码（检查写出内容用）。
    fn b64_decode(text: &str) -> Vec<u8> {
        let value = |byte: u8| -> u32 {
            match byte {
                b'A'..=b'Z' => u32::from(byte - b'A'),
                b'a'..=b'z' => u32::from(byte - b'a' + 26),
                b'0'..=b'9' => u32::from(byte - b'0' + 52),
                b'+' => 62,
                b'/' => 63,
                other => panic!("非法 base64 字符：{other}"),
            }
        };
        let bytes: Vec<u8> = text.bytes().filter(|byte| *byte != b'=').collect();
        let mut out = Vec::new();
        for chunk in bytes.chunks(4) {
            let mut acc = 0u32;
            for (index, byte) in chunk.iter().enumerate() {
                acc |= value(*byte) << (18 - 6 * index);
            }
            out.push((acc >> 16) as u8);
            if chunk.len() > 2 {
                out.push((acc >> 8) as u8);
            }
            if chunk.len() > 3 {
                out.push(acc as u8);
            }
        }
        out
    }

    fn gzip_bytes(data: &[u8]) -> Vec<u8> {
        let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoder.write_all(data).expect("gzip 写入");
        encoder.finish().expect("gzip 完成")
    }

    fn gz_b64_line(json: &[u8]) -> String {
        b64_encode(&gzip_bytes(json))
    }

    fn gunzip_b64(line: &str) -> Vec<u8> {
        let compressed = b64_decode(line);
        let mut decoder = flate2::read::MultiGzDecoder::new(&compressed[..]);
        let mut out = Vec::new();
        decoder.read_to_end(&mut out).expect("gzip 解压");
        out
    }

    /// 独立计算预设内容 SHA-256（大写 hex）。
    fn independent_preset_hash(preset: &PresetV6) -> String {
        let bytes = serde_json::to_vec(preset).expect("序列化预设");
        Sha256::digest(&bytes)
            .iter()
            .map(|byte| format!("{byte:02X}"))
            .collect()
    }

    fn preset_with_note(note: &str) -> Arc<PresetV6> {
        let mut preset = PresetV6::default();
        preset.preset_note = note.to_owned();
        Arc::new(preset)
    }

    fn snapshot_with_id(id: &str, name: &str) -> TaskSnapshot {
        TaskSnapshot {
            id: TaskId::from_string(id),
            name: name.to_owned(),
            input: PathBuf::from(format!("/data/{name}.mkv")),
            output: PathBuf::from(format!("/data/{name}_out.mp4")),
            preset: Some(preset_with_note("示例")),
            ..TaskSnapshot::default()
        }
    }

    fn command_snapshot(id: &str, name: &str, argv: &[&str]) -> TaskSnapshot {
        TaskSnapshot {
            id: TaskId::from_string(id),
            name: name.to_owned(),
            command_line: Some(argv.iter().map(|part| (*part).to_owned()).collect()),
            ..TaskSnapshot::default()
        }
    }

    fn rich_snapshot() -> (TaskSnapshot, Arc<PresetV6>) {
        let preset = preset_with_note("示例预设");
        let mut step = StepSnapshot::default();
        step.stage = CommandStage::ProbeDuration;
        step.display_name = "探测".to_owned();
        step.command_line = "ffprobe -v error".to_owned();
        step.actual_program = "/usr/bin/ffprobe".to_owned();
        step.actual_args = "-v error".to_owned();
        step.filter_graph = String::new();
        step.map_args = String::new();
        step.output_filter_args = String::new();
        step.needs_media_duration = true;
        step.note = "说明".to_owned();
        step.state = StepState::Completed;
        let mut progress = ProgressSnapshot::default();
        progress.stage = "编码".to_owned();
        progress.total_seconds = 60.0;
        progress.current_seconds = 10.0;
        progress.percent = 0.25;
        progress.percent_text = "25.0%".to_owned();
        progress.speed = 1.5;
        progress.speed_text = "1.5x".to_owned();
        progress.eta_text = "50s".to_owned();
        progress.size_kb = 1024;
        progress.size_text = "1 MB".to_owned();
        progress.estimate_text = "2 MB".to_owned();
        progress.quality = "28".to_owned();
        progress.bitrate = 1500.0;
        progress.bitrate_text = "1.50 Mbps".to_owned();
        progress.finished = true;
        let snapshot = TaskSnapshot {
            id: TaskId::from_string("5f0c0000000000000000000000000001"),
            name: "示例".to_owned(),
            input: PathBuf::from("/data/in.mkv"),
            output: PathBuf::from("/data/in_out.mp4"),
            output_auto_named: true,
            preset: Some(Arc::clone(&preset)),
            command_line: None,
            ffmpeg_feature: FfmpegFeature::Concat,
            state: TaskState::Running,
            schedule_after_completion: true,
            steps: vec![step],
            current_step: 0,
            allow_auto_start: true,
            manual_stop: false,
            progress,
            input_size: 104_857_600,
            media_duration: Some(60.0),
            avisynth_cache_path: "/tmp/a.avs".to_owned(),
            vapoursynth_cache_path: String::new(),
            saved_elapsed_ms: 10_000,
            restored: Some(RestoredProcess {
                pid: 12345,
                start_ticks: 999,
                boot_id: "boot-id".to_owned(),
                start_time_utc_ms: Some(1_798_106_400_000),
                saved_output_kb: 999,
            }),
        };
        (snapshot, preset)
    }

    fn header_json(seq: u64, task_count: usize, table: &str) -> String {
        format!(r#"{{"序号":{seq},"任务数":{task_count},"预设数据表":{table}}}"#)
    }

    fn tasks_array(items: &[String]) -> String {
        format!("[{}]", items.join(","))
    }

    fn minimal_task_json(id: &str) -> String {
        format!(r#"{{"ID":"{id}","状态":"未处理"}}"#)
    }

    /// 组合合法 v3 文件字节（供按行测试读取路径）。
    fn compose_v3(header: &str, tasks_json: &str, increments_json: &[&str]) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(JOURNAL_FORMAT_LINE.as_bytes());
        out.push(b'\n');
        out.extend_from_slice(header.as_bytes());
        out.push(b'\n');
        out.extend_from_slice(gz_b64_line(tasks_json.as_bytes()).as_bytes());
        out.push(b'\n');
        for increment in increments_json {
            out.extend_from_slice(gz_b64_line(increment.as_bytes()).as_bytes());
            out.push(b'\n');
        }
        out
    }

    fn simple_v3(seq: u64, items: &[(&str, &str)]) -> Vec<u8> {
        let tasks: Vec<String> = items
            .iter()
            .map(|(id, name)| format!(r#"{{"ID":"{id}","任务名称":"{name}","状态":"未处理"}}"#))
            .collect();
        let tasks_json = tasks_array(&tasks);
        compose_v3(&header_json(seq, tasks.len(), "{}"), &tasks_json, &[])
    }

    fn corrupt_archives(dir: &TestDir) -> Vec<PathBuf> {
        let mut archives: Vec<PathBuf> = fs::read_dir(&dir.path)
            .expect("读取测试目录")
            .map(|entry| entry.expect("目录项").path())
            .filter(|path| {
                path.file_name()
                    .map(|name| name.to_string_lossy().contains(".corrupt-"))
                    .unwrap_or(false)
            })
            .collect();
        archives.sort();
        archives
    }

    fn assert_archive_name(path: &Path) {
        let name = path
            .file_name()
            .expect("归档文件名")
            .to_string_lossy()
            .into_owned();
        let (_, suffix) = name.split_once(".corrupt-").expect("归档名含 .corrupt-");
        assert_eq!(suffix.len(), 32, "归档后缀必须是 32 位 hex：{name}");
        assert!(
            suffix
                .chars()
                .all(|ch| ch.is_ascii_digit() || ('a'..='f').contains(&ch)),
            "归档后缀必须是小写十六进制：{name}"
        );
    }

    fn load_loaded(path: &Path) -> LoadedJournal {
        match load_journal(path) {
            JournalLoad::Loaded(loaded) => loaded,
            other => panic!("期望 Loaded，得到 {other:?}"),
        }
    }

    fn load_failed(path: &Path) -> (String, bool) {
        match load_journal(path) {
            JournalLoad::Failed {
                dialog_message,
                archive_failed,
            } => (dialog_message, archive_failed),
            other => panic!("期望 Failed，得到 {other:?}"),
        }
    }

    fn ids(tasks: &[TaskSnapshot]) -> Vec<String> {
        tasks
            .iter()
            .map(|task| task.id.as_str().to_owned())
            .collect()
    }

    fn next_event(writer: &JournalWriter) -> JournalWriterEvent {
        writer
            .recv_event_timeout(Duration::from_secs(10))
            .expect("等待 writer 事件超时")
    }

    fn drive_write(
        writer: &JournalWriter,
        begin: BeginWrite,
        respond: impl FnOnce(&SnapshotRequest) -> SnapshotResponse,
    ) -> (SnapshotRequest, WriteFinished) {
        writer.begin_write(begin);
        let request = match next_event(writer) {
            JournalWriterEvent::SnapshotRequest(request) => request,
            other => panic!("期望 SnapshotRequest，得到 {other:?}"),
        };
        let response = respond(&request);
        writer.send_command(JournalWriterCommand::SnapshotResponse(response));
        let finished = match next_event(writer) {
            JournalWriterEvent::WriteFinished(finished) => finished,
            other => panic!("期望 WriteFinished，得到 {other:?}"),
        };
        (request, finished)
    }

    fn write_checkpoint(
        writer: &JournalWriter,
        snapshots: Vec<TaskSnapshot>,
    ) -> (SnapshotRequest, WriteFinished) {
        let queue_len = snapshots.len();
        drive_write(
            writer,
            BeginWrite {
                queue_len,
                ..Default::default()
            },
            |request| SnapshotResponse::new(request.token, snapshots),
        )
    }

    fn force_checkpoint(
        writer: &JournalWriter,
        snapshots: Vec<TaskSnapshot>,
    ) -> (SnapshotRequest, WriteFinished) {
        let queue_len = snapshots.len();
        drive_write(
            writer,
            BeginWrite {
                repair: true,
                queue_len,
                ..Default::default()
            },
            |request| SnapshotResponse::new(request.token, snapshots),
        )
    }

    fn expect_written(finished: WriteFinished, expected_kind: WriteKind) -> (u64, u64, u64) {
        match finished.result {
            Ok(WriteSummary::Written {
                kind,
                seq,
                checkpoint_bytes,
                increment_bytes,
            }) => {
                assert_eq!(kind, expected_kind, "写入类型不符");
                (seq, checkpoint_bytes, increment_bytes)
            }
            other => panic!("期望成功写入 {expected_kind:?}，得到 {other:?}"),
        }
    }

    fn expect_failure(finished: WriteFinished) -> WriteFailure {
        match finished.result {
            Err(failure) => failure,
            other => panic!("期望写入失败，得到 {other:?}"),
        }
    }

    fn summary_skipped(finished: WriteFinished) -> WriteSummary {
        match finished.result {
            Ok(summary) => summary,
            Err(failure) => panic!("期望跳过写入，得到失败：{failure:?}"),
        }
    }

    // ---- 常量 / 编解码工具 ----

    #[test]
    fn v3_constants_match_contract() {
        assert_eq!(JOURNAL_FORMAT_LINE, "3FUI Queue Journal v3");
        assert_eq!(QUEUE_SAVE_DEBOUNCE, Duration::from_millis(500));
        assert_eq!(JOURNAL_COMPACT_MIN_BYTES, 4 * 1024 * 1024);
        assert_eq!(JOURNAL_COMPACT_RETRY, Duration::from_secs(5));
        assert_ne!(JOURNAL_FORMAT_LINE, "FFMPEGFREEUI-RS Queue Journal v1");
    }

    #[test]
    fn v3_base64_standard_vectors_and_strict_errors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64_encode(&[0x00, 0xff, 0x80]), "AP+A");
        for valid in [
            "", "Zg==", "Zm8=", "Zm9v", "Zm9vYg==", "Zm9vYmE=", "Zm9vYmFy", "AP+A",
        ] {
            assert_eq!(
                base64_decode(valid).expect("合法 base64"),
                b64_decode(valid),
                "标准向量：{valid}"
            );
        }
        for invalid in [
            "Zg=", "Zg", "Zg===", "Z=g=", "Zm9v\n", "Zm9v ", "Zm9v!", "Zh==", "Zm9=", "====",
            "A===",
        ] {
            assert!(
                base64_decode(invalid).is_err(),
                "必须拒绝非法/非规范 base64：{invalid:?}"
            );
        }
    }

    #[test]
    fn v3_timespan_and_datetime_roundtrip_and_tolerance() {
        assert_eq!(format_timespan_ticks(0), "00:00:00");
        assert_eq!(format_timespan_ticks(10_000_000), "00:00:01");
        assert_eq!(format_timespan_ticks(625_000_000), "00:01:02.5000000");
        assert_eq!(format_timespan_ticks(-10_000_000), "-00:00:01");
        assert_eq!(format_timespan_ticks(900_610_000_000), "1.01:01:01");
        for text in [
            "00:00:00",
            "00:00:01",
            "00:01:02.5",
            "00:01:02.5000000",
            "1.02:03:04.1234567",
            "-00:00:01.5",
        ] {
            let ticks = parse_timespan_ticks(text).expect("合法 TimeSpan");
            let formatted = format_timespan_ticks(ticks);
            assert_eq!(
                parse_timespan_ticks(&formatted).expect("规范化往返"),
                ticks,
                "TimeSpan 往返：{text}"
            );
        }
        assert_eq!(parse_timespan_ticks("00:01:02.5").unwrap(), 625_000_000);
        assert_eq!(parse_timespan_ticks("1.02:03:04").unwrap(), 937_840_000_000);
        for invalid in ["bad", "00:60:00", "00:00:60", "", "1:2", "--00:00:01"] {
            assert!(
                parse_timespan_ticks(invalid).is_err(),
                "必须拒绝非法 TimeSpan：{invalid:?}"
            );
        }
        assert_eq!(progress_seconds_to_timespan(62.5), "00:01:02.5000000");
        assert_eq!(progress_seconds_to_timespan(-1.0), "00:00:00");
        assert_eq!(progress_seconds_to_timespan(f64::NAN), "00:00:00");
        assert_eq!(timespan_to_progress_seconds("00:01:02.5"), 62.5);
        assert_eq!(timespan_to_progress_seconds("-00:00:05"), 0.0);
        assert_eq!(timespan_to_progress_seconds("坏值"), 0.0);

        assert_eq!(
            format_datetime_utc_ms(1_798_106_400_000),
            "2026-12-24T10:00:00Z"
        );
        assert_eq!(
            format_datetime_utc_ms(1_798_106_400_123),
            "2026-12-24T10:00:00.123Z"
        );
        assert_eq!(
            parse_datetime_to_utc_ms("2026-12-24T10:00:00Z").unwrap(),
            Some(1_798_106_400_000)
        );
        assert_eq!(
            parse_datetime_to_utc_ms("2026-12-24T18:00:00+08:00").unwrap(),
            Some(1_798_106_400_000)
        );
        assert_eq!(
            parse_datetime_to_utc_ms("2026-12-24T10:00:00.1230000Z").unwrap(),
            Some(1_798_106_400_123)
        );
        assert_eq!(
            parse_datetime_to_utc_ms("0001-01-01T00:00:00").unwrap(),
            None
        );
        assert_eq!(
            parse_datetime_to_utc_ms("0001-01-01T00:00:00Z").unwrap(),
            None
        );
        for invalid in [
            "not-a-date",
            "2026-13-01T00:00:00Z",
            "2026-02-30T00:00:00Z",
            "2026-12-24T25:00:00Z",
        ] {
            assert!(
                parse_datetime_to_utc_ms(invalid).is_err(),
                "必须拒绝非法 DateTime：{invalid:?}"
            );
        }
    }

    // ---- v3 写出格式 / 读取往返 ----

    #[test]
    fn v3_checkpoint_wire_layout_and_rich_roundtrip() {
        let dir = TestDir::new("wire-layout");
        let (snapshot, preset) = rich_snapshot();
        let hash = independent_preset_hash(&preset);
        assert_eq!(preset_content_hash(&preset).unwrap(), hash);
        assert_eq!(hash.len(), 64);
        assert!(
            hash.chars()
                .all(|ch| ch.is_ascii_digit() || ch.is_ascii_uppercase())
        );
        let preset_json = serde_json::to_string(&*preset).unwrap();
        let writer = JournalWriter::spawn(dir.queue(), WriterSeed::default()).expect("启动 writer");
        let (request, finished) = write_checkpoint(&writer, vec![snapshot.clone()]);
        assert_eq!(request.kind, WriteKind::Checkpoint);
        let (seq, checkpoint_bytes, increment_bytes) =
            expect_written(finished, WriteKind::Checkpoint);
        writer.shutdown();

        let main = fs::read(dir.queue()).expect("读取主文件");
        assert_eq!(
            main,
            fs::read(dir.backup()).expect("读取备份"),
            "主备内容必须一致"
        );
        assert!(!main.starts_with(&[0xEF, 0xBB, 0xBF]), "不得写 BOM");
        let text = String::from_utf8(main.clone()).expect("UTF-8");
        let lines: Vec<&str> = text.split('\n').collect();
        assert_eq!(lines.len(), 4, "应为 标识/检查点头/任务行 + 尾换行");
        assert_eq!(lines[0], "3FUI Queue Journal v3");
        let expected_header =
            format!(r#"{{"序号":1,"任务数":1,"预设数据表":{{"{hash}":{preset_json}}}}}"#);
        assert_eq!(lines[1], expected_header, "检查点头紧凑且键顺序固定");
        let expected_task = r#"[{"ID":"5f0c0000000000000000000000000001","任务名称":"示例","输入文件":"/data/in.mkv","输出文件":"/data/in_out.mp4","输出文件由自动命名生成":true,"预设ID":"__HASH__","状态":"正在处理","FFmpeg功能":"合并","完成后自动调度队列":true,"步骤":[{"阶段":"FFprobe获取时长","显示名称":"探测","命令行":"ffprobe -v error","滤镜图":"","映射参数":"","输出滤镜参数":"","需要媒体总时长":true,"说明":"说明","状态":"已完成"}],"当前步骤索引":0,"允许自动启动":true,"手动停止":false,"进度":{"当前阶段":"编码","总时长":"00:01:00","当前时间":"00:00:10","百分比":0.25,"进度文本":"25.0%","效率文本":"1.5x","输出大小文本":"1 MB - 2 MB","输出大小KB":1024,"质量文本":"28","比特率文本":"1.50 Mbps","时间文本":"50s"},"输入文件大小":104857600,"媒体总时长":"60","AviSynthCachePath":"/tmp/a.avs","恢复进程ID":12345,"进程启动时间Utc":"2026-12-24T10:00:00Z","已保存耗时":"00:00:10","恢复输出大小KB":1024}]"#
            .replace("__HASH__", &hash);
        let task_json = String::from_utf8(gunzip_b64(lines[2])).expect("解压任务行");
        assert_eq!(
            task_json, expected_task,
            "任务行 wire 字段/顺序/空值规则必须符合约定"
        );
        let task_line_len = lines[2].len();
        assert!(task_line_len > 0);
        assert_eq!(lines[3], "", "文件必须以 LF 结尾");
        assert_eq!(seq, 1);
        assert_eq!(checkpoint_bytes, main.len() as u64);
        assert_eq!(increment_bytes, 0);

        let loaded = load_loaded(&dir.queue());
        assert_eq!(loaded.seq, 1);
        assert_eq!(loaded.checkpoint_bytes, main.len() as u64);
        assert_eq!(loaded.increment_bytes, 0);
        assert!(!loaded.needs_repair);
        assert!(loaded.read_errors.is_empty());
        assert_eq!(loaded.saved_preset_ids, HashSet::from([hash]));
        assert_eq!(loaded.file.tasks.len(), 1);
        let got = &loaded.file.tasks[0];
        assert_eq!(got.id, snapshot.id);
        assert_eq!(got.name, "示例");
        assert_eq!(got.input, PathBuf::from("/data/in.mkv"));
        assert_eq!(got.output, PathBuf::from("/data/in_out.mp4"));
        assert!(got.output_auto_named);
        assert_eq!(
            got.preset
                .as_deref()
                .map(|value| value.preset_note.as_str()),
            Some("示例预设")
        );
        assert_eq!(got.command_line, None);
        assert_eq!(got.ffmpeg_feature, FfmpegFeature::Concat);
        assert_eq!(got.state, TaskState::Running);
        assert!(got.schedule_after_completion);
        assert_eq!(got.steps.len(), 1);
        let step = &got.steps[0];
        assert_eq!(step.stage, CommandStage::ProbeDuration);
        assert_eq!(step.display_name, "探测");
        assert_eq!(step.command_line, "ffprobe -v error");
        assert_eq!(step.filter_graph, "");
        assert_eq!(step.map_args, "");
        assert_eq!(step.output_filter_args, "");
        assert!(step.needs_media_duration);
        assert_eq!(step.note, "说明");
        assert_eq!(step.state, StepState::Completed);
        assert_eq!(step.actual_program, "", "实际程序不持久化");
        assert_eq!(step.actual_args, "", "实际参数不持久化");
        assert_eq!(got.current_step, 0);
        assert!(got.allow_auto_start);
        assert!(!got.manual_stop);
        let progress = &got.progress;
        assert_eq!(progress.stage, "编码");
        assert_eq!(progress.total_seconds, 60.0);
        assert_eq!(progress.current_seconds, 10.0);
        assert_eq!(progress.percent, 0.25);
        assert_eq!(progress.percent_text, "25.0%");
        assert_eq!(progress.speed, 0.0, "speed 数值不持久化");
        assert_eq!(progress.speed_text, "1.5x");
        assert_eq!(progress.eta_text, "50s");
        assert_eq!(progress.size_kb, 1024);
        assert_eq!(progress.size_text, "1 MB - 2 MB");
        assert_eq!(progress.estimate_text, "");
        assert_eq!(progress.quality, "28");
        assert_eq!(progress.bitrate, 0.0, "bitrate 数值不持久化");
        assert_eq!(progress.bitrate_text, "1.50 Mbps");
        assert!(!progress.finished, "finished 不持久化");
        assert_eq!(got.input_size, 104_857_600);
        assert_eq!(got.media_duration, Some(60.0));
        assert_eq!(got.avisynth_cache_path, "/tmp/a.avs");
        assert_eq!(got.vapoursynth_cache_path, "");
        assert_eq!(got.saved_elapsed_ms, 10_000);
        let restored = got.restored.as_ref().expect("恢复进程信息");
        assert_eq!(restored.pid, 12345);
        assert_eq!(restored.start_ticks, 0);
        assert_eq!(restored.boot_id, "");
        assert_eq!(restored.start_time_utc_ms, Some(1_798_106_400_000));
        assert_eq!(restored.saved_output_kb, 1024);
        let task = got.to_task();
        assert_eq!(task.ffmpeg_feature, FfmpegFeature::Concat);
        assert_eq!(task.id, snapshot.id);
    }

    #[test]
    fn v3_empty_queue_writes_empty_checkpoint_and_keeps_files() {
        let dir = TestDir::new("empty-queue");
        let writer = JournalWriter::spawn(dir.queue(), WriterSeed::default()).expect("启动 writer");
        let (request, finished) = drive_write(
            &writer,
            BeginWrite {
                queue_len: 0,
                ..Default::default()
            },
            |request| SnapshotResponse::new(request.token, Vec::new()),
        );
        assert_eq!(request.kind, WriteKind::Checkpoint);
        let (seq, checkpoint_bytes, increment_bytes) =
            expect_written(finished, WriteKind::Checkpoint);
        assert_eq!((seq, increment_bytes), (1, 0));
        assert!(dir.queue().exists(), "空队列不再删除主文件");
        assert!(dir.backup().exists(), "空队列不再删除备份");
        let text = fs::read_to_string(dir.queue()).expect("读取主文件");
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], JOURNAL_FORMAT_LINE);
        assert_eq!(lines[1], r#"{"序号":1,"任务数":0,"预设数据表":{}}"#);
        assert_eq!(gunzip_b64(lines[2]), b"[]");
        assert_eq!(checkpoint_bytes, text.len() as u64);
        assert_eq!(
            fs::read(dir.queue()).unwrap(),
            fs::read(dir.backup()).unwrap()
        );
        writer.shutdown();
        let loaded = load_loaded(&dir.queue());
        assert_eq!(loaded.seq, 1);
        assert!(loaded.file.tasks.is_empty());
        assert!(!loaded.needs_repair);
        assert_eq!(loaded.checkpoint_bytes, text.len() as u64);
        assert_eq!(loaded.increment_bytes, 0);
        assert!(loaded.saved_preset_ids.is_empty());
        assert!(loaded.read_errors.is_empty());
        assert_eq!(
            dir.entries(),
            vec![
                "QueueTasks.json".to_owned(),
                "QueueTasks.json.bak".to_owned()
            ],
            "只应存在主/备文件"
        );
    }

    #[test]
    fn v3_preset_table_dedup_and_header_tolerance() {
        let dir = TestDir::new("preset-table");
        let preset = preset_with_note("共享预设");
        let preset_copy = preset_with_note("共享预设");
        let hash = independent_preset_hash(&preset);
        assert_eq!(hash, independent_preset_hash(&preset_copy));
        let mut t1 = snapshot_with_id("t1", "一");
        t1.preset = Some(Arc::clone(&preset));
        let mut t2 = snapshot_with_id("t2", "二");
        t2.preset = Some(Arc::clone(&preset));
        let mut t3 = snapshot_with_id("t3", "三");
        t3.preset = Some(preset_copy);
        let t4 = command_snapshot("t4", "命令", &["ffmpeg", "-version"]);
        let writer = JournalWriter::spawn(dir.queue(), WriterSeed::default()).expect("启动 writer");
        let (_, finished) = write_checkpoint(
            &writer,
            vec![t1.clone(), t2.clone(), t3.clone(), t4.clone()],
        );
        expect_written(finished, WriteKind::Checkpoint);
        let text = fs::read_to_string(dir.queue()).expect("读取主文件");
        let lines: Vec<&str> = text.lines().collect();
        let header: serde_json::Value = serde_json::from_str(lines[1]).expect("解析检查点头");
        let table = header["预设数据表"].as_object().expect("预设数据表对象");
        assert_eq!(table.len(), 1, "同内容共享实例/不同实例都只写一份预设");
        assert_eq!(table.keys().next().map(String::as_str), Some(hash.as_str()));
        let tasks: Vec<serde_json::Value> =
            serde_json::from_slice(&gunzip_b64(lines[2])).expect("解析任务数组");
        assert_eq!(tasks.len(), 4);
        for task in &tasks[..3] {
            assert_eq!(task["预设ID"].as_str(), Some(hash.as_str()));
            assert!(task.get("预设数据").is_none(), "任务快照不得内嵌预设内容");
        }
        assert!(tasks[3].get("预设ID").is_none());
        assert_eq!(tasks[3]["命令行"].as_str(), Some("ffmpeg -version"));
        writer.shutdown();

        let loaded = load_loaded(&dir.queue());
        assert_eq!(loaded.saved_preset_ids, HashSet::from([hash.clone()]));
        let arcs: Vec<&Arc<PresetV6>> = loaded.file.tasks[..3]
            .iter()
            .map(|task| task.preset.as_ref().expect("预设已恢复"))
            .collect();
        assert_eq!(arcs[0].preset_note, "共享预设");
        assert!(Arc::ptr_eq(arcs[0], arcs[1]), "同预设ID恢复后共享同一 Arc");
        assert!(
            Arc::ptr_eq(arcs[0], arcs[2]),
            "相同内容不同实例恢复后共享 Arc"
        );
        assert_eq!(
            loaded.file.tasks[3].command_line,
            Some(vec!["ffmpeg".to_owned(), "-version".to_owned()])
        );

        // 检查点头表：未引用预设与 null 垃圾键可存在；被引用时才解析。
        let p_json = serde_json::to_string(&*preset).unwrap();
        let task_json = format!(r#"[{{"ID":"a","状态":"未处理","预设ID":"{hash}"}}]"#);
        let header_with_garbage = format!(
            r#"{{"序号":1,"任务数":1,"预设数据表":{{"垃圾":null,"其他":{p_json},"{hash}":{p_json}}}}}"#
        );
        let dir2 = TestDir::new("preset-garbage");
        let bytes = compose_v3(&header_with_garbage, &task_json, &[]);
        fs::write(dir2.queue(), &bytes).unwrap();
        let loaded = load_loaded(&dir2.queue());
        assert_eq!(loaded.saved_preset_ids.len(), 3, "saved 集合包含表内全部键");
        assert!(loaded.saved_preset_ids.contains("垃圾"));
        assert!(loaded.saved_preset_ids.contains("其他"));
        assert!(loaded.saved_preset_ids.contains(&hash));
        assert_eq!(
            loaded.file.tasks[0]
                .preset
                .as_deref()
                .map(|p| p.preset_note.as_str()),
            Some("共享预设")
        );

        for (preset_id, needle) in [
            ("垃圾", "不存在的预设：垃圾"),
            ("缺失", "不存在的预设：缺失"),
        ] {
            let dir3 = TestDir::new("preset-missing");
            let task = format!(r#"[{{"ID":"a","状态":"未处理","预设ID":"{preset_id}"}}]"#);
            let bytes = compose_v3(&header_with_garbage, &task, &[]);
            fs::write(dir3.queue(), &bytes).unwrap();
            let (message, _) = load_failed(&dir3.queue());
            assert!(message.contains(needle), "实际：{message}");
        }

        let dir4 = TestDir::new("preset-blank");
        let bytes = compose_v3(
            &header_json(1, 1, "{}"),
            r#"[{"ID":"a","状态":"未处理","预设ID":"   "}]"#,
            &[],
        );
        fs::write(dir4.queue(), &bytes).unwrap();
        let loaded = load_loaded(&dir4.queue());
        assert_eq!(loaded.file.tasks[0].preset, None, "空白预设ID 视为无预设");
    }

    #[test]
    fn v3_increment_applies_add_update_delete_order_and_bytes() {
        let dir = TestDir::new("increment-apply");
        let p1 = preset_with_note("预设一");
        let p2 = preset_with_note("预设二");
        let h1 = independent_preset_hash(&p1);
        let h2 = independent_preset_hash(&p2);
        let p1_json = serde_json::to_string(&*p1).unwrap();
        let p2_json = serde_json::to_string(&*p2).unwrap();
        let header = format!(r#"{{"序号":1,"任务数":2,"预设数据表":{{"{h1}":{p1_json}}}}}"#);
        let checkpoint = r#"[{"ID":"a","任务名称":"A","状态":"未处理","预设ID":"__H1__"},{"ID":"b","任务名称":"B","状态":"未处理"}]"#
            .replace("__H1__", &h1);
        let inc2 = format!(
            r#"{{"序号":2,"更新":[{{"ID":"c","任务名称":"C","状态":"未处理","预设ID":"{h2}"}}],"预设数据表":{{"{h2}":{p2_json}}},"删除":["b","不存在"]}}"#
        );
        let inc3 = format!(
            r#"{{"序号":3,"更新":[{{"ID":"a","任务名称":"A2","状态":"已完成","预设ID":"{h1}"}}],"预设数据表":{{}},"顺序":["c","a"]}}"#
        );
        let inc4 = r#"{"序号":4,"更新":[],"预设数据表":{},"删除":["a"]}"#;
        let inc5 = format!(
            r#"{{"序号":5,"删除":["c"],"更新":[{{"ID":"c","任务名称":"C2","状态":"已停止","预设ID":"{h2}"}}],"预设数据表":{{}}}}"#
        );
        let inc6 = r#"{"序号":6,"更新":null,"预设数据表":{},"删除":null,"顺序":null}"#;
        let bytes = compose_v3(&header, &checkpoint, &[&inc2, &inc3, inc4, &inc5, inc6]);
        fs::write(dir.queue(), &bytes).unwrap();
        fs::write(dir.backup(), &bytes).unwrap();

        let loaded = load_loaded(&dir.queue());
        assert_eq!(loaded.seq, 6);
        assert!(!loaded.needs_repair);
        assert!(loaded.read_errors.is_empty());
        let text = String::from_utf8(bytes.clone()).unwrap();
        let lines: Vec<&str> = text.strip_suffix('\n').unwrap().split('\n').collect();
        assert_eq!(lines.len(), 2 + 1 + 5);
        let increment_bytes: u64 = lines[3..].iter().map(|line| line.len() as u64 + 1).sum();
        assert_eq!(loaded.increment_bytes, increment_bytes);
        assert_eq!(
            loaded.checkpoint_bytes,
            bytes.len() as u64 - increment_bytes
        );
        assert_eq!(loaded.saved_preset_ids, HashSet::from([h1, h2]));
        assert_eq!(loaded.file.tasks.len(), 1);
        let task = &loaded.file.tasks[0];
        assert_eq!(task.id, TaskId::from_string("c"));
        assert_eq!(task.name, "C2");
        assert_eq!(task.state, TaskState::Stopped);
        assert_eq!(
            task.preset
                .as_deref()
                .map(|preset| preset.preset_note.as_str()),
            Some("预设二")
        );
    }

    #[test]
    fn v3_increment_rejects_invalid_inputs() {
        let cases: [(&str, &str, &str); 12] = [
            (
                "seq-gap",
                r#"{"序号":3,"更新":[],"预设数据表":{}}"#,
                "队列增量序号不连续：期望 2，实际 3",
            ),
            ("missing-table", r#"{"序号":2,"更新":[]}"#, "队列增量无效"),
            (
                "null-table",
                r#"{"序号":2,"更新":[],"预设数据表":null}"#,
                "队列增量无效",
            ),
            (
                "blank-key",
                r#"{"序号":2,"更新":[],"预设数据表":{"":{}}}"#,
                "队列增量包含无效预设项",
            ),
            (
                "null-preset",
                r#"{"序号":2,"更新":[],"预设数据表":{"k":null}}"#,
                "队列增量包含无效预设项",
            ),
            (
                "blank-delete",
                r#"{"序号":2,"更新":[],"预设数据表":{},"删除":[""]}"#,
                "队列增量包含无效删除项",
            ),
            (
                "order-short",
                r#"{"序号":2,"更新":[],"预设数据表":{},"顺序":["a"]}"#,
                "队列增量的任务顺序无效",
            ),
            (
                "order-duplicate",
                r#"{"序号":2,"更新":[],"预设数据表":{},"顺序":["a","a"]}"#,
                "队列增量的任务顺序无效",
            ),
            (
                "order-unknown",
                r#"{"序号":2,"更新":[],"预设数据表":{},"顺序":["a","x"]}"#,
                "队列增量的任务顺序无效",
            ),
            (
                "order-extra",
                r#"{"序号":2,"更新":[],"预设数据表":{},"顺序":["a","b","c"]}"#,
                "队列增量的任务顺序无效",
            ),
            (
                "missing-preset",
                r#"{"序号":2,"更新":[{"ID":"c","预设ID":"缺失"}],"预设数据表":{}}"#,
                "不存在的预设：缺失",
            ),
            (
                "bad-state",
                r#"{"序号":2,"更新":[{"ID":"a","状态":"不存在"}],"预设数据表":{}}"#,
                "队列增量行无效",
            ),
        ];
        let header = header_json(1, 2, "{}");
        let tasks = tasks_array(&[minimal_task_json("a"), minimal_task_json("b")]);
        for (name, increment, needle) in cases {
            let dir = TestDir::new(&format!("inc-bad-{name}"));
            let bytes = compose_v3(&header, &tasks, &[increment]);
            fs::write(dir.queue(), &bytes).unwrap();
            let (message, archive_failed) = load_failed(&dir.queue());
            assert!(!archive_failed, "case {name}");
            assert!(
                message.contains(needle),
                "case {name}：期望包含 {needle:?}，实际：{message}"
            );
            let archives = corrupt_archives(&dir);
            assert_eq!(archives.len(), 1, "case {name}：应归档主文件");
            assert_archive_name(&archives[0]);
        }
    }

    #[test]
    fn v3_checkpoint_rejects_invalid_inputs() {
        let cases: Vec<(&str, Vec<u8>, &str)> = vec![
            ("empty", Vec::new(), "队列文件为空"),
            (
                "marker-only",
                format!("{JOURNAL_FORMAT_LINE}\n").into_bytes(),
                "队列检查点无效",
            ),
            (
                "header-bad-json",
                format!("{JOURNAL_FORMAT_LINE}\n{{bad}}\n").into_bytes(),
                "队列检查点无效",
            ),
            (
                "header-bad-seq",
                compose_v3(&header_json(0, 0, "{}"), "[]", &[]),
                "队列检查点无效",
            ),
            (
                "header-negative-count",
                compose_v3(r#"{"序号":1,"任务数":-1,"预设数据表":{}}"#, "[]", &[]),
                "队列检查点无效",
            ),
            (
                "header-null-table",
                compose_v3(&header_json(1, 0, "null"), "[]", &[]),
                "队列检查点无效",
            ),
            (
                "missing-task-line",
                format!("{JOURNAL_FORMAT_LINE}\n{}\n", header_json(1, 0, "{}")).into_bytes(),
                "队列检查点未写完",
            ),
            (
                "whitespace-task-line",
                format!("{JOURNAL_FORMAT_LINE}\n{}\n   \n", header_json(1, 0, "{}")).into_bytes(),
                "队列检查点未写完",
            ),
            (
                "unterminated-task-line",
                {
                    let mut bytes = format!("{JOURNAL_FORMAT_LINE}\n{}\n", header_json(1, 0, "{}"))
                        .into_bytes();
                    bytes.extend_from_slice(gz_b64_line(b"[]").as_bytes());
                    bytes
                },
                "队列检查点未写完",
            ),
            (
                "bad-base64-task-line",
                format!("{JOURNAL_FORMAT_LINE}\n{}\n!!!\n", header_json(1, 0, "{}")).into_bytes(),
                "队列检查点任务行无效",
            ),
            (
                "bad-gzip-task-line",
                format!(
                    "{JOURNAL_FORMAT_LINE}\n{}\n{}\n",
                    header_json(1, 0, "{}"),
                    b64_encode(b"not gzip")
                )
                .into_bytes(),
                "队列检查点任务行无效",
            ),
            (
                "bad-json-task-line",
                compose_v3(&header_json(1, 0, "{}"), "not-json", &[]),
                "队列检查点任务行无效",
            ),
            (
                "task-count-mismatch",
                compose_v3(
                    &header_json(1, 2, "{}"),
                    &tasks_array(&[minimal_task_json("a")]),
                    &[],
                ),
                "队列检查点任务数不符",
            ),
            (
                "tasks-null",
                compose_v3(&header_json(1, 0, "{}"), "null", &[]),
                "队列检查点任务数不符",
            ),
            (
                "duplicate-id",
                compose_v3(
                    &header_json(1, 2, "{}"),
                    &tasks_array(&[minimal_task_json("a"), minimal_task_json("a")]),
                    &[],
                ),
                "队列检查点包含重复任务 ID",
            ),
            (
                "blank-id",
                compose_v3(
                    &header_json(1, 1, "{}"),
                    r#"[{"ID":"   ","状态":"未处理"}]"#,
                    &[],
                ),
                "队列持久化文件包含无效任务",
            ),
            (
                "null-step",
                compose_v3(
                    &header_json(1, 1, "{}"),
                    r#"[{"ID":"a","状态":"未处理","步骤":[null]}]"#,
                    &[],
                ),
                "队列持久化文件包含无效任务",
            ),
            (
                "missing-preset",
                compose_v3(
                    &header_json(1, 1, "{}"),
                    r#"[{"ID":"a","状态":"未处理","预设ID":"x"}]"#,
                    &[],
                ),
                "不存在的预设：x",
            ),
            (
                "bad-task-state",
                compose_v3(
                    &header_json(1, 1, "{}"),
                    r#"[{"ID":"a","状态":"不存在"}]"#,
                    &[],
                ),
                "队列检查点任务行无效",
            ),
            (
                "bad-step-state",
                compose_v3(
                    &header_json(1, 1, "{}"),
                    r#"[{"ID":"a","状态":"未处理","步骤":[{"状态":"不存在"}]}]"#,
                    &[],
                ),
                "队列检查点任务行无效",
            ),
            (
                "bad-saved-elapsed",
                compose_v3(
                    &header_json(1, 1, "{}"),
                    r#"[{"ID":"a","状态":"未处理","已保存耗时":"坏"}]"#,
                    &[],
                ),
                "队列持久化文件包含无效任务",
            ),
            (
                "bad-start-time",
                compose_v3(
                    &header_json(1, 1, "{}"),
                    r#"[{"ID":"a","状态":"未处理","进程启动时间Utc":"坏"}]"#,
                    &[],
                ),
                "队列持久化文件包含无效任务",
            ),
        ];
        for (name, bytes, needle) in cases {
            let dir = TestDir::new(&format!("cp-bad-{name}"));
            fs::write(dir.queue(), &bytes).unwrap();
            let (message, archive_failed) = load_failed(&dir.queue());
            assert!(!archive_failed, "case {name}");
            assert!(
                message.contains(needle),
                "case {name}：期望包含 {needle:?}，实际：{message}"
            );
            let archives = corrupt_archives(&dir);
            assert_eq!(archives.len(), 1, "case {name}：应归档主文件");
            assert_archive_name(&archives[0]);
        }
    }

    // ---- 读取：尾截断、主备选择、旧格式、归档 ----

    #[test]
    fn v3_truncated_tail_is_ignored_and_checkpoint_tail_is_invalid() {
        let header = header_json(1, 1, "{}");
        let checkpoint = tasks_array(&[minimal_task_json("a")]);
        let inc2 = r#"{"序号":2,"更新":[{"ID":"b","状态":"未处理"}],"预设数据表":{}}"#;
        let inc3 = r#"{"序号":3,"更新":[{"ID":"c","状态":"未处理"}],"预设数据表":{}}"#;

        // 1) 完整 checkpoint + 已完整但无换行的尾增量 → 忽略、标记修复。
        let dir = TestDir::new("tail-uncommitted");
        let mut bytes = compose_v3(&header, &checkpoint, &[inc2, inc3]);
        bytes.pop();
        fs::write(dir.queue(), &bytes).unwrap();
        let loaded = load_loaded(&dir.queue());
        assert_eq!(loaded.seq, 2, "无换行的尾增量不提交");
        assert_eq!(ids(&loaded.file.tasks), vec!["a", "b"]);
        assert!(loaded.needs_repair, "忽略尾行必须标记修复");
        assert_eq!(loaded.checkpoint_bytes, 0);
        assert_eq!(loaded.increment_bytes, 0);
        assert!(loaded.read_errors.is_empty());
        assert!(corrupt_archives(&dir).is_empty());

        // 2) 尾部无换行且内容损坏（非合法 JSON）同样被忽略。
        let dir = TestDir::new("tail-garbage");
        let mut bytes = compose_v3(&header, &checkpoint, &[inc2]);
        bytes.extend_from_slice(b"!!!!");
        fs::write(dir.queue(), &bytes).unwrap();
        let loaded = load_loaded(&dir.queue());
        assert_eq!(ids(&loaded.file.tasks), vec!["a", "b"]);
        assert!(loaded.needs_repair);
        assert_eq!(loaded.seq, 2);
        assert!(corrupt_archives(&dir).is_empty());

        // 3) 已换行（已提交）但损坏的增量行 → 无效归档。
        let dir = TestDir::new("tail-committed-corrupt");
        let mut bytes = compose_v3(&header, &checkpoint, &[inc2]);
        bytes.extend_from_slice(b"!!!!\n");
        fs::write(dir.queue(), &bytes).unwrap();
        let (message, _) = load_failed(&dir.queue());
        assert!(message.contains("队列增量行无效"), "实际：{message}");
        assert_eq!(corrupt_archives(&dir).len(), 1);

        // 4) 中间增量损坏（后接合法增量）→ 无效归档。
        let dir = TestDir::new("tail-middle-corrupt");
        let mut bytes = compose_v3(&header, &checkpoint, &[inc2]);
        bytes.extend_from_slice(b"!!!!\n");
        bytes.extend_from_slice(gz_b64_line(inc3.as_bytes()).as_bytes());
        bytes.push(b'\n');
        fs::write(dir.queue(), &bytes).unwrap();
        let (message, _) = load_failed(&dir.queue());
        assert!(message.contains("队列增量行无效"), "实际：{message}");

        // 5) 检查点任务行缺少尾换行 → 检查点未写完。
        let dir = TestDir::new("tail-checkpoint");
        let mut bytes = compose_v3(&header, &checkpoint, &[]);
        bytes.pop();
        fs::write(dir.queue(), &bytes).unwrap();
        let (message, _) = load_failed(&dir.queue());
        assert!(message.contains("队列检查点未写完"), "实际：{message}");
        let archives = corrupt_archives(&dir);
        assert_eq!(archives.len(), 1);
        assert_archive_name(&archives[0]);
    }

    #[test]
    fn v3_main_backup_selection_and_repair_matrix() {
        // 1) 主备相同且完整：无需修复，不读备份。
        let dir = TestDir::new("matrix-same");
        let bytes = simple_v3(1, &[("a", "A")]);
        fs::write(dir.queue(), &bytes).unwrap();
        fs::write(dir.backup(), &bytes).unwrap();
        let loaded = load_loaded(&dir.queue());
        assert_eq!(loaded.seq, 1);
        assert!(!loaded.needs_repair);
        assert_eq!(loaded.checkpoint_bytes, bytes.len() as u64);
        assert_eq!(loaded.increment_bytes, 0);
        assert_eq!(ids(&loaded.file.tasks), vec!["a"]);
        assert!(loaded.read_errors.is_empty());

        // 2) 主有效、备份缺失：从主恢复并标记修复（下次整表重建备份）。
        let dir = TestDir::new("matrix-no-backup");
        fs::write(dir.queue(), &bytes).unwrap();
        let loaded = load_loaded(&dir.queue());
        assert!(loaded.needs_repair);
        assert_eq!(loaded.checkpoint_bytes, 0);
        assert_eq!(loaded.increment_bytes, 0);
        assert_eq!(ids(&loaded.file.tasks), vec!["a"]);
        assert!(loaded.read_errors.is_empty());
        assert!(corrupt_archives(&dir).is_empty());

        // 3) 主有效、备份为坏 v3（长度不同）：归档坏备份、保留主、标记修复。
        let dir = TestDir::new("matrix-bad-backup");
        fs::write(dir.queue(), &bytes).unwrap();
        let bad_backup = b"3FUI Queue Journal v3\n{bad backup}\n";
        fs::write(dir.backup(), bad_backup).unwrap();
        let loaded = load_loaded(&dir.queue());
        assert!(loaded.needs_repair);
        assert_eq!(ids(&loaded.file.tasks), vec!["a"]);
        assert_eq!(loaded.checkpoint_bytes, 0);
        assert_eq!(loaded.increment_bytes, 0);
        assert_eq!(loaded.read_errors.len(), 1);
        assert!(loaded.read_errors[0].contains("原文件已保留在"));
        let archives = corrupt_archives(&dir);
        assert_eq!(archives.len(), 1);
        assert_archive_name(&archives[0]);
        assert_eq!(fs::read(&archives[0]).unwrap(), bad_backup.to_vec());
        assert!(!dir.backup().exists());
        assert_eq!(fs::read(dir.queue()).unwrap(), bytes);

        // 4) 主有效、备份为随机首行（长度不同）：不归档、标记修复。
        let dir = TestDir::new("matrix-random-backup");
        fs::write(dir.queue(), &bytes).unwrap();
        let random_backup = b"random-bytes";
        fs::write(dir.backup(), random_backup).unwrap();
        let loaded = load_loaded(&dir.queue());
        assert!(loaded.needs_repair);
        assert_eq!(loaded.read_errors.len(), 0);
        assert!(corrupt_archives(&dir).is_empty());
        assert_eq!(fs::read(dir.backup()).unwrap(), random_backup.to_vec());

        // 5) 主有效、备份长度相同（随机内容）：不读备份、无需修复。
        let dir = TestDir::new("matrix-same-len-skip");
        fs::write(dir.queue(), &bytes).unwrap();
        let same_len_backup = vec![b'x'; bytes.len()];
        fs::write(dir.backup(), &same_len_backup).unwrap();
        let loaded = load_loaded(&dir.queue());
        assert!(!loaded.needs_repair);
        assert_eq!(loaded.checkpoint_bytes, bytes.len() as u64);
        assert!(loaded.read_errors.is_empty());
        assert!(corrupt_archives(&dir).is_empty());
        assert_eq!(fs::read(dir.backup()).unwrap(), same_len_backup);

        // 6) 主坏 v3、备份有效：归档主、从备份恢复、标记修复。
        let dir = TestDir::new("matrix-bad-main");
        let bad_main = b"3FUI Queue Journal v3\n{bad main}\n";
        let backup_bytes = simple_v3(2, &[("b", "B")]);
        fs::write(dir.queue(), bad_main).unwrap();
        fs::write(dir.backup(), &backup_bytes).unwrap();
        let loaded = load_loaded(&dir.queue());
        assert!(loaded.needs_repair);
        assert_eq!(loaded.seq, 2);
        assert_eq!(ids(&loaded.file.tasks), vec!["b"]);
        assert_eq!(loaded.checkpoint_bytes, 0);
        assert_eq!(loaded.increment_bytes, 0);
        assert_eq!(loaded.read_errors.len(), 1);
        let archives = corrupt_archives(&dir);
        assert_eq!(archives.len(), 1);
        assert_eq!(fs::read(&archives[0]).unwrap(), bad_main.to_vec());
        assert!(!dir.queue().exists());
        assert_eq!(fs::read(dir.backup()).unwrap(), backup_bytes);

        // 7) 主为旧格式（非 v3）、备份有效 v3：旧主不触碰、从备份恢复。
        let dir = TestDir::new("matrix-old-main");
        let old_main = b"FFMPEGFREEUI-RS Queue Journal v1\n{\"version\":1,\"tasks\":[]}\n";
        let backup_bytes = simple_v3(3, &[("c", "C")]);
        fs::write(dir.queue(), old_main).unwrap();
        fs::write(dir.backup(), &backup_bytes).unwrap();
        let loaded = load_loaded(&dir.queue());
        assert!(loaded.needs_repair);
        assert_eq!(loaded.seq, 3);
        assert_eq!(ids(&loaded.file.tasks), vec!["c"]);
        assert_eq!(fs::read(dir.queue()).unwrap(), old_main.to_vec());
        assert!(corrupt_archives(&dir).is_empty());

        // 8) 主有效、备份序号更大但长度不同：采用备份并标记修复。
        let dir = TestDir::new("matrix-higher-backup");
        let main_bytes = simple_v3(1, &[("a", "A")]);
        let backup_bytes = simple_v3(5, &[("b", "B-longer")]);
        assert_ne!(main_bytes.len(), backup_bytes.len());
        fs::write(dir.queue(), &main_bytes).unwrap();
        fs::write(dir.backup(), &backup_bytes).unwrap();
        let loaded = load_loaded(&dir.queue());
        assert!(loaded.needs_repair);
        assert_eq!(loaded.seq, 5);
        assert_eq!(ids(&loaded.file.tasks), vec!["b"]);
        assert_eq!(loaded.checkpoint_bytes, 0);
        assert_eq!(loaded.increment_bytes, 0);
        assert!(loaded.read_errors.is_empty());
        assert!(corrupt_archives(&dir).is_empty());
        assert_eq!(fs::read(dir.queue()).unwrap(), main_bytes);

        // 9) 主有效、备份序号更大但长度相同：不读备份，保留主、无需修复。
        let dir = TestDir::new("matrix-higher-same-len");
        let main_bytes = compose_v3(
            &header_json(1, 1, "{}"),
            &tasks_array(&[r#"{"ID":"a","任务名称":"same","状态":"未处理"}"#.to_owned()]),
            &[],
        );
        let backup_bytes = compose_v3(
            &header_json(2, 1, "{}"),
            &tasks_array(&[r#"{"ID":"a","任务名称":"same","状态":"未处理"}"#.to_owned()]),
            &[],
        );
        assert_eq!(main_bytes.len(), backup_bytes.len());
        fs::write(dir.queue(), &main_bytes).unwrap();
        fs::write(dir.backup(), &backup_bytes).unwrap();
        let loaded = load_loaded(&dir.queue());
        assert!(!loaded.needs_repair, "主有效且同长度时不读取备份");
        assert_eq!(loaded.seq, 1);
        assert_eq!(ids(&loaded.file.tasks), vec!["a"]);

        // 10) 主尾截断（已提交序号 1，尾增量 2 被忽略）+ 备份有效（序号 3）：采用备份。
        let dir = TestDir::new("matrix-torn-main-backup");
        let header = header_json(1, 1, "{}");
        let checkpoint = tasks_array(&[minimal_task_json("a")]);
        let inc2 = r#"{"序号":2,"更新":[{"ID":"b","状态":"未处理"}],"预设数据表":{}}"#;
        let mut main_bytes = compose_v3(&header, &checkpoint, &[inc2]);
        main_bytes.pop();
        let backup_bytes = simple_v3(3, &[("c", "C")]);
        fs::write(dir.queue(), &main_bytes).unwrap();
        fs::write(dir.backup(), &backup_bytes).unwrap();
        let loaded = load_loaded(&dir.queue());
        assert!(loaded.needs_repair);
        assert_eq!(loaded.seq, 3);
        assert_eq!(ids(&loaded.file.tasks), vec!["c"]);
        assert_eq!(loaded.checkpoint_bytes, 0);
        assert_eq!(loaded.increment_bytes, 0);
        assert!(corrupt_archives(&dir).is_empty());

        // 11) 主尾截断（已提交序号 1，尾增量 2 被忽略）+ 备份有效但序号相同（1）：保留主、标记修复。
        let dir = TestDir::new("matrix-torn-main-same-seq-backup");
        fs::write(dir.queue(), &main_bytes).unwrap();
        let backup_bytes = simple_v3(1, &[("z", "Z-other")]);
        fs::write(dir.backup(), &backup_bytes).unwrap();
        let loaded = load_loaded(&dir.queue());
        assert!(loaded.needs_repair);
        assert_eq!(loaded.seq, 1);
        assert_eq!(ids(&loaded.file.tasks), vec!["a"]);
        assert_eq!(loaded.checkpoint_bytes, 0);
        assert_eq!(loaded.increment_bytes, 0);
        assert!(corrupt_archives(&dir).is_empty());

        // 12) 空检查点（有效）：主有效、备份同内容（写入方应写两份）。
        let dir = TestDir::new("matrix-empty-checkpoint");
        let empty = compose_v3(&header_json(1, 0, "{}"), "[]", &[]);
        fs::write(dir.queue(), &empty).unwrap();
        fs::write(dir.backup(), &empty).unwrap();
        let loaded = load_loaded(&dir.queue());
        assert!(loaded.file.tasks.is_empty());
        assert!(!loaded.needs_repair);
        assert_eq!(loaded.seq, 1);
        assert!(loaded.saved_preset_ids.is_empty());
    }

    #[test]
    fn v3_old_formats_and_pending_cache_are_ignored_and_untouched() {
        let dir = TestDir::new("old-formats");
        fs::create_dir_all(dir.pending_cache().parent().unwrap()).unwrap();
        let pending_root_bytes = b"{\"version\":1,\"tasks\":[]}".to_vec();
        let pending_cache_bytes = "{\"version\":1,\"tasks\":[{\"name\":\"旧\"}]}"
            .as_bytes()
            .to_vec();
        fs::write(dir.pending_root(), &pending_root_bytes).unwrap();
        fs::write(dir.pending_cache(), &pending_cache_bytes).unwrap();

        let old_cases: Vec<Vec<u8>> = vec![
            b"FFMPEGFREEUI-RS Queue Journal v1\n{\"version\":1,\"seq\":1,\"task_count\":0}\n"
                .to_vec(),
            b"{\"version\":1,\"saved_at_utc\":\"\",\"tasks\":[]}\n".to_vec(),
            b"LEGACY Queue Journal v1\n".to_vec(),
            b"3FUI Queue Journal v2\n".to_vec(),
            b"3FUI Queue Journal v3 \n".to_vec(),
            b"random first line\n".to_vec(),
        ];
        for (index, bytes) in old_cases.iter().enumerate() {
            let queue = dir.path.join(format!("case{index}.json"));
            let backup = queue_backup_path(&queue);
            fs::write(&queue, bytes).unwrap();
            fs::write(&backup, bytes).unwrap();
            assert!(
                matches!(load_journal(&queue), JournalLoad::MissingOrUnsupported),
                "旧/不匹配首行必须返回无快照且无错误（case {index}）"
            );
            assert_eq!(fs::read(&queue).unwrap(), *bytes, "旧主文件不得被改写");
            assert_eq!(fs::read(&backup).unwrap(), *bytes, "旧备份不得被改写");
        }
        assert!(corrupt_archives(&dir).is_empty(), "旧格式不得被归档");
        assert_eq!(fs::read(dir.pending_root()).unwrap(), pending_root_bytes);
        assert_eq!(fs::read(dir.pending_cache()).unwrap(), pending_cache_bytes);

        // 主备都不存在 → MissingOrUnsupported。
        assert!(matches!(
            load_journal(&dir.queue()),
            JournalLoad::MissingOrUnsupported
        ));

        // 有效 v3：加载不读写旧 pending（删除由恢复成功后的清理/禁用开关负责）。
        let bytes = simple_v3(1, &[("a", "A")]);
        fs::write(dir.queue(), &bytes).unwrap();
        fs::write(dir.backup(), &bytes).unwrap();
        let loaded = load_loaded(&dir.queue());
        assert_eq!(ids(&loaded.file.tasks), vec!["a"]);
        assert_eq!(fs::read(dir.pending_root()).unwrap(), pending_root_bytes);
        assert_eq!(fs::read(dir.pending_cache()).unwrap(), pending_cache_bytes);

        let [root_path, cache_path] = legacy_pending_cache_paths(&dir.queue());
        assert_eq!(root_path, dir.pending_root());
        assert_eq!(cache_path, dir.pending_cache());
        delete_legacy_pending_caches(&dir.queue()).expect("删除两个历史 pending 位置");
        assert!(!dir.pending_root().exists());
        assert!(!dir.pending_cache().exists());
        assert!(
            dir.queue().exists() && dir.backup().exists(),
            "不得删除队列主备"
        );
        delete_legacy_pending_caches(&dir.queue()).expect("重复删除应视为成功");
    }

    #[test]
    fn v3_archive_naming_both_corrupt_and_archive_failure() {
        let bad_main = b"3FUI Queue Journal v3\n{bad main}\n";
        let bad_backup = b"3FUI Queue Journal v3\n{bad backup}\n";

        let dir = TestDir::new("both-corrupt");
        fs::write(dir.queue(), bad_main).unwrap();
        fs::write(dir.backup(), bad_backup).unwrap();
        let (message, archive_failed) = load_failed(&dir.queue());
        assert!(!archive_failed);
        assert!(message.contains("队列检查点无效"));
        assert_eq!(message.matches("原文件已保留在").count(), 2, "{message}");
        let archives = corrupt_archives(&dir);
        assert_eq!(archives.len(), 2);
        for archive in &archives {
            assert_archive_name(archive);
        }
        let contents: Vec<Vec<u8>> = archives
            .iter()
            .map(|archive| fs::read(archive).expect("读取归档"))
            .collect();
        assert!(contents.contains(&bad_main.to_vec()));
        assert!(contents.contains(&bad_backup.to_vec()));
        assert!(!dir.queue().exists() && !dir.backup().exists());

        let dir = TestDir::new("archive-fail");
        fs::write(dir.queue(), bad_main).unwrap();
        fs::write(dir.backup(), bad_backup).unwrap();
        let guard = PermissionGuard::dir_readonly(&dir.path);
        let (message, archive_failed) = load_failed(&dir.queue());
        assert!(archive_failed, "归档失败必须标记 archive_failed");
        assert!(message.contains("无法归档"), "实际：{message}");
        assert_eq!(message.matches("无法归档").count(), 2, "{message}");
        drop(guard);
        assert_eq!(fs::read(dir.queue()).unwrap(), bad_main.to_vec());
        assert_eq!(fs::read(dir.backup()).unwrap(), bad_backup.to_vec());
        assert!(corrupt_archives(&dir).is_empty());
    }

    #[test]
    fn v3_read_io_error_is_reported_without_archiving() {
        let dir = TestDir::new("io-error");
        let bytes = simple_v3(1, &[("a", "A")]);
        fs::write(dir.queue(), &bytes).unwrap();
        let guard = PermissionGuard::file_unreadable(&dir.queue());
        let (message, archive_failed) = load_failed(&dir.queue());
        assert!(!archive_failed);
        assert!(message.contains("无法读取"), "实际：{message}");
        drop(guard);
        assert_eq!(fs::read(dir.queue()).unwrap(), bytes);
        assert!(corrupt_archives(&dir).is_empty());
    }

    // ---- 任务 wire 映射 / 默认值 / 容错 ----

    #[test]
    fn v3_task_defaults_tolerance_and_field_mapping() {
        let dir = TestDir::new("task-defaults");
        let tasks_json = r#"[
          {"ID":"a","状态":"未处理","未知字段":{"x":1},"FFmpeg功能":"不存在功能"},
          {"ID":"b","状态":10,"FFmpeg功能":3,"预设ID":"   "},
          {"ID":"c","状态":"已完成","FFmpeg功能":"抽流","媒体总时长":"坏","已保存耗时":"00:00:01.5","AviSynthCachePath":null,
           "进度":{"当前阶段":"编码","总时长":"坏值","当前时间":"-00:00:05","百分比":0.5,"进度文本":"50%","效率文本":"1x","输出大小文本":"5 MB","输出大小KB":5,"质量文本":"","比特率文本":"","时间文本":"","未知":1},
           "步骤":[{"显示名称":"仅名称"}]},
          {"ID":"d","状态":"未处理","FFmpeg功能":"","媒体总时长":"12.3","命令行":"ffmpeg -i \"a b.mkv\" out.mp4","AviSynthCachePath":"/tmp/c.avs"},
          {"ID":"e","状态":"未处理","FFmpeg功能":null},
          {"ID":"f","状态":"未处理","FFmpeg功能":9}
        ]"#;
        let bytes = compose_v3(&header_json(1, 6, "{}"), tasks_json, &[]);
        fs::write(dir.queue(), &bytes).unwrap();
        fs::write(dir.backup(), &bytes).unwrap();
        let loaded = load_loaded(&dir.queue());
        assert!(loaded.read_errors.is_empty());
        let tasks = &loaded.file.tasks;
        assert_eq!(tasks.len(), 6);

        let a = &tasks[0];
        assert_eq!(a.id, TaskId::from_string("a"));
        assert_eq!(a.name, "");
        assert_eq!(a.input, PathBuf::new());
        assert_eq!(a.output, PathBuf::new());
        assert!(!a.output_auto_named);
        assert_eq!(a.preset, None);
        assert_eq!(a.command_line, None);
        assert_eq!(a.ffmpeg_feature, FfmpegFeature::PrimaryEncode);
        assert_eq!(a.state, TaskState::Pending);
        assert!(
            a.schedule_after_completion,
            "缺失的完成后自动调度队列默认 true"
        );
        assert!(a.steps.is_empty());
        assert_eq!(a.current_step, -1, "缺失的当前步骤索引默认 -1");
        assert!(!a.allow_auto_start, "缺失的允许自动启动按类型默认 false");
        assert!(!a.manual_stop);
        assert_eq!(a.progress, ProgressSnapshot::default());
        assert_eq!(a.input_size, 0);
        assert_eq!(a.media_duration, None);
        assert_eq!(a.avisynth_cache_path, "");
        assert_eq!(a.vapoursynth_cache_path, "");
        assert_eq!(a.saved_elapsed_ms, 0);
        assert_eq!(a.restored, None);

        let b = &tasks[1];
        assert_eq!(b.state, TaskState::Completed, "状态兼容数值");
        assert_eq!(b.ffmpeg_feature, FfmpegFeature::Concat, "功能兼容数值 3");
        assert_eq!(b.preset, None, "空白预设ID 视为无预设");

        let c = &tasks[2];
        assert_eq!(c.state, TaskState::Completed);
        assert_eq!(c.ffmpeg_feature, FfmpegFeature::Extract);
        assert_eq!(c.media_duration, None, "非法媒体总时长回退 None");
        assert_eq!(c.saved_elapsed_ms, 1500);
        assert_eq!(c.avisynth_cache_path, "", "null 字符串回退空串");
        assert_eq!(c.steps.len(), 1);
        let step = &c.steps[0];
        assert_eq!(step.display_name, "仅名称");
        assert_eq!(step.stage, CommandStage::NormalSingle);
        assert_eq!(step.state, StepState::Pending);
        assert_eq!(step.command_line, "");
        assert_eq!(step.filter_graph, "");
        assert_eq!(step.map_args, "");
        assert_eq!(step.output_filter_args, "");
        assert_eq!(step.note, "");
        assert!(!step.needs_media_duration);
        let progress = &c.progress;
        assert_eq!(progress.stage, "编码");
        assert_eq!(progress.total_seconds, 0.0, "非法总时长按 0");
        assert_eq!(progress.current_seconds, 0.0, "负数当前时间按 0");
        assert_eq!(progress.percent, 0.5);
        assert_eq!(progress.percent_text, "50%");
        assert_eq!(progress.speed_text, "1x");
        assert_eq!(progress.eta_text, "");
        assert_eq!(progress.size_kb, 5);
        assert_eq!(progress.size_text, "5 MB");
        assert_eq!(progress.estimate_text, "");
        assert_eq!(progress.quality, "");
        assert_eq!(progress.bitrate_text, "");
        assert_eq!(progress.speed, 0.0);
        assert_eq!(progress.bitrate, 0.0);
        assert!(!progress.finished);

        let d = &tasks[3];
        assert_eq!(
            d.ffmpeg_feature,
            FfmpegFeature::PrimaryEncode,
            "空功能回退主要编码任务"
        );
        assert_eq!(d.media_duration, Some(12.3));
        assert_eq!(
            d.command_line,
            Some(vec![
                "ffmpeg".to_owned(),
                "-i".to_owned(),
                "a b.mkv".to_owned(),
                "out.mp4".to_owned()
            ])
        );
        assert_eq!(d.avisynth_cache_path, "/tmp/c.avs");

        assert_eq!(
            tasks[4].ffmpeg_feature,
            FfmpegFeature::PrimaryEncode,
            "null 功能回退主要编码任务"
        );
        assert_eq!(
            tasks[5].ffmpeg_feature,
            FfmpegFeature::PrimaryEncode,
            "越界功能值回退主要编码任务"
        );
    }

    #[test]
    fn v3_task_omits_empty_fields_and_non_recoverable_progress() {
        let dir = TestDir::new("omit-empty");
        let writer = JournalWriter::spawn(dir.queue(), WriterSeed::default()).expect("启动 writer");
        let task_json = |snapshot: TaskSnapshot| -> String {
            let (_, finished) = drive_write(
                &writer,
                BeginWrite {
                    repair: true,
                    queue_len: 1,
                    ..Default::default()
                },
                |request| SnapshotResponse::new(request.token, vec![snapshot]),
            );
            expect_written(finished, WriteKind::Checkpoint);
            let text = fs::read_to_string(dir.queue()).expect("读取主文件");
            let lines: Vec<&str> = text.lines().collect();
            let raw = String::from_utf8(gunzip_b64(lines[2])).expect("UTF-8");
            let mut values: Vec<serde_json::Value> = serde_json::from_str(&raw).expect("解析任务");
            assert_eq!(values.len(), 1);
            values.remove(0);
            raw
        };
        let parse = |raw: &str| -> serde_json::Value {
            let values: Vec<serde_json::Value> = serde_json::from_str(raw).expect("解析任务");
            values[0].clone()
        };

        // 1) 运行中 + 默认进度：空串/空步骤/不可恢复进度全部省略。
        let mut snapshot = TaskSnapshot::default();
        snapshot.id = TaskId::from_string("t");
        snapshot.allow_auto_start = false;
        snapshot.state = TaskState::Running;
        let raw = task_json(snapshot);
        let expected = r#"[{"ID":"t","输出文件由自动命名生成":false,"状态":"正在处理","FFmpeg功能":"主要编码任务","完成后自动调度队列":true,"当前步骤索引":-1,"允许自动启动":false,"手动停止":false,"输入文件大小":0,"恢复进程ID":0,"进程启动时间Utc":"0001-01-01T00:00:00","已保存耗时":"00:00:00","恢复输出大小KB":0}]"#;
        assert_eq!(raw, expected, "空值省略与字段顺序应完全一致");
        let value = parse(&raw);
        for key in [
            "任务名称",
            "输入文件",
            "输出文件",
            "预设ID",
            "命令行",
            "步骤",
            "进度",
            "媒体总时长",
            "AviSynthCachePath",
            "VapourSynthCachePath",
        ] {
            assert!(value.get(key).is_none(), "不应写出 {key}：{value}");
        }

        // 2) 非运行中即使有进度也不写进度，恢复进程字段清零。
        let mut snapshot = TaskSnapshot::default();
        snapshot.id = TaskId::from_string("done");
        snapshot.name = "完成".to_owned();
        snapshot.state = TaskState::Completed;
        snapshot.progress.stage = "编码".to_owned();
        snapshot.progress.total_seconds = 60.0;
        snapshot.progress.size_kb = 2048;
        snapshot.restored = Some(RestoredProcess {
            pid: 4321,
            start_ticks: 1,
            boot_id: "b".to_owned(),
            start_time_utc_ms: Some(1234),
            saved_output_kb: 99,
        });
        let value = parse(&task_json(snapshot));
        assert!(value.get("进度").is_none(), "非运行中不得写进度");
        assert_eq!(value["恢复进程ID"], 0);
        assert_eq!(value["进程启动时间Utc"], "0001-01-01T00:00:00");
        assert_eq!(value["恢复输出大小KB"], 0);

        // 3) 运行中但无可恢复进度：进度省略；恢复输出大小在进度为 0 时回退保存值。
        let mut snapshot = TaskSnapshot::default();
        snapshot.id = TaskId::from_string("run-fallback");
        snapshot.state = TaskState::Running;
        snapshot.restored = Some(RestoredProcess {
            pid: 111,
            start_ticks: 5,
            boot_id: "boot".to_owned(),
            start_time_utc_ms: Some(123),
            saved_output_kb: 777,
        });
        let value = parse(&task_json(snapshot));
        assert!(value.get("进度").is_none());
        assert_eq!(value["恢复进程ID"], 111);
        assert_eq!(value["进程启动时间Utc"], "1970-01-01T00:00:00.123Z");
        assert_eq!(value["恢复输出大小KB"], 777);

        // 4) 运行中进度只含阶段：仍视为可恢复进度并写出全部 11 个字段。
        let mut snapshot = TaskSnapshot::default();
        snapshot.id = TaskId::from_string("stage-only");
        snapshot.state = TaskState::Running;
        snapshot.progress.stage = "编码".to_owned();
        let value = parse(&task_json(snapshot));
        let progress = value
            .get("进度")
            .expect("应写出进度")
            .as_object()
            .expect("进度对象");
        let keys: Vec<&str> = progress.keys().map(String::as_str).collect();
        for key in [
            "当前阶段",
            "总时长",
            "当前时间",
            "百分比",
            "进度文本",
            "效率文本",
            "输出大小文本",
            "输出大小KB",
            "质量文本",
            "比特率文本",
            "时间文本",
        ] {
            assert!(keys.contains(&key), "进度缺少字段 {key}：{keys:?}");
        }
        assert_eq!(progress["当前阶段"], "编码");
        assert_eq!(progress["总时长"], "00:00:00");
        assert_eq!(progress["当前时间"], "00:00:00");
        assert_eq!(progress["百分比"], 0.0);
        assert_eq!(progress["输出大小KB"], 0);

        // 5) 暂停中进度（当前大小非 0）：写出进度并用进度大小覆盖恢复输出大小。
        let mut snapshot = TaskSnapshot::default();
        snapshot.id = TaskId::from_string("paused");
        snapshot.state = TaskState::Paused;
        snapshot.progress.stage = "编码".to_owned();
        snapshot.progress.size_kb = 2048;
        snapshot.progress.size_text = "2 MB".to_owned();
        snapshot.progress.estimate_text = "3 MB".to_owned();
        snapshot.restored = Some(RestoredProcess {
            pid: 9,
            start_ticks: 1,
            boot_id: "b".to_owned(),
            start_time_utc_ms: Some(500),
            saved_output_kb: 99,
        });
        let value = parse(&task_json(snapshot));
        assert!(value.get("进度").is_some(), "暂停中应写进度");
        assert_eq!(value["进度"]["输出大小文本"], "2 MB - 3 MB");
        assert_eq!(value["进度"]["输出大小KB"], 2048);
        assert_eq!(value["恢复输出大小KB"], 2048);
        writer.shutdown();
    }

    #[test]
    fn v3_command_line_argv_encoding_roundtrip() {
        let args: Vec<String> = [
            "ffmpeg",
            "-i",
            "a b.mkv",
            "quote\"x",
            "back\\slash",
            "trail\\",
            "sp ace\\",
            "",
            "<占位 符>",
        ]
        .iter()
        .map(|part| (*part).to_owned())
        .collect();
        let text = argv_to_command_line(&args);
        assert_eq!(
            command_line_to_argv(&text).as_deref(),
            Some(args.as_slice()),
            "argv → 命令行 → argv 必须无损往返：{text}"
        );
        assert_eq!(argv_to_command_line(&[]), "");
        assert_eq!(command_line_to_argv(""), None);
        assert_eq!(command_line_to_argv("   "), None);
        assert_eq!(
            command_line_to_argv("ffmpeg -hide_banner -i in.mkv out.mp4"),
            Some(vec![
                "ffmpeg".to_owned(),
                "-hide_banner".to_owned(),
                "-i".to_owned(),
                "in.mkv".to_owned(),
                "out.mp4".to_owned()
            ])
        );

        let dir = TestDir::new("argv-wire");
        let mut with_args = command_snapshot("cmd", "命令", &[]);
        with_args.command_line = Some(args.clone());
        let empty = command_snapshot("empty", "空命令", &[]);
        let writer = JournalWriter::spawn(dir.queue(), WriterSeed::default()).expect("启动 writer");
        let (_, finished) = write_checkpoint(&writer, vec![with_args, empty]);
        expect_written(finished, WriteKind::Checkpoint);
        writer.shutdown();
        let loaded = load_loaded(&dir.queue());
        assert_eq!(
            loaded.file.tasks[0].command_line.as_deref(),
            Some(args.as_slice())
        );
        assert_eq!(
            loaded.file.tasks[1].command_line, None,
            "空命令行写 null/省略"
        );
    }

    // ---- 写入线程协议 / 预设去重 / 阈值 / 失败修复 / 开关 ----

    #[test]
    fn v3_writer_protocol_checkpoint_delta_and_field_omission() {
        let dir = TestDir::new("writer-protocol");
        let preset = preset_with_note("预设");
        let mut a = snapshot_with_id("a", "A");
        a.preset = Some(Arc::clone(&preset));
        let b = command_snapshot("b", "B", &["ffmpeg", "-version"]);
        let writer = JournalWriter::spawn(dir.queue(), WriterSeed::default()).expect("启动 writer");

        let (request, finished) = write_checkpoint(&writer, vec![a.clone(), b.clone()]);
        assert_eq!(request.kind, WriteKind::Checkpoint);
        let (seq, checkpoint_bytes, increment_bytes) =
            expect_written(finished, WriteKind::Checkpoint);
        assert_eq!((seq, increment_bytes), (1, 0));
        assert_eq!(checkpoint_bytes, fs::metadata(dir.queue()).unwrap().len());
        assert_eq!(
            fs::read(dir.queue()).unwrap(),
            fs::read(dir.backup()).unwrap()
        );
        let main_before_delta = fs::read(dir.queue()).unwrap();

        // 增量：新增 C + 更新 A + 删除 B + 顺序；检查 SnapshotRequest 字段。
        let c = snapshot_with_id("c", "C");
        let mut a2 = a.clone();
        a2.name = "A2".to_owned();
        let begin = BeginWrite {
            additions: vec![c.id.clone()],
            pending_ids: vec![a.id.clone()],
            order_changed: true,
            repair: false,
            queue_len: 3,
            refresh_running: false,
        };
        let (request, finished) = drive_write(&writer, begin, |request| {
            SnapshotResponse::with_changes(
                request.token,
                vec![c.clone(), a2.clone()],
                vec![b.id.clone()],
                Some(vec![c.id.clone(), a.id.clone()]),
            )
        });
        assert_eq!(request.kind, WriteKind::Delta);
        assert_eq!(request.additions, vec![c.id.clone()]);
        assert_eq!(request.pending_ids, vec![a.id.clone()]);
        assert!(request.order_changed);
        let (seq, cp, inc) = expect_written(finished, WriteKind::Delta);
        assert_eq!((seq, cp), (2, checkpoint_bytes));
        assert_eq!(
            fs::read(dir.queue()).unwrap(),
            fs::read(dir.backup()).unwrap()
        );
        let text = fs::read_to_string(dir.queue()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4);
        let delta_line = lines[3];
        assert_eq!(inc, delta_line.len() as u64 + 1);
        let raw = String::from_utf8(gunzip_b64(delta_line)).expect("UTF-8");
        assert!(raw.starts_with(r#"{"序号":2,"更新":["#), "{raw}");
        let table_pos = raw.find(r#","预设数据表":"#).expect("预设数据表");
        let delete_pos = raw.find(r#","删除":["#).expect("删除");
        let order_pos = raw.find(r#","顺序":["#).expect("顺序");
        assert!(table_pos < delete_pos && delete_pos < order_pos, "{raw}");

        let loaded = load_loaded(&dir.queue());
        assert_eq!(loaded.seq, 2);
        assert!(!loaded.needs_repair);
        assert_eq!(ids(&loaded.file.tasks), vec!["c", "a"]);
        assert_eq!(loaded.file.tasks[1].name, "A2");
        assert_eq!(loaded.increment_bytes, inc);
        assert_eq!(loaded.checkpoint_bytes, checkpoint_bytes);
        assert_eq!(
            loaded.file.tasks[1]
                .preset
                .as_deref()
                .map(|p| p.preset_note.as_str()),
            Some("预设")
        );
        assert_eq!(
            fs::read(dir.queue()).unwrap()[..main_before_delta.len()],
            main_before_delta,
            "增量必须只追加，不改写已有前缀"
        );

        // 增量：仅更新 A（无删除/无顺序）；空数组省略规则。
        let mut a3 = a2.clone();
        a3.name = "A3".to_owned();
        let (request, finished) = drive_write(
            &writer,
            BeginWrite {
                additions: Vec::new(),
                pending_ids: vec![a.id.clone()],
                order_changed: false,
                repair: false,
                queue_len: 2,
                refresh_running: false,
            },
            |request| SnapshotResponse::new(request.token, vec![a3.clone()]),
        );
        assert_eq!(request.kind, WriteKind::Delta);
        assert!(request.additions.is_empty());
        assert!(!request.order_changed);
        let (seq, cp, inc_cumulative) = expect_written(finished, WriteKind::Delta);
        assert_eq!((seq, cp), (3, checkpoint_bytes));
        let text = fs::read_to_string(dir.queue()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let delta_line = lines[4];
        let delta3_len = delta_line.len() as u64 + 1;
        assert_eq!(inc_cumulative, inc + delta3_len);
        let raw = String::from_utf8(gunzip_b64(delta_line)).expect("UTF-8");
        assert!(raw.starts_with(r#"{"序号":3,"更新":["#), "{raw}");
        assert!(!raw.contains("\"删除\""), "空删除必须省略：{raw}");
        assert!(!raw.contains("\"顺序\""), "无顺序变化必须省略：{raw}");

        // 增量：仅删除 C；更新为空数组仍需写出。
        let (request, finished) = drive_write(
            &writer,
            BeginWrite {
                additions: Vec::new(),
                pending_ids: vec![c.id.clone()],
                order_changed: false,
                repair: false,
                queue_len: 1,
                refresh_running: false,
            },
            |request| {
                SnapshotResponse::with_changes(request.token, Vec::new(), vec![c.id.clone()], None)
            },
        );
        assert_eq!(request.kind, WriteKind::Delta);
        let (seq, _, _) = expect_written(finished, WriteKind::Delta);
        assert_eq!(seq, 4);
        let text = fs::read_to_string(dir.queue()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 6);
        let raw = String::from_utf8(gunzip_b64(lines[5])).expect("UTF-8");
        assert_eq!(
            raw, r#"{"序号":4,"更新":[],"预设数据表":{},"删除":["c"]}"#,
            "删除/空更新序列化规则"
        );
        writer.shutdown();
        let loaded = load_loaded(&dir.queue());
        assert_eq!(loaded.seq, 4);
        assert_eq!(ids(&loaded.file.tasks), vec!["a"]);
        assert_eq!(loaded.file.tasks[0].name, "A3");
        assert_eq!(
            loaded.saved_preset_ids.len(),
            2,
            "删除任务后预设表项仍保留到下次检查点"
        );
        assert_eq!(
            dir.entries(),
            vec![
                "QueueTasks.json".to_owned(),
                "QueueTasks.json.bak".to_owned()
            ],
            "不得写旧 pending 或残留 tmp"
        );
    }

    #[test]
    fn v3_writer_preset_dedup_and_saved_set_lifecycle() {
        let dir = TestDir::new("preset-lifecycle");
        let p1 = preset_with_note("P1");
        let p1b = preset_with_note("P1");
        let p2 = preset_with_note("P2");
        let h1 = independent_preset_hash(&p1);
        let h2 = independent_preset_hash(&p2);
        let mut t1 = snapshot_with_id("t1", "一");
        t1.preset = Some(Arc::clone(&p1));
        let mut t2 = snapshot_with_id("t2", "二");
        t2.preset = Some(Arc::clone(&p1));
        let mut t3 = snapshot_with_id("t3", "三");
        t3.preset = Some(p1b);
        let writer = JournalWriter::spawn(dir.queue(), WriterSeed::default()).expect("启动 writer");

        let (_, finished) = write_checkpoint(&writer, vec![t1.clone(), t2.clone(), t3.clone()]);
        expect_written(finished, WriteKind::Checkpoint);
        let loaded = load_loaded(&dir.queue());
        assert_eq!(loaded.saved_preset_ids, HashSet::from([h1.clone()]));
        let arcs: Vec<&Arc<PresetV6>> = loaded
            .file
            .tasks
            .iter()
            .map(|task| task.preset.as_ref().expect("预设"))
            .collect();
        assert!(Arc::ptr_eq(arcs[0], arcs[1]) && Arc::ptr_eq(arcs[0], arcs[2]));

        // 增量：t1 切换到新预设 P2 → 只写新预设。
        let mut t1_p2 = t1.clone();
        t1_p2.preset = Some(Arc::clone(&p2));
        let (request, finished) = drive_write(
            &writer,
            BeginWrite {
                pending_ids: vec![t1.id.clone()],
                queue_len: 3,
                ..Default::default()
            },
            |request| SnapshotResponse::new(request.token, vec![t1_p2.clone()]),
        );
        assert_eq!(request.kind, WriteKind::Delta);
        expect_written(finished, WriteKind::Delta);
        let text = fs::read_to_string(dir.queue()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let delta: serde_json::Value =
            serde_json::from_slice(&gunzip_b64(lines[3])).expect("解析增量");
        let table = delta["预设数据表"].as_object().expect("增量预设表");
        assert_eq!(table.len(), 1);
        assert!(table.contains_key(&h2));
        assert_eq!(delta["更新"][0]["预设ID"].as_str(), Some(h2.as_str()));
        let loaded = load_loaded(&dir.queue());
        assert_eq!(
            loaded.saved_preset_ids,
            HashSet::from([h1.clone(), h2.clone()])
        );
        assert_eq!(
            loaded.file.tasks[0]
                .preset
                .as_deref()
                .map(|p| p.preset_note.as_str()),
            Some("P2")
        );

        // 增量：t1 切回已保存的 P1 → 预设表为空，不再写预设内容。
        let (_, finished) = drive_write(
            &writer,
            BeginWrite {
                pending_ids: vec![t1.id.clone()],
                queue_len: 3,
                ..Default::default()
            },
            |request| SnapshotResponse::new(request.token, vec![t1.clone()]),
        );
        expect_written(finished, WriteKind::Delta);
        let text = fs::read_to_string(dir.queue()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let raw = String::from_utf8(gunzip_b64(lines[4])).expect("UTF-8");
        assert!(
            raw.contains(r#""预设数据表":{}"#),
            "已保存预设不得重写：{raw}"
        );
        let loaded = load_loaded(&dir.queue());
        assert_eq!(
            loaded.file.tasks[0]
                .preset
                .as_deref()
                .map(|p| p.preset_note.as_str()),
            Some("P1")
        );
        assert_eq!(
            loaded.saved_preset_ids,
            HashSet::from([h1.clone(), h2.clone()])
        );

        // 增量：删除 t3 → 预设仍保留在已保存集合，直到检查点重建。
        let (_, finished) = drive_write(
            &writer,
            BeginWrite {
                pending_ids: vec![t3.id.clone()],
                queue_len: 2,
                ..Default::default()
            },
            |request| {
                SnapshotResponse::with_changes(request.token, Vec::new(), vec![t3.id.clone()], None)
            },
        );
        expect_written(finished, WriteKind::Delta);
        let loaded = load_loaded(&dir.queue());
        assert_eq!(ids(&loaded.file.tasks), vec!["t1", "t2"]);
        assert_eq!(
            loaded.saved_preset_ids,
            HashSet::from([h1.clone(), h2.clone()]),
            "删除任务不删除预设表项，h2 仍视为已保存直到检查点"
        );

        // 强制检查点：只写当前任务引用的预设，旧未引用预设被丢弃。
        let (request, finished) = force_checkpoint(&writer, vec![t1.clone(), t2.clone()]);
        assert_eq!(request.kind, WriteKind::Checkpoint);
        let (seq, _, _) = expect_written(finished, WriteKind::Checkpoint);
        assert_eq!(seq, 5);
        let text = fs::read_to_string(dir.queue()).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        let header: serde_json::Value = serde_json::from_str(lines[1]).expect("检查点头");
        let table = header["预设数据表"].as_object().expect("预设表");
        assert_eq!(table.len(), 1);
        assert!(table.contains_key(&h1));
        writer.shutdown();
        let loaded = load_loaded(&dir.queue());
        assert_eq!(loaded.saved_preset_ids, HashSet::from([h1]));
        assert_eq!(loaded.seq, 5);
        assert!(!loaded.needs_repair);
        assert_eq!(loaded.checkpoint_bytes, text.len() as u64);
        assert_eq!(loaded.increment_bytes, 0);
    }

    #[test]
    fn v3_writer_compaction_decision_and_thresholds() {
        assert_eq!(decide_write_kind(false, false, 100, 0, 1), WriteKind::Delta);
        assert_eq!(
            decide_write_kind(false, false, 100, JOURNAL_COMPACT_MIN_BYTES, 1),
            WriteKind::Checkpoint
        );
        assert_eq!(
            decide_write_kind(false, false, 5 * 1024 * 1024, JOURNAL_COMPACT_MIN_BYTES, 1),
            WriteKind::Delta
        );
        assert_eq!(
            decide_write_kind(false, false, 5 * 1024 * 1024, 5 * 1024 * 1024, 1),
            WriteKind::Checkpoint
        );
        assert_eq!(
            decide_write_kind(true, false, 100, 0, 1),
            WriteKind::Checkpoint
        );
        assert_eq!(
            decide_write_kind(false, true, 100, 0, 1),
            WriteKind::Checkpoint
        );
        assert_eq!(
            decide_write_kind(false, false, 0, 0, 1),
            WriteKind::Checkpoint
        );
        assert_eq!(
            decide_write_kind(false, false, 100, 0, 0),
            WriteKind::Checkpoint
        );

        // 集成：种子状态决定发起 Delta 还是 Checkpoint（只检查 SnapshotRequest 类型后关闭）。
        let dir = TestDir::new("decision");
        let path = dir.queue();
        let request_kind = |seed: WriterSeed, begin: BeginWrite| -> WriteKind {
            let writer = JournalWriter::spawn(&path, seed).expect("启动 writer");
            writer.begin_write(begin);
            let kind = match next_event(&writer) {
                JournalWriterEvent::SnapshotRequest(request) => request.kind,
                other => panic!("期望 SnapshotRequest，得到 {other:?}"),
            };
            writer.shutdown();
            kind
        };
        assert_eq!(
            request_kind(
                WriterSeed {
                    seq: 7,
                    checkpoint_bytes: 100,
                    increment_bytes: 0,
                    ..Default::default()
                },
                BeginWrite {
                    queue_len: 1,
                    ..Default::default()
                },
            ),
            WriteKind::Delta
        );
        assert_eq!(
            request_kind(
                WriterSeed {
                    seq: 7,
                    checkpoint_bytes: 100,
                    increment_bytes: 0,
                    needs_repair: true,
                    ..Default::default()
                },
                BeginWrite {
                    queue_len: 1,
                    ..Default::default()
                },
            ),
            WriteKind::Checkpoint
        );
        assert_eq!(
            request_kind(
                WriterSeed {
                    seq: 7,
                    checkpoint_bytes: 100,
                    increment_bytes: JOURNAL_COMPACT_MIN_BYTES,
                    ..Default::default()
                },
                BeginWrite {
                    queue_len: 1,
                    ..Default::default()
                },
            ),
            WriteKind::Checkpoint
        );
        assert_eq!(
            request_kind(
                WriterSeed {
                    seq: 7,
                    checkpoint_bytes: 5 * 1024 * 1024,
                    increment_bytes: JOURNAL_COMPACT_MIN_BYTES,
                    ..Default::default()
                },
                BeginWrite {
                    queue_len: 1,
                    ..Default::default()
                },
            ),
            WriteKind::Delta
        );
    }

    #[test]
    fn v3_writer_failure_marks_repair_and_retries_with_checkpoint() {
        // 1) 首次检查点写入完整失败（目录只读）：错误携带 5s 重试；下次内部修复强制检查点且序号前进。
        let dir = TestDir::new("fail-full");
        let writer = JournalWriter::spawn(dir.queue(), WriterSeed::default()).expect("启动 writer");
        let a = snapshot_with_id("a", "A");
        let guard = PermissionGuard::dir_readonly(&dir.path);
        let (_, finished) = write_checkpoint(&writer, vec![a.clone()]);
        let failure = expect_failure(finished);
        assert_eq!(failure.retry_after, Duration::from_secs(5));
        assert!(!failure.message.is_empty());
        assert!(!dir.queue().exists() && !dir.backup().exists());
        assert!(corrupt_archives(&dir).is_empty());
        drop(guard);
        let (request, finished) = write_checkpoint(&writer, vec![a.clone()]);
        assert_eq!(
            request.kind,
            WriteKind::Checkpoint,
            "失败后必须整表重建检查点"
        );
        let (seq, checkpoint_bytes, increment_bytes) =
            expect_written(finished, WriteKind::Checkpoint);
        assert_eq!((seq, increment_bytes), (2, 0), "失败也消耗写入序号");
        assert_eq!(checkpoint_bytes, fs::metadata(dir.queue()).unwrap().len());
        let b = snapshot_with_id("b", "B");
        let (request, finished) = drive_write(
            &writer,
            BeginWrite {
                additions: vec![b.id.clone()],
                queue_len: 2,
                ..Default::default()
            },
            |request| SnapshotResponse::new(request.token, vec![b.clone()]),
        );
        assert_eq!(request.kind, WriteKind::Delta);
        let (seq, _, _) = expect_written(finished, WriteKind::Delta);
        assert_eq!(seq, 3);
        writer.shutdown();
        let loaded = load_loaded(&dir.queue());
        assert_eq!(loaded.seq, 3);
        assert_eq!(ids(&loaded.file.tasks), vec!["a", "b"]);
        assert!(!loaded.needs_repair);

        // 2) 部分失败：备份缺失时追加增量失败（主已追加）→ 内部修复，下次检查点重建两份。
        let dir = TestDir::new("fail-partial");
        let writer = JournalWriter::spawn(dir.queue(), WriterSeed::default()).expect("启动 writer");
        let a = snapshot_with_id("a", "A");
        let (_, finished) = write_checkpoint(&writer, vec![a.clone()]);
        expect_written(finished, WriteKind::Checkpoint);
        fs::remove_file(dir.backup()).expect("移除备份以制造部分失败");
        let b = snapshot_with_id("b", "B");
        let (request, finished) = drive_write(
            &writer,
            BeginWrite {
                additions: vec![b.id.clone()],
                queue_len: 2,
                ..Default::default()
            },
            |request| SnapshotResponse::new(request.token, vec![b.clone()]),
        );
        assert_eq!(request.kind, WriteKind::Delta);
        let failure = expect_failure(finished);
        assert_eq!(failure.retry_after, Duration::from_secs(5));
        assert!(dir.queue().exists(), "主文件已追加");
        assert!(!dir.backup().exists(), "备份写入失败");
        let (request, finished) = drive_write(
            &writer,
            BeginWrite {
                queue_len: 2,
                ..Default::default()
            },
            |request| SnapshotResponse::new(request.token, vec![a.clone(), b.clone()]),
        );
        assert_eq!(
            request.kind,
            WriteKind::Checkpoint,
            "部分失败后必须整表重建"
        );
        let (seq, _, increment_bytes) = expect_written(finished, WriteKind::Checkpoint);
        assert_eq!((seq, increment_bytes), (3, 0));
        writer.shutdown();
        let loaded = load_loaded(&dir.queue());
        assert_eq!(loaded.seq, 3);
        assert_eq!(ids(&loaded.file.tasks), vec!["a", "b"]);
        assert!(!loaded.needs_repair);
        assert_eq!(
            fs::read(dir.queue()).unwrap(),
            fs::read(dir.backup()).unwrap()
        );
    }

    #[test]
    fn v3_writer_disable_enable_and_legacy_cache_deletion() {
        let dir = TestDir::new("disable-enable");
        fs::write(dir.pending_root(), b"pending root").unwrap();
        fs::create_dir_all(dir.pending_cache().parent().unwrap()).unwrap();
        fs::write(dir.pending_cache(), b"pending cache").unwrap();
        let writer = JournalWriter::spawn(dir.queue(), WriterSeed::default()).expect("启动 writer");
        let a = snapshot_with_id("a", "A");
        let (_, finished) = write_checkpoint(&writer, vec![a.clone()]);
        expect_written(finished, WriteKind::Checkpoint);
        assert!(
            dir.pending_root().exists() && dir.pending_cache().exists(),
            "正常保存不得写/删旧 pending 缓存"
        );

        let disable_token = writer.disable();
        let (token, result) = match next_event(&writer) {
            JournalWriterEvent::Disabled { token, result } => (token, result),
            other => panic!("期望 Disabled，得到 {other:?}"),
        };
        assert_eq!(token, disable_token);
        assert_eq!(result, Ok(()));
        assert!(!dir.queue().exists() && !dir.backup().exists());
        assert!(
            !dir.pending_root().exists() && !dir.pending_cache().exists(),
            "禁用开关必须删除两个历史 pending 位置"
        );

        // 禁用期间跳过写入。
        writer.begin_write(BeginWrite {
            queue_len: 1,
            ..Default::default()
        });
        let finished = match next_event(&writer) {
            JournalWriterEvent::WriteFinished(finished) => finished,
            other => panic!("期望 WriteFinished，得到 {other:?}"),
        };
        assert_eq!(summary_skipped(finished), WriteSummary::SkippedDisabled);
        assert!(!dir.queue().exists() && !dir.backup().exists());

        // 重新启用 → 从当前队列重建检查点（序号只增不减，不重置为 1）。
        let enable_token = writer.enable();
        let token = match next_event(&writer) {
            JournalWriterEvent::Enabled { token } => token,
            other => panic!("期望 Enabled，得到 {other:?}"),
        };
        assert_eq!(token, enable_token);
        assert_ne!(enable_token, disable_token);
        let (request, finished) = write_checkpoint(&writer, vec![a.clone()]);
        assert_eq!(request.kind, WriteKind::Checkpoint);
        let (seq, _, increment_bytes) = expect_written(finished, WriteKind::Checkpoint);
        assert_eq!(
            (seq, increment_bytes),
            (2, 0),
            "重新启用保留序号（1 → 下一次 2），避免旧副本按更大序号被选中"
        );
        assert!(dir.queue().exists() && dir.backup().exists());
        assert!(
            !dir.pending_root().exists() && !dir.pending_cache().exists(),
            "启用后不写旧 pending 缓存"
        );

        // 仅启用写一批后删除失败：返回错误（文件保留），再次禁用可成功。
        fs::create_dir_all(dir.pending_cache().parent().unwrap()).unwrap();
        fs::write(dir.pending_cache(), b"pending cache").unwrap();
        let guard = PermissionGuard::dir_readonly(&dir.path);
        let token = writer.disable();
        let (got_token, result) = match next_event(&writer) {
            JournalWriterEvent::Disabled { token, result } => (token, result),
            other => panic!("期望 Disabled，得到 {other:?}"),
        };
        assert_eq!(got_token, token);
        assert!(result.is_err(), "删除失败必须返回错误：{result:?}");
        drop(guard);
        let token = writer.disable();
        let (got_token, result) = match next_event(&writer) {
            JournalWriterEvent::Disabled { token, result } => (token, result),
            other => panic!("期望 Disabled，得到 {other:?}"),
        };
        assert_eq!(got_token, token);
        assert_eq!(result, Ok(()));
        assert!(!dir.queue().exists() && !dir.backup().exists());
        assert!(!dir.pending_cache().exists());
        writer.shutdown();
    }

    #[test]
    fn v3_accepts_utf8_bom_crlf_and_multi_member_gzip_header() {
        let dir = TestDir::new("bom-crlf-multigz");
        let header = header_json(1, 1, "{}");
        let tasks_json = tasks_array(&[minimal_task_json("a")]);
        let raw = tasks_json.as_bytes();
        let split = raw.len() / 2;
        let mut first = gzip_bytes(&raw[..split]);
        // 任意 gzip header（OS 字节改为 3）：解码器不得依赖特定 OS 字节。
        first[9] = 0x03;
        let second = gzip_bytes(&raw[split..]);
        let mut compressed = first;
        compressed.extend_from_slice(&second);
        let task_line = b64_encode(&compressed);

        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(JOURNAL_FORMAT_LINE.as_bytes());
        bytes.extend_from_slice(b"\r\n");
        bytes.extend_from_slice(header.as_bytes());
        bytes.extend_from_slice(b"\r\n");
        bytes.extend_from_slice(task_line.as_bytes());
        bytes.extend_from_slice(b"\r\n");
        fs::write(dir.queue(), &bytes).unwrap();
        fs::write(dir.backup(), &bytes).unwrap();
        let loaded = load_loaded(&dir.queue());
        assert_eq!(ids(&loaded.file.tasks), vec!["a"]);
        assert_eq!(loaded.seq, 1);
        assert!(!loaded.needs_repair);
        assert!(loaded.read_errors.is_empty());
    }

    #[test]
    fn v3_writer_seed_from_loaded_preserves_state() {
        let dir = TestDir::new("writer-seed");
        let header = header_json(1, 1, "{}");
        let checkpoint = tasks_array(&[minimal_task_json("a")]);
        let inc2 = r#"{"序号":2,"更新":[{"ID":"b","状态":"未处理"}],"预设数据表":{}}"#;
        let bytes = compose_v3(&header, &checkpoint, &[inc2]);
        fs::write(dir.queue(), &bytes).unwrap();
        fs::write(dir.backup(), &bytes).unwrap();
        let loaded = load_loaded(&dir.queue());
        let seed = WriterSeed::from_loaded(&loaded);
        assert_eq!(seed.seq, loaded.seq);
        assert_eq!(seed.checkpoint_bytes, loaded.checkpoint_bytes);
        assert_eq!(seed.increment_bytes, loaded.increment_bytes);
        assert_eq!(seed.saved_preset_ids, loaded.saved_preset_ids);
        assert_eq!(seed.needs_repair, loaded.needs_repair);
        assert!(seed.enabled, "加载后的 writer 默认启用自恢复");
        assert!(seed.increment_bytes > 0);
        let default = WriterSeed::default();
        assert_eq!(default.seq, 0);
        assert_eq!(default.checkpoint_bytes, 0);
        assert!(default.enabled);
    }
}
