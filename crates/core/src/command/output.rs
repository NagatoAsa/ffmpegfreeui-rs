//! 输出路径计算与 13 种自动命名策略（Task 9）。
//!
//! 复刻 3FUI v6.2.42 `编码队列_v6.vb` 的 `计算输出位置_v6` / `生成输出文件名` /
//! `应用非冲突检测命名选项` / `应用存在检测命名选项` / `获取递增输出路径` /
//! `获取补零结尾序号输出路径` / `清理文件名` 以及 `Module1.vb` 的 `随机字符串生成`。
//!
//! 接口（见 `.superpowers/sdd/freefui-v1/interfaces.md`）：
//! - [`compute_output_path`]：`PresetV6 + 输入路径 + 已保留路径集合 + 当前时间 → 输出路径`；
//! - [`AutoNamingMode`]：13 种自动命名策略（0..12，与 3FUI 枚举一一对应）；
//! - [`format_timestamp_3fui`]：`_yyyy.MM.dd-HH.mm.ss` 本地时间戳；
//! - [`random_suffix`]：无第三方依赖的随机后缀。
//!
//! TODO(naming)：`quote_windows`/占位符在 Task 8 的 `command::naming` 中提供；本模块
//! 自包含路径工具（不跨模块依赖，避免与 core-model-dev 的文件冲突）。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::LazyLock;
use std::time::{SystemTime, UNIX_EPOCH};

use regex::Regex;

use crate::preset::{AutoNamingOption, OutputFileParamUsage, PresetV6};

/// 13 种自动命名策略（0..12，与 3FUI `自动命名选项` 枚举一一对应）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AutoNamingMode {
    /// 不使用自动命名（0）。
    Disabled,
    /// 附加_递增时间戳（1）。
    AppendIncrementTimestamp,
    /// 附加_递增数字（2）。
    AppendIncrementNumber,
    /// 附加_兼容后缀（3）。
    AppendCompat,
    /// 常规压片_附加编码器和质量参数（4）。
    CommonEncodeAppendEncoderAndQuality,
    /// 附加_随机8位数字（5）。
    AppendRandom8Digits,
    /// 附加_随机8位字母（6）。
    AppendRandom8Letters,
    /// 附加_随机8位数字和字母组合（7）。
    AppendRandom8Alnum,
    /// 附加_随机16位数字（8）。
    AppendRandom16Digits,
    /// 附加_随机16位字母（9）。
    AppendRandom16Letters,
    /// 附加_随机16位数字和字母组合（10）。
    AppendRandom16Alnum,
    /// 附加_2位结尾序号（11）。
    Append2DigitSequence,
    /// 附加_3位结尾序号（12）。
    Append3DigitSequence,
}

impl AutoNamingMode {
    /// 3FUI 枚举数值。
    pub fn as_i32(self) -> i32 {
        match self {
            Self::Disabled => 0,
            Self::AppendIncrementTimestamp => 1,
            Self::AppendIncrementNumber => 2,
            Self::AppendCompat => 3,
            Self::CommonEncodeAppendEncoderAndQuality => 4,
            Self::AppendRandom8Digits => 5,
            Self::AppendRandom8Letters => 6,
            Self::AppendRandom8Alnum => 7,
            Self::AppendRandom16Digits => 8,
            Self::AppendRandom16Letters => 9,
            Self::AppendRandom16Alnum => 10,
            Self::Append2DigitSequence => 11,
            Self::Append3DigitSequence => 12,
        }
    }

    /// 从 3FUI 枚举数值构造（未知值按「不使用自动命名」处理）。
    pub fn from_i32(value: i32) -> Self {
        match value {
            1 => Self::AppendIncrementTimestamp,
            2 => Self::AppendIncrementNumber,
            3 => Self::AppendCompat,
            4 => Self::CommonEncodeAppendEncoderAndQuality,
            5 => Self::AppendRandom8Digits,
            6 => Self::AppendRandom8Letters,
            7 => Self::AppendRandom8Alnum,
            8 => Self::AppendRandom16Digits,
            9 => Self::AppendRandom16Letters,
            10 => Self::AppendRandom16Alnum,
            11 => Self::Append2DigitSequence,
            12 => Self::Append3DigitSequence,
            _ => Self::Disabled,
        }
    }

    /// 从预设枚举映射（未知值按「不使用自动命名」处理）。
    pub fn from_option(option: AutoNamingOption) -> Self {
        Self::from_i32(option.as_i32())
    }
}

/// 时间戳结尾正则（3FUI `自动命名时间戳结尾正则`）：`_yyyy.MM.dd-HH.mm.ss`。
static TIMESTAMP_SUFFIX_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"_\d{4}\.\d{2}\.\d{2}-\d{2}\.\d{2}\.\d{2}$").expect("时间戳正则合法")
});

/// 结尾数字正则（补零序号策略用来续号）。
static TRAILING_DIGITS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\d+$").expect("尾数正则合法"));

/// 递增数字正则（`~N` 冲突后缀）。
static TILDE_SUFFIX_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"~\d+$").expect("递增序号正则合法"));

/// 随机后缀种子（`SystemTime` 不可用时退化为纯计数器）。
static RANDOM_STATE: AtomicU64 = AtomicU64::new(0x9E37_79B9_7F4A_7C15);

/// 生成「随机」后缀：只用 `std::time` + 原子计数器，不引入 rand 依赖。
///
/// 字符集按 3FUI `随机字符串生成` 顺序拼接：数字 → 大写字母 → 小写字母。
/// 长度 0 或字符集为空返回空串。
pub fn random_suffix(len: usize, digits: bool, upper: bool, lower: bool) -> String {
    let mut charset = String::new();
    if digits {
        charset.push_str("0123456789");
    }
    if upper {
        charset.push_str("ABCDEFGHIJKLMNOPQRSTUVWXYZ");
    }
    if lower {
        charset.push_str("abcdefghijklmnopqrstuvwxyz");
    }
    if len == 0 || charset.is_empty() {
        return String::new();
    }
    let chars: Vec<char> = charset.chars().collect();
    let mut state = next_random_state();
    let mut result = String::with_capacity(len);
    for _ in 0..len {
        state = xorshift64(state);
        result.push(chars[(state % chars.len() as u64) as usize]);
    }
    result
}

/// 取下一个随机状态：`SystemTime` 纳秒与原子计数器混合，避免同一纳秒内重复。
fn next_random_state() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let counter = RANDOM_STATE.fetch_add(0x9E37_79B9_7F4A_7C15, Ordering::Relaxed);
    nanos ^ counter
}

/// xorshift64 伪随机推进。
fn xorshift64(mut state: u64) -> u64 {
    if state == 0 {
        state = 0x9E37_79B9_7F4A_7C15;
    }
    state ^= state << 13;
    state ^= state >> 7;
    state ^= state << 17;
    state
}

/// 3FUI `_yyyy.MM.dd-HH.mm.ss` 本地时间戳（输出文件名使用）。
pub fn format_timestamp_3fui(now: SystemTime) -> String {
    format!(
        "_{}",
        format_local_datetime(now, local_utc_offset_seconds(now))
    )
}

/// 指定 UTC 偏移（秒）时的 3FUI 时间戳，便于测试与日志显示。
pub fn format_timestamp_3fui_at_offset(now: SystemTime, offset_seconds: i32) -> String {
    format!("_{}", format_local_datetime(now, offset_seconds))
}

/// 探测本机 UTC 偏移（秒）：优先 `TZ` 环境变量，其次 `/etc/localtime`，失败按 0（UTC）。
///
/// 说明：core 不引入 chrono 等日期库，这里直接解析 TZif（v1/v2+）文件取当前时刻偏移；
/// 仅支持 IANA 时区文件的固定/夏令时偏移，无法解析的 `TZ` 形式回退 `localtime`/UTC。
pub fn local_utc_offset_seconds(now: SystemTime) -> i32 {
    let seconds = unix_seconds(now);
    if let Ok(tz) = std::env::var("TZ") {
        let tz = tz.trim();
        if !tz.is_empty() {
            if let Some(offset) = offset_from_tz_value(tz, seconds) {
                return offset;
            }
        }
    }
    if let Ok(bytes) = std::fs::read("/etc/localtime") {
        if let Some(offset) = offset_from_tzif(&bytes, seconds) {
            return offset;
        }
    }
    0
}

/// 当前机器名（复刻 VB `Environment.MachineName`；容器/精简环境可能为空）。
///
/// 优先 `HOSTNAME` 环境变量，其次 `/proc/sys/kernel/hostname`，最后 `/etc/hostname`。
pub fn current_machine_name() -> String {
    if let Ok(name) = std::env::var("HOSTNAME") {
        let name = name.trim();
        if !name.is_empty() {
            return name.to_owned();
        }
    }
    for path in ["/proc/sys/kernel/hostname", "/etc/hostname"] {
        if let Ok(raw) = std::fs::read_to_string(path) {
            let name = raw.trim();
            if !name.is_empty() {
                return name.to_owned();
            }
        }
    }
    String::new()
}

/// 计算输出文件路径（3FUI `计算输出位置_v6`）。
///
/// - 输出文件参数使用方法不是「正常使用」（不附加/声明丢弃/未知）或输出容器为空时
///   **静默返回空路径**（3FUI `编码队列_v6.vb:772-783`，无错误、无日志）；
/// - 输出目录：默认输入文件目录；预设保存了可用输出位置（机器名匹配/运行时标记且目录
///   存在）时改用输出位置，并按「保留子文件夹结构起始点」拼接相对子目录；
/// - 基础名 = 开头文本 + （替代文本或输入词干）+ 结尾文本；
/// - 按 `输出_自动命名选项` 追加后缀并做冲突检测（时间戳/递增数字用 `~N`，
///   2/3 位序号续号，其余策略不检测）；
/// - 输出容器裸后缀自动补 `.`；Windows 非法文件名字符替换为 `_`。
pub fn compute_output_path(
    preset: &PresetV6,
    input: &Path,
    reserved: &HashSet<PathBuf>,
    now: SystemTime,
) -> PathBuf {
    compute_output_path_with_options(preset, input, reserved, now, false)
}

/// 同 [`compute_output_path`]，`force_unique = true` 时对「不检测冲突」的命名策略
/// （不使用自动命名/3FUI/编码器质量/随机）也用 `~N` 保证唯一（安全模式）。
pub fn compute_output_path_with_options(
    preset: &PresetV6,
    input: &Path,
    reserved: &HashSet<PathBuf>,
    now: SystemTime,
    force_unique: bool,
) -> PathBuf {
    if preset.output_file_param_usage != OutputFileParamUsage::Normal {
        return PathBuf::new();
    }
    let Some(container) = normalize_container(&preset.output_container) else {
        return PathBuf::new();
    };

    let mode = AutoNamingMode::from_option(preset.auto_naming_option);
    let input_dir = input
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let output_dir = resolve_output_directory(preset, &input_dir);

    // 非冲突检测阶段的后缀（时间戳/3FUI/编码器质量/随机）；序号与递增数字留到冲突阶段。
    let mut file_name = base_file_name(preset, input);
    match mode {
        AutoNamingMode::AppendIncrementTimestamp => {
            file_name = apply_timestamp_suffix(&file_name, now);
        }
        AutoNamingMode::Append2DigitSequence
        | AutoNamingMode::Append3DigitSequence
        | AutoNamingMode::Disabled => {}
        _ => file_name.push_str(&generate_naming_suffix(preset, mode)),
    }
    let file_name = sanitize_file_name(&file_name);
    let path = output_dir.join(format!("{file_name}{container}"));

    match mode {
        AutoNamingMode::AppendIncrementTimestamp | AutoNamingMode::AppendIncrementNumber => {
            unique_with_tilde(path, reserved, now)
        }
        AutoNamingMode::Append2DigitSequence => unique_with_sequence(path, 2, reserved, now),
        AutoNamingMode::Append3DigitSequence => unique_with_sequence(path, 3, reserved, now),
        _ if force_unique => unique_with_tilde(path, reserved, now),
        _ => path,
    }
}

/// 输出容器规范化：空 → `None`；没有前导 `.` 时补 `.`（保留用户写法大小写）。
fn normalize_container(value: &str) -> Option<String> {
    let container = value.trim();
    if container.is_empty() {
        None
    } else if container.starts_with('.') {
        Some(container.to_owned())
    } else {
        Some(format!(".{container}"))
    }
}

/// 输出目录解析（默认输入目录；预设输出位置可用时切换 + 保留子目录结构）。
fn resolve_output_directory(preset: &PresetV6, input_dir: &Path) -> PathBuf {
    custom_output_directory(preset, input_dir).unwrap_or_else(|| input_dir.to_path_buf())
}

/// 3FUI `选择自定义输出目录`：预设输出位置（机器名匹配）或运行时输出位置可用时返回
/// 输出目录（含保留子文件夹结构相对目录），否则 `None`（使用输入目录）。
fn custom_output_directory(preset: &PresetV6, input_dir: &Path) -> Option<PathBuf> {
    let location = preset.output_location.trim();
    if location.is_empty() {
        return None;
    }
    let location_path = Path::new(location);
    let machine_matches = {
        let saved = preset.machine_name.trim();
        saved.is_empty() || saved.eq_ignore_ascii_case(&current_machine_name())
    };
    let preset_location_usable = machine_matches && location_path.is_dir();
    let runtime_location_usable = preset.runtime_use_output_location && location_path.is_dir();
    if !preset_location_usable && !runtime_location_usable {
        return None;
    }
    let mut output_dir = location_path.to_path_buf();
    if let Some(relative) =
        relative_structure_subdir(input_dir, preset.output_location_structure_root.trim())
    {
        output_dir.push(relative);
    }
    Some(output_dir)
}

/// 输入目录相对「保留子文件夹结构起始点」的子目录（不在其下返回 `None`）。
fn relative_structure_subdir(input_dir: &Path, root: &str) -> Option<PathBuf> {
    if root.is_empty() {
        return None;
    }
    let input_abs = absolutize(input_dir);
    let root_abs = absolutize(Path::new(root));
    let relative = input_abs.strip_prefix(&root_abs).ok()?;
    if relative.as_os_str().is_empty() {
        return None;
    }
    Some(relative.to_path_buf())
}

/// 相对路径按当前工作目录展开（用于比较目录包含关系）。
fn absolutize(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

/// 基础文件名 = 开头文本 + （替代文本或输入词干）+ 结尾文本。
fn base_file_name(preset: &PresetV6, input: &Path) -> String {
    let stem = input
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("");
    let stem = if stem.trim().is_empty() {
        "output"
    } else {
        stem
    };
    let replacement = if preset.naming_replacement_text.is_empty() {
        stem
    } else {
        preset.naming_replacement_text.as_str()
    };
    format!(
        "{}{}{}",
        preset.naming_prefix_text, replacement, preset.naming_suffix_text
    )
}

/// 时间戳策略：词干结尾已有 3FUI 时间戳则替换，否则追加。
fn apply_timestamp_suffix(file_name: &str, now: SystemTime) -> String {
    let timestamp = format_timestamp_3fui(now);
    if TIMESTAMP_SUFFIX_RE.is_match(file_name) {
        TIMESTAMP_SUFFIX_RE
            .replace(file_name, timestamp.as_str())
            .into_owned()
    } else {
        format!("{file_name}{timestamp}")
    }
}

/// 生成非冲突检测命名后缀（3FUI `生成自动命名后缀`；时间戳/序号策略由调用方处理）。
fn generate_naming_suffix(preset: &PresetV6, mode: AutoNamingMode) -> String {
    match mode {
        AutoNamingMode::Disabled
        | AutoNamingMode::AppendIncrementTimestamp
        | AutoNamingMode::Append2DigitSequence
        | AutoNamingMode::Append3DigitSequence => String::new(),
        // 3FUI `生成自动命名后缀`：附加_递增数字在非冲突阶段也固定追加 `~1`，
        // 冲突阶段由 `获取递增输出路径` 去掉 `~\\d+$` 后从 1 重新递增。
        AutoNamingMode::AppendIncrementNumber => "~1".to_owned(),
        AutoNamingMode::AppendCompat => "_compat".to_owned(),
        AutoNamingMode::CommonEncodeAppendEncoderAndQuality => {
            let mut parts: Vec<String> = Vec::new();
            let codec = preset.video_encoder_codec.trim();
            if !codec.is_empty() {
                parts.push(codec.to_owned());
            }
            let encoder_preset = preset.video_encoder_preset.trim();
            if !encoder_preset.is_empty() {
                parts.push(encoder_preset.to_owned());
            }
            let quality_name = preset.video_quality_param_name.trim();
            let quality_value = preset.video_quality_value.trim();
            if !quality_name.is_empty() && !quality_value.is_empty() {
                let name = quality_name.trim_start_matches('-');
                parts.push(format!("{name}{quality_value}"));
            }
            let bitrate = preset.video_bitrate_base.trim();
            if !bitrate.is_empty() {
                parts.push(bitrate.to_owned());
            }
            let bitrate_min = preset.video_bitrate_min.trim();
            if !bitrate_min.is_empty() {
                parts.push(format!("L{bitrate_min}"));
            }
            let bitrate_max = preset.video_bitrate_max.trim();
            if !bitrate_max.is_empty() {
                parts.push(format!("H{bitrate_max}"));
            }
            let bitrate_buffer = preset.video_bitrate_buffer.trim();
            if !bitrate_buffer.is_empty() {
                parts.push(format!("BF{bitrate_buffer}"));
            }
            if parts.is_empty() {
                String::new()
            } else {
                format!(".{}", parts.join("."))
            }
        }
        AutoNamingMode::AppendRandom8Digits => format!("_{}", random_suffix(8, true, false, false)),
        AutoNamingMode::AppendRandom8Letters => {
            format!("_{}", random_suffix(8, false, true, true))
        }
        AutoNamingMode::AppendRandom8Alnum => format!("_{}", random_suffix(8, true, true, true)),
        AutoNamingMode::AppendRandom16Digits => {
            format!("_{}", random_suffix(16, true, false, false))
        }
        AutoNamingMode::AppendRandom16Letters => {
            format!("_{}", random_suffix(16, false, true, true))
        }
        AutoNamingMode::AppendRandom16Alnum => format!("_{}", random_suffix(16, true, true, true)),
    }
}

/// Windows 非法文件名字符替换为 `_`（3FUI `清理文件名`：0x00-0x1F 与 `<>:"/\|?*`）。
fn sanitize_file_name(value: &str) -> String {
    let replaced: String = value
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
            {
                '_'
            } else {
                ch
            }
        })
        .collect();
    if replaced.is_empty() {
        "output".to_owned()
    } else {
        replaced
    }
}

/// 路径是否可写（文件不存在且未被其他任务保留）。
fn output_path_available(path: &Path, reserved: &HashSet<PathBuf>) -> bool {
    !path.exists() && !reserved.contains(path)
}

/// 按扩展名/词干拆分路径（保留末尾扩展名文本，无扩展名返回空串）。
fn split_file_name(path: &Path) -> (PathBuf, String, String) {
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let extension = path
        .extension()
        .map(|extension| format!(".{}", extension.to_string_lossy()))
        .unwrap_or_default();
    (directory, stem, extension)
}

/// 冲突时用 `~N` 递增（3FUI `获取递增输出路径`；时间戳/递增数字/安全模式共用）。
fn unique_with_tilde(path: PathBuf, reserved: &HashSet<PathBuf>, now: SystemTime) -> PathBuf {
    if output_path_available(&path, reserved) {
        return path;
    }
    let (directory, stem, extension) = split_file_name(&path);
    let base = TILDE_SUFFIX_RE.replace(&stem, "").into_owned();
    for index in 1..=99_999u32 {
        let candidate = directory.join(format!("{base}~{index}{extension}"));
        if output_path_available(&candidate, reserved) {
            return candidate;
        }
    }
    // 兜底：时间戳保证唯一（3FUI 行为，正常不会走到）。
    directory.join(format!(
        "{base}~{}{extension}",
        format_compact_timestamp(now)
    ))
}

/// 冲突时用零填充结尾序号（3FUI `获取补零结尾序号输出路径`）。
///
/// 词干结尾已有数字则从其 +1 续号，宽度取 `位数` 与已有数字位数的较大值。
fn unique_with_sequence(
    path: PathBuf,
    digits: usize,
    reserved: &HashSet<PathBuf>,
    now: SystemTime,
) -> PathBuf {
    let (directory, stem, extension) = split_file_name(&path);
    let mut base_name = stem.clone();
    let mut start_number: u64 = 1;
    let mut width = digits.max(1);
    if let Some(found) = TRAILING_DIGITS_RE.find(&stem) {
        base_name = stem[..found.start()].to_owned();
        width = width.max(found.as_str().len());
        if let Ok(current) = found.as_str().parse::<u64>() {
            start_number = current.saturating_add(1);
        }
    }
    for offset in 0..=99_999u64 {
        let serial = start_number.saturating_add(offset);
        let candidate = directory.join(format!(
            "{base_name}{serial:0width$}{extension}",
            width = width
        ));
        if output_path_available(&candidate, reserved) {
            return candidate;
        }
    }
    directory.join(format!(
        "{base_name}{}{extension}",
        format_compact_timestamp(now)
    ))
}

/// `_yyyy.MM.dd-HH.mm.ss` 本地时间（不含前导下划线，内部使用）。
fn format_local_datetime(now: SystemTime, offset_seconds: i32) -> String {
    let local_seconds = unix_seconds(now) + i64::from(offset_seconds);
    let (year, month, day, hour, minute, second) = civil_from_unix_seconds(local_seconds);
    format!("{year:04}.{month:02}.{day:02}-{hour:02}.{minute:02}.{second:02}")
}

/// `yyyyMMddHHmmss` 本地时间（冲突兜底用）。
fn format_compact_timestamp(now: SystemTime) -> String {
    let local_seconds = unix_seconds(now) + i64::from(local_utc_offset_seconds(now));
    let (year, month, day, hour, minute, second) = civil_from_unix_seconds(local_seconds);
    format!("{year:04}{month:02}{day:02}{hour:02}{minute:02}{second:02}")
}

/// Unix 秒（`SystemTime` 早于纪元时为负）。
fn unix_seconds(now: SystemTime) -> i64 {
    match now.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs() as i64,
        Err(error) => -(error.duration().as_secs() as i64),
    }
}

/// 时间戳 → 公历日期时间（Howard Hinnant civil_from_days 算法，纯整数运算）。
fn civil_from_unix_seconds(seconds: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = seconds.div_euclid(86_400);
    let seconds_of_day = seconds.rem_euclid(86_400);
    let hour = (seconds_of_day / 3_600) as u32;
    let minute = ((seconds_of_day % 3_600) / 60) as u32;
    let second = (seconds_of_day % 60) as u32;
    let (year, month, day) = civil_from_days(days);
    (year, month, day, hour, minute, second)
}

/// 自 1970-01-01 起的天数 → `(年, 月, 日)`（Howard Hinnant civil_from_days）。
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let days_of_era = z - era * 146_097; // [0, 146096]
    let year_of_era =
        (days_of_era - days_of_era / 1_460 + days_of_era / 36_524 - days_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = days_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_prime + 2) / 5 + 1) as u32;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    } as u32;
    let year = if month <= 2 { year + 1 } else { year };
    (year, month, day)
}

/// 从 `TZ` 环境变量值取偏移（支持 IANA 名称、":名称"、绝对路径、UTC/GMT 固定值）。
fn offset_from_tz_value(tz: &str, unix_seconds: i64) -> Option<i32> {
    let name = tz.strip_prefix(':').unwrap_or(tz);
    let upper = name.trim().to_ascii_uppercase();
    if upper == "UTC" || upper == "GMT" || upper == "UT" || upper == "Z" {
        return Some(0);
    }
    let path = if name.starts_with('/') {
        PathBuf::from(name)
    } else {
        Path::new("/usr/share/zoneinfo").join(name)
    };
    let bytes = std::fs::read(path).ok()?;
    offset_from_tzif(&bytes, unix_seconds)
}

/// 解析 TZif 文件（v1 / v2+）取指定 Unix 时刻的 UTC 偏移（秒）。
fn offset_from_tzif(bytes: &[u8], unix_seconds: i64) -> Option<i32> {
    if bytes.len() < 44 || &bytes[0..4] != b"TZif" {
        return None;
    }
    let version = bytes[4];
    let header = |offset: usize| -> Option<(usize, usize, usize, usize, usize, usize)> {
        // (isutcnt, isstdcnt, leapcnt, timecnt, typecnt, charcnt)
        Some((
            read_be_u32(bytes, offset)? as usize,
            read_be_u32(bytes, offset + 4)? as usize,
            read_be_u32(bytes, offset + 8)? as usize,
            read_be_u32(bytes, offset + 12)? as usize,
            read_be_u32(bytes, offset + 16)? as usize,
            read_be_u32(bytes, offset + 20)? as usize,
        ))
    };
    if version == b'2' || version == b'3' || version == b'4' {
        let (isutcnt, isstdcnt, leapcnt, timecnt, typecnt, charcnt) = header(20)?;
        // 跳过 v1 数据块（32 位 transition 时间）。
        let v1_block =
            timecnt * 4 + timecnt + typecnt * 6 + charcnt + leapcnt * 8 + isstdcnt + isutcnt;
        let second_header = 44 + v1_block;
        let (_isutcnt, _isstdcnt, _leapcnt, timecnt, typecnt, _charcnt) = header(second_header)?;
        let mut position = second_header + 44;
        if bytes.len() < position + timecnt * 8 + timecnt + typecnt * 6 {
            return None;
        }
        let transitions = &bytes[position..position + timecnt * 8];
        position += timecnt * 8;
        let type_indices = &bytes[position..position + timecnt];
        position += timecnt;
        let types = &bytes[position..position + typecnt * 6];
        select_offset(transitions, type_indices, types, unix_seconds, true)
    } else {
        let (_isutcnt, _isstdcnt, _leapcnt, timecnt, typecnt, _charcnt) = header(20)?;
        let mut position = 44;
        if bytes.len() < position + timecnt * 4 + timecnt + typecnt * 6 {
            return None;
        }
        let transitions = &bytes[position..position + timecnt * 4];
        position += timecnt * 4;
        let type_indices = &bytes[position..position + timecnt];
        position += timecnt;
        let types = &bytes[position..position + typecnt * 6];
        select_offset(transitions, type_indices, types, unix_seconds, false)
    }
}

/// 在 transition/type 表中选出指定时刻的偏移。
fn select_offset(
    transitions: &[u8],
    type_indices: &[u8],
    types: &[u8],
    unix_seconds: i64,
    use_64bit: bool,
) -> Option<i32> {
    let typecnt = types.len() / 6;
    if typecnt == 0 {
        return None;
    }
    // 默认取第一个非 DST 类型，没有则取类型 0（TZif 规范：transition 之前的初始类型）。
    let mut chosen = 0usize;
    for index in 0..typecnt {
        if types[index * 6 + 4] == 0 {
            chosen = index;
            break;
        }
    }
    let transition_count = type_indices.len();
    for index in 0..transition_count {
        let time = if use_64bit {
            i64::from_be_bytes(transitions.get(index * 8..index * 8 + 8)?.try_into().ok()?)
        } else {
            i64::from(i32::from_be_bytes(
                transitions.get(index * 4..index * 4 + 4)?.try_into().ok()?,
            ))
        };
        if time <= unix_seconds {
            chosen = usize::from(*type_indices.get(index)?);
        } else {
            break;
        }
    }
    if chosen >= typecnt {
        chosen = 0;
    }
    Some(i32::from_be_bytes(
        types.get(chosen * 6..chosen * 6 + 4)?.try_into().ok()?,
    ))
}

/// 大端读取 u32。
fn read_be_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    Some(u32::from_be_bytes(
        bytes.get(offset..offset + 4)?.try_into().ok()?,
    ))
}

/// 任务开始前创建「输出位置 + 保留子文件夹结构」输出目录
/// （3FUI `编码队列_v6.vb:783,812-819`：`计算输出目录(..., 创建输出目录)`）。
///
/// 只有自定义输出位置可用时才创建（与 3FUI 一致：默认输入目录/create_dir_all 不参与）。
pub fn create_output_directory(
    preset: &PresetV6,
    input: &Path,
    output: &Path,
) -> std::io::Result<()> {
    if output.as_os_str().is_empty() {
        return Ok(());
    }
    let input_dir = input
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    match custom_output_directory(preset, &input_dir) {
        Some(directory) => std::fs::create_dir_all(directory),
        None => Ok(()),
    }
}

/// 应用「保留创建/修改/访问时间」设置（3FUI `编码任务_v6.vb:845-857` `完成后处理输出时间`）。
///
/// 输入/输出任一不存在时静默成功（3FUI `File.Exists` 双条件）；三个开关全关时不做任何事。
/// Linux 无法写创建时间（btime），`保留创建时间` 在该平台是 no-op（移植必需差异）。
pub fn apply_output_times(preset: &PresetV6, input: &Path, output: &Path) -> Result<(), String> {
    if !preset.naming_keep_creation_time
        && !preset.naming_keep_modification_time
        && !preset.naming_keep_access_time
    {
        return Ok(());
    }
    // 3FUI `If File.Exists(输出文件) AndAlso File.Exists(输入文件)`：任一不存在静默跳过。
    if !input.is_file() || !output.is_file() {
        return Ok(());
    }
    let input_metadata =
        std::fs::metadata(input).map_err(|error| format!("读取输入文件时间失败：{error}"))?;
    let output_metadata =
        std::fs::metadata(output).map_err(|error| format!("读取输出文件时间失败：{error}"))?;
    if !output_metadata.is_file() {
        return Ok(());
    }
    let mut times = std::fs::FileTimes::new();
    let mut apply = false;
    if preset.naming_keep_modification_time {
        if let Ok(modified) = input_metadata.modified() {
            times = times.set_modified(modified);
            apply = true;
        }
    }
    if preset.naming_keep_access_time {
        if let Ok(accessed) = input_metadata.accessed() {
            times = times.set_accessed(accessed);
            apply = true;
        }
    }
    // `保留创建时间`：Linux 无等价可写接口（statx btime 只读），按移植差异忽略。
    if !apply {
        return Ok(());
    }
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(output)
        .map_err(|error| format!("打开输出文件失败：{error}"))?;
    file.set_times(times)
        .map_err(|error| format!("写入输出文件时间失败：{error}"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 逐字段构造 3FUI 预设，可读性更好。

    use super::*;
    use crate::preset::{AutoNamingOption, PresetV6};
    use std::collections::HashSet;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    /// 每测试独立临时目录（避免并行测试互相清理）。
    fn temp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir =
            std::env::temp_dir().join(format!("freefui-task09-{}-{tag}-{id}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn base_preset() -> PresetV6 {
        let mut preset = PresetV6::default();
        preset.output_container = "mkv".to_owned();
        preset.auto_naming_option = AutoNamingOption::Disabled;
        preset
    }

    fn empty_reserved() -> HashSet<PathBuf> {
        HashSet::new()
    }

    /// 2020-05-17T08:00:00Z（东八区 16:00:00）。
    fn fixed_now() -> SystemTime {
        UNIX_EPOCH + Duration::from_secs(1_589_702_400)
    }

    #[test]
    fn auto_naming_timestamp_and_conflict() {
        // 固定时刻 + 固定偏移：`_yyyy.MM.dd-HH.mm.ss`。
        assert_eq!(
            format_timestamp_3fui_at_offset(fixed_now(), 8 * 3600),
            "_2020.05.17-16.00.00"
        );
        assert_eq!(
            format_timestamp_3fui_at_offset(fixed_now(), -5 * 3600),
            "_2020.05.17-03.00.00"
        );
        assert_eq!(
            format_timestamp_3fui_at_offset(fixed_now(), 0),
            "_2020.05.17-08.00.00"
        );
        assert_eq!(format_timestamp_3fui(fixed_now()).len(), 20);

        let dir = temp_dir("timestamp");
        let input = dir.join("in.mp4");
        let mut preset = base_preset();
        preset.auto_naming_option = AutoNamingOption::AppendIncrementTimestamp;
        let timestamp = format_timestamp_3fui(fixed_now());

        // 无冲突：文件名词干 + 时间戳 + 容器点后缀。
        let first = compute_output_path(&preset, &input, &empty_reserved(), fixed_now());
        assert_eq!(first, dir.join(format!("in{timestamp}.mkv")));

        // 冲突（已占用/已存在）→ `~1` 递增。
        let mut reserved = empty_reserved();
        reserved.insert(first.clone());
        let second = compute_output_path(&preset, &input, &reserved, fixed_now());
        assert_eq!(second, dir.join(format!("in{timestamp}~1.mkv")));
        reserved.insert(second.clone());
        let third = compute_output_path(&preset, &input, &reserved, fixed_now());
        assert_eq!(third, dir.join(format!("in{timestamp}~2.mkv")));

        // 真实文件已存在也视为冲突（~1/~2 都被占用后是 ~3）。
        for candidate in [&first, &second, &third] {
            fs::write(candidate, b"x").unwrap();
        }
        let fourth = compute_output_path(&preset, &input, &empty_reserved(), fixed_now());
        assert_eq!(fourth, dir.join(format!("in{timestamp}~3.mkv")));

        // 词干结尾已有时间戳时替换而不是重复追加。
        preset.naming_replacement_text = format!("clip{timestamp}");
        let replaced = compute_output_path(&preset, &input, &empty_reserved(), fixed_now());
        assert_eq!(replaced, dir.join(format!("clip{timestamp}.mkv")));

        // 基础名 = 开头 + 替代/词干 + 结尾。
        preset.naming_prefix_text = "pre_".to_owned();
        preset.naming_replacement_text = "alt".to_owned();
        preset.naming_suffix_text = "_post".to_owned();
        let composed = compute_output_path(&preset, &input, &empty_reserved(), fixed_now());
        assert_eq!(composed, dir.join(format!("pre_alt_post{timestamp}.mkv")));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_naming_two_digit_sequence_starts_at_01() {
        let dir = temp_dir("sequence");
        let input = dir.join("in.mp4");
        let mut preset = base_preset();
        preset.naming_prefix_text = "x_".to_owned();
        preset.auto_naming_option = AutoNamingOption::Append2DigitSequence;

        // 2 位序号从 01 开始（首个文件即 01），冲突时递增。
        let first = compute_output_path(&preset, &input, &empty_reserved(), fixed_now());
        assert_eq!(first, dir.join("x_in01.mkv"));
        let mut reserved = empty_reserved();
        reserved.insert(first.clone());
        let second = compute_output_path(&preset, &input, &reserved, fixed_now());
        assert_eq!(second, dir.join("x_in02.mkv"));
        reserved.insert(second);
        let third = compute_output_path(&preset, &input, &reserved, fixed_now());
        assert_eq!(third, dir.join("x_in03.mkv"));

        // 3 位序号从 001 开始。
        preset.auto_naming_option = AutoNamingOption::Append3DigitSequence;
        let first3 = compute_output_path(&preset, &input, &empty_reserved(), fixed_now());
        assert_eq!(first3, dir.join("x_in001.mkv"));

        // 词干结尾自带数字：从尾数 +1 续号（2 位序号保持 2 位）。
        preset.naming_prefix_text = String::new();
        preset.naming_replacement_text = "clip12".to_owned();
        preset.auto_naming_option = AutoNamingOption::Append2DigitSequence;
        let continued = compute_output_path(&preset, &input, &empty_reserved(), fixed_now());
        assert_eq!(continued, dir.join("clip13.mkv"));
        preset.naming_replacement_text = "clip9".to_owned();
        preset.auto_naming_option = AutoNamingOption::Append3DigitSequence;
        let widened = compute_output_path(&preset, &input, &empty_reserved(), fixed_now());
        assert_eq!(widened, dir.join("clip010.mkv"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_path_respects_saved_output_location_and_machine_name() {
        let dir = temp_dir("location");
        let out_dir = dir.join("out");
        fs::create_dir_all(&out_dir).unwrap();
        let input = dir.join("input").join("in.mp4");
        fs::create_dir_all(input.parent().unwrap()).unwrap();

        let mut preset = base_preset();
        preset.output_container = "mp4".to_owned();
        preset.output_location = out_dir.to_string_lossy().into_owned();
        preset.machine_name = current_machine_name();

        // 机器名匹配且目录存在 → 使用预设输出位置。
        let path = compute_output_path(&preset, &input, &empty_reserved(), fixed_now());
        assert_eq!(path, out_dir.join("in.mp4"));

        // 机器名不匹配 → 回退输入文件所在目录。
        preset.machine_name = "definitely-not-this-machine".to_owned();
        let fallback = compute_output_path(&preset, &input, &empty_reserved(), fixed_now());
        assert_eq!(fallback, input.parent().unwrap().join("in.mp4"));

        // 运行时输出位置（UI 状态）优先于机器名校验。
        preset.runtime_use_output_location = true;
        let runtime = compute_output_path(&preset, &input, &empty_reserved(), fixed_now());
        assert_eq!(runtime, out_dir.join("in.mp4"));
        preset.runtime_use_output_location = false;

        // 保存的输出位置不存在 → 回退输入目录。
        preset.machine_name = current_machine_name();
        preset.output_location = dir.join("missing").to_string_lossy().into_owned();
        let missing = compute_output_path(&preset, &input, &empty_reserved(), fixed_now());
        assert_eq!(missing, input.parent().unwrap().join("in.mp4"));

        // 保留子文件夹结构：输入在起始点之下时把相对目录拼到输出位置后。
        preset.output_location = out_dir.to_string_lossy().into_owned();
        let root = dir.join("input");
        preset.output_location_structure_root = root.to_string_lossy().into_owned();
        let nested_input = root.join("a").join("b").join("in.mp4");
        fs::create_dir_all(nested_input.parent().unwrap()).unwrap();
        let nested = compute_output_path(&preset, &nested_input, &empty_reserved(), fixed_now());
        assert_eq!(nested, out_dir.join("a").join("b").join("in.mp4"));

        // 输入不在起始点之下 → 只使用输出位置根目录。
        let outside = dir.join("elsewhere").join("in.mp4");
        fs::create_dir_all(outside.parent().unwrap()).unwrap();
        let plain = compute_output_path(&preset, &outside, &empty_reserved(), fixed_now());
        assert_eq!(plain, out_dir.join("in.mp4"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn windows_illegal_chars_replaced() {
        let dir = temp_dir("sanitize");
        let input = dir.join("in.mp4");
        let mut preset = base_preset();
        preset.naming_prefix_text = "a<b>c:d\"e/f\\g|h?i*j".to_owned();

        let path = compute_output_path(&preset, &input, &empty_reserved(), fixed_now());
        assert_eq!(
            path.file_name().unwrap().to_string_lossy(),
            "a_b_c_d_e_f_g_h_i_jin.mkv"
        );

        // 控制字符也替换为下划线（Windows 非法文件名字符集）。
        preset.naming_prefix_text = "a\u{1}b\tc".to_owned();
        let control = compute_output_path(&preset, &input, &empty_reserved(), fixed_now());
        assert_eq!(
            control.file_name().unwrap().to_string_lossy(),
            "a_b_cin.mkv"
        );

        // 没有任何文件名词干且无命名文本 → 兜底 `output`。
        preset.naming_prefix_text = String::new();
        let empty = compute_output_path(&preset, Path::new(""), &empty_reserved(), fixed_now());
        assert_eq!(empty.file_name().unwrap().to_string_lossy(), "output.mkv");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_naming_suffix_modes_and_force_unique() {
        let dir = temp_dir("modes");
        let input = dir.join("in.mp4");
        let mut preset = base_preset();

        // 附加_递增数字：非冲突阶段也固定追加 `~1`（3FUI `生成自动命名后缀`），
        // 冲突时去掉 `~\\d+$` 后从 1 重新递增。
        preset.auto_naming_option = AutoNamingOption::AppendIncrementNumber;
        assert_eq!(
            compute_output_path(&preset, &input, &empty_reserved(), fixed_now()),
            dir.join("in~1.mkv")
        );
        let mut reserved_increment = empty_reserved();
        reserved_increment.insert(dir.join("in~1.mkv"));
        assert_eq!(
            compute_output_path(&preset, &input, &reserved_increment, fixed_now()),
            dir.join("in~2.mkv")
        );
        reserved_increment.insert(dir.join("in~2.mkv"));
        assert_eq!(
            compute_output_path(&preset, &input, &reserved_increment, fixed_now()),
            dir.join("in~3.mkv")
        );

        // 附加_兼容后缀。
        preset.auto_naming_option = AutoNamingOption::AppendCompat;
        let path = compute_output_path(&preset, &input, &empty_reserved(), fixed_now());
        assert_eq!(path, dir.join("in_compat.mkv"));

        // 常规压片_附加编码器和质量参数：编码器/预设/质量/码率拼接。
        preset.auto_naming_option = AutoNamingOption::CommonEncodeAppendEncoderAndQuality;
        preset.video_encoder_codec = "libx264".to_owned();
        preset.video_encoder_preset = "slow".to_owned();
        preset.video_quality_param_name = "-crf".to_owned();
        preset.video_quality_value = "23".to_owned();
        preset.video_bitrate_base = "4000k".to_owned();
        preset.video_bitrate_min = "2000k".to_owned();
        preset.video_bitrate_max = "8000k".to_owned();
        preset.video_bitrate_buffer = "16000k".to_owned();
        let path = compute_output_path(&preset, &input, &empty_reserved(), fixed_now());
        assert_eq!(
            path,
            dir.join("in.libx264.slow.crf23.4000k.L2000k.H8000k.BF16000k.mkv")
        );

        // 随机数字/字母/混合（8/16 位）模式只断言形状。
        let cases = [
            (AutoNamingOption::AppendRandom8Digits, 8usize),
            (AutoNamingOption::AppendRandom8Letters, 8),
            (AutoNamingOption::AppendRandom8Alnum, 8),
            (AutoNamingOption::AppendRandom16Digits, 16),
            (AutoNamingOption::AppendRandom16Letters, 16),
            (AutoNamingOption::AppendRandom16Alnum, 16),
        ];
        for (option, len) in cases {
            preset.auto_naming_option = option;
            let name = compute_output_path(&preset, &input, &empty_reserved(), fixed_now())
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            let suffix = name.trim_start_matches("in_").trim_end_matches(".mkv");
            assert_eq!(suffix.len(), len, "{option:?} 后缀长度");
            assert!(suffix.chars().all(|ch| ch.is_ascii_alphanumeric()));
        }

        // 不使用自动命名 + force_unique：冲突时也 `~1`（安全模式）。
        preset.auto_naming_option = AutoNamingOption::Disabled;
        let plain = compute_output_path(&preset, &input, &empty_reserved(), fixed_now());
        assert_eq!(plain, dir.join("in.mkv"));
        let mut reserved = empty_reserved();
        reserved.insert(plain);
        let forced =
            compute_output_path_with_options(&preset, &input, &reserved, fixed_now(), true);
        assert_eq!(forced, dir.join("in~1.mkv"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn container_suffix_and_output_modes() {
        let dir = temp_dir("container");
        let input = dir.join("in.mp4");
        let mut preset = base_preset();

        // 裸后缀自动补点；带点后缀保持。
        preset.output_container = "mkv".to_owned();
        assert_eq!(
            compute_output_path(&preset, &input, &empty_reserved(), fixed_now())
                .extension()
                .unwrap(),
            "mkv"
        );
        preset.output_container = ".mp4".to_owned();
        assert_eq!(
            compute_output_path(&preset, &input, &empty_reserved(), fixed_now())
                .extension()
                .unwrap(),
            "mp4"
        );
        preset.output_container = "  ".to_owned();
        assert!(
            compute_output_path(&preset, &input, &empty_reserved(), fixed_now())
                .as_os_str()
                .is_empty()
        );

        // 不附加 / 声明丢弃输出 → 静默返回空路径（3FUI 语义，不是错误）。
        preset.output_container = "mkv".to_owned();
        preset.output_file_param_usage = crate::preset::OutputFileParamUsage::NoAttach;
        assert!(
            compute_output_path(&preset, &input, &empty_reserved(), fixed_now())
                .as_os_str()
                .is_empty()
        );
        preset.output_file_param_usage = crate::preset::OutputFileParamUsage::DeclareDiscardOutput;
        assert!(
            compute_output_path(&preset, &input, &empty_reserved(), fixed_now())
                .as_os_str()
                .is_empty()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn auto_naming_mode_and_random_helpers() {
        // 13 种策略枚举与 3FUI 数值一一对应。
        let all = [
            (AutoNamingMode::Disabled, 0, AutoNamingOption::Disabled),
            (
                AutoNamingMode::AppendIncrementTimestamp,
                1,
                AutoNamingOption::AppendIncrementTimestamp,
            ),
            (
                AutoNamingMode::AppendIncrementNumber,
                2,
                AutoNamingOption::AppendIncrementNumber,
            ),
            (
                AutoNamingMode::AppendCompat,
                3,
                AutoNamingOption::AppendCompat,
            ),
            (
                AutoNamingMode::CommonEncodeAppendEncoderAndQuality,
                4,
                AutoNamingOption::CommonEncodeAppendEncoderAndQuality,
            ),
            (
                AutoNamingMode::AppendRandom8Digits,
                5,
                AutoNamingOption::AppendRandom8Digits,
            ),
            (
                AutoNamingMode::AppendRandom8Letters,
                6,
                AutoNamingOption::AppendRandom8Letters,
            ),
            (
                AutoNamingMode::AppendRandom8Alnum,
                7,
                AutoNamingOption::AppendRandom8Alnum,
            ),
            (
                AutoNamingMode::AppendRandom16Digits,
                8,
                AutoNamingOption::AppendRandom16Digits,
            ),
            (
                AutoNamingMode::AppendRandom16Letters,
                9,
                AutoNamingOption::AppendRandom16Letters,
            ),
            (
                AutoNamingMode::AppendRandom16Alnum,
                10,
                AutoNamingOption::AppendRandom16Alnum,
            ),
            (
                AutoNamingMode::Append2DigitSequence,
                11,
                AutoNamingOption::Append2DigitSequence,
            ),
            (
                AutoNamingMode::Append3DigitSequence,
                12,
                AutoNamingOption::Append3DigitSequence,
            ),
        ];
        for (mode, code, option) in all {
            assert_eq!(mode.as_i32(), code);
            assert_eq!(AutoNamingMode::from_i32(code), mode);
            assert_eq!(AutoNamingMode::from_option(option), mode);
        }
        assert_eq!(AutoNamingMode::from_i32(99), AutoNamingMode::Disabled);

        // 随机后缀字符集与长度。
        let digits = random_suffix(8, true, false, false);
        assert_eq!(digits.len(), 8);
        assert!(digits.chars().all(|ch| ch.is_ascii_digit()));
        let letters = random_suffix(16, false, true, true);
        assert_eq!(letters.len(), 16);
        assert!(letters.chars().all(|ch| ch.is_ascii_alphabetic()));
        let alnum = random_suffix(32, true, true, false);
        assert_eq!(alnum.len(), 32);
        assert!(alnum.chars().all(|ch| ch.is_ascii_alphanumeric()));
        // 边界：长度 0 或没有可用字符集 → 空串。
        assert_eq!(random_suffix(0, true, true, true), "");
        assert_eq!(random_suffix(8, false, false, false), "");
        // 主机名探测不应 panic；允许为空（容器/精简环境）。
        let _ = current_machine_name();
    }

    #[test]
    fn output_directory_is_created_for_nested_structure() {
        let dir = temp_dir("create-dir");
        let out_root = dir.join("out-root");
        let input_root = dir.join("input-root");
        fs::create_dir_all(&out_root).unwrap();
        fs::create_dir_all(&input_root).unwrap();
        let input = input_root.join("a").join("b").join("in.mp4");
        fs::create_dir_all(input.parent().unwrap()).unwrap();
        let output = out_root.join("a").join("b").join("in.mkv");

        let mut preset = base_preset();
        preset.output_location = out_root.to_string_lossy().into_owned();
        preset.output_location_structure_root = input_root.to_string_lossy().into_owned();
        create_output_directory(&preset, &input, &output).expect("创建输出目录");
        assert!(output.parent().expect("父目录").is_dir());
        // 已存在时幂等。
        create_output_directory(&preset, &input, &output).expect("重复创建");

        // 未配置自定义输出位置 → 不创建（3FUI 默认输入目录不创建）。
        let plain = PresetV6::default();
        let missing = dir.join("missing").join("x.mkv");
        create_output_directory(&plain, &input, &missing).expect("默认目录");
        assert!(!missing.parent().unwrap().exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn preserved_output_times_are_applied_from_input() {
        let dir = temp_dir("times");
        let input = dir.join("in.mp4");
        let output = dir.join("out.mkv");
        fs::write(&input, b"input").unwrap();
        fs::write(&output, b"output").unwrap();

        let modified = UNIX_EPOCH + Duration::from_secs(1_600_000_000);
        let accessed = UNIX_EPOCH + Duration::from_secs(1_600_000_100);
        let file = fs::OpenOptions::new().write(true).open(&input).unwrap();
        file.set_times(
            fs::FileTimes::new()
                .set_modified(modified)
                .set_accessed(accessed),
        )
        .unwrap();

        let mut preset = PresetV6::default();
        preset.naming_keep_modification_time = true;
        preset.naming_keep_access_time = true;
        apply_output_times(&preset, &input, &output).expect("应用输出时间");
        let metadata = fs::metadata(&output).unwrap();
        assert_eq!(metadata.modified().unwrap(), modified);
        assert_eq!(metadata.accessed().unwrap(), accessed);

        // 全关 / 输入不存在 / 输出不存在：静默成功且不改动。
        let off = PresetV6::default();
        apply_output_times(&off, &input, &output).expect("开关全关");
        apply_output_times(&preset, &dir.join("missing.mp4"), &output).expect("输入不存在");
        apply_output_times(&preset, &input, &dir.join("missing.mkv")).expect("输出不存在");

        let _ = fs::remove_dir_all(&dir);
    }
}
