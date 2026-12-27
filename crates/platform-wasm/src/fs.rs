//! 浏览器端没有本机文件系统：所有文件/目录操作显式失败。
//!
//! 文件列表、预设读写、导入导出、FFmpeg 目录等都必须走远端服务 API（见 `ui/src/remote/`
//! 端口与 `ui-web` HTTP 实现），调用方不得把浏览器当成拥有本地磁盘的桌面进程。

use std::path::{Path, PathBuf};

/// 统一的“Web 端不支持本机文件系统”错误文案。
pub const UNSUPPORTED_FS_MESSAGE: &str =
    "Web 端不支持本机文件系统操作；请通过远端服务 API 访问文件";

/// 浏览器端读取本机文件：显式失败。
pub fn read(_path: &Path) -> Result<Vec<u8>, String> {
    Err(UNSUPPORTED_FS_MESSAGE.to_owned())
}

/// 浏览器端读取本机文本文件：显式失败。
pub fn read_to_string(_path: &Path) -> Result<String, String> {
    Err(UNSUPPORTED_FS_MESSAGE.to_owned())
}

/// 浏览器端写本机文件：显式失败。
pub fn write(_path: &Path, _contents: &[u8]) -> Result<(), String> {
    Err(UNSUPPORTED_FS_MESSAGE.to_owned())
}

/// 浏览器端读本机目录：显式失败（不返回空列表伪装“目录为空”）。
pub fn read_dir(_path: &Path) -> Result<Vec<PathBuf>, String> {
    Err(UNSUPPORTED_FS_MESSAGE.to_owned())
}

/// 浏览器端创建本机目录：显式失败。
pub fn create_dir_all(_path: &Path) -> Result<(), String> {
    Err(UNSUPPORTED_FS_MESSAGE.to_owned())
}

/// 浏览器端删除本机文件：显式失败。
pub fn remove_file(_path: &Path) -> Result<(), String> {
    Err(UNSUPPORTED_FS_MESSAGE.to_owned())
}

/// 浏览器端改名/移动本机文件：显式失败。
pub fn rename(_from: &Path, _to: &Path) -> Result<(), String> {
    Err(UNSUPPORTED_FS_MESSAGE.to_owned())
}

/// 浏览器端不探测本机路径是否存在（恒为 `false`，调用方应改用服务端列表/校验）。
#[must_use]
pub fn exists(_path: &Path) -> bool {
    false
}
