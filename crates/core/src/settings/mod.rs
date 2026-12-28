//! 设置模型与便携数据目录约定。
//!
//! 数据目录采用便携模式，默认位于可执行文件同目录下的 `data/`：
//! `Settings.json`、`Preset_v6/`、`Cache/`、`Logs/`、`tmp/`。
//! 其中 `tmp/` 是**运行时临时文件**的唯一去处（便携化：不写系统临时目录）。
//! 优先级：`--data-dir` > 环境变量 `FFMPEGFREEUI_RS_DATA_DIR`（兼容旧名 `FFMPEG_GUI_DATA_DIR`）
//! > 可执行文件目录/`data`。
//!
//! 所有持久化均为 UTF-8 无 BOM JSON，写入使用「临时文件 + rename」原子替换。
//! 支持设置校验（`validate_and_fix`）、自定义编码器兼容解析与 3FUI Settings 导入。

use crate::time::{Duration, SystemTime, UNIX_EPOCH};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use serde::{Deserialize, Deserializer, Serialize};

use crate::command::output::local_utc_offset_seconds;
use crate::ffmpeg::FfmpegFeature;

/// 设置文件 schema 版本（自有 schema，与 3FUI 设置不同）。
///
/// v2（v0.11.0）：新增 `ffmpeg_versions`（FFmpeg 自定义目录与按功能分配）与
/// `queue.self_recovery_enabled`；旧 `paths` 字段被忽略、不迁移（v0.11.0 已移除）。
pub const SETTINGS_VERSION: u32 = 2;
/// 设置文件名（位于数据目录根）。
pub const SETTINGS_FILE_NAME: &str = "Settings.json";
/// 预设子目录名（与 3FUI 的 `Preset_v6` 目录兼容）。
pub const PRESET_DIR_NAME: &str = "Preset_v6";
/// 缓存子目录名（未处理队列缓存等）。
pub const CACHE_DIR_NAME: &str = "Cache";
/// 日志子目录名。
pub const LOG_DIR_NAME: &str = "Logs";
/// 运行时临时子目录名（便携化：所有运行时临时文件都落在 `<数据目录>/tmp`）。
pub const TMP_DIR_NAME: &str = "tmp";
/// 数据目录环境变量（优先于默认的可执行文件目录/data）。
pub const DATA_DIR_ENV: &str = "FFMPEGFREEUI_RS_DATA_DIR";
/// 设计文档 中使用过的旧环境变量名（仅为兼容保留，优先级更低）。
pub const DATA_DIR_ENV_LEGACY: &str = "FFMPEG_GUI_DATA_DIR";

/// 设置读写错误。
#[derive(Debug, thiserror::Error)]
pub enum SettingsError {
    /// 创建数据目录失败。
    #[error("无法创建数据目录 {path}：{source}")]
    CreateDir {
        /// 目标目录。
        path: PathBuf,
        /// 底层 IO 错误。
        #[source]
        source: io::Error,
    },
    /// 读取设置文件失败。
    #[error("无法读取设置文件 {path}：{source}")]
    Read {
        /// 设置文件路径。
        path: PathBuf,
        /// 底层 IO 错误。
        #[source]
        source: io::Error,
    },
    /// 写入设置文件失败。
    #[error("无法写入设置文件 {path}：{source}")]
    Write {
        /// 设置文件路径。
        path: PathBuf,
        /// 底层 IO 错误。
        #[source]
        source: io::Error,
    },
    /// JSON 序列化/反序列化失败。
    #[error("设置 JSON 处理失败：{0}")]
    Json(#[from] serde_json::Error),
    /// 3FUI 设置导入失败（例如根节点不是 JSON 对象）。
    #[error("旧版设置导入失败：{0}（请确认选择的是旧版 Settings.json）")]
    Import(String),
}

/// UI 主题模式。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemeMode {
    /// 深色主题（默认，复刻 3FUI 暗色风格）。
    #[default]
    Dark,
    /// 跟随系统（egui 0.37 系统主题信号；不可用时回退深色）。
    System,
    /// 浅色模式（3FUI 社区维护浅色映射；按 token 表取色，不做运行时转浅）。
    Light,
}

/// 窗口边框模式。
///
/// - [`WindowChromeMode::Auto`]：Wayland 使用系统标题栏，X11 使用自绘标题栏；
/// - [`WindowChromeMode::Custom`]：始终使用自绘标题栏；
/// - [`WindowChromeMode::System`]：始终请求系统标题栏（Wayland 为 xdg-decoration SSD）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WindowChromeMode {
    /// 自动（默认）：按会话类型选择。
    #[default]
    Auto,
    /// 自绘标题栏（无系统装饰）。
    Custom,
    /// 系统标题栏（服务端装饰）。
    System,
}

/// Linux 窗口后端（仅 Linux 生效，启动时读取，修改需重启）。
///
/// - `Auto`：有 Wayland 会话就用 Wayland 原生，否则 X11；
/// - `Wayland`：优先 Wayland 原生（注意：winit 0.30 的 Wayland 后端不支持
///   从文件管理器拖拽文件，需用「浏览文件…」或用 X11 后端）；
/// - `X11`：使用 X11/XWayland（支持拖拽文件，KWin 等合成器仍提供窗口管理）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum LinuxBackend {
    /// 自动（默认）。
    #[default]
    Auto,
    /// Wayland 原生。
    Wayland,
    /// X11 / XWayland。
    X11,
}

/// 界面设置。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UiSettings {
    /// 主题模式。
    pub theme: ThemeMode,
    /// 全局 UI 缩放（1.0 = 100%）。
    pub scale: f32,
    /// 是否启用界面动画。
    pub animations: bool,
    /// 标题栏是否显示 CPU/内存/GPU 状态。
    pub titlebar_status: bool,
    /// 窗口边框模式（旧 JSON 缺失时默认为 [`WindowChromeMode::Auto`]）。
    #[serde(default)]
    pub window_chrome: WindowChromeMode,
    /// Linux 窗口后端（旧 JSON 缺失时默认为 [`LinuxBackend::Auto`]）。
    #[serde(default)]
    pub linux_backend: LinuxBackend,
    /// 界面语言（v1 固定 zh-CN，为后续 i18n 留结构）。
    pub language: String,
    /// 界面字体族名（空串 = 使用内置捆绑的中文字体）。
    ///
    /// 3FUI 的设置项「字体」在 [`Settings::from_3fui_settings_json`] 中迁移到这里。
    pub font: String,
}

impl Default for UiSettings {
    fn default() -> Self {
        Self {
            theme: ThemeMode::Dark,
            scale: 1.0,
            animations: true,
            titlebar_status: true,
            window_chrome: WindowChromeMode::Auto,
            linux_backend: LinuxBackend::Auto,
            language: "zh-CN".to_owned(),
            font: String::new(),
        }
    }
}

/// 容错读取 `ffmpeg_versions.custom_dirs`：缺失/null/非数组 → 空；数组中的非字符串项
/// 与空/仅空白项跳过；保持原顺序与原值（不检查存在性、不绝对化、不去重）。
fn deserialize_custom_dirs<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(tolerant_custom_dirs(&value))
}

/// 从 JSON 值容错提取自定义目录列表（见 [`deserialize_custom_dirs`]）。
fn tolerant_custom_dirs(value: &serde_json::Value) -> Vec<String> {
    let Some(items) = value.as_array() else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(serde_json::Value::as_str)
        .filter(|dir| !dir.trim().is_empty())
        .map(str::to_owned)
        .collect()
}

/// 容错读取 `ffmpeg_versions.feature_assignments`：缺失/null/非对象 → 空；非字符串值
/// 跳过；键原样保留（未知键不参与解析但保留；已知键空白值视为未分配）。
fn deserialize_feature_assignments<'de, D>(
    deserializer: D,
) -> Result<BTreeMap<String, String>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(tolerant_feature_assignments(&value))
}

/// 从 JSON 值容错提取功能分配表（见 [`deserialize_feature_assignments`]）。
fn tolerant_feature_assignments(value: &serde_json::Value) -> BTreeMap<String, String> {
    let Some(object) = value.as_object() else {
        return BTreeMap::new();
    };
    object
        .iter()
        .filter_map(|(key, value)| value.as_str().map(|dir| (key.clone(), dir.to_owned())))
        .collect()
}

/// 容错读取整个 `ffmpeg_versions`：缺失走默认；null/非对象 → 默认空设置；
/// 对象内字段由各自的容错反序列化处理，不因一个坏字段让整份 `Settings.json` 回退默认。
fn deserialize_ffmpeg_version_settings<'de, D>(
    deserializer: D,
) -> Result<FfmpegVersionSettings, D::Error>
where
    D: Deserializer<'de>,
{
    let value = serde_json::Value::deserialize(deserializer)?;
    match value {
        serde_json::Value::Object(_) => {
            Ok(serde_json::from_value::<FfmpegVersionSettings>(value).unwrap_or_default())
        }
        _ => Ok(FfmpegVersionSettings::default()),
    }
}

/// FFmpeg 版本管理设置：自定义目录与 8 个功能分配。
///
/// 纯数据模型：目录路径的扫描/存在性/规范化由平台层完成；这里只保存用户配置。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct FfmpegVersionSettings {
    /// 用户登记的自定义目录（顺序即 UI 自定义组顺序；每项为规范化后的绝对路径字符串）。
    #[serde(default, deserialize_with = "deserialize_custom_dirs")]
    pub custom_dirs: Vec<String>,
    /// 功能 → 目录。键为功能稳定 id；值为规范化目录字符串。
    ///
    /// 使用 String 键而不是枚举键：未知键保留并忽略（与上游 Dictionary(Of String,String) 一致，
    /// 且不会因手工编辑/未来新增功能导致整份 Settings.json 解析失败）。
    #[serde(default, deserialize_with = "deserialize_feature_assignments")]
    pub feature_assignments: BTreeMap<String, String>,
}

/// 去掉末尾分隔符并保留根目录；Windows 额外统一分隔符并忽略 ASCII 大小写。
///
/// 用于自定义目录与功能分配目录的“同一目录”判定；`windows` 显式传入便于测试两套规则。
fn dir_compare_key(dir: &str, windows: bool) -> String {
    let trimmed = dir.trim();
    let mut key = if windows {
        trimmed.replace('/', "\\")
    } else {
        trimmed.to_owned()
    };
    let separator = if windows { '\\' } else { '/' };
    let stripped = key.trim_end_matches(separator).to_owned();
    key = if stripped.is_empty() && !key.is_empty() {
        // 仅由分隔符组成（如 `/`）：归一为根目录，避免根目录与空串混淆。
        separator.to_string()
    } else {
        stripped
    };
    if windows {
        key.make_ascii_lowercase();
    }
    key
}

/// 按当前平台的路径相等规则比较两个目录字符串。
fn paths_equal_for_platform(a: &str, b: &str) -> bool {
    dir_compare_key(a, cfg!(windows)) == dir_compare_key(b, cfg!(windows))
}

impl FfmpegVersionSettings {
    /// 仅查该功能显式绑定的目录（无回退）；空/仅空白视为未分配。
    pub fn assigned_dir(&self, feature: FfmpegFeature) -> Option<&str> {
        self.feature_assignments
            .get(feature.id())
            .map(|dir| dir.trim())
            .filter(|dir| !dir.is_empty())
    }

    /// 显式绑定；否则非主要编码功能回退主要编码任务绑定；否则 `None`。
    pub fn assigned_dir_with_fallback(&self, feature: FfmpegFeature) -> Option<&str> {
        self.assigned_dir(feature).or_else(|| {
            if feature == FfmpegFeature::PrimaryEncode {
                None
            } else {
                self.assigned_dir(FfmpegFeature::PrimaryEncode)
            }
        })
    }

    /// 设置/解除某功能的目录绑定；`None` 或空白删除该功能键；不校验目录/组件存在性。
    pub fn set_feature_dir(&mut self, feature: FfmpegFeature, dir: Option<&str>) {
        let key = feature.id();
        match dir.map(str::trim).filter(|dir| !dir.is_empty()) {
            Some(dir) => {
                self.feature_assignments
                    .insert(key.to_owned(), dir.to_owned());
            }
            None => {
                self.feature_assignments.remove(key);
            }
        }
    }

    /// 登记自定义目录：空白忽略；按平台路径相等规则去重后追加；不改功能分配。
    pub fn add_custom_dir(&mut self, dir: &str) {
        let dir = dir.trim();
        if dir.is_empty()
            || self
                .custom_dirs
                .iter()
                .any(|existing| paths_equal_for_platform(existing, dir))
        {
            return;
        }
        self.custom_dirs.push(dir.to_owned());
    }

    /// 移除自定义目录：同时删除所有指向该目录的功能分配；不操作磁盘文件。
    pub fn remove_custom_dir(&mut self, dir: &str) {
        let dir = dir.trim();
        if dir.is_empty() {
            return;
        }
        self.custom_dirs
            .retain(|existing| !paths_equal_for_platform(existing, dir));
        self.feature_assignments
            .retain(|_, value| !paths_equal_for_platform(value, dir));
    }

    /// 以传入顺序为前缀重排自定义目录，追加既有列表中未出现项；
    /// 规范化/去重后与原顺序不同返回 `true` 并替换，否则返回 `false`。
    pub fn set_custom_order(&mut self, order: &[String]) -> bool {
        let mut next: Vec<String> = Vec::with_capacity(self.custom_dirs.len().max(order.len()));
        let push_unique = |list: &mut Vec<String>, candidate: &str| {
            let candidate = candidate.trim();
            if candidate.is_empty()
                || list
                    .iter()
                    .any(|existing| paths_equal_for_platform(existing, candidate))
            {
                return;
            }
            list.push(candidate.to_owned());
        };
        for dir in order {
            push_unique(&mut next, dir);
        }
        for dir in &self.custom_dirs {
            push_unique(&mut next, dir);
        }
        if next == self.custom_dirs {
            false
        } else {
            self.custom_dirs = next;
            true
        }
    }

    /// 删除所有显式绑定到该目录的功能；返回是否有变化（不删除自定义目录本身）。
    pub fn reset_dir_features(&mut self, dir: &str) -> bool {
        let dir = dir.trim();
        if dir.is_empty() {
            return false;
        }
        let before = self.feature_assignments.len();
        self.feature_assignments
            .retain(|_, value| !paths_equal_for_platform(value, dir));
        self.feature_assignments.len() != before
    }
}

/// 3FUI `编码队列刷新速度` 的 5 档候选（毫秒），默认索引 2 = 1000ms。
pub const QUEUE_REFRESH_INTERVAL_OPTIONS_MS: [u64; 5] = [200, 500, 1000, 2000, 3000];

/// 3FUI `任务日志保留行数选项` 的 4 档候选（0 = 不限制），默认索引 1 = 500 行。
pub const QUEUE_LOG_KEEP_OPTIONS: [usize; 4] = [100, 500, 1000, 0];

/// 3FUI 6.6.2 `每个编码任务的进度日志保留条数` 的 4 档候选（0 = 关闭），默认关闭。
///
/// 与总软上限 [`QueueSettings::log_keep`] 独立：只约束进度行，非进度行永不裁剪。
pub const QUEUE_PROGRESS_LOG_KEEP_OPTIONS: [usize; 4] = [0, 100, 200, 300];

/// 队列设置。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct QueueSettings {
    /// 并发任务数（1..=10；= 3FUI `自动同时运行任务数量选项` 索引 + 1）。
    pub concurrency: u32,
    /// 队列是否自动开始。
    pub auto_start: bool,
    /// 队列界面刷新间隔（毫秒；默认 1000ms，对应 3FUI 「默认速度（1s）」）。
    pub refresh_interval_ms: u64,
    /// 日志保留条数（总条数上限；0 = 不限制）。
    pub log_keep: usize,
    /// 每个任务的进度日志保留条数（0 = 关闭；3FUI 6.6.2 默认关闭）。
    ///
    /// 只裁剪进度行；非进度行仍由 [`QueueSettings::log_keep`] 的总软上限约束
    /// （且永不删除）。与上游 `进度日志保留等级` 0..=3 的映射为 0/100/200/300。
    pub progress_log_keep: usize,
    /// 队列页任务名称下方是否显示最新日志行（3FUI `编码队列显示最新日志行`，默认显示）。
    pub show_latest_log: bool,
    /// 任务日志窗口是否显示任务性能计数器（3FUI `任务日志性能计数器`，默认显示）。
    pub log_performance: bool,
    /// 指定处理器核心（3FUI `指定处理器核心`；性能调度页 `MTB_处理器线程`
    /// `Form_v6_设置_性能调度.Designer.vb:243`）：逗号分隔的 CPU 序号（如 `0,2,4`），
    /// 空串 = 不限制。3FUI 通过 `Process.ProcessorAffinity` 应用，并注明「仅对新任务生效」。
    pub processor_affinity: String,
    /// 是否启用编码队列自恢复（3FUI `启用编码队列自恢复`，默认开启）。
    ///
    /// 关闭时由引擎停止写入并删除队列缓存文件；旧配置缺字段时按 `true` 加载。
    pub self_recovery_enabled: bool,
}

impl Default for QueueSettings {
    fn default() -> Self {
        Self {
            concurrency: 1,
            auto_start: true,
            // 3FUI `编码队列刷新速度` 默认索引 2 = {200,500,1000,2000,3000}[2]。
            refresh_interval_ms: QUEUE_REFRESH_INTERVAL_OPTIONS_MS[2],
            // 3FUI `任务日志保留行数选项` 默认索引 1 = 500 行。
            log_keep: QUEUE_LOG_KEEP_OPTIONS[1],
            // 3FUI 6.6.2 `进度日志保留等级` 默认索引 0 = 关闭。
            progress_log_keep: QUEUE_PROGRESS_LOG_KEEP_OPTIONS[0],
            show_latest_log: true,
            log_performance: true,
            processor_affinity: String::new(),
            self_recovery_enabled: true,
        }
    }
}

impl QueueSettings {
    /// 解析 `processor_affinity` 为 CPU 序号列表（3FUI 用逗号分隔；这里也容忍空格/分号/
    /// 全角逗号，非法项忽略，空串 = 空列表 = 不限制）。
    pub fn processor_affinity_cores(&self) -> Vec<u32> {
        self.processor_affinity
            .split([',', '，', ';', '；', ' ', '\t'])
            .filter_map(|part| part.trim().parse::<u32>().ok())
            .collect()
    }
}

/// 通知的定时免打扰跨度（3FUI `FFmpeg错误退出提示暂停至` 的「今日 / 本月」两档）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NoticeSnoozeSpan {
    /// 到本地当天结束（次日 00:00）。
    Today,
    /// 到本地当月结束（下月 1 日 00:00）。
    ThisMonth,
}

/// 计算「本地当天/当月结束」的 unix 秒截止时间（不含）：截止时刻起恢复提示。
///
/// 使用本机 UTC 偏移（复用 `command::output::local_utc_offset_seconds`，不引入 chrono）；
/// 若截止时刻处于夏令时切换边界，偏移可能不同，这里按边界时刻的偏移重算一次。
pub fn notice_snooze_deadline(now: SystemTime, span: NoticeSnoozeSpan) -> i64 {
    let now_unix = unix_seconds(now);
    let offset = local_utc_offset_seconds(now);
    let first = notice_snooze_deadline_at(now_unix, offset, span);
    // 边界时刻的本地偏移可能因 DST 与当前不同；用边界时刻偏移再算一次。
    let boundary = if first >= 0 {
        UNIX_EPOCH + Duration::from_secs(first as u64)
    } else {
        UNIX_EPOCH - Duration::from_secs(first.unsigned_abs())
    };
    let boundary_offset = local_utc_offset_seconds(boundary);
    if boundary_offset == offset {
        first
    } else {
        notice_snooze_deadline_at(now_unix, boundary_offset, span)
    }
}

/// 指定本地 UTC 偏移（秒）的截止时间计算（纯函数，便于跨时区单测）。
///
/// 返回值为最早恢复提示的 unix 秒：本地次日/下月 1 日 00:00 对应的 UTC 时刻。
pub fn notice_snooze_deadline_at(
    now_unix: i64,
    offset_seconds: i32,
    span: NoticeSnoozeSpan,
) -> i64 {
    let local_seconds = now_unix + i64::from(offset_seconds);
    let local_days = local_seconds.div_euclid(86_400);
    let boundary_days = match span {
        NoticeSnoozeSpan::Today => local_days + 1,
        NoticeSnoozeSpan::ThisMonth => {
            let (year, month, _) = civil_from_days(local_days);
            if month == 12 {
                days_from_civil(year + 1, 1, 1)
            } else {
                days_from_civil(year, month + 1, 1)
            }
        }
    };
    boundary_days * 86_400 - i64::from(offset_seconds)
}

/// Unix 秒（`SystemTime` 早于纪元时为负）。
fn unix_seconds(now: SystemTime) -> i64 {
    match now.duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs() as i64,
        Err(error) => -(error.duration().as_secs() as i64),
    }
}

/// 自 1970-01-01 起的天数 → `(年, 月, 日)`（Howard Hinnant `civil_from_days`）。
fn civil_from_days(days_since_epoch: i64) -> (i64, u32, u32) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_prime + 2) / 5 + 1) as u32;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    };
    (if month <= 2 { year + 1 } else { year }, month as u32, day)
}

/// `(年, 月, 日)` → 自 1970-01-01 起的天数（Howard Hinnant `days_from_civil`）。
fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = (i64::from(month) + 9) % 12;
    let day_of_year = (153 * month_prime + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// 有任务运行时系统保持的状态（3FUI `有任务时系统保持状态选项`，默认 0）。
///
/// 3FUI 通过 Win32 `SetThreadExecutionState` 实现（`功能/编码任务_v6.vb:912-928`）：
/// - 0 = `ES_CONTINUOUS | ES_SYSTEM_REQUIRED`（阻止系统休眠，默认）；
/// - 1 = 再加 `ES_DISPLAY_REQUIRED`（阻止显示器超时关闭）；
/// - 2 = 仅 `ES_CONTINUOUS`（默认状态，不推荐）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SystemStateWhileRunning {
    /// 0 = 阻止系统休眠（默认）。
    #[default]
    PreventSleep,
    /// 1 = 阻止显示器超时关闭。
    PreventDisplaySleep,
    /// 2 = 默认状态（不推荐）。
    Default,
}

impl SystemStateWhileRunning {
    /// 由 3FUI 数值（0/1/2）恢复；未知值按默认「阻止系统休眠」处理。
    pub fn from_i32(value: i32) -> Self {
        match value {
            1 => Self::PreventDisplaySleep,
            2 => Self::Default,
            _ => Self::PreventSleep,
        }
    }

    /// 3FUI 数值。
    pub fn as_i32(self) -> i32 {
        match self {
            Self::PreventSleep => 0,
            Self::PreventDisplaySleep => 1,
            Self::Default => 2,
        }
    }
}

/// 任务名称混淆（3FUI `任务名称混淆`，默认 0）。
///
/// 3FUI 在任务入队时套用（`功能/编码队列_v6.vb:76-85,279,307`）：
/// - 0 = 默认（不混淆）；
/// - 1 = 「我请来了喵喵星神」：整名逐字符替换为「喵」；
/// - 2 = 「华强买瓜宇宙」：从固定台词表里随机取一句作为任务名。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TaskNameObfuscation {
    /// 0 = 默认。
    #[default]
    None,
    /// 1 = 喵化（长度不变）。
    Neko,
    /// 2 = 华强买瓜宇宙台词。
    Huaqiang,
}

impl TaskNameObfuscation {
    /// 由 3FUI 数值（0/1/2）恢复；未知值按默认「不混淆」处理。
    pub fn from_i32(value: i32) -> Self {
        match value {
            1 => Self::Neko,
            2 => Self::Huaqiang,
            _ => Self::None,
        }
    }

    /// 3FUI 数值。
    pub fn as_i32(self) -> i32 {
        match self {
            Self::None => 0,
            Self::Neko => 1,
            Self::Huaqiang => 2,
        }
    }
}

/// 失败/停止后对已报废输出的处理方式（3FUI `任务失败自动删除输出文件` 三态）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FailedOutputDelete {
    /// 0 = 删除到回收站（默认；Linux 无回收站能力时回退永久删除）。
    #[default]
    RecycleBin,
    /// 1 = 永久删除。
    Permanently,
    /// 2 = 什么都不做。
    DoNothing,
}

impl FailedOutputDelete {
    /// 由 3FUI 数值（0/1/2）恢复；未知值按默认「回收站」处理。
    pub fn from_i32(value: i32) -> Self {
        match value {
            1 => Self::Permanently,
            2 => Self::DoNothing,
            _ => Self::RecycleBin,
        }
    }

    /// 3FUI 数值。
    pub fn as_i32(self) -> i32 {
        match self {
            Self::RecycleBin => 0,
            Self::Permanently => 1,
            Self::DoNothing => 2,
        }
    }

    /// Web 端生效值：Web 不提供「删除到回收站」，旧配置里的回收站按彻底删除显示/处理。
    ///
    /// 桌面端仍保留三态（默认回收站），不经过本映射。
    #[must_use]
    pub fn web_effective(self) -> Self {
        match self {
            Self::RecycleBin => Self::Permanently,
            Self::Permanently => Self::Permanently,
            Self::DoNothing => Self::DoNothing,
        }
    }
}

/// 行为设置。
///
/// 反序列化使用自定义实现（见本文件 `impl<'de> Deserialize<'de> for BehaviorSettings`），
/// 以兼容 v0.3.x 的旧字段 `behavior.delete_failed_output`（bool，已由三态
/// [`BehaviorSettings::failed_output_delete`] 取代）与已删除的死设置
/// `behavior.log_to_file`、`behavior.reset_panel_on_return`、
/// `behavior.open_standalone_panel_in_preset_manager`（旧 JSON 中的这些键被忽略，不写回）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BehaviorSettings {
    /// 任务失败/停止后已报废输出的处理方式（3FUI `任务失败自动删除输出文件`：默认 0=回收站）。
    pub failed_output_delete: FailedOutputDelete,
    /// 任务完成时是否播放提示音（3FUI 默认开启）。
    pub play_finished_sound: bool,
    /// 有任务时系统保持的状态（3FUI `有任务时系统保持状态选项`，默认 0=阻止系统休眠）。
    pub system_state_while_running: SystemStateWhileRunning,
    /// 任务名称混淆（3FUI `任务名称混淆`，默认不混淆；入队时套用）。
    pub task_name_obfuscation: TaskNameObfuscation,
}

impl Default for BehaviorSettings {
    fn default() -> Self {
        Self {
            failed_output_delete: FailedOutputDelete::default(),
            // 3FUI `提示音选项` 默认 0 = 启用提示音。
            play_finished_sound: true,
            // 3FUI `设置_v6.vb:41-46` 默认均为 0。
            system_state_while_running: SystemStateWhileRunning::default(),
            task_name_obfuscation: TaskNameObfuscation::default(),
        }
    }
}

/// [`BehaviorSettings`] 的兼容反序列化中间表示（旧字段只读不写）。
#[derive(Debug, Deserialize)]
#[serde(default)]
struct BehaviorSettingsDe {
    /// v0.3.x 旧布尔开关：true = 永久删除、false = 不删除；仅用于迁移。
    delete_failed_output: Option<bool>,
    /// 新三态字段；`None` 表示旧 JSON 中缺失（好回退到旧 bool 或默认值）。
    failed_output_delete: Option<FailedOutputDelete>,
    /// 任务完成/失败提示音开关。
    play_finished_sound: bool,
    /// 有任务时系统保持的状态（u4 新增；旧 JSON 缺失时用默认值）。
    system_state_while_running: SystemStateWhileRunning,
    /// 任务名称混淆（新增）。
    task_name_obfuscation: TaskNameObfuscation,
}

impl Default for BehaviorSettingsDe {
    fn default() -> Self {
        Self {
            delete_failed_output: None,
            failed_output_delete: None,
            play_finished_sound: true,
            system_state_while_running: SystemStateWhileRunning::default(),
            task_name_obfuscation: TaskNameObfuscation::default(),
        }
    }
}

impl<'de> Deserialize<'de> for BehaviorSettings {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let raw = BehaviorSettingsDe::deserialize(deserializer)?;
        // v0.3.8 的 Settings.json 会**同时**写出旧 bool `delete_failed_output` 与新三态
        // `failed_output_delete`（三态默认 recycle_bin）。迁移规则（三态数值语义对齐 3FUI
        // `功能/设置_v6.vb:47,466` + `功能/编码任务_v6.vb:873-880`：0=回收站 / 1=彻底删除 /
        // 其它=什么都不做）：
        // - 旧 bool=true（旧版显式开启永久删除）→ 三态 1（永久）；
        // - 旧 bool=false 且三态为默认 0 → 保持 0（回收站）；
        // - 旧 bool=false 且三态显式非 0 → 以三态为准；
        // - 只有旧 bool（v0.3.7 及更早）→ true=永久、false=什么都不做；
        // - 都没有 → 3FUI 默认 0（回收站）。
        let failed_output_delete = match (raw.failed_output_delete, raw.delete_failed_output) {
            (Some(_value), Some(true)) => FailedOutputDelete::Permanently,
            (Some(value), Some(false)) | (Some(value), None) => value,
            (None, Some(true)) => FailedOutputDelete::Permanently,
            (None, Some(false)) => FailedOutputDelete::DoNothing,
            (None, None) => FailedOutputDelete::default(),
        };
        Ok(Self {
            failed_output_delete,
            play_finished_sound: raw.play_finished_sound,
            system_state_while_running: raw.system_state_while_running,
            task_name_obfuscation: raw.task_name_obfuscation,
        })
    }
}

/// 自定义视频编码器配置。
///
/// 兼容 3FUI 旧格式（纯字符串数组）的反序列化；
/// 结构为扩展后的文本显示名 + 实际命令行名 + 可选附加参数。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct CustomVideoEncoder {
    /// UI 中显示的名称。
    pub display_name: String,
    /// 传给 ffmpeg `-c:v` 的命令行名（如 `libx264`）。
    pub command_name: String,
    /// 默认附加参数（如 `-preset medium`）。
    pub params: Vec<String>,
}

impl CustomVideoEncoder {
    /// 构造一个自定义视频编码器（无附加参数）。
    pub fn new(display_name: impl Into<String>, command_name: impl Into<String>) -> Self {
        Self {
            display_name: display_name.into(),
            command_name: command_name.into(),
            params: Vec::new(),
        }
    }

    /// 补齐/裁剪字段：显示名与命令行名互为回退，空条目返回 `None`。
    fn normalized(mut self) -> Option<Self> {
        self.display_name = self.display_name.trim().to_owned();
        self.command_name = self.command_name.trim().to_owned();
        if self.display_name.is_empty() && self.command_name.is_empty() {
            return None;
        }
        if self.display_name.is_empty() {
            self.display_name = self.command_name.clone();
        }
        if self.command_name.is_empty() {
            self.command_name = self.display_name.clone();
        }
        self.params = self
            .params
            .into_iter()
            .map(|param| param.trim().to_owned())
            .filter(|param| !param.is_empty())
            .collect();
        Some(self)
    }
}

/// 自定义编码器的兼容反序列化表示（3FUI 旧格式为纯字符串数组）。
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum CustomVideoEncoderRepr {
    /// 3FUI 旧格式：`"libx264"`（显示名 = 命令行名，无附加参数）。
    Name(String),
    /// ffmpegfreeui-rs 新格式：`{"display_name": "...", "command_name": "...", "params": [...]}`。
    Object(CustomVideoEncoder),
}

/// 反序列化 `Settings.custom_video_encoders`：同时接受 3FUI 的字符串数组与对象数组。
fn deserialize_custom_video_encoders<'de, D>(
    deserializer: D,
) -> Result<Vec<CustomVideoEncoder>, D::Error>
where
    D: Deserializer<'de>,
{
    let raw = Vec::<CustomVideoEncoderRepr>::deserialize(deserializer)?;
    let mut encoders = Vec::with_capacity(raw.len());
    for item in raw {
        let encoder = match item {
            CustomVideoEncoderRepr::Name(name) => {
                let name = name.trim();
                if name.is_empty() {
                    None
                } else {
                    Some(CustomVideoEncoder::new(name, name))
                }
            }
            CustomVideoEncoderRepr::Object(encoder) => encoder.normalized(),
        };
        if let Some(encoder) = encoder {
            encoders.push(encoder);
        }
    }
    Ok(encoders)
}

/// 全局设置。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// schema 版本。
    pub version: u32,
    /// 界面设置。
    pub ui: UiSettings,
    /// FFmpeg 版本管理（自定义目录与按功能分配）。
    ///
    /// 字段级容错：缺失/null/非对象/内部坏字段均只影响本字段，不回退整份设置。
    #[serde(default, deserialize_with = "deserialize_ffmpeg_version_settings")]
    pub ffmpeg_versions: FfmpegVersionSettings,
    /// 队列设置。
    pub queue: QueueSettings,
    /// 行为设置。
    pub behavior: BehaviorSettings,
    /// 用户点过「不再提示」的通知 key 列表（稳定排序去重，旧 Settings.json 缺字段为空）。
    ///
    /// 只存放可安全抑制的提示性通知 key；错误/关键警告不应写入。查询/记录请用
    /// [`Settings::is_notice_suppressed`] / [`Settings::suppress_notice`]。
    pub suppressed_notices: Vec<String>,
    /// 定时免打扰：通知 key → 恢复提示的 unix 秒截止时间（不含；3FUI 6.6.2 新增）。
    ///
    /// 只记录「今日/本月」两类临时免打扰；永久免打扰仍写入
    /// [`Settings::suppressed_notices`]。旧 Settings.json 缺字段时为空表；过期项由
    /// [`Settings::normalize_snoozed_notices`] 清理。查询/记录请用
    /// [`Settings::is_notice_silenced`] / [`Settings::snooze_notice`]。
    pub snoozed_notices: BTreeMap<String, i64>,
    /// 自定义视频编码器列表。
    ///
    /// serde 兼容两种表示：
    /// - 3FUI 旧格式：`["libx264", "libx265"]`（显示名 = 命令行名、无附加参数）；
    /// - ffmpegfreeui-rs 新格式：`[{"display_name": "...", "command_name": "...", "params": [...]}]`；
    ///   混合数组也可读。写出统一为新格式。
    #[serde(default, deserialize_with = "deserialize_custom_video_encoders")]
    pub custom_video_encoders: Vec<CustomVideoEncoder>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            version: SETTINGS_VERSION,
            ui: UiSettings::default(),
            ffmpeg_versions: FfmpegVersionSettings::default(),
            queue: QueueSettings::default(),
            behavior: BehaviorSettings::default(),
            suppressed_notices: Vec::new(),
            snoozed_notices: BTreeMap::new(),
            custom_video_encoders: Vec::new(),
        }
    }
}

impl Settings {
    /// 从 JSON 文本反序列化（容忍 UTF-8 BOM；未知字段忽略，缺失字段用默认值）。
    pub fn from_json(text: &str) -> Result<Self, serde_json::Error> {
        serde_json::from_str(strip_utf8_bom(text))
    }

    /// 序列化为带缩进的 JSON 文本（UTF-8、无 BOM）。
    pub fn to_json_pretty(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// Web 端默认设置：没有「删除到回收站」选项，失败输出默认「彻底删除」。
    ///
    /// 其它字段与 [`Settings::default`]（桌面默认）一致；仅用于 Web 服务首次创建
    /// `Settings.json` 或显示/保存 Web 生效设置。
    #[must_use]
    pub fn web_default() -> Self {
        Self {
            behavior: BehaviorSettings {
                failed_output_delete: FailedOutputDelete::Permanently,
                ..BehaviorSettings::default()
            },
            ..Self::default()
        }
    }

    /// Web 端生效设置：把旧配置的三态投影为 Web 语义（回收站 → 彻底删除）。
    ///
    /// 不修改磁盘文件；Web 设置服务/客户端读取后以本映射显示与处理，写回时落盘为
    /// [`FailedOutputDelete::Permanently`] 或 [`FailedOutputDelete::DoNothing`]。
    #[must_use]
    pub fn web_effective(&self) -> Self {
        let mut settings = self.clone();
        settings.behavior.failed_output_delete =
            settings.behavior.failed_output_delete.web_effective();
        settings
    }

    /// 该通知 key 是否已被用户「不再提示」。
    ///
    /// 空 key 视为未抑制；查询时对 key 做 trim（与 [`Settings::suppress_notice`] 一致）。
    #[must_use]
    pub fn is_notice_suppressed(&self, key: &str) -> bool {
        let key = key.trim();
        !key.is_empty()
            && self
                .suppressed_notices
                .iter()
                .any(|suppressed| suppressed == key)
    }

    /// 记录「不再提示」通知 key（trim、忽略空/重复、稳定排序）；返回是否新增。
    pub fn suppress_notice(&mut self, key: &str) -> bool {
        let key = key.trim();
        if key.is_empty() || self.is_notice_suppressed(key) {
            return false;
        }
        self.suppressed_notices.push(key.to_owned());
        self.suppressed_notices.sort();
        self.suppressed_notices.dedup();
        true
    }

    /// 规范化「不再提示」列表（trim、去空、去重、稳定排序）；返回是否发生修改。
    pub fn normalize_suppressed_notices(&mut self) -> bool {
        let before = self.suppressed_notices.clone();
        let mut normalized: Vec<String> = before
            .iter()
            .map(|key| key.trim().to_owned())
            .filter(|key| !key.is_empty())
            .collect();
        normalized.sort();
        normalized.dedup();
        self.suppressed_notices = normalized;
        self.suppressed_notices != before
    }

    /// 该通知 key 是否处于定时免打扰窗口内（`until > now`；空 key 视为否）。
    #[must_use]
    pub fn is_notice_snoozed(&self, key: &str, now: SystemTime) -> bool {
        let key = key.trim();
        if key.is_empty() {
            return false;
        }
        self.snoozed_notices
            .get(key)
            .is_some_and(|until| *until > unix_seconds(now))
    }

    /// 该通知 key 是否被永久抑制或处于定时免打扰窗口内（当前时刻）。
    #[must_use]
    pub fn is_notice_silenced(&self, key: &str) -> bool {
        self.is_notice_silenced_at(key, SystemTime::now())
    }

    /// 同 [`Settings::is_notice_silenced`]，显式指定当前时刻（便于单测）。
    #[must_use]
    pub fn is_notice_silenced_at(&self, key: &str, now: SystemTime) -> bool {
        self.is_notice_suppressed(key) || self.is_notice_snoozed(key, now)
    }

    /// 按「今日/本月」记录定时免打扰（截止到本地日/月边界）；返回是否新增/更新。
    pub fn snooze_notice(&mut self, key: &str, span: NoticeSnoozeSpan) -> bool {
        self.snooze_notice_until(key, notice_snooze_deadline(SystemTime::now(), span))
    }

    /// 记录指定 unix 秒截止时间（exclusive）的定时免打扰；空 key 忽略。
    ///
    /// 已过期的截止时间不写入，并移除既有记录；返回是否发生修改（新增/更新或移除）。
    pub fn snooze_notice_until(&mut self, key: &str, until_unix: i64) -> bool {
        let key = key.trim();
        if key.is_empty() {
            return false;
        }
        if until_unix <= unix_seconds(SystemTime::now()) {
            return self.snoozed_notices.remove(key).is_some();
        }
        self.snoozed_notices.insert(key.to_owned(), until_unix) != Some(until_unix)
    }

    /// 移除指定 key 的定时免打扰；返回是否确有记录被移除。
    pub fn clear_notice_snooze(&mut self, key: &str) -> bool {
        self.snoozed_notices.remove(key.trim()).is_some()
    }

    /// 规范化定时免打扰表（trim key、去空、清理已过期项）；返回是否发生修改。
    ///
    /// `BTreeMap` 天然按 key 排序，无需额外排序。
    pub fn normalize_snoozed_notices(&mut self, now: SystemTime) -> bool {
        let now_unix = unix_seconds(now);
        let before = self.snoozed_notices.clone();
        let mut normalized = BTreeMap::new();
        for (key, until) in &self.snoozed_notices {
            let key = key.trim();
            if !key.is_empty() && *until > now_unix {
                normalized.insert(key.to_owned(), *until);
            }
        }
        let changed = normalized != before;
        self.snoozed_notices = normalized;
        changed
    }
}

/// 3FUI `Settings.json` 导入结果。
#[derive(Debug, Clone, PartialEq)]
pub struct SettingsImport {
    /// 迁移后的 ffmpegfreeui-rs 设置（未导入的 3FUI 项使用 ffmpegfreeui-rs 默认值）。
    pub settings: Settings,
    /// 警告列表：无法迁移/被忽略的 3FUI 设置项、类型不匹配、以及校验修正说明。
    pub warnings: Vec<String>,
}

/// 3FUI `Settings.json` 中可迁移到 ffmpegfreeui-rs 的字段。
const F3UI_SETTINGS_IMPORTED_KEYS: &[&str] = &[
    "字体",
    "替代进程文件名",
    "工作目录",
    "FFmpeg自定义目录",
    "FFmpeg功能分配",
    "启用编码队列自恢复",
    "界面主题",
    "指定处理器核心",
    "有任务时系统保持状态选项",
    "混淆任务名称",
    "自动同时运行任务数量选项",
];

impl Settings {
    /// 从 3FUI 的 `Settings.json` 文本导入设置。
    ///
    /// 3FUI 与本程序的设置模型差异很大：这里只迁移有对应语义的字段——
    /// - `字体` → [`UiSettings::font`]；
    /// - `FFmpeg自定义目录` → [`FfmpegVersionSettings::custom_dirs`]（仅字符串项，trim 后非空；
    ///   保持数组顺序，不检查存在性）；
    /// - `FFmpeg功能分配` → [`FfmpegVersionSettings::feature_assignments`]（键为中文功能名或
    ///   本项目稳定 id；未知功能名/非字符串值忽略并警告；空白值视为未分配）；
    /// - `启用编码队列自恢复` → [`QueueSettings::self_recovery_enabled`]；
    /// - `界面主题` → [`UiSettings::theme`]（3FUI 0=跟随 Windows、1=浅色、2=深色，默认 2）；
    /// - `指定处理器核心` → [`QueueSettings::processor_affinity`]；
    /// - `有任务时系统保持状态选项` → [`BehaviorSettings::system_state_while_running`]；
    /// - `混淆任务名称` → [`BehaviorSettings::task_name_obfuscation`]；
    /// - `自动同时运行任务数量选项`（0..=9）→ [`QueueSettings::concurrency`]（索引 + 1）。
    ///
    /// 旧字段 `替代进程文件名` 与 `工作目录` 不再导入为旧路径/工作目录：v0.11.0 已移除手动
    /// 组件路径设置与工作目录，出现时仅写入移除警告（指向「FFmpeg 版本管理」）。
    /// 其余字段（图形/LakeUI/更新/Agent 等）无法迁移，逐个写入 [`SettingsImport::warnings`]。
    /// 导入后会执行 [`Settings::validate_and_fix`] 并把修正说明追加到警告列表。
    pub fn from_3fui_settings_json(text: &str) -> Result<SettingsImport, SettingsError> {
        let text = strip_utf8_bom(text);
        let value: serde_json::Value = serde_json::from_str(text)?;
        let object = value
            .as_object()
            .ok_or_else(|| SettingsError::Import("根节点不是 JSON 对象".to_owned()))?;

        let mut settings = Settings::default();
        let mut warnings = Vec::new();

        match object.get("字体") {
            Some(serde_json::Value::String(font)) => {
                let font = font.trim();
                if !font.is_empty() {
                    settings.ui.font = font.to_owned();
                }
            }
            Some(serde_json::Value::Null) | None => {}
            Some(_) => {
                warnings.push("旧版设置「字体」不是字符串，已忽略（字体保持默认）".to_owned())
            }
        }

        // 旧版手动组件路径与工作目录已被移除：不再导入为旧路径，只提示用户到新页面配置。
        if object.contains_key("替代进程文件名") {
            warnings.push(
                "旧版设置「替代进程文件名」已移除：v0.11.0 不再支持手动组件路径设置，\
                 请在「FFmpeg 版本管理」中配置 FFmpeg 目录"
                    .to_owned(),
            );
        }
        if object.contains_key("工作目录") {
            warnings.push(
                "旧版设置「工作目录」已移除：子进程改为继承应用当前目录，不再使用工作目录设置"
                    .to_owned(),
            );
        }

        // 6.6.11+ 的 FFmpeg 版本管理字段。
        match object.get("FFmpeg自定义目录") {
            Some(serde_json::Value::Array(items)) => {
                for item in items {
                    match item {
                        serde_json::Value::String(dir) => {
                            let dir = dir.trim();
                            if !dir.is_empty() {
                                settings.ffmpeg_versions.custom_dirs.push(dir.to_owned());
                            }
                        }
                        _ => warnings
                            .push("旧版设置「FFmpeg自定义目录」包含非字符串项，已忽略".to_owned()),
                    }
                }
            }
            Some(serde_json::Value::Null) | None => {}
            Some(_) => {
                warnings.push("旧版设置「FFmpeg自定义目录」不是字符串数组，已忽略".to_owned())
            }
        }

        match object.get("FFmpeg功能分配") {
            Some(serde_json::Value::Object(map)) => {
                for (name, value) in map {
                    let Some(feature) = FfmpegFeature::from_3fui_name(name)
                        .or_else(|| FfmpegFeature::from_id(name))
                    else {
                        warnings.push(format!(
                            "旧版设置「FFmpeg功能分配」包含未知功能「{name}」，已忽略"
                        ));
                        continue;
                    };
                    match value {
                        serde_json::Value::String(dir) => {
                            let dir = dir.trim();
                            if dir.is_empty() {
                                settings.ffmpeg_versions.set_feature_dir(feature, None);
                            } else {
                                settings.ffmpeg_versions.set_feature_dir(feature, Some(dir));
                            }
                        }
                        _ => warnings.push(format!(
                            "旧版设置「FFmpeg功能分配」的「{name}」不是字符串，已忽略"
                        )),
                    }
                }
            }
            Some(serde_json::Value::Null) | None => {}
            Some(_) => warnings.push("旧版设置「FFmpeg功能分配」不是对象，已忽略".to_owned()),
        }

        match object.get("启用编码队列自恢复") {
            Some(serde_json::Value::Bool(enabled)) => {
                settings.queue.self_recovery_enabled = *enabled;
            }
            Some(serde_json::Value::Null) | None => {}
            Some(_) => {
                warnings.push("旧版设置「启用编码队列自恢复」不是布尔值，已保持默认开启".to_owned())
            }
        }

        // 3FUI `功能/设置_v6.vb:28-29`：0=跟随 Windows、1=始终浅色、2=始终深色（默认 2）。
        match object.get("界面主题") {
            Some(serde_json::Value::Number(index)) => match index.as_i64() {
                Some(0) => settings.ui.theme = ThemeMode::System,
                Some(1) => settings.ui.theme = ThemeMode::Light,
                Some(2) => settings.ui.theme = ThemeMode::Dark,
                Some(other) => warnings.push(format!(
                    "旧版设置「界面主题」={other} 超出 0/1/2，已保持默认深色"
                )),
                None => warnings.push("旧版设置「界面主题」不是整数，已保持默认深色".to_owned()),
            },
            Some(serde_json::Value::Null) | None => {}
            Some(_) => warnings.push("旧版设置「界面主题」不是整数，已保持默认深色".to_owned()),
        }

        // 下列新增项在 3FUI Settings.json 中都是整数索引（0 起）或纯字符串；旧配置缺少时保持默认。
        let import_index = |key: &str, warnings: &mut Vec<String>| -> Option<i64> {
            match object.get(key) {
                Some(serde_json::Value::Number(index)) => match index.as_i64() {
                    Some(value) => Some(value),
                    None => {
                        warnings.push(format!("旧版设置「{key}」不是整数，已忽略"));
                        None
                    }
                },
                Some(serde_json::Value::Null) | None => None,
                Some(_) => {
                    warnings.push(format!("旧版设置「{key}」不是整数，已忽略"));
                    None
                }
            }
        };

        if let Some(value) = import_index("有任务时系统保持状态选项", &mut warnings) {
            if (0..=2).contains(&value) {
                settings.behavior.system_state_while_running =
                    SystemStateWhileRunning::from_i32(value as i32);
            } else {
                warnings.push(format!(
                    "旧版设置「有任务时系统保持状态选项」={value} 超出 0/1/2，已保持默认"
                ));
            }
        }

        if let Some(value) = import_index("混淆任务名称", &mut warnings) {
            if (0..=2).contains(&value) {
                settings.behavior.task_name_obfuscation =
                    TaskNameObfuscation::from_i32(value as i32);
            } else {
                warnings.push(format!(
                    "旧版设置「混淆任务名称」={value} 超出 0/1/2，已保持默认"
                ));
            }
        }

        if let Some(value) = import_index("自动同时运行任务数量选项", &mut warnings) {
            if (0..=9).contains(&value) {
                settings.queue.concurrency = value as u32 + 1;
            } else {
                warnings.push(format!(
                    "旧版设置「自动同时运行任务数量选项」={value} 超出 0..=9，已保持默认 1 个任务"
                ));
            }
        }

        match object.get("指定处理器核心") {
            Some(serde_json::Value::String(cores)) => {
                let cores = cores.trim();
                if !cores.is_empty() {
                    settings.queue.processor_affinity = cores.to_owned();
                }
            }
            Some(serde_json::Value::Null) | None => {}
            Some(_) => warnings.push("旧版设置「指定处理器核心」不是字符串，已忽略".to_owned()),
        }

        for key in object.keys() {
            if !F3UI_SETTINGS_IMPORTED_KEYS.contains(&key.as_str()) {
                warnings.push(format!(
                    "旧版设置「{key}」在 ffmpegfreeui-rs 中没有对应项，已忽略"
                ));
            }
        }

        warnings.extend(settings.validate_and_fix());
        Ok(SettingsImport { settings, warnings })
    }

    /// 校验并修正设置（原地修改），返回说明列表。
    ///
    /// 规则：
    /// - 队列并发 clamp 到 `1..=10`；刷新间隔/日志保留归一化到 3FUI 候选档；
    /// - 新版本字段：写 `version = SETTINGS_VERSION`；版本管理字段仅清理空白自定义目录项与
    ///   已知功能的空白分配键（保持顺序/未知键/目录值原样），不做存在性校验（由版本管理页
    ///   显示不可用并在任务/工具启动时报错）。
    /// - 旧 `paths` 字段已移除：读取时由 serde 忽略，不迁移、不回退默认。
    pub fn validate_and_fix(&mut self) -> Vec<String> {
        let mut warnings = Vec::new();

        if self.queue.concurrency < 1 {
            warnings.push(format!(
                "并发任务数 {} 无效，已修正为 1",
                self.queue.concurrency
            ));
            self.queue.concurrency = 1;
        } else if self.queue.concurrency > 10 {
            warnings.push(format!(
                "并发任务数 {} 超过上限，已修正为 10",
                self.queue.concurrency
            ));
            self.queue.concurrency = 10;
        }

        // 3FUI 的刷新速度/日志保留是「候选索引」，只存在 5 档/4 档；旧版设置页允许任意值，
        // 这里把越界值归一化到默认档（与队列页/桥的运行时回退语义一致）。
        if !QUEUE_REFRESH_INTERVAL_OPTIONS_MS.contains(&self.queue.refresh_interval_ms) {
            warnings.push(format!(
                "队列刷新间隔 {} ms 不在支持的 5 档（200/500/1000/2000/3000 ms）内，已修正为默认 {} ms",
                self.queue.refresh_interval_ms, QUEUE_REFRESH_INTERVAL_OPTIONS_MS[2]
            ));
            self.queue.refresh_interval_ms = QUEUE_REFRESH_INTERVAL_OPTIONS_MS[2];
        }
        if !QUEUE_LOG_KEEP_OPTIONS.contains(&self.queue.log_keep) {
            warnings.push(format!(
                "任务日志保留条数 {} 不在支持的 4 档（100/500/1000/不限制）内，已修正为默认 {}",
                self.queue.log_keep, QUEUE_LOG_KEEP_OPTIONS[1]
            ));
            self.queue.log_keep = QUEUE_LOG_KEEP_OPTIONS[1];
        }
        if !QUEUE_PROGRESS_LOG_KEEP_OPTIONS.contains(&self.queue.progress_log_keep) {
            warnings.push(format!(
                "进度日志保留条数 {} 不在支持的 4 档（关闭/100/200/300）内，已修正为默认关闭",
                self.queue.progress_log_keep
            ));
            self.queue.progress_log_keep = QUEUE_PROGRESS_LOG_KEEP_OPTIONS[0];
        }

        // 「不再提示」列表：手改/旧版本可能未排序或含空白项，静默规范化（不产生可见警告）。
        self.normalize_suppressed_notices();
        // 定时免打扰：清理空白/过期项（静默；不影响其它设置的校验结果）。
        self.normalize_snoozed_notices(SystemTime::now());

        // 版本记账：加载旧版本文件后由保存路径写为当前 schema 版本（不做旧字段迁移）。
        self.version = SETTINGS_VERSION;
        // 版本管理：空白自定义目录项移除（保持其它项顺序/原值）；已知功能的空白分配键移除；
        // 未知功能键保持原样（与「未知键保留并忽略」语义一致）。
        self.ffmpeg_versions
            .custom_dirs
            .retain(|dir| !dir.trim().is_empty());
        self.ffmpeg_versions
            .feature_assignments
            .retain(|key, dir| FfmpegFeature::from_id(key).is_none() || !dir.trim().is_empty());

        warnings
    }
}

/// 便携数据目录布局。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataPaths {
    /// 数据目录根。
    pub root: PathBuf,
    /// `Settings.json` 路径。
    pub settings_file: PathBuf,
    /// 预设目录（`Preset_v6/`）。
    pub preset_dir: PathBuf,
    /// 缓存目录（`Cache/`）。
    pub cache_dir: PathBuf,
    /// 日志目录（`Logs/`）。
    pub log_dir: PathBuf,
    /// 运行时临时目录（`tmp/`）：便携化后所有运行时临时文件都在这里，不再写系统 TEMP。
    pub tmp_dir: PathBuf,
}

impl DataPaths {
    /// 解析数据目录：`cli_root` > `FFMPEGFREEUI_RS_DATA_DIR`（兼容 `FFMPEG_GUI_DATA_DIR`）
    /// > 可执行文件目录/`data`。
    pub fn resolve(cli_root: Option<&Path>) -> Self {
        if let Some(root) = cli_root {
            return Self::from_root(root);
        }
        if let Some(root) = env_data_root() {
            return Self::from_root(root);
        }
        Self::from_root(Self::default_root())
    }

    /// 由根目录推导全部子路径。
    pub fn from_root(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        Self {
            settings_file: root.join(SETTINGS_FILE_NAME),
            preset_dir: root.join(PRESET_DIR_NAME),
            cache_dir: root.join(CACHE_DIR_NAME),
            log_dir: root.join(LOG_DIR_NAME),
            tmp_dir: runtime_tmp_dir_for_root(&root),
            root,
        }
    }

    /// 默认数据目录：可执行文件所在目录下的 `data/`；取不到时退化为相对路径 `data`。
    pub fn default_root() -> PathBuf {
        std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(|dir| dir.join("data")))
            .unwrap_or_else(|| PathBuf::from("data"))
    }

    /// 创建数据目录及其子目录（含运行时临时目录 `tmp/`）。
    ///
    /// 首次调用还会执行一次便携化启动清理：删除旧版本残留在系统临时目录里的
    /// `ffmpegfreeui-rs*` 条目，以及 `<数据目录>/tmp` 里过期的孤儿临时文件
    /// （见 [`crate::portable_temp::purge_at_startup`]；每进程一次，失败不影响启动）。
    pub fn ensure_dirs(&self) -> Result<(), SettingsError> {
        for dir in [
            &self.root,
            &self.preset_dir,
            &self.cache_dir,
            &self.log_dir,
            &self.tmp_dir,
        ] {
            std::fs::create_dir_all(dir).map_err(|source| SettingsError::CreateDir {
                path: dir.clone(),
                source,
            })?;
        }
        crate::portable_temp::purge_at_startup(&self.root, &self.tmp_dir);
        Ok(())
    }

    /// 读取设置；文件不存在或损坏时返回默认设置（损坏时打印警告，不阻塞启动）。
    pub fn load_or_default(&self) -> Settings {
        let bytes = match std::fs::read(&self.settings_file) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Settings::default(),
            Err(err) => {
                eprintln!(
                    "[ffmpegfreeui-rs][警告] 读取设置失败，使用默认设置：{}（{err}）",
                    self.settings_file.display()
                );
                return Settings::default();
            }
        };
        let text = String::from_utf8_lossy(&bytes);
        match Settings::from_json(&text) {
            Ok(settings) => settings,
            Err(err) => {
                eprintln!(
                    "[ffmpegfreeui-rs][警告] 设置文件解析失败，使用默认设置：{}（{err}）",
                    self.settings_file.display()
                );
                Settings::default()
            }
        }
    }

    /// 原子保存设置（同目录临时文件 + rename；自动创建数据目录）。
    pub fn save_atomic(&self, settings: &Settings) -> Result<(), SettingsError> {
        self.ensure_dirs()?;
        let json = settings.to_json_pretty()?;
        write_atomic(&self.settings_file, json.as_bytes()).map_err(|source| SettingsError::Write {
            path: self.settings_file.clone(),
            source,
        })
    }
}

/// 进程级运行时临时目录覆盖（app 启动时用 `--data-dir` 解析结果注入）。
static RUNTIME_TMP_DIR: OnceLock<PathBuf> = OnceLock::new();

/// 由数据根推导运行时临时目录（纯函数：不读环境变量/可执行文件路径，便于单测）。
pub fn runtime_tmp_dir_for_root(root: impl Into<PathBuf>) -> PathBuf {
    root.into().join(TMP_DIR_NAME)
}

/// 注册进程级运行时临时目录（通常为 `DataPaths::tmp_dir`）；只有首次调用生效。
///
/// 用于 `--data-dir` 指定数据目录的场景：core/platform 的运行时临时文件通过
/// [`runtime_tmp_dir`] 读取该值，保证与数据目录一致。返回是否注册成功。
pub fn set_runtime_tmp_dir(dir: impl Into<PathBuf>) -> bool {
    RUNTIME_TMP_DIR.set(dir.into()).is_ok()
}

/// 进程级运行时临时目录：已注册值优先；否则按 `DataPaths::resolve(None)` 推导。
///
/// 默认结果是 `<可执行文件目录>/data/tmp`——便携版所有运行时临时文件都必须落在这里，
/// 不得使用 [`std::env::temp_dir`]（系统 TEMP 是旧版残留来源，启动时会被清理）。
pub fn runtime_tmp_dir() -> PathBuf {
    match RUNTIME_TMP_DIR.get() {
        Some(dir) => dir.clone(),
        None => runtime_tmp_dir_for_root(DataPaths::resolve(None).root),
    }
}

/// 用「同目录临时文件 + rename」原子替换写入。
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write as _;

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;

    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "ffmpegfreeui-rs-temp".to_owned());
    let temp_path = parent.join(format!(".{file_name}.tmp-{}", crate::runtime::process_id()));

    let result = (|| {
        let mut file = std::fs::File::create(&temp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        std::fs::rename(&temp_path, path)
    })();
    if result.is_err() {
        std::fs::remove_file(&temp_path).ok();
    }
    result
}

/// 读取数据目录环境变量（新名优先，兼容旧名）。
fn env_data_root() -> Option<PathBuf> {
    for key in [DATA_DIR_ENV, DATA_DIR_ENV_LEGACY] {
        if let Some(value) = std::env::var_os(key) {
            let path = PathBuf::from(value);
            if !path.as_os_str().is_empty() {
                return Some(path);
            }
        }
    }
    None
}

/// 去掉 UTF-8 BOM（3FUI 导出的部分文件带 BOM）。
fn strip_utf8_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 测试里逐个设置字段更直观

    use super::*;
    use crate::time::{SystemTime, UNIX_EPOCH};

    fn unique_temp_dir(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时间早于 UNIX_EPOCH")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-{tag}-{}-{nanos}",
            crate::runtime::process_id()
        ));
        std::fs::create_dir_all(&dir).expect("创建测试临时目录");
        dir
    }

    #[test]
    fn default_settings_roundtrip_keeps_values() {
        let settings = Settings::default();
        assert_eq!(settings.version, SETTINGS_VERSION);
        assert_eq!(settings.queue.concurrency, 1);
        assert!(settings.queue.auto_start);
        // 3FUI 6.5.2 默认：编码队列刷新速度索引 2 = 1000ms；日志保留索引 1 = 500 行。
        assert_eq!(settings.queue.refresh_interval_ms, 1000);
        assert_eq!(settings.queue.log_keep, 500);
        assert!(settings.queue.show_latest_log);
        assert!(settings.queue.log_performance);
        // 3FUI 默认：提示音开启、失败输出删除到回收站。
        assert!(settings.behavior.play_finished_sound);
        assert_eq!(
            settings.behavior.failed_output_delete,
            FailedOutputDelete::RecycleBin
        );
        assert_eq!(settings.ui.theme, ThemeMode::Dark);

        let json = settings.to_json_pretty().expect("序列化设置");
        let restored = Settings::from_json(&json).expect("反序列化设置");
        assert_eq!(restored, settings);

        // 容忍 BOM 与新增未知字段（向前兼容）
        let with_bom = "\u{feff}{\"version\":2,\"future_field\":1,\"queue\":{\"concurrency\":4}}";
        let tolerant = Settings::from_json(with_bom).expect("容忍 BOM/未知字段");
        assert_eq!(tolerant.version, 2);
        assert_eq!(tolerant.queue.concurrency, 4);
        assert!(tolerant.queue.auto_start);

        // save_atomic → load_or_default 走真实文件，且不残留临时文件
        let dir = unique_temp_dir("settings-roundtrip");
        let paths = DataPaths::from_root(&dir);
        paths.save_atomic(&settings).expect("原子保存设置");
        assert!(paths.settings_file.is_file());
        assert_eq!(paths.load_or_default(), settings);

        let mut edited = settings.clone();
        edited.queue.concurrency = 3;
        paths.save_atomic(&edited).expect("再次原子保存");
        assert_eq!(paths.load_or_default().queue.concurrency, 3);
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .expect("读取测试目录")
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "原子写不应留下临时文件");

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn queue_and_behavior_defaults_match_3fui_6_5_2() {
        // 3FUI `设置_v6.vb:37-50` 默认值；`设置_v6.vb:613-618` 提示音默认启用。
        assert_eq!(
            QUEUE_REFRESH_INTERVAL_OPTIONS_MS,
            [200, 500, 1000, 2000, 3000]
        );
        assert_eq!(QUEUE_LOG_KEEP_OPTIONS, [100, 500, 1000, 0]);
        let settings = Settings::default();
        assert_eq!(settings.queue.refresh_interval_ms, 1000);
        assert_eq!(settings.queue.log_keep, 500);
        assert!(settings.queue.show_latest_log);
        assert!(settings.queue.log_performance);
        assert!(settings.behavior.play_finished_sound);
        assert_eq!(
            settings.behavior.failed_output_delete,
            FailedOutputDelete::RecycleBin
        );
        // 3FUI 三态数值映射：0 回收站 / 1 永久删除 / 2 什么都不做。
        assert_eq!(FailedOutputDelete::from_i32(0).as_i32(), 0);
        assert_eq!(FailedOutputDelete::from_i32(1).as_i32(), 1);
        assert_eq!(FailedOutputDelete::from_i32(2).as_i32(), 2);
        assert_eq!(FailedOutputDelete::from_i32(99).as_i32(), 0);

        // 旧设置 JSON 缺少新字段时用默认值填充。
        let json =
            r#"{"queue":{"refresh_interval_ms":200},"behavior":{"play_finished_sound":false}}"#;
        let restored = Settings::from_json(json).expect("解析旧设置");
        assert_eq!(restored.queue.refresh_interval_ms, 200);
        assert_eq!(restored.queue.log_keep, 500);
        assert!(restored.queue.show_latest_log);
        assert!(!restored.behavior.play_finished_sound);
        assert_eq!(
            restored.behavior.failed_output_delete,
            FailedOutputDelete::RecycleBin
        );
    }

    #[test]
    fn legacy_delete_failed_output_bool_migrates_to_tristate() {
        // v0.3.x 旧设置 JSON：behavior.delete_failed_output 为 bool。
        // 旧实现：true = 永久删除本任务创建的输出；false = 不删除。迁移后不能丢用户配置。
        let legacy_true = r#"{"behavior":{"delete_failed_output":true}}"#;
        let restored = Settings::from_json(legacy_true).expect("解析旧设置（true）");
        assert_eq!(
            restored.behavior.failed_output_delete,
            FailedOutputDelete::Permanently,
            "旧 delete_failed_output=true 应迁移为「彻底删除」"
        );

        let legacy_false = r#"{"behavior":{"delete_failed_output":false}}"#;
        let restored = Settings::from_json(legacy_false).expect("解析旧设置（false）");
        assert_eq!(
            restored.behavior.failed_output_delete,
            FailedOutputDelete::DoNothing,
            "旧 delete_failed_output=false 应迁移为「什么都不做」"
        );

        // 只有三态字段时独立生效。
        let modern = r#"{"behavior":{"failed_output_delete":"do_nothing"}}"#;
        assert_eq!(
            Settings::from_json(modern)
                .expect("解析新设置")
                .behavior
                .failed_output_delete,
            FailedOutputDelete::DoNothing
        );

        // v0.3.8 双字段规则：旧 bool=true 优先迁移为永久，哪怕三态仍是默认 0。
        let both_true =
            r#"{"behavior":{"delete_failed_output":true,"failed_output_delete":"recycle_bin"}}"#;
        assert_eq!(
            Settings::from_json(both_true)
                .expect("解析新旧混合设置（true/回收站）")
                .behavior
                .failed_output_delete,
            FailedOutputDelete::Permanently,
            "旧 bool=true 必须迁移为「彻底删除」，不能因三态默认 0 丢失用户旧配置"
        );

        // 旧 bool=false + 三态默认 0 → 保持 0（回收站）。
        let both_false_default =
            r#"{"behavior":{"delete_failed_output":false,"failed_output_delete":"recycle_bin"}}"#;
        assert_eq!(
            Settings::from_json(both_false_default)
                .expect("解析新旧混合设置（false/回收站）")
                .behavior
                .failed_output_delete,
            FailedOutputDelete::RecycleBin
        );

        // 旧 bool=false + 三态显式非 0 → 以三态为准。
        for (json, expected) in [
            (
                r#"{"behavior":{"delete_failed_output":false,"failed_output_delete":"permanently"}}"#,
                FailedOutputDelete::Permanently,
            ),
            (
                r#"{"behavior":{"delete_failed_output":false,"failed_output_delete":"do_nothing"}}"#,
                FailedOutputDelete::DoNothing,
            ),
        ] {
            assert_eq!(
                Settings::from_json(json)
                    .expect("解析新旧混合设置（false/显式三态）")
                    .behavior
                    .failed_output_delete,
                expected,
                "旧 bool=false 时显式三态应生效：{json}"
            );
        }

        // 都没有时用 3FUI 默认：回收站。
        assert_eq!(
            Settings::from_json("{}")
                .expect("解析空设置")
                .behavior
                .failed_output_delete,
            FailedOutputDelete::RecycleBin
        );
    }

    #[test]
    fn web_effective_settings_treat_recycle_bin_as_permanently_and_default_to_permanently() {
        // 桌面端保留三态，默认仍为「删除到回收站」。
        assert_eq!(
            FailedOutputDelete::default(),
            FailedOutputDelete::RecycleBin
        );
        assert_eq!(
            Settings::default().behavior.failed_output_delete,
            FailedOutputDelete::RecycleBin
        );
        // Web 端没有回收站选项：旧值 0（回收站）按彻底删除显示/处理，其余不变。
        assert_eq!(
            FailedOutputDelete::RecycleBin.web_effective(),
            FailedOutputDelete::Permanently
        );
        assert_eq!(
            FailedOutputDelete::Permanently.web_effective(),
            FailedOutputDelete::Permanently
        );
        assert_eq!(
            FailedOutputDelete::DoNothing.web_effective(),
            FailedOutputDelete::DoNothing
        );
        let mut legacy = Settings::default();
        legacy.behavior.failed_output_delete = FailedOutputDelete::RecycleBin;
        legacy.behavior.play_finished_sound = false;
        legacy.queue.concurrency = 4;
        let web = legacy.web_effective();
        assert_eq!(
            web.behavior.failed_output_delete,
            FailedOutputDelete::Permanently
        );
        assert!(!web.behavior.play_finished_sound);
        assert_eq!(web.queue, legacy.queue);
        assert_eq!(web.ui, legacy.ui);

        // Web 默认设置：彻底删除；其余字段与桌面默认一致。
        let default = Settings::web_default();
        assert_eq!(
            default.behavior.failed_output_delete,
            FailedOutputDelete::Permanently
        );
        let mut expected = Settings::default();
        expected.behavior.failed_output_delete = FailedOutputDelete::Permanently;
        assert_eq!(default, expected);
    }

    #[test]
    fn removed_behavior_settings_are_ignored_and_not_written_back() {
        // 旧 Settings.json 含已删除死设置：解析不报错、其它字段不回退默认、不写回。
        let old = r#"{
            "version": 2,
            "behavior": {
                "play_finished_sound": false,
                "system_state_while_running": "prevent_display_sleep",
                "reset_panel_on_return": "overview",
                "open_standalone_panel_in_preset_manager": true,
                "task_name_obfuscation": "huaqiang"
            }
        }"#;
        let settings = Settings::from_json(old).expect("旧设置含死设置键仍应解析成功");
        assert!(
            !settings.behavior.play_finished_sound,
            "其它行为字段不得回退默认"
        );
        assert_eq!(
            settings.behavior.system_state_while_running,
            SystemStateWhileRunning::PreventDisplaySleep
        );
        assert_eq!(
            settings.behavior.task_name_obfuscation,
            TaskNameObfuscation::Huaqiang
        );
        let json = settings.to_json_pretty().expect("序列化设置");
        assert!(
            !json.contains("reset_panel_on_return"),
            "死设置不得写回：{json}"
        );
        assert!(
            !json.contains("open_standalone_panel_in_preset_manager"),
            "死设置不得写回：{json}"
        );

        // 旧值类型异常也只忽略未知键，不影响其它字段（不报错）。
        let malformed = r#"{"behavior":{"reset_panel_on_return":99,"open_standalone_panel_in_preset_manager":"yes","play_finished_sound":false}}"#;
        let settings = Settings::from_json(malformed).expect("死设置类型异常也应忽略");
        assert!(!settings.behavior.play_finished_sound);
    }

    #[test]
    fn real_v0_3_8_settings_json_migrates_dual_fields() {
        // 真实 v0.3.8 `Settings.json` 结构（tag v0.3.8 `crates/core/src/settings/mod.rs`
        // behavior 字段：delete_failed_output / failed_output_delete / play_finished_sound /
        // log_to_file）。v0.3.8 会同时写出旧 bool 与三态（默认回收站）。
        let v038_true = r#"{
            "version": 1,
            "ui": {
                "theme": "dark",
                "scale": 1.0,
                "animations": true,
                "titlebar_status": true,
                "window_chrome": "auto",
                "linux_backend": "auto",
                "language": "zh-CN",
                "font": "Microsoft YaHei UI"
            },
            "paths": {
                "ffmpeg": "",
                "ffprobe": "",
                "ffplay": "",
                "work_dir": ""
            },
            "queue": {
                "concurrency": 2,
                "auto_start": false,
                "refresh_interval_ms": 1000,
                "log_keep": 500,
                "show_latest_log": true,
                "log_performance": true
            },
            "behavior": {
                "delete_failed_output": true,
                "failed_output_delete": "recycle_bin",
                "play_finished_sound": false,
                "log_to_file": false
            },
            "custom_video_encoders": []
        }"#;
        let mut restored = Settings::from_json(v038_true).expect("解析真实 v0.3.8 设置");
        assert_eq!(
            restored.behavior.failed_output_delete,
            FailedOutputDelete::Permanently,
            "v0.3.8 旧 bool=true 应迁移为彻底删除"
        );
        assert!(!restored.behavior.play_finished_sound);
        assert_eq!(restored.queue.concurrency, 2);
        assert!(!restored.queue.auto_start);
        assert_eq!(restored.ui.font, "Microsoft YaHei UI");
        assert!(
            restored.validate_and_fix().is_empty(),
            "真实 v0.3.8 设置应无需修正"
        );

        // 重新保存后不再写旧字段；再次读取保持迁移结果。
        let json = restored.to_json_pretty().expect("序列化迁移后的设置");
        assert!(!json.contains("delete_failed_output"));
        assert!(!json.contains("log_to_file"));
        assert!(!json.contains("override_args_transfer"));
        assert_eq!(
            Settings::from_json(&json)
                .expect("重新读取迁移后的设置")
                .behavior
                .failed_output_delete,
            FailedOutputDelete::Permanently
        );
    }

    #[test]
    fn legacy_fields_are_not_serialized_but_old_json_still_parses() {
        // 3FUI 无「日志写入文件」设置；旧 JSON 里的 log_to_file/delete_failed_output
        // 不得再写回（新 schema 只写三态字段），但旧文件仍可解析。
        let mut settings = Settings::default();
        settings.behavior.failed_output_delete = FailedOutputDelete::Permanently;
        let json = settings.to_json_pretty().expect("序列化设置");
        assert!(
            !json.contains("delete_failed_output"),
            "旧 bool 字段不应再序列化：{json}"
        );
        assert!(
            !json.contains("log_to_file"),
            "死设置 log_to_file 不应再序列化：{json}"
        );

        let legacy = r#"{"behavior":{"delete_failed_output":true,"log_to_file":true,"play_finished_sound":false}}"#;
        let restored = Settings::from_json(legacy).expect("旧设置仍可解析");
        assert!(!restored.behavior.play_finished_sound);
        assert_eq!(
            restored.behavior.failed_output_delete,
            FailedOutputDelete::Permanently
        );
    }

    #[test]
    fn settings_validation_normalizes_queue_options_to_3fui_lists() {
        let mut settings = Settings::default();
        // 旧版设置页允许任意值（刷新 100~5000ms 拖动、日志 50~5000 拖动）。
        settings.queue.refresh_interval_ms = 250;
        settings.queue.log_keep = 300;
        let warnings = settings.validate_and_fix();
        assert_eq!(
            settings.queue.refresh_interval_ms, QUEUE_REFRESH_INTERVAL_OPTIONS_MS[2],
            "非 3FUI 5 档的刷新间隔应回退默认 1000ms"
        );
        assert_eq!(
            settings.queue.log_keep, QUEUE_LOG_KEEP_OPTIONS[1],
            "非 3FUI 4 档的日志保留条数应回退默认 500"
        );
        assert_eq!(warnings.len(), 2, "每个修正都应给出说明：{warnings:?}");

        // 4 档/5 档内的值保持不变（含「不限制」= 0）。
        settings.queue.refresh_interval_ms = 3000;
        settings.queue.log_keep = 0;
        assert!(settings.validate_and_fix().is_empty());
        assert_eq!(settings.queue.refresh_interval_ms, 3000);
        assert_eq!(settings.queue.log_keep, 0);
    }

    #[test]
    fn legacy_override_args_transfer_key_is_tolerated_but_ignored() {
        // 删除「覆盖参数传递」功能后，旧 Settings.json 里的
        // `behavior.override_args_transfer` 必须被容忍忽略（不报错、不丢其它配置），
        // 重新保存时该键不再写出。
        let legacy = r#"{
            "version": 1,
            "queue": { "concurrency": 3 },
            "behavior": {
                "override_args_transfer": "-progress pipe:1 <args>",
                "play_finished_sound": false
            }
        }"#;
        let restored = Settings::from_json(legacy).expect("旧设置含已删除键也应能解析");
        assert!(!restored.behavior.play_finished_sound);
        assert_eq!(restored.queue.concurrency, 3);
        let json = restored.to_json_pretty().expect("序列化设置");
        assert!(
            !json.contains("override_args_transfer"),
            "已删除的覆盖参数传递不应再写出：{json}"
        );
    }

    #[test]
    fn suppressed_notices_default_empty_and_legacy_json_loads() {
        // 旧 Settings.json 没有 suppressed_notices 字段时按默认空列表加载。
        let legacy = r#"{"version":1,"queue":{"concurrency":2}}"#;
        let settings = Settings::from_json(legacy).expect("旧设置应可加载");
        assert!(settings.suppressed_notices.is_empty());
        assert_eq!(settings.queue.concurrency, 2);
        assert_eq!(Settings::default().suppressed_notices, Vec::<String>::new());
        // 含未知键的新旧混合 JSON 仍忽略未知键。
        let mixed = r#"{"suppressed_notices":["a"],"future_notice_ui":{}}"#;
        let settings = Settings::from_json(mixed).expect("未知键应忽略");
        assert_eq!(settings.suppressed_notices, vec!["a".to_owned()]);
    }

    #[test]
    fn suppress_notice_dedups_trims_and_sorts() {
        let mut settings = Settings::default();
        assert!(!settings.is_notice_suppressed("notice.a"));
        assert!(settings.suppress_notice(" notice.b "));
        assert!(settings.suppress_notice("notice.a"));
        assert!(
            !settings.suppress_notice("notice.a"),
            "重复 key 不应重复记录"
        );
        assert!(!settings.suppress_notice("   "), "空 key 不应记录");
        assert_eq!(
            settings.suppressed_notices,
            vec!["notice.a".to_owned(), "notice.b".to_owned()],
            "应 trim、去重并稳定排序"
        );
        assert!(settings.is_notice_suppressed("notice.a"));
        assert!(
            settings.is_notice_suppressed(" notice.b "),
            "查询时也应 trim"
        );
        assert!(!settings.is_notice_suppressed("notice.c"));
        assert!(!settings.is_notice_suppressed("  "));
    }

    #[test]
    fn suppressed_notices_roundtrip_and_validate_normalizes() {
        // 手工编辑/旧版本写入的列表可能未排序、含空白项；validate_and_fix 规范化但不报错。
        let messy = r#"{"suppressed_notices":["b","a","a"," ","a "],"ui":{"scale":1.0}}"#;
        let mut settings = Settings::from_json(messy).expect("解析未规范化列表");
        let warnings = settings.validate_and_fix();
        assert_eq!(
            settings.suppressed_notices,
            vec!["a".to_owned(), "b".to_owned()]
        );
        assert!(
            warnings.is_empty(),
            "规范化不再提示列表不应产生用户可见警告：{warnings:?}"
        );
        // 序列化 → 再解析保持稳定（roundtrip）。
        let json = settings.to_json_pretty().expect("序列化设置");
        assert!(json.contains("suppressed_notices"));
        let restored = Settings::from_json(&json).expect("重新解析设置");
        assert_eq!(restored, settings);
    }

    #[test]
    fn notice_snooze_deadline_tracks_local_day_and_month_boundaries() {
        // 2026-01-15 10:30 本地（UTC+8）= 2026-01-15 02:30 UTC。
        let now = 1_768_444_200;
        let offset = 8 * 3600;
        // 次日 00:00 本地 = 2026-01-15 16:00 UTC。
        assert_eq!(
            notice_snooze_deadline_at(now, offset, NoticeSnoozeSpan::Today),
            1_768_492_800
        );
        // 下月 1 日 00:00 本地 = 2026-01-31 16:00 UTC。
        assert_eq!(
            notice_snooze_deadline_at(now, offset, NoticeSnoozeSpan::ThisMonth),
            1_769_875_200
        );

        // 负偏移跨年：2025-12-15 07:00 本地（UTC-5）= 2025-12-15 12:00 UTC。
        let now = 1_765_800_000;
        let offset = -5 * 3600;
        // 2026-01-01 00:00 本地 = 2026-01-01 05:00 UTC。
        assert_eq!(
            notice_snooze_deadline_at(now, offset, NoticeSnoozeSpan::ThisMonth),
            1_767_243_600
        );
        // 今日边界同样按本地 00:00 计算（2025-12-16 00:00 本地 = 05:00 UTC）。
        assert_eq!(
            notice_snooze_deadline_at(now, offset, NoticeSnoozeSpan::Today),
            1_765_861_200
        );
        // 结论与 `local_utc_offset_seconds` 独立，纯整数运算（避免测试依赖机器时区）。
        assert_eq!(
            notice_snooze_deadline_at(1_767_225_600, 0, NoticeSnoozeSpan::Today),
            1_767_312_000,
            "UTC 2026-01-01 00:00 的今日边界应为 2026-01-02 00:00"
        );
    }

    #[test]
    fn snoozed_notices_silence_until_deadline_and_expire() {
        let mut settings = Settings::default();
        let now = SystemTime::now();
        let now_unix = unix_seconds(now);
        let until = now_unix + 1_000;
        let key = "notice.queue.task_failed";
        assert!(!settings.is_notice_silenced_at(key, now));
        assert!(settings.snooze_notice_until(" notice.demo ", until));
        assert_eq!(settings.snoozed_notices.get("notice.demo"), Some(&until));
        // 截止时间前静默，到达截止时间自动恢复（exclusive）。
        assert!(settings.is_notice_snoozed("notice.demo", now));
        assert!(settings.is_notice_silenced_at("notice.demo", now));
        // 恰好到达截止时间即恢复（exclusive）。
        let deadline = UNIX_EPOCH + Duration::from_secs(until as u64);
        assert!(!settings.is_notice_snoozed("notice.demo", deadline));
        assert!(!settings.is_notice_silenced_at("notice.demo", deadline));
        assert!(!settings.is_notice_snoozed(
            "notice.demo",
            SystemTime::now() + Duration::from_secs(1_001)
        ));
        assert!(!settings.is_notice_silenced_at(
            "notice.demo",
            SystemTime::now() + Duration::from_secs(1_001)
        ));
        // 空 key 忽略；相同截止时间不报告变化；可显式清除。
        assert!(!settings.snooze_notice_until("   ", until + 1));
        assert!(
            !settings.snooze_notice_until("notice.demo", until),
            "相同截止时间不应报告变化"
        );
        assert!(settings.clear_notice_snooze("notice.demo"));
        assert!(!settings.clear_notice_snooze("notice.demo"));
        assert!(!settings.is_notice_snoozed("notice.demo", now));

        // 永久抑制与临时免打扰都通过同一个查询入口。
        assert!(settings.suppress_notice("notice.forever"));
        assert!(settings.is_notice_silenced_at("notice.forever", now));
        // 公开的本地边界函数至少落在「今天结束」的合理范围内（不依赖测试机时区）。
        let deadline = notice_snooze_deadline(now, NoticeSnoozeSpan::Today);
        assert!(
            (now_unix..=now_unix + 2 * 86_400).contains(&deadline),
            "今日免打扰截止时间应落在 0..=2 天内：{deadline}"
        );
    }

    #[test]
    fn snoozed_notices_legacy_json_loads_serializes_and_cleanup() {
        // 旧 Settings.json 缺字段 → 空表；未知键忽略。
        let legacy = r#"{"version":1,"queue":{"concurrency":2}}"#;
        let settings = Settings::from_json(legacy).expect("旧设置应可加载");
        assert!(settings.snoozed_notices.is_empty());
        assert_eq!(settings.queue.progress_log_keep, 0, "旧配置缺字段默认关闭");
        assert_eq!(Settings::default().snoozed_notices, BTreeMap::new());

        let mixed = r#"{"snoozed_notices":{"b":300,"a":200},"future_notice_ui":{}}"#;
        let mut settings = Settings::from_json(mixed).expect("未知键应忽略");
        assert_eq!(
            settings.snoozed_notices.keys().cloned().collect::<Vec<_>>(),
            vec!["a".to_owned(), "b".to_owned()],
            "BTreeMap 应按 key 稳定排序"
        );
        // 清理：空白 key、已过期项；保留未来项（显式时刻，不依赖系统时间）。
        settings =
            Settings::from_json(r#"{"snoozed_notices":{" b ":300,"a":100,"":400,"a ":150}}"#)
                .expect("容忍未规范化表");
        let now = UNIX_EPOCH + Duration::from_secs(200);
        assert!(settings.normalize_snoozed_notices(now));
        assert_eq!(
            settings.snoozed_notices.keys().cloned().collect::<Vec<_>>(),
            vec!["b".to_owned()],
            "应 trim、去空并清理过期项"
        );
        assert_eq!(settings.snoozed_notices.get("b"), Some(&300));

        // roundtrip 保持稳定。
        let json = settings.to_json_pretty().expect("序列化设置");
        assert!(json.contains("snoozed_notices"));
        assert_eq!(
            Settings::from_json(&json).expect("重新解析"),
            settings,
            "定时免打扰表应可往返"
        );

        // validate_and_fix 静默清理过期项（不产生用户可见警告）。
        settings.snoozed_notices.insert("expired".to_owned(), 10);
        let warnings = settings.validate_and_fix();
        assert!(warnings.is_empty(), "清理免打扰表不应告警：{warnings:?}");
        assert!(!settings.snoozed_notices.contains_key("expired"));
        assert_eq!(settings.queue.progress_log_keep, 0);
    }

    #[test]
    fn data_paths_tmp_dir_is_under_data_root_and_created() {
        // 便携化要求：tmp 只能是 `<数据目录>/tmp`，不能是系统临时目录。
        let root = unique_temp_dir("data-tmp");
        let paths = DataPaths::from_root(&root);
        assert_eq!(paths.tmp_dir, root.join(TMP_DIR_NAME));
        assert_eq!(paths.tmp_dir.parent(), Some(root.as_path()));
        paths.ensure_dirs().expect("创建数据目录");
        assert!(
            paths.tmp_dir.is_dir(),
            "ensure_dirs 必须创建运行时临时目录 tmp/"
        );

        // 纯函数推导（不读环境变量/可执行文件路径）结果一致。
        assert_eq!(runtime_tmp_dir_for_root(&root), paths.tmp_dir);
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn custom_encoders_accept_legacy_string_array_and_object_array() {
        // 3FUI 旧格式：纯字符串数组 → 显示名 = 命令行名，无附加参数
        let legacy = r#"{
            "custom_video_encoders": ["libx264", " libx265 ", "", "ffv1"]
        }"#;
        let settings = Settings::from_json(legacy).expect("3FUI 字符串数组");
        assert_eq!(
            settings.custom_video_encoders.len(),
            3,
            "空字符串条目应被忽略"
        );
        assert_eq!(
            settings.custom_video_encoders[0],
            CustomVideoEncoder::new("libx264", "libx264")
        );
        assert_eq!(settings.custom_video_encoders[1].command_name, "libx265");
        assert!(settings.custom_video_encoders[1].params.is_empty());

        // ffmpegfreeui-rs 新格式：对象数组（含字段回退与空参数过滤）
        let modern = r#"{
            "custom_video_encoders": [
                {"display_name": "x264 自定义", "command_name": "libx264", "params": ["-preset", "medium", ""]},
                {"command_name": "libsvtav1"},
                {"display_name": "只有显示名"}
            ]
        }"#;
        let settings = Settings::from_json(modern).expect("对象数组");
        assert_eq!(settings.custom_video_encoders.len(), 3);
        assert_eq!(
            settings.custom_video_encoders[0].display_name,
            "x264 自定义"
        );
        assert_eq!(
            settings.custom_video_encoders[0].params,
            vec!["-preset".to_owned(), "medium".to_owned()]
        );
        // 缺显示名 → 用命令行名；缺命令行名 → 用显示名
        assert_eq!(settings.custom_video_encoders[1].display_name, "libsvtav1");
        assert_eq!(settings.custom_video_encoders[1].command_name, "libsvtav1");
        assert_eq!(settings.custom_video_encoders[2].command_name, "只有显示名");

        // 混合数组也可读；写出统一为对象数组
        let mixed = r#"{"custom_video_encoders": ["libx264", {"display_name": "svt", "command_name": "libsvtav1"}]}"#;
        let settings = Settings::from_json(mixed).expect("混合数组");
        assert_eq!(settings.custom_video_encoders.len(), 2);
        let json = settings.to_json_pretty().expect("序列化设置");
        let value: serde_json::Value = serde_json::from_str(&json).expect("设置 JSON");
        let list = value
            .get("custom_video_encoders")
            .and_then(serde_json::Value::as_array)
            .expect("对象数组");
        assert!(list.iter().all(serde_json::Value::is_object));
        let restored = Settings::from_json(&json).expect("设置往返");
        assert_eq!(restored, settings);
    }

    #[test]
    fn settings_validation_clamps_queue_and_cleans_version_fields() {
        let mut settings = Settings::default();
        settings.version = 1;
        settings.queue.concurrency = 0;
        settings.queue.refresh_interval_ms = 123;
        settings.queue.log_keep = 1;
        settings.queue.progress_log_keep = 99;
        settings.ffmpeg_versions.custom_dirs = vec![
            "  /opt/ffmpeg  ".to_owned(),
            "   ".to_owned(),
            "/opt/other".to_owned(),
        ];
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::Mux, Some("/opt/ffmpeg"));
        settings
            .ffmpeg_versions
            .feature_assignments
            .insert(FfmpegFeature::Quality.id().to_owned(), "   ".to_owned());

        let warnings = settings.validate_and_fix();
        assert_eq!(settings.queue.concurrency, 1);
        assert!(
            warnings
                .iter()
                .any(|warning| warning.contains("并发任务数"))
        );
        assert_eq!(
            settings.queue.refresh_interval_ms,
            QUEUE_REFRESH_INTERVAL_OPTIONS_MS[2]
        );
        assert_eq!(settings.queue.log_keep, QUEUE_LOG_KEEP_OPTIONS[1]);
        assert_eq!(settings.queue.progress_log_keep, 0);
        assert_eq!(settings.version, SETTINGS_VERSION);
        // 空白自定义目录项移除、其余原样保留顺序；已知功能的空白分配键移除。
        assert_eq!(
            settings.ffmpeg_versions.custom_dirs,
            vec!["  /opt/ffmpeg  ".to_owned(), "/opt/other".to_owned()]
        );
        assert_eq!(
            settings.ffmpeg_versions.assigned_dir(FfmpegFeature::Mux),
            Some("/opt/ffmpeg")
        );
        assert!(
            !settings
                .ffmpeg_versions
                .feature_assignments
                .contains_key(FfmpegFeature::Quality.id())
        );

        settings.queue.concurrency = 42;
        settings.validate_and_fix();
        assert_eq!(settings.queue.concurrency, 10);

        // 合法值保持不动
        settings.queue.concurrency = 4;
        assert!(settings.validate_and_fix().is_empty());
        assert_eq!(settings.queue.concurrency, 4);
    }

    #[test]
    fn theme_mode_serde_accepts_light_and_legacy_values() {
        // 新增 Light 不破坏旧 Settings.json（"dark"/"system" 原样解析）。
        assert_eq!(
            serde_json::from_str::<ThemeMode>("\"dark\"").expect("旧 dark"),
            ThemeMode::Dark
        );
        assert_eq!(
            serde_json::from_str::<ThemeMode>("\"system\"").expect("旧 system"),
            ThemeMode::System
        );
        assert_eq!(
            serde_json::from_str::<ThemeMode>("\"light\"").expect("新 light"),
            ThemeMode::Light
        );
        let settings = Settings::from_json(r#"{"ui":{"theme":"system"}}"#).expect("旧设置");
        assert_eq!(settings.ui.theme, ThemeMode::System);
        let settings = Settings::from_json(r#"{"ui":{"theme":"light"}}"#).expect("浅色设置");
        assert_eq!(settings.ui.theme, ThemeMode::Light);
        // 序列化仍为 snake_case。
        assert_eq!(
            serde_json::to_string(&ThemeMode::Light).expect("序列化"),
            "\"light\""
        );
    }

    #[test]
    fn settings_from_3fui_settings_json_maps_theme_indices() {
        // 3FUI `功能/设置_v6.vb:28-29`：0=跟随 Windows、1=浅色、2=深色（默认 2）。
        for (index, expected) in [
            (0, ThemeMode::System),
            (1, ThemeMode::Light),
            (2, ThemeMode::Dark),
        ] {
            let text = format!(r#"{{"界面主题":{index}}}"#);
            let imported = Settings::from_3fui_settings_json(&text).expect("导入界面主题");
            assert_eq!(
                imported.settings.ui.theme, expected,
                "界面主题={index} 应映射为 {expected:?}"
            );
            assert!(imported.warnings.is_empty(), "已迁移项不应再报警告");
        }
        // 越界/类型错误：保持默认深色并给出警告。
        let imported = Settings::from_3fui_settings_json(r#"{"界面主题":9}"#).expect("容忍越界");
        assert_eq!(imported.settings.ui.theme, ThemeMode::Dark);
        assert!(
            imported
                .warnings
                .iter()
                .any(|warning| warning.contains("界面主题"))
        );
    }

    #[test]
    fn settings_from_3fui_settings_json_imports_font_and_warns_process_path_removed() {
        let text = "\u{feff}{\"字体\":\"Microsoft YaHei UI\",\"替代进程文件名\":\"D:/Tools/ffmpeg/bin/ffmpeg.exe\",\"工作目录\":\"\",\"图形DX抗锯齿\":1,\"窗口样式\":2,\"自定义视频编码器列表\":[\"libx264\"]}";
        let imported = Settings::from_3fui_settings_json(text).expect("导入 3FUI 设置");
        assert_eq!(imported.settings.ui.font, "Microsoft YaHei UI");
        // 「替代进程文件名」「工作目录」不再导入；旧路径/工作目录符号已删除。
        assert!(
            imported
                .warnings
                .iter()
                .any(|warning| warning.contains("替代进程文件名") && warning.contains("已移除")),
            "应提示替代进程文件名已移除：{:?}",
            imported.warnings
        );
        assert!(
            imported
                .warnings
                .iter()
                .any(|warning| warning.contains("工作目录") && warning.contains("已移除")),
            "应提示工作目录已移除：{:?}",
            imported.warnings
        );
        assert!(
            imported
                .warnings
                .iter()
                .any(|warning| warning.contains("FFmpeg 版本管理")),
            "应提示到 FFmpeg 版本管理配置：{:?}",
            imported.warnings
        );
        // 其余设置保持 ffmpegfreeui-rs 默认
        assert_eq!(imported.settings.queue, QueueSettings::default());
        assert!(
            imported
                .warnings
                .iter()
                .any(|warning| warning.contains("图形DX抗锯齿"))
        );
        assert!(
            imported
                .warnings
                .iter()
                .any(|warning| warning.contains("窗口样式"))
        );
        assert!(
            imported
                .warnings
                .iter()
                .any(|warning| warning.contains("自定义视频编码器列表"))
        );

        // 类型不匹配：给出警告且不中断导入
        let bad_type = r#"{"字体": 123, "替代进程文件名": null}"#;
        let imported = Settings::from_3fui_settings_json(bad_type).expect("容忍类型不匹配");
        assert!(imported.settings.ui.font.is_empty());
        assert!(
            imported
                .warnings
                .iter()
                .any(|warning| warning.contains("「字体」不是字符串"))
        );

        // 非法 JSON / 根节点不是对象 → 中文错误
        assert!(Settings::from_3fui_settings_json("[]").is_err());
        assert!(Settings::from_3fui_settings_json("{ not json").is_err());
    }

    #[test]
    fn window_chrome_defaults_to_auto_for_legacy_json() {
        // v0.1.0 旧 JSON：ui 段没有 window_chrome 字段，反序列化应回退到 Auto。
        let legacy = r#"{
            "version": 1,
            "ui": {
                "theme": "dark",
                "scale": 1.0,
                "animations": true,
                "titlebar_status": true,
                "language": "zh-CN",
                "font": ""
            }
        }"#;
        let settings = Settings::from_json(legacy).expect("旧设置 JSON 应可解析");
        assert_eq!(settings.ui.window_chrome, WindowChromeMode::Auto);
        assert_eq!(settings.ui.theme, ThemeMode::Dark);

        // 整个 ui 段缺失时也应使用默认值。
        let minimal = Settings::from_json("{}").expect("空对象应可解析");
        assert_eq!(minimal.ui.window_chrome, WindowChromeMode::Auto);
    }

    #[test]
    fn window_chrome_roundtrip_preserves_all_modes() {
        let mut settings = Settings::default();
        assert_eq!(settings.ui.window_chrome, WindowChromeMode::Auto);

        for (mode, json_value) in [
            (WindowChromeMode::Auto, "auto"),
            (WindowChromeMode::Custom, "custom"),
            (WindowChromeMode::System, "system"),
        ] {
            settings.ui.window_chrome = mode;
            let json = settings.to_json_pretty().expect("序列化设置");
            let value: serde_json::Value = serde_json::from_str(&json).expect("设置 JSON");
            assert_eq!(
                value["ui"]["window_chrome"],
                serde_json::Value::String(json_value.to_owned()),
                "枚举应序列化为 snake_case"
            );
            let restored = Settings::from_json(&json).expect("反序列化设置");
            assert_eq!(restored, settings, "新旧设置 JSON 应可往返");
            assert_eq!(restored.ui.window_chrome, mode);
        }
    }

    #[test]
    fn linux_backend_defaults_to_auto_and_roundtrips() {
        // 旧 Settings.json（无 ui.linux_backend 字段）→ 默认 Auto
        let minimal = Settings::from_json("{\"ui\":{\"scale\":1.25}}").expect("旧设置可解析");
        assert_eq!(minimal.ui.linux_backend, LinuxBackend::Auto);

        let mut settings = Settings::default();
        assert_eq!(settings.ui.linux_backend, LinuxBackend::Auto);
        for (mode, json_value) in [
            (LinuxBackend::Auto, "auto"),
            (LinuxBackend::Wayland, "wayland"),
            (LinuxBackend::X11, "x11"),
        ] {
            settings.ui.linux_backend = mode;
            let json = settings.to_json_pretty().expect("序列化设置");
            let value: serde_json::Value = serde_json::from_str(&json).expect("设置 JSON");
            assert_eq!(
                value["ui"]["linux_backend"],
                serde_json::Value::String(json_value.to_owned()),
                "枚举应序列化为 snake_case"
            );
            let restored = Settings::from_json(&json).expect("反序列化设置");
            assert_eq!(restored.ui.linux_backend, mode);
            assert_eq!(restored, settings);
        }
    }

    #[test]
    fn behavior_and_schedule_defaults_match_3fui_6_5_2() {
        // 3FUI `功能/设置_v6.vb:36-46`：指定处理器核心空、自动开始数量索引 0、
        // 有任务时系统状态 0、任务名称混淆 0。
        let settings = Settings::default();
        assert!(settings.queue.processor_affinity.is_empty());
        assert_eq!(settings.queue.concurrency, 1);
        assert_eq!(
            settings.behavior.system_state_while_running,
            SystemStateWhileRunning::PreventSleep
        );
        assert_eq!(
            settings.behavior.task_name_obfuscation,
            TaskNameObfuscation::None
        );
        assert_eq!(SystemStateWhileRunning::default().as_i32(), 0);
        assert_eq!(TaskNameObfuscation::default().as_i32(), 0);
    }

    #[test]
    fn new_behavior_fields_use_snake_case_and_legacy_json_defaults() {
        let json = r#"{
            "version": 1,
            "queue": {"concurrency": 3, "processor_affinity": "0, 2,4"},
            "behavior": {
                "system_state_while_running": "prevent_display_sleep",
                "task_name_obfuscation": "huaqiang"
            }
        }"#;
        let settings = Settings::from_json(json).expect("新字段 JSON");
        assert_eq!(
            settings.behavior.system_state_while_running,
            SystemStateWhileRunning::PreventDisplaySleep
        );
        assert_eq!(
            settings.behavior.task_name_obfuscation,
            TaskNameObfuscation::Huaqiang
        );
        assert_eq!(settings.queue.processor_affinity_cores(), vec![0, 2, 4]);

        let serialized = settings.to_json_pretty().expect("序列化");
        let value: serde_json::Value = serde_json::from_str(&serialized).expect("JSON");
        assert_eq!(
            value["behavior"]["system_state_while_running"],
            "prevent_display_sleep"
        );
        assert_eq!(value["behavior"]["task_name_obfuscation"], "huaqiang");
        assert_eq!(value["queue"]["processor_affinity"], "0, 2,4");
        assert_eq!(Settings::from_json(&serialized).expect("往返"), settings);

        // v0.4.3 及更早的设置 JSON 没有这些键 → 全部回退 3FUI 默认值。
        let legacy =
            r#"{"version":1,"queue":{"concurrency":2},"behavior":{"play_finished_sound":false}}"#;
        let old = Settings::from_json(legacy).expect("旧 JSON 可解析");
        assert_eq!(old.queue.concurrency, 2);
        assert!(!old.behavior.play_finished_sound);
        assert_eq!(
            old.behavior.system_state_while_running,
            SystemStateWhileRunning::PreventSleep
        );
        assert_eq!(
            old.behavior.task_name_obfuscation,
            TaskNameObfuscation::None
        );
        assert!(old.queue.processor_affinity.is_empty());
    }

    #[test]
    fn processor_affinity_parsing_tolerates_3fui_and_human_formats() {
        let mut settings = Settings::default();
        for (text, expected) in [
            ("", Vec::<u32>::new()),
            ("0", vec![0]),
            ("0,2,4", vec![0, 2, 4]),
            (" 0 , 2 , 4 ", vec![0, 2, 4]),
            ("0，2；4", vec![0, 2, 4]),
            ("0,abc,4", vec![0, 4]),
            ("-1,0", vec![0]),
        ] {
            settings.queue.processor_affinity = text.to_owned();
            assert_eq!(
                settings.queue.processor_affinity_cores(),
                expected,
                "输入 {text:?}"
            );
        }
    }

    #[test]
    fn import_3fui_u4_behavior_and_schedule_settings() {
        let json = r#"{
            "有任务时系统保持状态选项": 1,
            "混淆任务名称": 2,
            "自动同时运行任务数量选项": 4,
            "指定处理器核心": "0,2,4"
        }"#;
        let import = Settings::from_3fui_settings_json(json).expect("导入 3FUI 设置");
        assert_eq!(
            import.settings.behavior.system_state_while_running,
            SystemStateWhileRunning::PreventDisplaySleep
        );
        assert_eq!(
            import.settings.behavior.task_name_obfuscation,
            TaskNameObfuscation::Huaqiang
        );
        assert_eq!(
            import.settings.queue.concurrency, 5,
            "索引 4 → 同时 5 个任务"
        );
        assert_eq!(import.settings.queue.processor_affinity, "0,2,4");
        assert!(
            import.warnings.iter().all(|warning| !warning
                .contains("「有任务时系统保持状态选项」在 ffmpegfreeui-rs 中没有对应项")),
            "新增迁移项不应再报「没有对应项」：{:?}",
            import.warnings
        );

        // 越界索引不迁移、给警告、保持默认。
        let out_of_range = r#"{"自动同时运行任务数量选项": 12, "有任务时系统保持状态选项": 9}"#;
        let import = Settings::from_3fui_settings_json(out_of_range).expect("越界索引");
        assert_eq!(import.settings.queue.concurrency, 1);
        assert_eq!(
            import.settings.behavior.system_state_while_running,
            SystemStateWhileRunning::PreventSleep
        );
        assert!(
            import
                .warnings
                .iter()
                .any(|warning| warning.contains("「自动同时运行任务数量选项」=12"))
        );
        assert!(
            import
                .warnings
                .iter()
                .any(|warning| warning.contains("「有任务时系统保持状态选项」=9"))
        );
    }

    #[test]
    fn import_3fui_ignores_removed_behavior_settings() {
        let json = r#"{
            "自动重置参数面板的页面选择": 1,
            "打开独立参数面板时自动切到预设管理页面": 1,
            "混淆任务名称": 2
        }"#;
        let import = Settings::from_3fui_settings_json(json).expect("导入 3FUI 设置");
        assert_eq!(
            import.settings.behavior.task_name_obfuscation,
            TaskNameObfuscation::Huaqiang
        );
        for removed in [
            "自动重置参数面板的页面选择",
            "打开独立参数面板时自动切到预设管理页面",
        ] {
            assert!(
                import
                    .warnings
                    .iter()
                    .any(|warning| warning.contains(removed) && warning.contains("没有对应项")),
                "已移除的死设置「{removed}」应按无对应项忽略并给出警告：{:?}",
                import.warnings
            );
        }
    }
}
