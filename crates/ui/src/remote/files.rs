//! 文件数据源端口（`/fs/roots`、`/fs/list`）。
//!
//! 未安装时 `FilePicker` 沿用本地 `std::fs`；wasm 由 `ui-web` 安装只读媒体根数据源。
//! 本端口不提供保存/上传/建目录。

use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// 目录列表项（服务器 `FsEntryDto` 的 UI 侧映射）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntryData {
    /// 文件名（不含目录）。
    pub name: String,
    /// 完整路径。
    pub path: PathBuf,
    /// 是否为目录。
    pub is_dir: bool,
    /// 文件大小（字节；目录或不可读时 `None`）。
    pub size_bytes: Option<u64>,
    /// 修改时间（Unix 毫秒；不可读时 `None`）。
    pub modified_unix_ms: Option<u64>,
}

/// 浏览器/远程文件数据源。
pub trait FileSource: Send + Sync {
    /// 允许浏览的媒体根。
    fn roots(&self) -> Vec<PathBuf>;
    /// 是否为远程数据源（`true` 时 `FilePicker` 走异步加载并禁用保存）。
    fn is_remote(&self) -> bool;
    /// 发起目录列表请求，返回请求号（用于 [`Self::poll_list`]）。
    fn request_list(&self, path: &Path) -> u64;
    /// 取走请求结果；`None` = 仍在进行（或请求号未知）。
    fn poll_list(&self, request_id: u64) -> Option<Result<Vec<DirEntryData>, String>>;
    /// 是否支持“保存到本机”对话框（Web 恒为 `false`，改用下载）。
    fn save_supported(&self) -> bool;
    /// 重新请求媒体根列表（刷新 `/fs/roots` 缓存；用于首次无根或获取失败后的显式重试）。
    ///
    /// 默认无操作返回 `false`（本地/静态源无需刷新）；浏览器实现仅在当前无缓存且
    /// 没有在途 roots 请求时发起一次新获取并返回 `true`。
    fn request_roots(&self) -> bool {
        false
    }
}

static FILE_SOURCE: OnceLock<Arc<dyn FileSource>> = OnceLock::new();

/// 安装文件数据源（全局一次）；已安装时返回传入的 `Arc`。
pub fn install_file_source(source: Arc<dyn FileSource>) -> Result<(), Arc<dyn FileSource>> {
    FILE_SOURCE.set(source)
}

/// 当前文件数据源（未安装 = `None`，走本地实现）。
#[must_use]
pub fn file_source() -> Option<Arc<dyn FileSource>> {
    FILE_SOURCE.get().cloned()
}
