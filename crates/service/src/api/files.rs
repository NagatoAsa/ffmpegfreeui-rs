//! 文件浏览/媒体根 API DTO（接口契约）。
//!
//! `/fs/list` 只接受媒体根内路径；省略 `path` 时返回根列表（`path` 省略）。
//! `is_media` 的扩展名表由 `service::media::MEDIA_EXTENSIONS` 固定。

use serde::{Deserialize, Serialize};

/// 文件系统条目类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FsEntryKind {
    /// 目录。
    Dir,
    /// 普通文件。
    File,
}

/// 目录列表中的一项。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsEntryDto {
    /// 文件名（不含目录）。
    pub name: String,
    /// 绝对路径文本（位于媒体根内）。
    pub path: String,
    /// 类型。
    pub kind: FsEntryKind,
    /// 是否为媒体文件（按固定扩展名表；目录恒为 `false`）。
    pub is_media: bool,
    /// 文件大小（字节；目录/不可读时省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// 修改时间（Unix 毫秒；不可读时省略）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modified_unix_ms: Option<u64>,
}

/// `GET /fs/list?path=` 响应。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsListDto {
    /// 被列出的目录路径（省略 = 返回媒体根列表）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    /// 条目列表。
    #[serde(default)]
    pub entries: Vec<FsEntryDto>,
}

/// `GET /fs/roots` 响应：`{roots:[string]}`。
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsRootsDto {
    /// 媒体根绝对路径列表。
    #[serde(default)]
    pub roots: Vec<String>,
}
