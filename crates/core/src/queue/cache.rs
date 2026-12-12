//! 未处理任务缓存（Task 23）。
//!
//! 复刻 3FUI `QueuePendingTasks_v6.json` 的语义（见 `项目设计说明` §6）：
//! - 只持久化「未处理（Pending）」的任务；
//! - 自有 JSON schema，带 `version` 字段（加载时版本不匹配报错并按需删除）；
//! - 加载时重新生成 `TaskId`（新 GUID）、`allow_auto_start=false`（不会被自动调度重启）；
//! - 使用「同目录临时文件 + rename」原子写（UTF-8 无 BOM）。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::preset::PresetV6;
use crate::queue::{Task, TaskState};
use crate::settings::DataPaths;

/// 缓存 schema 版本（不兼容时拒绝加载，避免误读）。
pub const CACHE_VERSION: u32 = 1;

/// 缓存文件名（位于 `DataPaths::cache_dir`）。
pub const CACHE_FILE_NAME: &str = "QueuePendingTasks_v6.json";

/// 未处理任务缓存错误。
#[derive(Debug, thiserror::Error)]
pub enum CacheError {
    /// 读取/写入缓存文件失败。
    #[error("队列缓存文件 {path} 读写失败：{source}")]
    Io {
        /// 缓存文件路径。
        path: PathBuf,
        /// 底层 IO 错误。
        #[source]
        source: std::io::Error,
    },
    /// JSON 序列化/反序列化失败。
    #[error("队列缓存 JSON 解析失败：{0}")]
    Json(#[from] serde_json::Error),
    /// 缓存版本与当前程序不兼容。
    #[error("队列缓存版本不兼容：文件版本 {actual}，当前支持 {expected}")]
    VersionMismatch {
        /// 当前程序支持的版本。
        expected: u32,
        /// 文件里的版本。
        actual: u32,
    },
}

/// 单个未处理任务的缓存项（自有字段命名，保持稳定）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PendingTask {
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
    /// 现成命令行（集成工具任务）。
    pub command_line: Option<Vec<String>>,
    /// 是否允许自动启动（写出时保留，加载时强制为 false）。
    pub allow_auto_start: bool,
}

/// 缓存文件内容。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct PendingTaskCache {
    /// schema 版本。
    pub version: u32,
    /// 保存时间（UNIX 秒；便于人工排查，不参与逻辑）。
    pub saved_at_secs: u64,
    /// 任务列表。
    pub tasks: Vec<PendingTask>,
}

/// 缓存文件路径。
pub fn cache_file_path(data: &DataPaths) -> PathBuf {
    data.cache_dir.join(CACHE_FILE_NAME)
}

/// 保存未处理任务；返回实际写入的任务数量（非 Pending 任务被忽略）。
pub fn save_pending(data: &DataPaths, tasks: &[Task]) -> Result<usize, CacheError> {
    let items: Vec<PendingTask> = tasks
        .iter()
        .filter(|task| task.state == TaskState::Pending)
        .filter(|task| task.preset.is_some() || task.command_line.is_some())
        .map(|task| PendingTask {
            name: task.name.clone(),
            input: task.input.clone(),
            output: task.output.clone(),
            output_auto_named: task.output_auto_named,
            preset: task.preset.clone(),
            command_line: task.command_line.clone(),
            allow_auto_start: task.allow_auto_start,
        })
        .collect();
    let cache = PendingTaskCache {
        version: CACHE_VERSION,
        saved_at_secs: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0),
        tasks: items,
    };
    let path = cache_file_path(data);
    let json = serde_json::to_vec_pretty(&cache)?;
    write_atomic(&path, &json).map_err(|source| CacheError::Io {
        path: path.clone(),
        source,
    })?;
    Ok(cache.tasks.len())
}

/// 加载缓存并恢复为任务；文件不存在返回空列表。
///
/// 按 3FUI 语义：每个任务使用**新 TaskId**、`allow_auto_start=false`。
pub fn load_pending(data: &DataPaths) -> Result<Vec<Task>, CacheError> {
    let path = cache_file_path(data);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(source) => return Err(CacheError::Io { path, source }),
    };
    let text = String::from_utf8_lossy(&bytes);
    let cache: PendingTaskCache = serde_json::from_str(strip_utf8_bom(&text))?;
    if cache.version != CACHE_VERSION {
        return Err(CacheError::VersionMismatch {
            expected: CACHE_VERSION,
            actual: cache.version,
        });
    }
    Ok(cache.tasks.into_iter().map(task_from_pending).collect())
}

/// 删除缓存文件；返回是否真的删除了文件（不存在返回 `false`）。
pub fn delete_pending(data: &DataPaths) -> Result<bool, CacheError> {
    let path = cache_file_path(data);
    match fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(source) => Err(CacheError::Io { path, source }),
    }
}

/// 加载并随后删除缓存文件（引擎启动时使用；文件不存在返回空列表）。
///
/// 即使加载失败也会尝试删除文件（避免坏缓存每次启动都重复报错）。
pub fn take_pending(data: &DataPaths) -> Result<Vec<Task>, CacheError> {
    let result = load_pending(data);
    let _ = delete_pending(data);
    result
}

/// 缓存项 → 任务（新 TaskId、允许自动启动固定 false）。
fn task_from_pending(item: PendingTask) -> Task {
    let mut task = match (item.preset, item.command_line) {
        (Some(preset), _) => Task::new_preset(item.input.clone(), preset),
        (None, Some(argv)) => Task::new_command_line(item.name.clone(), argv),
        // 理论不可达（save_pending 过滤了两种都为空的任务）；保底作为空命令行任务。
        (None, None) => Task::new_command_line(item.name.clone(), Vec::new()),
    };
    task.name = item.name;
    task.input = item.input;
    task.output = item.output;
    task.output_auto_named = item.output_auto_named;
    // 3FUI：加载后的任务不允许自动启动，必须用户手动开始。
    task.allow_auto_start = false;
    task
}

/// 用「同目录临时文件 + rename」原子写。
fn write_atomic(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write as _;

    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "ffmpegfreeui-rs-cache".to_owned());
    let temp_path = parent.join(format!(".{file_name}.tmp-{}", std::process::id()));
    let result = (|| {
        let mut file = fs::File::create(&temp_path)?;
        file.write_all(bytes)?;
        file.flush()?;
        file.sync_all()?;
        fs::rename(&temp_path, path)
    })();
    if result.is_err() {
        fs::remove_file(&temp_path).ok();
    }
    result
}

/// 去掉 UTF-8 BOM（容忍手工编辑过的缓存文件）。
fn strip_utf8_bom(text: &str) -> &str {
    text.strip_prefix('\u{feff}').unwrap_or(text)
}
