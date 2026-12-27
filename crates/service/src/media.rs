//! 媒体根与路径安全。
//!
//! - 启动时用 [`MediaRoots::from_roots`] 校验并 canonicalize 全部根；拒绝缺失/非目录/相对根，
//!   拒绝与**配置的 canonical 数据目录**重叠（根等于/包含数据目录，或根位于数据目录内）。
//!   不硬编码字面 `/data`：默认容器数据目录是 `/data` 时自然受保护，自定义 `--data-dir`
//!   只保护该自定义目录；
//! - 默认媒体根 `/media`（`FFMPEGFREEUI_RS_WEB_MEDIA_ROOTS` 未设置/为空时），Unix 下用 `:`
//!   分隔（Windows 用 `;`，经 `std::env::split_paths` 保持跨目标可编译）；
//! - 所有路径解析先拒绝空/相对/含 `..`/NUL 的原始路径，再 `canonicalize` 后按组件前缀
//!   判断是否位于任一媒体根内；根外符号链接一律拒绝，列举目录时隐藏逃逸/悬空符号链接；
//! - [`MEDIA_EXTENSIONS`] 与 UI `FileFilter::CommonMedia`（视频/音频/字幕/图片并集）一致，
//!   用于 `/fs/list` 的 `is_media` 标记；本模块不依赖 UI（service 不得依赖 ui），因此为
//!   独立实现并以等价测试钉住（边界复制）；
//! - [`MediaRoots`] 只读、可跨线程共享；真正的输出写入强制仍由引擎 `EngineConfig::output_roots`
//!   完成，本模块提供 service 侧预校验（`resolve_output_dir`/`contains`）。

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::UNIX_EPOCH;

pub use crate::api::files::{FsEntryDto, FsEntryKind};

/// 媒体根配置环境变量。
pub const MEDIA_ROOTS_ENV: &str = "FFMPEGFREEUI_RS_WEB_MEDIA_ROOTS";
/// 未配置媒体根时的默认根（容器约定）。
pub const DEFAULT_MEDIA_ROOT: &str = "/media";

/// 媒体文件扩展名表（小写；与 UI `FileFilter::CommonMedia` 的视频/音频/字幕/图片并集一致）。
///
/// 顺序与 UI 的 `VIDEO_EXTS` → `AUDIO_EXTS` → `SUBTITLE_EXTS` → `IMAGE_EXTS` 一致；
/// `is_media` 判定大小写不敏感。目录、无扩展名与表外扩展名一律 `false`。
pub const MEDIA_EXTENSIONS: &[&str] = &[
    // 视频（UI VIDEO_EXTS）
    "mp4", "mkv", "mov", "avi", "webm", "ts", "m2ts", "flv", "wmv", "mp4v", "m4v", "es", "mpg",
    "mpeg", "vob", "3gp", "ogv", "mxf", "rmvb", "rm", "divx", "asf", "f4v",
    // 音频（UI AUDIO_EXTS）
    "mp3", "aac", "flac", "wav", "m4a", "opus", "ogg", "oga", "wma", "ape", "alac", "aiff", "aif",
    "ac3", "dts", "mka", "amr", "mid", "midi", // 字幕（UI SUBTITLE_EXTS）
    "srt", "ass", "ssa", "vtt", "sup", "sub", "idx", "sbv", "lrc", "ttml", "dfxp",
    // 图片（UI IMAGE_EXTS）
    "jpg", "jpeg", "png", "webp", "bmp", "gif", "tif", "tiff", "avif", "jxl", "heic", "heif", "ico",
    "svg",
];

/// 媒体根配置/校验错误（启动失败时由 Web 映射为配置错误 exit 2）。
#[derive(Debug, thiserror::Error)]
pub enum MediaRootError {
    /// 未配置任何媒体根。
    #[error("未配置媒体根（至少需要一个已存在的绝对目录）")]
    NoRoots,
    /// 媒体根不是绝对路径（含空路径）。
    #[error("媒体根必须为绝对路径：{}", .0.display())]
    Relative(PathBuf),
    /// 媒体根不存在。
    #[error("媒体根不存在：{}", .0.display())]
    Missing(PathBuf),
    /// 媒体根存在但不是目录。
    #[error("媒体根不是目录：{}", .0.display())]
    NotDirectory(PathBuf),
    /// 媒体根与配置的数据目录重叠（相等、根包含数据目录或根位于数据目录内）。
    #[error(
        "媒体根与数据目录重叠（媒体根 {}，数据目录 {}）；媒体根不能等于/包含数据目录，也不能位于数据目录内",
        .root.display(),
        .data_dir.display()
    )]
    OverlapsDataDir {
        /// canonical 媒体根。
        root: PathBuf,
        /// canonical 数据目录。
        data_dir: PathBuf,
    },
    /// 配置的数据目录无法规范化（不存在/不可访问）。
    #[error("数据目录无效（{}）：{reason}", .path.display())]
    InvalidDataDir {
        /// 配置的数据目录。
        path: PathBuf,
        /// 失败原因。
        reason: String,
    },
    /// 媒体根无法访问/规范化。
    #[error("媒体根无效（{}）：{reason}", .path.display())]
    InvalidRoot {
        /// 配置的媒体根。
        path: PathBuf,
        /// 失败原因。
        reason: String,
    },
}

/// 路径解析错误（越界/缺失/类型不符/无效；均携带调用方传入的原始路径）。
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PathError {
    /// 路径（规范化后）不在任何媒体根内。
    #[error("路径不在媒体根内：{}", .0.display())]
    OutsideRoot(PathBuf),
    /// 路径不存在。
    #[error("路径不存在：{}", .0.display())]
    NotFound(PathBuf),
    /// 路径存在但不是目录。
    #[error("不是目录：{}", .0.display())]
    NotADirectory(PathBuf),
    /// 路径存在但不是普通文件。
    #[error("不是文件：{}", .0.display())]
    NotAFile(PathBuf),
    /// 原始路径无效（空/相对/含 `..`/NUL/特殊文件类型）。
    #[error("无效路径：{}", .0.display())]
    Invalid(PathBuf),
}

impl PathError {
    /// 出错路径（调用方传入的原始路径）。
    #[must_use]
    pub fn path(&self) -> &Path {
        match self {
            PathError::OutsideRoot(path)
            | PathError::NotFound(path)
            | PathError::NotADirectory(path)
            | PathError::NotAFile(path)
            | PathError::Invalid(path) => path,
        }
    }
}

/// 列目录错误：路径解析错误或底层 IO 读取失败。
#[derive(Debug, thiserror::Error)]
pub enum FsError {
    /// 目标目录路径解析失败。
    #[error(transparent)]
    Path(#[from] PathError),
    /// 读取目录项失败。
    #[error("无法读取目录 {}：{source}", .path.display())]
    Read {
        /// 目录路径。
        path: PathBuf,
        /// 底层 IO 错误。
        #[source]
        source: io::Error,
    },
}

/// 已校验的媒体根集合。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaRoots {
    roots: Vec<PathBuf>,
}

impl MediaRoots {
    /// 校验并 canonicalize 媒体根（见模块文档）。
    ///
    /// 根按输入顺序保留、canonical 重复项去重；`data_dir` 必须可 canonicalize（Web 启动时
    /// 已 `ensure_dirs`）。`data_dir` 只按配置值比较，不硬编码 `/data`。
    pub fn from_roots(roots: &[PathBuf], data_dir: &Path) -> Result<Self, MediaRootError> {
        if roots.is_empty() {
            return Err(MediaRootError::NoRoots);
        }
        let data_canonical =
            std::fs::canonicalize(data_dir).map_err(|error| MediaRootError::InvalidDataDir {
                path: data_dir.to_path_buf(),
                reason: error.to_string(),
            })?;
        let mut canonical_roots: Vec<PathBuf> = Vec::new();
        for root in roots {
            if root.as_os_str().is_empty() || !root.is_absolute() {
                return Err(MediaRootError::Relative(root.clone()));
            }
            let metadata = match std::fs::metadata(root) {
                Ok(metadata) => metadata,
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Err(MediaRootError::Missing(root.clone()));
                }
                Err(error) => {
                    return Err(MediaRootError::InvalidRoot {
                        path: root.clone(),
                        reason: error.to_string(),
                    });
                }
            };
            if !metadata.is_dir() {
                return Err(MediaRootError::NotDirectory(root.clone()));
            }
            let canonical =
                std::fs::canonicalize(root).map_err(|error| MediaRootError::InvalidRoot {
                    path: root.clone(),
                    reason: error.to_string(),
                })?;
            if canonical.starts_with(&data_canonical) || data_canonical.starts_with(&canonical) {
                return Err(MediaRootError::OverlapsDataDir {
                    root: canonical,
                    data_dir: data_canonical.clone(),
                });
            }
            if !canonical_roots.contains(&canonical) {
                canonical_roots.push(canonical);
            }
        }
        Ok(Self {
            roots: canonical_roots,
        })
    }

    /// 从 `FFMPEGFREEUI_RS_WEB_MEDIA_ROOTS` 读取媒体根；未设置/为空时使用默认 `/media`。
    ///
    /// 值按平台路径分隔符拆分（Unix `:`；Windows `;`），空段忽略；解析结果经
    /// [`Self::from_roots`] 校验（相对/缺失/非目录/与数据目录重叠均拒绝）。
    pub fn from_env(data_dir: &Path) -> Result<Self, MediaRootError> {
        let value = std::env::var_os(MEDIA_ROOTS_ENV);
        Self::from_env_value(value.as_deref(), data_dir)
    }

    /// 可注入环境值的 [`Self::from_env`]（不读写进程环境，便于测试）。
    fn from_env_value(value: Option<&OsStr>, data_dir: &Path) -> Result<Self, MediaRootError> {
        let roots = parse_env_roots(value);
        Self::from_roots(&roots, data_dir)
    }

    /// 已校验的 canonical 媒体根列表（按配置顺序）。
    #[must_use]
    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    /// 列举媒体根（`None`）或根内目录（`Some(dir)`）。
    ///
    /// - `None`：返回每个媒体根对应的目录条目（`kind=dir`、`is_media=false`、`size=None`）；
    /// - `Some(path)`：必须先通过根内目录校验；条目按「目录优先、再小写名称、再原名称」排序；
    ///   根外/悬空符号链接条目隐藏，根内符号链接按链接名保留。
    /// - 条目 `size` 仅文件给出；`modified_unix_ms` 读不到时省略。
    pub fn list(&self, path: Option<&Path>) -> Result<Vec<FsEntryDto>, FsError> {
        match path {
            None => Ok(self.list_roots()),
            Some(path) => {
                let directory = self.resolve_directory_for_list(path)?;
                self.list_directory(&directory)
            }
        }
    }

    /// 解析输入路径：必须存在（文件或目录）且 canonical 后位于某个媒体根内。
    ///
    /// 返回 canonical 路径；空/相对/含 `..`/NUL → [`PathError::Invalid`]，
    /// 缺失 → [`PathError::NotFound`]，根外（含符号链接逃逸）→ [`PathError::OutsideRoot`]。
    pub fn resolve_input(&self, path: &Path) -> Result<PathBuf, PathError> {
        let canonical = self.canonicalize_checked(path)?;
        let metadata =
            std::fs::metadata(&canonical).map_err(|_| PathError::NotFound(path.to_path_buf()))?;
        if metadata.is_file() || metadata.is_dir() {
            Ok(canonical)
        } else {
            Err(PathError::Invalid(path.to_path_buf()))
        }
    }

    /// 解析输出目录：必须已存在、是目录且在媒体根内；不创建目录。
    pub fn resolve_output_dir(&self, path: &Path) -> Result<PathBuf, PathError> {
        let canonical = self.canonicalize_checked(path)?;
        let metadata =
            std::fs::metadata(&canonical).map_err(|_| PathError::NotFound(path.to_path_buf()))?;
        if metadata.is_dir() {
            Ok(canonical)
        } else {
            Err(PathError::NotADirectory(path.to_path_buf()))
        }
    }

    /// 解析媒体文件：必须存在、是普通文件且在媒体根内（扩展名不限，内容类型由 Web 层判定）。
    pub fn resolve_media_file(&self, path: &Path) -> Result<PathBuf, PathError> {
        let canonical = self.canonicalize_checked(path)?;
        let metadata =
            std::fs::metadata(&canonical).map_err(|_| PathError::NotFound(path.to_path_buf()))?;
        if metadata.is_file() {
            Ok(canonical)
        } else {
            Err(PathError::NotAFile(path.to_path_buf()))
        }
    }

    /// 路径扩展名是否在 [`MEDIA_EXTENSIONS`] 内（大小写不敏感；不访问文件系统）。
    #[must_use]
    pub fn is_media_path(&self, path: &Path) -> bool {
        is_media_extension(path)
    }

    /// 路径是否指向媒体根内（存在或不存在均可；根外符号链接逃逸返回 `false`）。
    ///
    /// 已存在路径按 canonical 结果判断；不存在路径取最近的已存在祖先 canonical 后拼接
    /// 余下普通组件，再判断前缀。空/相对/含 `..` 一律 `false`；无法确认落点的路径
    /// （悬空/循环符号链接等）一律 fail-closed 返回 `false`。
    #[must_use]
    pub fn contains(&self, path: &Path) -> bool {
        if !raw_path_is_safe(path) {
            return false;
        }
        let mut probe = path.to_path_buf();
        let mut tail: Vec<OsString> = Vec::new();
        loop {
            if let Ok(canonical) = std::fs::canonicalize(&probe) {
                let mut resolved = canonical;
                for name in tail.iter().rev() {
                    resolved.push(name);
                }
                return self.is_within_roots(&resolved);
            }
            // `canonicalize` 失败但路径本身存在（悬空/循环符号链接等）：无法确认落点，
            // 不能按「根内+剩余普通组件」放行，fail-closed。
            if std::fs::symlink_metadata(&probe).is_ok() {
                return false;
            }
            let Some(name) = probe.file_name().map(OsStr::to_os_string) else {
                return false;
            };
            if !probe.pop() {
                return false;
            }
            tail.push(name);
        }
    }

    fn is_within_roots(&self, canonical: &Path) -> bool {
        self.roots.iter().any(|root| canonical.starts_with(root))
    }

    fn canonicalize_checked(&self, path: &Path) -> Result<PathBuf, PathError> {
        check_raw_path(path)?;
        let canonical = match std::fs::canonicalize(path) {
            Ok(canonical) => canonical,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                return Err(PathError::NotFound(path.to_path_buf()));
            }
            Err(_) => return Err(PathError::Invalid(path.to_path_buf())),
        };
        if !self.is_within_roots(&canonical) {
            return Err(PathError::OutsideRoot(path.to_path_buf()));
        }
        Ok(canonical)
    }

    fn resolve_directory_for_list(&self, path: &Path) -> Result<PathBuf, PathError> {
        let canonical = self.canonicalize_checked(path)?;
        let metadata =
            std::fs::metadata(&canonical).map_err(|_| PathError::NotFound(path.to_path_buf()))?;
        if metadata.is_dir() {
            Ok(canonical)
        } else {
            Err(PathError::NotADirectory(path.to_path_buf()))
        }
    }

    fn list_roots(&self) -> Vec<FsEntryDto> {
        let mut entries: Vec<FsEntryDto> = self
            .roots
            .iter()
            .map(|root| {
                let modified_unix_ms = std::fs::metadata(root)
                    .ok()
                    .and_then(|metadata| metadata.modified().ok())
                    .and_then(system_time_to_unix_ms);
                let name = root
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| root.to_string_lossy().into_owned());
                FsEntryDto {
                    name,
                    path: root.to_string_lossy().into_owned(),
                    kind: FsEntryKind::Dir,
                    is_media: false,
                    size: None,
                    modified_unix_ms,
                }
            })
            .collect();
        sort_entries(&mut entries);
        entries
    }

    fn list_directory(&self, directory: &Path) -> Result<Vec<FsEntryDto>, FsError> {
        let read_dir = std::fs::read_dir(directory).map_err(|source| FsError::Read {
            path: directory.to_path_buf(),
            source,
        })?;
        let mut entries = Vec::new();
        for entry in read_dir {
            let entry = entry.map_err(|source| FsError::Read {
                path: directory.to_path_buf(),
                source,
            })?;
            if let Some(dto) = self.entry_dto(&entry) {
                entries.push(dto);
            }
        }
        sort_entries(&mut entries);
        Ok(entries)
    }

    fn entry_dto(&self, entry: &std::fs::DirEntry) -> Option<FsEntryDto> {
        let raw_path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.is_empty() {
            return None;
        }
        let link_metadata = std::fs::symlink_metadata(&raw_path).ok()?;
        let metadata = if link_metadata.file_type().is_symlink() {
            // 只暴露解析后仍在媒体根内的符号链接；逃逸/悬空链接不列出（不泄露根外存在性）。
            let target = std::fs::canonicalize(&raw_path).ok()?;
            if !self.is_within_roots(&target) {
                return None;
            }
            std::fs::metadata(&raw_path).ok()?
        } else {
            link_metadata
        };
        let kind = if metadata.is_dir() {
            FsEntryKind::Dir
        } else if metadata.is_file() {
            FsEntryKind::File
        } else {
            return None;
        };
        let is_media = kind == FsEntryKind::File && is_media_extension(&raw_path);
        let size = (kind == FsEntryKind::File).then_some(metadata.len());
        let modified_unix_ms = metadata.modified().ok().and_then(system_time_to_unix_ms);
        Some(FsEntryDto {
            name,
            path: raw_path.to_string_lossy().into_owned(),
            kind,
            is_media,
            size,
            modified_unix_ms,
        })
    }
}

/// 解析环境值中的媒体根（默认 `/media`；空值/空白回退默认；空段忽略）。
fn parse_env_roots(value: Option<&OsStr>) -> Vec<PathBuf> {
    let default = || vec![PathBuf::from(DEFAULT_MEDIA_ROOT)];
    let Some(value) = value else {
        return default();
    };
    if value.to_str().is_some_and(|text| text.trim().is_empty()) {
        return default();
    }
    let roots: Vec<PathBuf> = std::env::split_paths(value)
        .filter(|path| !path.as_os_str().is_empty())
        .collect();
    if roots.is_empty() { default() } else { roots }
}

/// 原始路径安全前置检查（绝对、非空、无 `..`、无 NUL）。
fn raw_path_is_safe(path: &Path) -> bool {
    !path.as_os_str().is_empty()
        && path.is_absolute()
        && !path.to_string_lossy().contains('\0')
        && !path
            .components()
            .any(|component| matches!(component, Component::ParentDir))
}

fn check_raw_path(path: &Path) -> Result<(), PathError> {
    if raw_path_is_safe(path) {
        Ok(())
    } else {
        Err(PathError::Invalid(path.to_path_buf()))
    }
}

fn is_media_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            MEDIA_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str())
        })
}

fn system_time_to_unix_ms(time: std::time::SystemTime) -> Option<u64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|duration| u64::try_from(duration.as_millis()).ok())
}

fn sort_entries(entries: &mut [FsEntryDto]) {
    entries.sort_by(|left, right| {
        let left_dir = left.kind == FsEntryKind::Dir;
        let right_dir = right.kind == FsEntryKind::Dir;
        right_dir
            .cmp(&left_dir)
            .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
            .then_with(|| left.name.cmp(&right.name))
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(1);

    struct TempTree {
        root: PathBuf,
    }

    impl TempTree {
        fn new(tag: &str) -> Self {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("系统时间")
                .as_nanos();
            let root = std::env::temp_dir().join(format!(
                "ffmpegfreeui-rs-service-media-{tag}-{}-{nanos}-{id}",
                std::process::id()
            ));
            fs::create_dir_all(&root).expect("创建临时目录");
            Self { root }
        }

        fn path(&self) -> &Path {
            &self.root
        }

        fn dir(&self, relative: &str) -> PathBuf {
            let path = self.root.join(relative);
            fs::create_dir_all(&path).expect("创建临时子目录");
            path
        }

        fn file(&self, relative: &str, bytes: &[u8]) -> PathBuf {
            let path = self.root.join(relative);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("创建文件父目录");
            }
            fs::write(&path, bytes).expect("写测试文件");
            path
        }
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn canonical(path: &Path) -> PathBuf {
        fs::canonicalize(path).expect("规范化测试路径")
    }

    fn roots_for(media: &[&Path], data: &Path) -> Result<MediaRoots, MediaRootError> {
        let paths: Vec<PathBuf> = media.iter().map(|path| path.to_path_buf()).collect();
        MediaRoots::from_roots(&paths, data)
    }

    // -----------------------------------------------------------------------
    // 媒体根校验与数据目录保护
    // -----------------------------------------------------------------------

    #[test]
    fn media_roots_reject_root_equal_to_data_dir() {
        let tree = TempTree::new("equal");
        let data = tree.dir("data");
        let error = MediaRoots::from_roots(std::slice::from_ref(&data), &data)
            .expect_err("根等于数据目录必须拒绝");
        assert!(
            matches!(&error, MediaRootError::OverlapsDataDir { .. }),
            "{error}"
        );
        assert!(error.to_string().contains("重叠"), "{error}");
        assert!(error.to_string().contains("data"), "{error}");
    }

    #[test]
    fn reject_root_containing_data_dir() {
        let tree = TempTree::new("contains");
        let data = tree.dir("data");
        let root = tree.path().to_path_buf();
        let error = roots_for(&[&root], &data).expect_err("根包含数据目录必须拒绝");
        assert!(
            matches!(&error, MediaRootError::OverlapsDataDir { .. }),
            "{error}"
        );
        assert!(error.to_string().contains("重叠"), "{error}");
    }

    #[test]
    fn reject_root_inside_data_dir() {
        let tree = TempTree::new("inside");
        let data = tree.dir("data");
        let root = tree.dir("data/media");
        let error = roots_for(&[&root], &data).expect_err("根位于数据目录内必须拒绝");
        assert!(
            matches!(&error, MediaRootError::OverlapsDataDir { .. }),
            "{error}"
        );
    }

    #[test]
    fn reject_missing_or_relative_root() {
        let tree = TempTree::new("missing-relative");
        let data = tree.dir("data");

        let missing = tree.path().join("missing-media");
        let error = roots_for(&[&missing], &data).expect_err("缺失根必须拒绝");
        assert!(matches!(&error, MediaRootError::Missing(_)), "{error}");

        let relative = PathBuf::from("relative-media-root");
        let error = roots_for(&[&relative], &data).expect_err("相对根必须拒绝");
        assert!(matches!(&error, MediaRootError::Relative(_)), "{error}");

        let file = tree.file("not-a-dir.mp4", b"x");
        let error = roots_for(&[&file], &data).expect_err("非目录根必须拒绝");
        assert!(matches!(&error, MediaRootError::NotDirectory(_)), "{error}");

        let error = MediaRoots::from_roots(&[], &data).expect_err("空根列表必须拒绝");
        assert!(matches!(&error, MediaRootError::NoRoots), "{error}");
    }

    /// 数据目录保护只比较配置的 canonical `data_dir`，不硬编码字面 `/data`。
    #[test]
    fn configured_data_dir_is_the_only_protected_directory() {
        let tree = TempTree::new("configured-data");
        let data = tree.dir("data-a");
        // 同级目录名含 `data` 段（与配置的数据目录不重叠），必须接受。
        let sibling = tree.dir("data");
        let other = tree.dir("data-b");
        let roots = roots_for(&[&sibling, &other], &data).expect("不重叠的同级根应接受");
        assert_eq!(
            roots.roots(),
            [canonical(&sibling), canonical(&other)],
            "根应按配置顺序 canonicalize"
        );

        // 配置数据目录为 `data-a` 时，`data-a` 的后代与祖先仍被拒绝。
        let inside = tree.dir("data-a/sub");
        assert!(matches!(
            roots_for(&[&inside], &data).expect_err("后代必须拒绝"),
            MediaRootError::OverlapsDataDir { .. }
        ));
        let parent = tree.path().to_path_buf();
        assert!(matches!(
            roots_for(&[&parent], &data).expect_err("祖先必须拒绝"),
            MediaRootError::OverlapsDataDir { .. }
        ));
    }

    #[test]
    fn parse_colon_separated_roots_and_default_media() {
        assert_eq!(parse_env_roots(None), vec![PathBuf::from("/media")]);
        assert_eq!(
            parse_env_roots(Some(OsStr::new(""))),
            vec![PathBuf::from("/media")]
        );
        assert_eq!(
            parse_env_roots(Some(OsStr::new("   "))),
            vec![PathBuf::from("/media")]
        );

        let tree = TempTree::new("env");
        let data = tree.dir("data");
        let first = tree.dir("media-one");
        let second = tree.dir("media-two");
        let value = format!("{}:{}", first.display(), second.display());
        let parsed = parse_env_roots(Some(OsStr::new(&value)));
        assert_eq!(parsed, vec![first.clone(), second.clone()]);
        let roots = MediaRoots::from_env_value(Some(OsStr::new(&value)), &data)
            .expect("冒号分隔的媒体根应解析成功");
        assert_eq!(roots.roots(), [canonical(&first), canonical(&second)]);

        // 去重保序。
        let duplicated = format!("{}:{}", first.display(), first.display());
        let roots =
            MediaRoots::from_env_value(Some(OsStr::new(&duplicated)), &data).expect("重复根应去重");
        assert_eq!(roots.roots().len(), 1);

        // 相对根经环境变量传入时仍被拒绝。
        let error = MediaRoots::from_env_value(Some(OsStr::new("relative-root")), &data)
            .expect_err("相对媒体根必须拒绝");
        assert!(matches!(error, MediaRootError::Relative(_)), "{error}");
    }

    // -----------------------------------------------------------------------
    // 目录列举
    // -----------------------------------------------------------------------

    #[test]
    fn list_returns_roots_and_entries_sorted() {
        let tree = TempTree::new("list-sort");
        let data = tree.dir("data");
        let root_b = tree.dir("mediaB");
        let root_a = tree.dir("mediaA");
        fs::create_dir_all(root_a.join("Gamma")).expect("建 Gamma");
        fs::create_dir_all(root_a.join("alpha")).expect("建 alpha");
        fs::create_dir_all(root_a.join("Beta")).expect("建 Beta");
        tree.file("mediaA/Zed.mp4", b"zz");
        tree.file("mediaA/apple.txt", b"a");
        tree.file("mediaA/Banana.txt", b"bb");

        let roots = roots_for(&[&root_b, &root_a], &data).expect("构造媒体根");

        // 省略 path：返回全部根（目录项，按小写名排序）。
        let listed_roots = roots.list(None).expect("列出媒体根");
        let names: Vec<&str> = listed_roots.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["mediaA", "mediaB"], "根按名称排序");
        for entry in &listed_roots {
            assert_eq!(entry.kind, FsEntryKind::Dir);
            assert!(!entry.is_media, "根目录不是媒体文件");
            assert_eq!(entry.size, None, "目录不返回大小");
            assert!(entry.modified_unix_ms.is_some(), "根应带修改时间");
        }
        assert_eq!(listed_roots[0].path, canonical(&root_a).to_string_lossy());
        assert_eq!(listed_roots[1].path, canonical(&root_b).to_string_lossy());

        // 列出根：目录优先，再按小写名称排序。
        let entries = roots.list(Some(&root_a)).expect("列出根条目");
        let names: Vec<&str> = entries.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "alpha",
                "Beta",
                "Gamma",
                "apple.txt",
                "Banana.txt",
                "Zed.mp4"
            ]
        );
        for entry in &entries {
            assert_eq!(
                entry.path,
                canonical(&root_a)
                    .join(&entry.name)
                    .to_string_lossy()
                    .into_owned(),
                "条目路径应为 canonical 根下的路径"
            );
            match entry.kind {
                FsEntryKind::Dir => assert_eq!(entry.size, None),
                FsEntryKind::File => assert!(entry.size.is_some()),
            }
        }
        assert!(entries.iter().all(|entry| entry.modified_unix_ms.is_some()));
        assert_eq!(entries[3].size, Some(1), "apple.txt 大小");

        // 子目录只列本身内容。
        tree.file("mediaA/alpha/nested.mkv", b"nested");
        let nested = roots.list(Some(&root_a.join("alpha"))).expect("列出子目录");
        assert_eq!(nested.len(), 1);
        assert_eq!(nested[0].name, "nested.mkv");

        // 文件路径不能当作目录列举。
        let error = roots
            .list(Some(&root_a.join("Zed.mp4")))
            .expect_err("文件不是目录");
        assert!(
            matches!(&error, FsError::Path(PathError::NotADirectory(_))),
            "{error}"
        );
        // 缺失目录。
        let error = roots
            .list(Some(&root_a.join("no-such-dir")))
            .expect_err("缺失目录");
        assert!(
            matches!(&error, FsError::Path(PathError::NotFound(_))),
            "{error}"
        );
    }

    #[test]
    fn list_marks_media_files_by_extension() {
        let tree = TempTree::new("list-media");
        let data = tree.dir("data");
        let root = tree.dir("media");
        tree.file("media/movie.MP4", b"12345");
        tree.file("media/song.flac", b"123");
        tree.file("media/subs.srt", b"1");
        tree.file("media/poster.PNG", b"12");
        tree.file("media/readme.txt", b"4567");
        tree.file("media/noext", b"89");
        tree.dir("media/empty-dir");

        let roots = roots_for(&[&root], &data).expect("构造媒体根");
        let entries = roots.list(Some(&root)).expect("列出条目");
        let by_name = |name: &str| {
            entries
                .iter()
                .find(|entry| entry.name == name)
                .unwrap_or_else(|| panic!("缺少条目 {name}"))
        };
        assert!(by_name("movie.MP4").is_media, "扩展名大小写不敏感");
        assert!(by_name("song.flac").is_media);
        assert!(by_name("subs.srt").is_media);
        assert!(by_name("poster.PNG").is_media);
        assert!(!by_name("readme.txt").is_media);
        assert!(!by_name("noext").is_media);
        assert!(!by_name("empty-dir").is_media);
        assert_eq!(by_name("empty-dir").kind, FsEntryKind::Dir);
        assert_eq!(by_name("empty-dir").size, None);
        assert_eq!(by_name("movie.MP4").size, Some(5));
        assert_eq!(by_name("readme.txt").size, Some(4));

        // 扩展名表与 UI `FileFilter::CommonMedia`（视频/音频/字幕/图片并集）逐项一致，且小写唯一。
        #[rustfmt::skip]
        let expected: &[&str] = &[
            "mp4", "mkv", "mov", "avi", "webm", "ts", "m2ts", "flv",
            "wmv", "mp4v", "m4v", "es", "mpg", "mpeg", "vob", "3gp",
            "ogv", "mxf", "rmvb", "rm", "divx", "asf", "f4v", "mp3",
            "aac", "flac", "wav", "m4a", "opus", "ogg", "oga", "wma",
            "ape", "alac", "aiff", "aif", "ac3", "dts", "mka", "amr",
            "mid", "midi", "srt", "ass", "ssa", "vtt", "sup", "sub",
            "idx", "sbv", "lrc", "ttml", "dfxp", "jpg", "jpeg", "png",
            "webp", "bmp", "gif", "tif", "tiff", "avif", "jxl", "heic",
            "heif", "ico", "svg",
        ];
        assert_eq!(MEDIA_EXTENSIONS, expected);
        assert_eq!(MEDIA_EXTENSIONS.len(), 67);
        let mut unique: Vec<&str> = MEDIA_EXTENSIONS.to_vec();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), MEDIA_EXTENSIONS.len(), "扩展名表不得重复");
        assert!(
            MEDIA_EXTENSIONS
                .iter()
                .all(|extension| *extension == extension.to_ascii_lowercase()),
            "扩展名表应全为小写"
        );

        assert!(roots.is_media_path(Path::new("/anywhere/Clip.MKV")));
        assert!(roots.is_media_path(Path::new("photo.jpeg")));
        assert!(!roots.is_media_path(Path::new("notes.md")));
        assert!(!roots.is_media_path(Path::new("noext")));
        assert!(!roots.is_media_path(Path::new("/media/dir.mp4/file")));
    }

    #[test]
    fn list_rejects_outside_dotdot_and_symlink_escape() {
        let tree = TempTree::new("list-escape");
        let data = tree.dir("data");
        let root = tree.dir("media");
        let outside = tree.dir("outside");
        tree.file("outside/secret.mp4", b"secret");
        let roots = roots_for(&[&root], &data).expect("构造媒体根");

        let error = roots.list(Some(&outside)).expect_err("根外路径");
        assert!(
            matches!(&error, FsError::Path(PathError::OutsideRoot(_))),
            "{error}"
        );

        let dotdot = root.join("..").join("outside");
        let error = roots.list(Some(&dotdot)).expect_err("`..` 必须拒绝");
        assert!(
            matches!(&error, FsError::Path(PathError::Invalid(_))),
            "{error}"
        );
        // 即使 `..` 最终仍落在根内也拒绝。
        let dotdot_inside = root.join("sub").join("..");
        fs::create_dir_all(root.join("sub")).expect("建 sub");
        let error = roots.list(Some(&dotdot_inside)).expect_err("`..` 一律拒绝");
        assert!(
            matches!(&error, FsError::Path(PathError::Invalid(_))),
            "{error}"
        );
        // 相对路径。
        let relative = PathBuf::from("media");
        let error = roots.list(Some(&relative)).expect_err("相对路径");
        assert!(
            matches!(&error, FsError::Path(PathError::Invalid(_))),
            "{error}"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            // 根内符号链接指向根外目录：不能作为目录列举。
            let escape = root.join("escape");
            symlink(&outside, &escape).expect("创建逃逸符号链接");
            let error = roots.list(Some(&escape)).expect_err("符号链接逃逸必须拒绝");
            assert!(
                matches!(&error, FsError::Path(PathError::OutsideRoot(_))),
                "{error}"
            );

            // 根内符号链接指向根内目录：允许列举，列表按链接名呈现。
            let real = tree.dir("media/real");
            tree.file("media/real/inside.mp4", b"x");
            symlink(&real, root.join("alias")).expect("创建根内符号链接");
            let listed = roots.list(Some(&root)).expect("列出根内符号链接");
            let names: Vec<&str> = listed.iter().map(|entry| entry.name.as_str()).collect();
            assert!(names.contains(&"alias"), "{names:?}");
            assert_eq!(
                listed
                    .iter()
                    .find(|entry| entry.name == "alias")
                    .expect("alias 条目")
                    .kind,
                FsEntryKind::Dir
            );
            // 逃逸符号链接不出现在列表中（不泄露根外存在性）。
            assert!(!names.contains(&"escape"), "{names:?}");
            let alias_entries = roots
                .list(Some(&root.join("alias")))
                .expect("通过根内符号链接列举");
            assert_eq!(alias_entries.len(), 1);
            assert_eq!(alias_entries[0].name, "inside.mp4");
            assert!(alias_entries[0].is_media);
        }
    }

    // -----------------------------------------------------------------------
    // 输入/输出/媒体文件解析
    // -----------------------------------------------------------------------

    #[test]
    fn resolve_input_accepts_file_and_dir_inside_root() {
        let tree = TempTree::new("resolve-ok");
        let data = tree.dir("data");
        let root = tree.dir("media");
        let file = tree.file("media/clip.mp4", b"data");
        let dir = tree.dir("media/sub");
        let roots = roots_for(&[&root], &data).expect("构造媒体根");

        assert_eq!(
            roots.resolve_input(&file).expect("文件输入"),
            canonical(&file)
        );
        assert_eq!(
            roots.resolve_input(&dir).expect("目录输入"),
            canonical(&dir)
        );
        assert_eq!(
            roots
                .resolve_input(&root)
                .expect("根目录本身可作为目录输入"),
            canonical(&root)
        );

        // 根内符号链接解析到 canonical 目标（仍在根内）。
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let link = root.join("link.mp4");
            symlink(&file, &link).expect("创建根内符号链接");
            assert_eq!(
                roots.resolve_input(&link).expect("根内符号链接输入"),
                canonical(&file)
            );
        }

        // contains：存在/不存在、根内/根外、`..`、相对路径、符号链接逃逸。
        assert!(roots.contains(&file));
        assert!(roots.contains(&dir));
        assert!(roots.contains(&root));
        assert!(roots.contains(&root.join("new-output.mp4")));
        assert!(roots.contains(&root.join("new-sub/new-output.mp4")));
        assert!(!roots.contains(&tree.dir("outside")));
        assert!(!roots.contains(Path::new("relative/file.mp4")));
        assert!(!roots.contains(&root.join("..").join("outside")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let outside = tree.dir("outside");
            let escape = root.join("escape-link");
            symlink(&outside, &escape).expect("创建逃逸符号链接");
            assert!(!roots.contains(&escape), "符号链接逃逸不在根内");
            assert!(!roots.contains(&escape.join("new.mp4")));
            let inside = tree.dir("media/inside-dir");
            let alias = root.join("inside-link");
            symlink(&inside, &alias).expect("创建根内符号链接");
            assert!(roots.contains(&alias.join("new.mp4")));
        }
    }

    #[test]
    fn resolve_input_rejects_outside_missing_and_symlink_escape() {
        let tree = TempTree::new("resolve-reject");
        let data = tree.dir("data");
        let root = tree.dir("media");
        let outside = tree.dir("outside");
        let outside_file = tree.file("outside/secret.mp4", b"secret");
        let roots = roots_for(&[&root], &data).expect("构造媒体根");

        let error = roots
            .resolve_input(&outside_file)
            .expect_err("根外文件必须拒绝");
        assert!(
            matches!(&error, PathError::OutsideRoot(path) if path == &outside_file),
            "{error}"
        );

        let missing = root.join("missing.mp4");
        let error = roots.resolve_input(&missing).expect_err("缺失输入必须拒绝");
        assert!(
            matches!(&error, PathError::NotFound(path) if path == &missing),
            "{error}"
        );

        let dotdot = root.join("..").join("outside").join("secret.mp4");
        let error = roots.resolve_input(&dotdot).expect_err("`..` 必须拒绝");
        assert!(matches!(&error, PathError::Invalid(_)), "{error}");

        let relative = PathBuf::from("clip.mp4");
        let error = roots
            .resolve_input(&relative)
            .expect_err("相对路径必须拒绝");
        assert!(matches!(&error, PathError::Invalid(_)), "{error}");

        let empty = PathBuf::new();
        let error = roots.resolve_input(&empty).expect_err("空路径必须拒绝");
        assert!(matches!(&error, PathError::Invalid(_)), "{error}");

        // 根内普通文件经 `..` 仍拒绝（不做路径归一化放行）。
        let file = tree.file("media/clip.mp4", b"x");
        let error = roots
            .resolve_input(&root.join("sub/../clip.mp4"))
            .expect_err("`..` 必须拒绝");
        assert!(matches!(&error, PathError::Invalid(_)), "{error}");
        assert_eq!(
            roots.resolve_input(&file).expect("正常文件"),
            canonical(&file)
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let escape = root.join("escape.mp4");
            symlink(&outside_file, &escape).expect("创建逃逸符号链接");
            let error = roots
                .resolve_input(&escape)
                .expect_err("符号链接逃逸必须拒绝");
            assert!(
                matches!(&error, PathError::OutsideRoot(path) if path == &escape),
                "{error}"
            );
            // 根外悬空/缺失符号链接不泄露目标：canonicalize 失败 → NotFound。
            let dangling = root.join("dangling.mp4");
            symlink(outside.join("missing-target.mp4"), &dangling).expect("创建悬空符号链接");
            let error = roots
                .resolve_input(&dangling)
                .expect_err("悬空符号链接必须拒绝");
            assert!(matches!(&error, PathError::NotFound(_)), "{error}");
        }
    }

    #[test]
    fn contains_fails_closed_for_dangling_symlink_escape() {
        let tree = TempTree::new("contains-dangling");
        let data = tree.dir("data");
        let root = tree.dir("media");
        let roots = roots_for(&[&root], &data).expect("构造媒体根");

        // 根内尚未创建的普通路径仍视为根内。
        assert!(roots.contains(&root.join("new-output.mp4")));
        assert!(roots.contains(&root.join("new-sub/new-output.mp4")));

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            // 最终组件是悬空外部符号链接：目标在根外且不存在，必须 fail-closed。
            let dangling_outside = root.join("dangling-outside.mp4");
            symlink(
                tree.path().join("outside/missing-target.mp4"),
                &dangling_outside,
            )
            .expect("创建悬空外链");
            assert!(
                !roots.contains(&dangling_outside),
                "最终组件为悬空外部符号链接时必须返回 false"
            );
            assert!(
                !roots.contains(&dangling_outside.join("child")),
                "悬空外链下的子路径必须返回 false"
            );

            // 中间组件是悬空外部符号链接。
            let dangling_dir = root.join("dangling-dir");
            symlink(tree.path().join("outside/missing-dir"), &dangling_dir)
                .expect("创建悬空目录链接");
            assert!(
                !roots.contains(&dangling_dir.join("new.mp4")),
                "中间组件为悬空外部符号链接时必须返回 false"
            );

            // 悬空符号链接（目标写法在根内但不存在）无法确认落点 → fail-closed。
            let dangling_inside = root.join("dangling-inside.mp4");
            symlink(root.join("missing-target.mp4"), &dangling_inside).expect("创建悬空内链");
            assert!(
                !roots.contains(&dangling_inside),
                "悬空符号链接应 fail-closed 返回 false"
            );

            // 有效根内/根外符号链接仍按 canonical 目标判断（不回归）。
            let inside_dir = tree.dir("media/inside");
            let alias = root.join("alias");
            symlink(&inside_dir, &alias).expect("创建根内链接");
            assert!(roots.contains(&alias.join("new.mp4")));
            let outside_dir = tree.dir("outside");
            let escape = root.join("escape");
            symlink(&outside_dir, &escape).expect("创建逃逸链接");
            assert!(!roots.contains(&escape));
            assert!(!roots.contains(&escape.join("new.mp4")));
        }
    }

    #[test]
    fn resolve_output_dir_requires_existing_dir_inside_root() {
        let tree = TempTree::new("output-dir");
        let data = tree.dir("data");
        let root = tree.dir("media");
        let inside = tree.dir("media/output");
        let file = tree.file("media/not-a-dir.txt", b"x");
        let outside = tree.dir("outside");
        let roots = roots_for(&[&root], &data).expect("构造媒体根");

        assert_eq!(
            roots.resolve_output_dir(&inside).expect("根内已存在目录"),
            canonical(&inside)
        );
        assert_eq!(
            roots.resolve_output_dir(&root).expect("根目录本身"),
            canonical(&root)
        );

        let error = roots.resolve_output_dir(&file).expect_err("文件不是目录");
        assert!(
            matches!(&error, PathError::NotADirectory(path) if path == &file),
            "{error}"
        );
        let missing = root.join("missing-output");
        let error = roots
            .resolve_output_dir(&missing)
            .expect_err("输出目录必须已存在");
        assert!(
            matches!(&error, PathError::NotFound(path) if path == &missing),
            "{error}"
        );
        let error = roots
            .resolve_output_dir(&outside)
            .expect_err("根外输出目录");
        assert!(matches!(&error, PathError::OutsideRoot(_)), "{error}");
        let error = roots
            .resolve_output_dir(&root.join("..").join("outside"))
            .expect_err("`..` 输出目录");
        assert!(matches!(&error, PathError::Invalid(_)), "{error}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let escape = root.join("escape-dir");
            symlink(&outside, &escape).expect("创建逃逸符号链接");
            let error = roots
                .resolve_output_dir(&escape)
                .expect_err("符号链接逃逸输出目录");
            assert!(matches!(&error, PathError::OutsideRoot(_)), "{error}");
            // 根内符号链接指向根内已存在目录：返回 canonical 目标。
            let alias = root.join("alias-dir");
            symlink(&inside, &alias).expect("创建根内符号链接");
            assert_eq!(
                roots.resolve_output_dir(&alias).expect("根内符号链接目录"),
                canonical(&inside)
            );
        }
    }

    #[test]
    fn resolve_media_file_requires_regular_file_inside_root() {
        let tree = TempTree::new("media-file");
        let data = tree.dir("data");
        let root = tree.dir("media");
        let file = tree.file("media/plain.txt", b"text");
        let dir = tree.dir("media/sub");
        let outside = tree.file("outside/secret.mp4", b"secret");
        let roots = roots_for(&[&root], &data).expect("构造媒体根");

        assert_eq!(
            roots.resolve_media_file(&file).expect("普通文件"),
            canonical(&file)
        );
        let error = roots.resolve_media_file(&dir).expect_err("目录不是文件");
        assert!(
            matches!(&error, PathError::NotAFile(path) if path == &dir),
            "{error}"
        );
        let missing = root.join("missing.mp4");
        let error = roots.resolve_media_file(&missing).expect_err("缺失文件");
        assert!(matches!(&error, PathError::NotFound(_)), "{error}");
        let error = roots.resolve_media_file(&outside).expect_err("根外文件");
        assert!(matches!(&error, PathError::OutsideRoot(_)), "{error}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::symlink;
            let escape = root.join("escape-file.mp4");
            symlink(&outside, &escape).expect("创建逃逸符号链接");
            let error = roots
                .resolve_media_file(&escape)
                .expect_err("符号链接逃逸文件");
            assert!(matches!(&error, PathError::OutsideRoot(_)), "{error}");
            let alias = root.join("alias-file.txt");
            symlink(&file, &alias).expect("创建根内符号链接");
            assert_eq!(
                roots.resolve_media_file(&alias).expect("根内符号链接文件"),
                canonical(&file)
            );
            // 指向根内目录的符号链接不是文件。
            let inner_dir = tree.dir("media/inner-dir");
            let dir_alias = root.join("dir-alias");
            symlink(&inner_dir, &dir_alias).expect("创建目录符号链接");
            let error = roots
                .resolve_media_file(&dir_alias)
                .expect_err("指向目录的符号链接不是文件");
            assert!(matches!(&error, PathError::NotAFile(_)), "{error}");
        }
    }

    #[test]
    fn path_error_exposes_offending_path() {
        let path = PathBuf::from("/media/missing.mp4");
        for error in [
            PathError::OutsideRoot(path.clone()),
            PathError::NotFound(path.clone()),
            PathError::NotADirectory(path.clone()),
            PathError::NotAFile(path.clone()),
            PathError::Invalid(path.clone()),
        ] {
            assert_eq!(error.path(), path);
            assert!(
                error.to_string().contains(path.to_string_lossy().as_ref()),
                "错误消息应含路径：{error}"
            );
        }
    }
}
