//! 3FUI 兼容的预设 JSON 导入/导出与预设存储。
//!
//! 行为对齐 3FUI v6.2.42：
//! - 读取：UTF-8（容忍 BOM）、无版本校验、缺失字段用默认值、未知字段保留（不拒绝）、
//!   枚举容错（见 [`super::enums`]）、`null` 归一为空值（见 [`super::PresetV6`] 的
//!   `deserialize_null_default`），读完立即执行 [`normalize`]（复刻 `初始化空集合`）；
//! - 写出：UTF-8 无 BOM、`WriteIndented` 漂亮 JSON、所有字段都写出、原子替换
//!   （同目录临时文件 + rename）；
//! - 目录：`<root>/User/*.json`（用户预设，顺序存 `.preset-order.txt`）与
//!   `<root>/Community/*.json`（社区预设，按文件修改时间排序）；
//! - 安全文件名：空名回退 `预设-yyyyMMdd-HHmmss`，Windows 非法字符替换为 `_`；
//! - 保存输出位置三态：保存时按 `额外保存输出位置`/调用方开关决定是否清空
//!   `计算机名称`、`输出位置`、`输出位置_保留子文件夹结构起始点`；
//! - 保存语义（6.6.8 对齐）：[`PresetStore::save_with_output_location`] 覆盖同名文件
//!   [`PresetStore::save_new`] 用于“保存新预设”，重名自动追加 `-2`/`-3`… 并以排他方式落位，
//!   **绝不覆盖**已有文件；导入同名预设同样避让。

use crate::time::{SystemTime, UNIX_EPOCH};
use std::collections::BTreeMap;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde_json::Value;

use super::PresetV6;
use super::normalize::normalize;

/// 用户预设排序文件名（每行一个 `*.json` 文件名，大小写不敏感去重）。
pub const PRESET_ORDER_FILE_NAME: &str = ".preset-order.txt";
/// 用户预设目录名。
pub const USER_DIR_NAME: &str = "User";
/// 社区预设目录名。
pub const COMMUNITY_DIR_NAME: &str = "Community";

/// “保存新预设”重名避让的最大序号（`基名-2` … `基名-9999`）。
const MAX_UNIQUE_SUFFIX: u32 = 9999;
/// “保存新预设”排他落位的最大重试次数（文件名检查与落位之间存在竞态）。
const SAVE_NEW_RETRIES: usize = 8;

/// 预设读写错误（消息为简体中文，带可操作提示）。
#[derive(Debug, thiserror::Error)]
pub enum PresetError {
    /// 读取预设文件失败。
    #[error("无法读取预设文件 {path}：{source}（请检查文件是否存在、是否有读取权限）")]
    Read {
        /// 目标文件。
        path: PathBuf,
        /// 底层 IO 错误。
        #[source]
        source: io::Error,
    },
    /// 写入预设文件失败。
    #[error("无法写入预设文件 {path}：{source}（请检查目录是否存在、是否有写入权限）")]
    Write {
        /// 目标文件。
        path: PathBuf,
        /// 底层 IO 错误。
        #[source]
        source: io::Error,
    },
    /// JSON 解析失败。
    #[error("预设 JSON 解析失败：{0}（预设应为 UTF-8 JSON；请检查文件是否来自兼容的旧版格式）")]
    Json(#[from] serde_json::Error),
    /// 找不到预设。
    #[error("找不到预设：{0}（请确认名称或来源目录）")]
    NotFound(String),
    /// 预设名称/文件路径无效。
    #[error("预设名称无效：{0}（名称不能为空，且不能包含路径分隔符）")]
    InvalidName(String),
    /// 无法为“保存新预设”生成不冲突的文件名。
    #[error("预设名称冲突：{0}（同名文件过多，已尝试追加序号；请改用其他名称）")]
    NameConflict(String),
}

/// 预设 JSON 编解码器。
///
/// 所有入口都会在读取后执行 [`normalize`]（3FUI 的 `初始化空集合`），
/// 写出前也会规范化快照，因此 round-trip 不保证恒等（与 3FUI 一致）。
pub struct PresetIo;

impl PresetIo {
    /// 从 3FUI 预设 JSON 文本导入（容忍 BOM、null、未知字段、未知枚举值），
    /// 并执行规范化（旧滤镜迁移 + 内置滤镜排序同步）。
    pub fn from_str_3fui(text: &str) -> Result<PresetV6, PresetError> {
        let text = strip_utf8_bom(text);
        // 先解析为 `serde_json::Value`：3FUI（.NET）对重复 JSON 键是「后者覆盖前者」，
        // 而 serde 的派生反序列化会报 duplicate field；Value 的 Map 天然是后写覆盖。
        let value: Value = serde_json::from_str(text)?;
        let mut preset: PresetV6 = serde_json::from_value(value)?;
        normalize(&mut preset);
        Ok(preset)
    }

    /// 序列化为 3FUI 风格的漂亮 JSON（UTF-8 无 BOM、缩进 2、中文不转义）。
    ///
    /// 序列化前会规范化一份快照（不修改入参）；`额外保存输出位置`/`运行时使用输出位置`
    /// 不写出（3FUI `JsonIgnore`）。
    pub fn to_json_pretty(preset: &PresetV6) -> String {
        let mut snapshot = preset.clone();
        normalize(&mut snapshot);
        match serde_json::to_string_pretty(&snapshot) {
            Ok(text) => text,
            Err(err) => {
                // PresetV6 只含可序列化类型：这里不可达；保留兜底避免 panic。
                debug_assert!(false, "PresetV6 序列化不应失败：{err}");
                eprintln!("[ffmpegfreeui-rs][错误] 预设序列化失败：{err}");
                String::from("{}")
            }
        }
    }

    /// 从文件读取预设（文件不存在/损坏返回错误；读成功后执行规范化）。
    pub fn load_file(path: &Path) -> Result<PresetV6, PresetError> {
        let bytes = std::fs::read(path).map_err(|source| PresetError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        let text = String::from_utf8_lossy(&bytes);
        Self::from_str_3fui(&text)
    }

    /// 原子写入预设文件（同目录临时文件 + rename，UTF-8 无 BOM）。
    ///
    /// 写入的是规范化后的快照；调用方如需保留/清空输出位置，请使用
    /// [`PresetStore::save`] / [`PresetStore::save_with_output_location`]。
    pub fn save_atomic(path: &Path, preset: &PresetV6) -> Result<(), PresetError> {
        let text = Self::to_json_pretty(preset);
        write_atomic(path, text.as_bytes()).map_err(|source| PresetError::Write {
            path: path.to_path_buf(),
            source,
        })
    }
}

/// 预设列表项（名称 = 文件名去扩展名；备注来自 `预设备注`）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetEntry {
    /// 预设名称（文件名，不含 `.json`）。
    pub name: String,
    /// 文件绝对/相对路径（`PresetStore::root` 拼接而来）。
    pub path: PathBuf,
    /// 预设备注（读取失败时为中文错误说明）。
    pub note: String,
}

/// 预设存储：`Preset_v6/User` 与 `Preset_v6/Community`。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresetStore {
    /// 预设根目录（即 `Preset_v6/`，其下为 `User/`、`Community/`）。
    pub root: PathBuf,
}

impl PresetStore {
    /// 以预设根目录（`Preset_v6/`）创建存储。
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// 由数据目录（`data/`）创建存储（预设根目录 = `<data>/Preset_v6`）。
    pub fn from_data_dir(data_dir: impl Into<PathBuf>) -> Self {
        Self::new(data_dir.into().join(crate::settings::PRESET_DIR_NAME))
    }

    /// 用户预设目录。
    pub fn user_dir(&self) -> PathBuf {
        self.root.join(USER_DIR_NAME)
    }

    /// 社区预设目录。
    pub fn community_dir(&self) -> PathBuf {
        self.root.join(COMMUNITY_DIR_NAME)
    }

    /// 用户预设列表（按 `.preset-order.txt` 排序，未登记的按文件名追加）。
    pub fn list_user(&self) -> Result<Vec<PresetEntry>, PresetError> {
        let dir = self.user_dir();
        let files = json_files(&dir)?;
        let files = self.apply_user_order(files);
        Ok(files.iter().map(|path| entry_for(path)).collect())
    }

    /// 社区预设列表（按文件修改时间升序，再按名称排序）。
    pub fn list_community(&self) -> Result<Vec<PresetEntry>, PresetError> {
        let dir = self.community_dir();
        let mut files = json_files(&dir)?;
        files.sort_by(|left, right| {
            let left_time = modified_time(left);
            let right_time = modified_time(right);
            left_time
                .cmp(&right_time)
                .then_with(|| stem_lower(left).cmp(&stem_lower(right)))
        });
        Ok(files.iter().map(|path| entry_for(path)).collect())
    }

    /// 按名称读取预设（先找用户预设，再找社区预设；名称大小写不敏感）。
    pub fn load(&self, name: &str) -> Result<PresetV6, PresetError> {
        let path = self
            .find_file(&self.user_dir(), name)?
            .or(self.find_file(&self.community_dir(), name)?);
        let path = path.ok_or_else(|| PresetError::NotFound(name.to_owned()))?;
        PresetIo::load_file(&path)
    }

    /// 保存用户预设（名称已存在则覆盖）。
    ///
    /// 是否保存输出位置沿用 3FUI 默认规则：预设含输出位置或勾选了
    /// `额外保存输出位置` 时保存。返回最终安全文件名（不含 `.json`）。
    pub fn save(&self, name: &str, preset: &PresetV6) -> Result<String, PresetError> {
        let keep_output_location =
            preset.extra_save_output_location || !preset.output_location.trim().is_empty();
        self.save_with_output_location(name, preset, keep_output_location)
    }

    /// 保存用户预设并显式指定是否保存输出位置（3FUI 预设管理页复选框语义）。
    ///
    /// 同名文件会被覆盖（“覆盖保存当前”语义）；如需“绝不覆盖”，使用 [`Self::save_new`]。
    pub fn save_with_output_location(
        &self,
        name: &str,
        preset: &PresetV6,
        save_output_location: bool,
    ) -> Result<String, PresetError> {
        let dir = self.user_dir();
        std::fs::create_dir_all(&dir).map_err(|source| PresetError::Write {
            path: dir.clone(),
            source,
        })?;
        let safe_name = safe_file_name(name);
        let path = dir.join(format!("{safe_name}.json"));
        let is_new = !path.exists();

        let snapshot = snapshot_for_save(preset, save_output_location);
        PresetIo::save_atomic(&path, &snapshot)?;
        if is_new {
            self.append_order(&path)?;
        }
        Ok(safe_name)
    }

    /// 保存为**新**用户预设：绝不覆盖已有文件，重名时自动追加 `-2`、`-3`…（从 2 开始）。
    ///
    /// 名称规则同 [`safe_file_name`]：首尾空白清理、`.json` 后缀剥离、空名回退
    /// `预设-yyyyMMdd-HHmmss`、Windows 非法字符替换为 `_`。落位采用排他原子写
    /// （临时文件 + 无覆盖落位），目标已存在即失败，不会静默覆盖。
    /// 成功后追加到 `.preset-order.txt` 末尾，返回最终安全文件名（不含 `.json`）。
    pub fn save_new(
        &self,
        name: &str,
        preset: &PresetV6,
        save_output_location: bool,
    ) -> Result<String, PresetError> {
        let dir = self.user_dir();
        std::fs::create_dir_all(&dir).map_err(|source| PresetError::Write {
            path: dir.clone(),
            source,
        })?;
        let snapshot = snapshot_for_save(preset, save_output_location);
        let text = PresetIo::to_json_pretty(&snapshot);
        // 名称检查与排他落位之间可能有竞态（其他进程/窗口抢先创建同名文件）：
        // 落位返回 AlreadyExists 时重新计算唯一名再试。
        for _ in 0..SAVE_NEW_RETRIES {
            let safe_name = self.unique_user_name(name)?;
            let path = dir.join(format!("{safe_name}.json"));
            match write_atomic_new(&path, text.as_bytes()) {
                Ok(()) => {
                    self.append_order(&path)?;
                    return Ok(safe_name);
                }
                Err(source) if source.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(source) => {
                    return Err(PresetError::Write { path, source });
                }
            }
        }
        Err(PresetError::NameConflict(safe_file_name(name)))
    }

    /// 计算 [`Self::save_new`] 预计使用的唯一名称（不写盘；用于确认框与提示）。
    ///
    /// 与 `save_new` 同一规则：大小写不敏感地避让用户目录下已有的 `*.json`，
    /// 依次尝试 `基名`、`基名-2`、`基名-3`…。
    pub fn unique_user_name(&self, name: &str) -> Result<String, PresetError> {
        let base = safe_file_name(name);
        let existing: std::collections::HashSet<String> = json_files(&self.user_dir())?
            .iter()
            .map(|path| stem_lower(path))
            .collect();
        for suffix in 1..=MAX_UNIQUE_SUFFIX {
            let candidate = if suffix == 1 {
                base.clone()
            } else {
                format!("{base}-{suffix}")
            };
            if !existing.contains(&candidate.to_lowercase()) {
                return Ok(candidate);
            }
        }
        Err(PresetError::NameConflict(base))
    }

    /// 用户预设文件路径（`<root>/User/<安全名称>.json`，不检查是否存在）。
    pub fn user_preset_path(&self, name: &str) -> PathBuf {
        self.user_dir()
            .join(format!("{}.json", safe_file_name(name)))
    }

    /// 删除预设（先找用户预设，再找社区预设）；`.preset-order.txt` 不清理（与 3FUI 一致）。
    pub fn delete(&self, name: &str) -> Result<(), PresetError> {
        let path = self
            .find_file(&self.user_dir(), name)?
            .or(self.find_file(&self.community_dir(), name)?);
        let path = path.ok_or_else(|| PresetError::NotFound(name.to_owned()))?;
        std::fs::remove_file(&path).map_err(|source| PresetError::Write {
            path: path.clone(),
            source,
        })
    }

    /// 重命名预设。
    ///
    /// - 用户预设：写入新文件、删除旧文件、并在排序文件中替换对应行；
    /// - 社区预设：复制到用户目录（社区文件保留），新文件追加排序。
    ///
    /// 返回最终安全文件名（不含 `.json`）。
    pub fn rename(&self, old_name: &str, new_name: &str) -> Result<String, PresetError> {
        let old_path = self
            .find_file(&self.user_dir(), old_name)?
            .or(self.find_file(&self.community_dir(), old_name)?)
            .ok_or_else(|| PresetError::NotFound(old_name.to_owned()))?;
        let old_is_user = old_path.starts_with(self.user_dir());
        let preset = PresetIo::load_file(&old_path)?;
        let new_safe = self.save_with_output_location(
            new_name,
            &preset,
            !preset.output_location.trim().is_empty(),
        )?;
        let new_path = self.user_dir().join(format!("{new_safe}.json"));

        if old_is_user && old_path != new_path {
            std::fs::remove_file(&old_path).map_err(|source| PresetError::Write {
                path: old_path.clone(),
                source,
            })?;
            self.replace_order(&old_path, &new_path)?;
        } else if !old_is_user {
            self.append_order(&new_path)?;
        }
        Ok(new_safe)
    }

    /// 导入预设文件到用户目录（读取时规范化并重新写出；名称取源文件名）。
    ///
    /// 与 3FUI 的差异：同名用户预设**不覆盖**，自动追加 `-2`、`-3`…
    /// 返回最终安全文件名（不含 `.json`）。
    pub fn import_file(&self, source_path: &Path) -> Result<String, PresetError> {
        let preset = PresetIo::load_file(source_path)?;
        let stem = source_path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        let keep_output_location =
            preset.extra_save_output_location || !preset.output_location.trim().is_empty();
        self.save_new(&stem, &preset, keep_output_location)
    }

    /// 导出预设到指定文件（按 3FUI 行为复制用户/社区预设原始 JSON 文件）。
    pub fn export_file(&self, name: &str, dest_path: &Path) -> Result<(), PresetError> {
        let path = self
            .find_file(&self.user_dir(), name)?
            .or(self.find_file(&self.community_dir(), name)?)
            .ok_or_else(|| PresetError::NotFound(name.to_owned()))?;
        if let Some(parent) = dest_path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| PresetError::Write {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        std::fs::copy(&path, dest_path)
            .map(|_| ())
            .map_err(|source| PresetError::Write {
                path: dest_path.to_path_buf(),
                source,
            })
    }

    /// 读取用户排序文件名列表（每行一个 `.json` 文件名，大小写不敏感去重）。
    pub fn read_order(&self) -> Vec<String> {
        let path = self.order_file();
        let text = match std::fs::read(&path) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(_) => return Vec::new(),
        };
        let mut seen = std::collections::HashSet::new();
        let mut result = Vec::new();
        for line in text.lines() {
            let name = Path::new(line.trim())
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !name.is_empty() && seen.insert(name.to_lowercase()) {
                result.push(name);
            }
        }
        result
    }

    /// 写入用户排序文件（原子写；内容相同则跳过写入）。
    pub fn write_order(&self, names: &[String]) -> Result<(), PresetError> {
        let dir = self.user_dir();
        std::fs::create_dir_all(&dir).map_err(|source| PresetError::Write {
            path: dir.clone(),
            source,
        })?;
        let mut seen = std::collections::HashSet::new();
        let mut cleaned = Vec::new();
        for name in names {
            let name = Path::new(name.trim())
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_default();
            if !name.is_empty() && seen.insert(name.to_lowercase()) {
                cleaned.push(name);
            }
        }
        let content = cleaned.join("\n");
        let path = self.order_file();
        if let Ok(existing) = std::fs::read(&path)
            && String::from_utf8_lossy(&existing) == content
        {
            return Ok(());
        }
        write_atomic(&path, content.as_bytes()).map_err(|source| PresetError::Write {
            path: path.clone(),
            source,
        })
    }

    /// 排序文件路径。
    pub fn order_file(&self) -> PathBuf {
        self.user_dir().join(PRESET_ORDER_FILE_NAME)
    }

    fn find_file(&self, dir: &Path, name: &str) -> Result<Option<PathBuf>, PresetError> {
        let wanted = normalized_stem(name);
        if wanted.is_empty() {
            return Err(PresetError::InvalidName(name.to_owned()));
        }
        for path in json_files(dir)? {
            if normalized_stem(&stem_of(&path)) == wanted {
                return Ok(Some(path));
            }
        }
        Ok(None)
    }

    fn apply_user_order(&self, files: Vec<PathBuf>) -> Vec<PathBuf> {
        let order = self.read_order();
        let mut remaining: BTreeMap<String, PathBuf> = BTreeMap::new();
        for path in files {
            remaining.entry(stem_lower(&path)).or_insert(path);
        }
        let mut result = Vec::new();
        for name in order {
            if let Some(path) = remaining.remove(&normalized_stem(&name)) {
                result.push(path);
            }
        }
        result.extend(remaining.into_values());
        result
    }

    fn append_order(&self, file: &Path) -> Result<(), PresetError> {
        let mut names = self.read_order();
        let name = file
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        if !names
            .iter()
            .any(|existing| normalized_stem(existing) == normalized_stem(&name))
        {
            names.push(name);
        }
        self.write_order(&names)
    }

    fn replace_order(&self, old_file: &Path, new_file: &Path) -> Result<(), PresetError> {
        let old_name = old_file
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let new_name = new_file
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_default();
        let mut names = self.read_order();
        let mut replaced = false;
        for name in names.iter_mut() {
            if normalized_stem(name) == normalized_stem(&old_name) {
                *name = new_name.clone();
                replaced = true;
                break;
            }
        }
        if !replaced {
            names.push(new_name);
        }
        self.write_order(&names)
    }
}

/// 安全文件名（3FUI `安全文件名`）：空名回退 `预设-yyyyMMdd-HHmmss`，
/// Windows 非法文件名字符（`<>:"/\|?*` 与控制字符）替换为 `_`。
pub fn safe_file_name(name: &str) -> String {
    let mut result = name.trim().to_owned();
    if let Some(stem) = result
        .strip_suffix(".json")
        .or_else(|| result.strip_suffix(".JSON"))
    {
        result = stem.to_owned();
    }
    if result.is_empty() {
        result = new_preset_name();
    }
    let mut sanitized = String::with_capacity(result.len());
    for ch in result.chars() {
        if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') {
            sanitized.push('_');
        } else {
            sanitized.push(ch);
        }
    }
    if sanitized.is_empty() {
        new_preset_name()
    } else {
        sanitized
    }
}

/// 新建预设默认名称：`预设-yyyyMMdd-HHmmss`（使用 UTC 时间，避免依赖时区库）。
pub fn new_preset_name() -> String {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or(0);
    let days = (seconds / 86_400) as i64;
    let seconds_of_day = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "预设-{year:04}{month:02}{day:02}-{:02}{:02}{:02}",
        seconds_of_day / 3_600,
        (seconds_of_day % 3_600) / 60,
        seconds_of_day % 60
    )
}

/// 由 Unix 纪元天数换算公历年月日（Howard Hinnant `civil_from_days` 算法）。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let shifted = days + 719_468;
    let era = if shifted >= 0 {
        shifted
    } else {
        shifted - 146_096
    } / 146_097;
    let day_of_era = (shifted - era * 146_097) as u64; // [0, 146096]
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era as i64 + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_prime + 2) / 5 + 1) as u32;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    } as u32;
    (if month <= 2 { year + 1 } else { year }, month, day)
}

/// 去掉 UTF-8 BOM（3FUI 部分导出文件带 BOM）。
fn strip_utf8_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}

/// 目录下的 `*.json` 文件（不存在目录视为空；按小写文件名排序保证确定性）。
fn json_files(dir: &Path) -> Result<Vec<PathBuf>, PresetError> {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => {
            return Err(PresetError::Read {
                path: dir.to_path_buf(),
                source,
            });
        }
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|source| PresetError::Read {
            path: dir.to_path_buf(),
            source,
        })?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_json = path
            .extension()
            .and_then(|extension| extension.to_str())
            .map(|extension| extension.eq_ignore_ascii_case("json"))
            .unwrap_or(false);
        if is_json {
            files.push(path);
        }
    }
    files.sort_by(|left, right| {
        stem_lower(left)
            .cmp(&stem_lower(right))
            .then_with(|| left.cmp(right))
    });
    Ok(files)
}

fn entry_for(path: &Path) -> PresetEntry {
    PresetEntry {
        name: stem_of(path),
        path: path.to_path_buf(),
        note: read_note(path),
    }
}

fn read_note(path: &Path) -> String {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(_) => return "此文件无法按 v6 预设读取".to_owned(),
    };
    let text = String::from_utf8_lossy(&bytes);
    match serde_json::from_str::<Value>(strip_utf8_bom(&text)) {
        Ok(value) => value
            .get("预设备注")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned(),
        Err(_) => "此文件无法按 v6 预设读取".to_owned(),
    }
}

fn stem_of(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn stem_lower(path: &Path) -> String {
    stem_of(path).to_lowercase()
}

fn normalized_stem(name: &str) -> String {
    let trimmed = name.trim();
    let trimmed = trimmed
        .strip_suffix(".json")
        .or_else(|| trimmed.strip_suffix(".JSON"))
        .unwrap_or(trimmed);
    trimmed.trim().to_lowercase()
}

fn modified_time(path: &Path) -> SystemTime {
    std::fs::metadata(path)
        .and_then(|metadata| metadata.modified())
        .map(crate::time::from_std_system_time)
        .unwrap_or(UNIX_EPOCH)
}

/// 保存前快照：规范化，并按 `额外保存输出位置` 语义决定是否清空输出位置字段。
fn snapshot_for_save(preset: &PresetV6, save_output_location: bool) -> PresetV6 {
    let mut snapshot = preset.clone();
    normalize(&mut snapshot);
    if !save_output_location {
        snapshot.machine_name.clear();
        snapshot.output_location.clear();
        snapshot.output_location_structure_root.clear();
    }
    snapshot
}

/// 同目录临时文件路径（`.文件名.tag-进程-序号`）。
fn temp_path_for(path: &Path, tag: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "ffmpegfreeui-rs-temp".to_owned());
    parent.join(format!(
        ".{file_name}.{tag}-{}-{}",
        crate::runtime::process_id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ))
}

/// 写入临时文件内容并落盘（不落位）；失败时清理临时文件。
fn write_temp_file(path: &Path, bytes: &[u8]) -> io::Result<PathBuf> {
    let temp_path = temp_path_for(path, "tmp");
    let result = (|| {
        let mut file = std::fs::File::create(&temp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()
    })();
    match result {
        Ok(()) => Ok(temp_path),
        Err(err) => {
            std::fs::remove_file(&temp_path).ok();
            Err(err)
        }
    }
}

/// 用「同目录临时文件 + rename」原子写入（UTF-8 无 BOM；覆盖已有文件）。
fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let temp_path = write_temp_file(path, bytes)?;
    let result = std::fs::rename(&temp_path, path);
    if result.is_err() {
        std::fs::remove_file(&temp_path).ok();
    }
    result
}

/// 排他原子写入：目标已存在时返回 [`io::ErrorKind::AlreadyExists`]，绝不覆盖。
///
/// 先写同目录临时文件，再用 `hard_link` 原子落位（目标存在即失败）；
/// 文件系统不支持硬链接时退化为“目标不存在检查 + rename”。
fn write_atomic_new(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    std::fs::create_dir_all(parent)?;
    let temp_path = write_temp_file(path, bytes)?;
    let result = match std::fs::hard_link(&temp_path, path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Err(err),
        Err(_) => {
            // 某些文件系统/平台不支持硬链接：退化为存在性检查 + rename
            //（单用户桌面场景下竞态窗口极小，重名避让仍由调用方兜底）。
            if path.exists() {
                Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    "目标预设文件已存在",
                ))
            } else {
                std::fs::rename(&temp_path, path)
            }
        }
    };
    // 硬链接/失败路径下临时文件仍在；rename 成功时它已不存在（remove 失败可忽略）。
    std::fs::remove_file(&temp_path).ok();
    result
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 测试里逐个设置字段更直观

    use super::*;

    fn unique_temp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("系统时间早于 UNIX_EPOCH")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-preset-{tag}-{}-{nanos}-{}",
            crate::runtime::process_id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).expect("创建测试临时目录");
        dir
    }

    #[test]
    fn preset_io_imports_3fui_dirty_fixture() {
        let text = include_str!("../../tests/fixtures/3fui_dirty.json");
        // 含 BOM：include_str! 会保留 U+FEFF，导入必须容忍
        assert!(text.starts_with('\u{feff}'));
        let preset = PresetIo::from_str_3fui(text).expect("脏 fixture 应能导入");

        // 未知字段进入 extra，不丢弃
        assert_eq!(
            preset.extra.get("未来新增字段"),
            Some(&serde_json::json!({"说明": "3FUI 未来版本字段"}))
        );
        assert_eq!(
            preset.extra.get("未知数字"),
            Some(&serde_json::json!(12345))
        );

        // null 数组/对象归一为空
        assert!(
            preset
                .filter_order
                .iter()
                .any(|item| { item.filter_identifier == super::super::FilterIdentifier::Scale })
        );
        assert!(preset.metadata_items.is_empty());
        assert!(preset.attachment_items.is_empty());
        assert!(preset.stream_video_map.is_empty());
        assert_eq!(
            preset.subtitle_primary_color,
            super::super::SubtitleColor::default()
        );

        // 数字枚举容错
        assert_eq!(
            preset.video_quality_control_mode,
            super::super::QualityControlMode::Crf
        );
        assert_eq!(preset.auto_naming_option.as_i32(), 2);

        // 旧自定义滤镜字段迁移到排序系统后清空
        assert!(
            preset.custom_video_filters.is_empty(),
            "旧视频滤镜字段应被清空"
        );
        assert!(
            preset.custom_audio_filters.is_empty(),
            "旧音频滤镜字段应被清空"
        );
        let custom_items: Vec<_> = preset
            .filter_order
            .iter()
            .filter(|item| item.filter_identifier.is_custom())
            .collect();
        assert_eq!(custom_items.len(), 2, "旧视频/音频自定义滤镜应迁移为排序项");
        assert!(
            custom_items
                .iter()
                .any(|item| item.custom_filter_content == "hqdn3d=4:3:6:4.5"),
            "迁移后的视频自定义滤镜内容应保留"
        );

        // 未知枚举字符串容错为 Unknown(-1)
        assert_eq!(
            preset.subtitle_source,
            super::super::SubtitleSource::Unknown(-1)
        );

        // 旧写法的 null 字符串归一为空串
        assert!(preset.preset_note.is_empty());
        assert!(preset.output_container.is_empty());

        // 重新序列化后仍可再次导入（未知字段保留 + 旧字段已迁移）
        let exported = PresetIo::to_json_pretty(&preset);
        let again = PresetIo::from_str_3fui(&exported).expect("导出后重新导入");
        assert_eq!(again, preset);
    }

    #[test]
    fn preset_io_accepts_minimal_and_full_fixtures() {
        let minimal = include_str!("../../tests/fixtures/3fui_minimal.json");
        let preset = PresetIo::from_str_3fui(minimal).expect("最小 fixture");
        assert_eq!(preset.preset_note, "最小预设");
        assert_eq!(preset.video_encoder_codec, "libx264");
        // fixture 使用旧成员名 `附加_3FUI`，导入后映射为兼容后缀策略。
        assert_eq!(
            preset.auto_naming_option,
            crate::preset::AutoNamingOption::AppendCompat
        );
        assert_eq!(preset.extra.len(), 1);

        let full = include_str!("../../tests/fixtures/3fui_full_clean.json");
        let preset = PresetIo::from_str_3fui(full).expect("全量 fixture");
        assert_eq!(preset.preset_note, "全量干净预设");
        assert_eq!(preset.video_encoder_codec, "libx265");
        assert_eq!(preset.audio_encoder_id, "aac");
        // 全量 fixture 写出全部 189 个持久化字段（3FUI 行为：所有字段都写）
        let value: Value = serde_json::from_str(full.strip_prefix('\u{feff}').unwrap_or(full))
            .expect("全量 fixture 是合法 JSON");
        let object = value.as_object().expect("JSON 对象");
        assert_eq!(object.len(), 189, "全量 fixture 应包含 189 个持久化字段");
        assert_eq!(
            object.get("视频参数_分段分钟"),
            Some(&serde_json::json!(0)),
            "全量 fixture 应包含分段分钟默认值 0"
        );
        assert_eq!(
            object.get("视频参数_分段最低分钟"),
            Some(&serde_json::json!(0)),
            "全量 fixture 应包含分段最低分钟默认值 0"
        );
        let exported = PresetIo::to_json_pretty(&preset);
        let value: Value = serde_json::from_str(&exported).expect("导出 JSON");
        assert_eq!(value.as_object().expect("对象").len(), 189);
    }

    /// 旧预设的 `附加_3FUI` 成员名可导入为兼容后缀策略；导出统一使用新成员名。
    #[test]
    fn legacy_auto_naming_member_name_imports_and_exports_new_name() {
        let legacy = r#"{"输出_自动命名选项":"附加_3FUI"}"#;
        let preset = PresetIo::from_str_3fui(legacy).expect("旧成员名应可导入");
        assert_eq!(
            preset.auto_naming_option,
            crate::preset::AutoNamingOption::AppendCompat
        );

        let exported = PresetIo::to_json_pretty(&preset);
        assert!(
            exported.contains("\"输出_自动命名选项\": \"附加_兼容后缀\""),
            "导出应使用新成员名：{exported}"
        );
        assert!(
            !exported.contains("附加_3FUI"),
            "导出不应再写旧成员名：{exported}"
        );
    }

    #[test]
    fn preset_io_rejects_invalid_json_with_chinese_error() {
        let error = PresetIo::from_str_3fui("{ 不是 JSON").expect_err("非法 JSON 应报错");
        assert!(matches!(error, PresetError::Json(_)));
        assert!(error.to_string().contains("预设 JSON 解析失败"));
        assert!(!PresetIo::to_json_pretty(&PresetV6::default()).contains('\u{feff}'));
    }

    #[test]
    fn safe_file_name_and_default_name_match_3fui() {
        assert_eq!(safe_file_name("  我的预设  "), "我的预设");
        assert_eq!(
            safe_file_name("a/b\\c:d*e?f\"g<h>i|j"),
            "a_b_c_d_e_f_g_h_i_j"
        );
        assert_eq!(safe_file_name("预设.json"), "预设");
        let fallback = safe_file_name("");
        assert!(
            fallback.starts_with("预设-"),
            "空名回退为 预设-yyyyMMdd-HHmmss"
        );
        let rest = fallback.trim_start_matches("预设-");
        assert_eq!(rest.len(), 15, "yyyyMMdd-HHmmss 共 15 个字符");
        assert!(rest.as_bytes()[8] == b'-');
        assert!(
            rest.chars()
                .enumerate()
                .all(|(index, ch)| index == 8 || ch.is_ascii_digit())
        );
        // 非法字符逐个替换为 _（与 3FUI 一致，不因全非法而回退）
        assert_eq!(safe_file_name("///"), "___");
    }

    /// “保存新预设”绝不覆盖已有文件：重名依次追加 `-2`、`-3`…
    #[test]
    fn save_new_avoids_existing_names_and_never_overwrites() {
        let root = unique_temp_dir("save-new");
        let store = PresetStore::new(&root);

        let mut existing = PresetV6::default();
        existing.preset_note = "原有内容".to_owned();
        assert_eq!(
            store.save("阿尔法", &existing).expect("保存既有预设"),
            "阿尔法"
        );
        let existing_path = store.user_dir().join("阿尔法.json");
        let existing_text = std::fs::read_to_string(&existing_path).expect("读取既有预设");

        let mut fresh = PresetV6::default();
        fresh.preset_note = "新预设".to_owned();
        assert_eq!(
            store.save_new("阿尔法", &fresh, false).expect("保存新预设"),
            "阿尔法-2"
        );
        assert_eq!(
            std::fs::read_to_string(&existing_path).expect("读取既有预设"),
            existing_text,
            "既有预设文件不得被覆盖"
        );
        assert_eq!(
            store.load("阿尔法-2").expect("读取新预设").preset_note,
            "新预设"
        );
        assert_eq!(
            store
                .save_new("阿尔法.json", &fresh, false)
                .expect("保存新预设"),
            "阿尔法-3",
            "带 .json 后缀的名称应剥后缀后参与避让"
        );
        assert_eq!(
            store
                .save_new("  阿尔法  ", &fresh, false)
                .expect("保存新预设"),
            "阿尔法-4",
            "首尾空白应清理后参与避让"
        );
        // 排序文件：新预设追加末尾，旧项保持在开头。
        assert_eq!(
            store.read_order(),
            vec![
                "阿尔法.json".to_owned(),
                "阿尔法-2.json".to_owned(),
                "阿尔法-3.json".to_owned(),
                "阿尔法-4.json".to_owned(),
            ]
        );

        // 大小写不敏感避让（与列表/排序文件的去重语义一致）。
        assert_eq!(
            store.save_new("Alpha", &fresh, false).expect("保存"),
            "Alpha"
        );
        assert_eq!(
            store.save_new("alpha", &fresh, false).expect("保存"),
            "alpha-2"
        );

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn save_new_empty_name_uses_timestamp_and_stays_unique() {
        let root = unique_temp_dir("save-new-empty");
        let store = PresetStore::new(&root);
        let first = store
            .save_new("   ", &PresetV6::default(), false)
            .expect("空名应回退时间戳名");
        assert!(first.starts_with("预设-"), "空名回退名称：{first}");
        let second = store
            .save_new("", &PresetV6::default(), false)
            .expect("再次空名保存");
        assert!(second.starts_with("预设-"));
        assert_ne!(first, second, "同一秒内再次保存也必须避让");
        assert!(store.user_dir().join(format!("{first}.json")).is_file());
        assert!(store.user_dir().join(format!("{second}.json")).is_file());
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn unique_user_name_previews_without_writing() {
        let root = unique_temp_dir("unique-preview");
        let store = PresetStore::new(&root);
        assert_eq!(store.unique_user_name("预览").expect("计算唯一名"), "预览");
        assert!(
            !store.user_dir().join("预览.json").exists(),
            "仅计算唯一名时不应写盘"
        );
        std::fs::create_dir_all(store.user_dir()).expect("创建用户目录");
        std::fs::write(store.user_dir().join("预览.json"), b"{}").expect("写占位预设");
        assert_eq!(
            store.unique_user_name("预览").expect("计算唯一名"),
            "预览-2"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// 覆盖保存（“覆盖当前”）沿用同一路径并改写内容。
    #[test]
    fn save_with_output_location_overwrites_same_user_preset() {
        let root = unique_temp_dir("overwrite");
        let store = PresetStore::new(&root);
        let mut preset = PresetV6::default();
        preset.preset_note = "第一版".to_owned();
        assert_eq!(
            store
                .save_with_output_location("覆盖项", &preset, false)
                .expect("首次保存"),
            "覆盖项"
        );
        preset.preset_note = "第二版".to_owned();
        assert_eq!(
            store
                .save_with_output_location("覆盖项", &preset, false)
                .expect("覆盖保存"),
            "覆盖项"
        );
        assert_eq!(store.load("覆盖项").expect("读取").preset_note, "第二版");
        // 覆盖不产生 -2 文件，排序文件只有一行。
        assert!(!store.user_dir().join("覆盖项-2.json").exists());
        assert_eq!(store.read_order(), vec!["覆盖项.json".to_owned()]);
        std::fs::remove_dir_all(&root).ok();
    }

    /// 导入同名预设改为避让（与上游“会覆盖同名文件”的差异）。
    #[test]
    fn import_file_avoids_overwriting_existing_user_preset() {
        let root = unique_temp_dir("import-avoid");
        let store = PresetStore::new(&root);
        std::fs::create_dir_all(store.community_dir()).expect("创建社区目录");
        let mut source = PresetV6::default();
        source.preset_note = "社区来源".to_owned();
        PresetIo::save_atomic(&store.community_dir().join("同名导入.json"), &source)
            .expect("写社区预设");

        let mut existing = PresetV6::default();
        existing.preset_note = "用户原有".to_owned();
        store.save("同名导入", &existing).expect("保存已有用户预设");

        let imported = store
            .import_file(&store.community_dir().join("同名导入.json"))
            .expect("导入预设");
        assert_eq!(imported, "同名导入-2");
        assert_eq!(
            store.load("同名导入").expect("读取原有预设").preset_note,
            "用户原有",
            "导入不得覆盖同名用户预设"
        );
        assert_eq!(
            store.load("同名导入-2").expect("读取导入预设").preset_note,
            "社区来源"
        );
        std::fs::remove_dir_all(&root).ok();
    }

    /// 排他原子写：目标存在时返回 `AlreadyExists` 且不改动原文件、不残留临时文件。
    #[test]
    fn write_atomic_new_refuses_existing_target() {
        let root = unique_temp_dir("atomic-new");
        let path = root.join("锁定.json");
        std::fs::write(&path, "原始内容").expect("写原文件");
        let error = write_atomic_new(&path, "新内容".as_bytes()).expect_err("目标存在应失败");
        assert_eq!(error.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read_to_string(&path).expect("读取原文件"),
            "原始内容"
        );

        let new_path = root.join("新文件.json");
        write_atomic_new(&new_path, "新内容".as_bytes()).expect("新目标应写入");
        assert_eq!(
            std::fs::read_to_string(&new_path).expect("读取新文件"),
            "新内容"
        );
        let leftovers: Vec<String> = std::fs::read_dir(&root)
            .expect("读取临时目录")
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "不应残留临时文件：{leftovers:?}");
        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn preset_store_roundtrip_and_order() {
        let root = unique_temp_dir("store-roundtrip");
        let store = PresetStore::new(&root);

        let mut first = PresetV6::default();
        first.preset_note = "第一个".to_owned();
        first.output_location = root.to_string_lossy().into_owned();
        let first_name = store.save("阿尔法", &first).expect("保存预设");
        assert_eq!(first_name, "阿尔法");
        assert!(store.user_dir().join("阿尔法.json").is_file());
        // 保存输出位置（预设含输出位置 → 默认保存）
        let loaded = store.load("阿尔法").expect("读取预设");
        assert_eq!(loaded.output_location, first.output_location);

        let mut second = PresetV6::default();
        second.preset_note = "第二个".to_owned();
        store.save("贝塔", &second).expect("保存第二个预设");

        // list_user 按排序文件顺序（保存顺序）返回
        let list = store.list_user().expect("列出用户预设");
        assert_eq!(
            list.iter()
                .map(|entry| entry.name.as_str())
                .collect::<Vec<_>>(),
            vec!["阿尔法", "贝塔"]
        );
        assert_eq!(list[0].note, "第一个");
        assert!(store.order_file().is_file());

        // 重命名：替换排序文件对应行，不追加
        store.rename("贝塔", "伽马").expect("重命名");
        assert!(!store.user_dir().join("贝塔.json").exists());
        assert!(store.user_dir().join("伽马.json").is_file());
        let order = store.read_order();
        assert_eq!(order, vec!["阿尔法.json", "伽马.json"]);
        assert_eq!(
            store
                .list_user()
                .expect("重命名后列表")
                .iter()
                .map(|entry| entry.name.clone())
                .collect::<Vec<_>>(),
            vec!["阿尔法", "伽马"]
        );

        // 手工重排排序文件后列表顺序跟随
        store
            .write_order(&["伽马.json".to_owned(), "阿尔法.json".to_owned()])
            .expect("写排序");
        assert_eq!(
            store
                .list_user()
                .expect("重排后列表")
                .iter()
                .map(|entry| entry.name.clone())
                .collect::<Vec<_>>(),
            vec!["伽马", "阿尔法"]
        );

        // 删除：文件消失但排序文件保留旧行（3FUI 行为）
        store.delete("伽马").expect("删除预设");
        assert!(!store.user_dir().join("伽马.json").exists());
        assert!(store.read_order().iter().any(|name| name == "伽马.json"));
        assert!(matches!(
            store.delete("伽马"),
            Err(PresetError::NotFound(_))
        ));

        // 保存时显式清空输出位置
        let name = store
            .save_with_output_location("无输出位置", &first, false)
            .expect("保存且清空输出位置");
        let cleared = store.load(&name).expect("读取");
        assert!(cleared.output_location.is_empty());
        assert!(cleared.machine_name.is_empty());

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn preset_store_community_order_and_import_export() {
        let root = unique_temp_dir("store-community");
        let store = PresetStore::new(&root);
        std::fs::create_dir_all(store.community_dir()).expect("创建社区目录");

        let mut older = PresetV6::default();
        older.preset_note = "社区旧".to_owned();
        PresetIo::save_atomic(&store.community_dir().join("社区旧.json"), &older)
            .expect("写社区预设");
        // 修改时间排序：先写旧，后写新（文件系统 mtime 精度足够）
        std::thread::sleep(crate::time::Duration::from_millis(20));
        let mut newer = PresetV6::default();
        newer.preset_note = "社区新".to_owned();
        PresetIo::save_atomic(&store.community_dir().join("社区新.json"), &newer)
            .expect("写社区预设");

        let community = store.list_community().expect("社区列表");
        assert_eq!(
            community
                .iter()
                .map(|entry| entry.name.clone())
                .collect::<Vec<_>>(),
            vec!["社区旧", "社区新"]
        );

        // 从社区读取
        let loaded = store.load("社区旧").expect("读取社区预设");
        assert_eq!(loaded.preset_note, "社区旧");

        // 导入：写入用户目录并追加排序文件
        let imported = store
            .import_file(&store.community_dir().join("社区新.json"))
            .expect("导入预设");
        assert_eq!(imported, "社区新");
        assert!(store.user_dir().join("社区新.json").is_file());
        assert!(store.read_order().iter().any(|name| name == "社区新.json"));

        // 导出：复制原始文件
        let export_path = root.join("导出").join("我的导出.json");
        store.export_file("社区新", &export_path).expect("导出预设");
        assert!(export_path.is_file());
        let exported = PresetIo::load_file(&export_path).expect("读取导出文件");
        assert_eq!(exported.preset_note, "社区新");
        assert!(matches!(
            store.export_file("不存在", &export_path),
            Err(PresetError::NotFound(_))
        ));

        std::fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn preset_store_handles_broken_preset_file_gracefully() {
        let root = unique_temp_dir("store-broken");
        let store = PresetStore::new(&root);
        std::fs::create_dir_all(store.user_dir()).expect("创建用户目录");
        std::fs::write(store.user_dir().join("损坏.json"), b"{ not json").expect("写坏文件");
        let list = store.list_user().expect("列表不应因坏文件失败");
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].note, "此文件无法按 v6 预设读取");
        assert!(matches!(store.load("损坏"), Err(PresetError::Json(_))));
        std::fs::remove_dir_all(&root).ok();
    }
}
