//! 质量评测页原生文件 helper（仅非 wasm 目标编译）。
//!
//! 读取与原子写入与桌面历史实现逐项对等：写前读现有文件校验（损坏/高版本、
//! `evaluation` 非对象一律拒绝覆盖并保留原文件）；同目录唯一临时文件
//! （pid + 进程内序号）、`create_new`、`write_all`、`sync_all`、rename；
//! 失败清理临时文件。写锁保证进程内并发写与读改写互斥。

use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use super::validate_quality_document_bytes;

static QUALITY_WRITE_LOCK: Mutex<()> = Mutex::new(());
static QUALITY_TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// 读取页面状态文本；文件不存在返回 `Ok(None)`（不创建文件）。
///
/// # Errors
/// 读取失败（权限、IO、非 UTF-8 等）返回原始 `io::Error`。
pub fn read_quality_page_text(path: &Path) -> io::Result<Option<String>> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

/// 原子写页面状态：同目录唯一临时文件 + 改名替换；已有文件损坏时拒绝覆盖。
///
/// # Errors
/// 已有文件损坏/版本不兼容返回 [`io::ErrorKind::InvalidData`]；IO 失败返回原始错误。
pub fn write_quality_json_atomic(path: &Path, text: &str) -> io::Result<()> {
    write_quality_json_atomic_with_rename(path, text, |temp, target| fs::rename(temp, target))
}

/// 原子写页面状态（可注入 rename 实现，供失败注入测试）。
///
/// # Errors
/// 已有文件损坏/版本不兼容返回 [`io::ErrorKind::InvalidData`]；IO 失败返回原始错误。
pub fn write_quality_json_atomic_with_rename(
    path: &Path,
    text: &str,
    rename: impl FnOnce(&Path, &Path) -> io::Result<()>,
) -> io::Result<()> {
    let _guard = QUALITY_WRITE_LOCK
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    match fs::read(path) {
        Ok(bytes) => {
            validate_quality_document_bytes(&bytes).map_err(|problem| {
                io::Error::new(io::ErrorKind::InvalidData, problem.write_message())
            })?;
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("QualityPage.json");
    let sequence = QUALITY_TEMP_SEQ.fetch_add(1, Ordering::SeqCst);
    let temp = parent.join(format!(".{name}.{}.{}.tmp", std::process::id(), sequence));
    let result = (|| -> io::Result<()> {
        let mut file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        drop(file);
        rename(&temp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}
