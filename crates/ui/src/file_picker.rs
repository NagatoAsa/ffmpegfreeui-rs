//! 内置文件/文件夹选择器（纯 egui，不依赖 rfd/GTK）。
//!
//! - [`FilePicker::show`] 返回 [`FilePickerAction`]：`Open` 表示仍在等待用户操作，
//!   `Cancelled` 表示用户取消/关闭，`Confirmed` 携带选择结果；
//! - 状态由调用方持有（[`crate::state::AppState::file_picker`]），选择器本身不弹窗；
//! - 原生：文件列表由本机文件系统读取（`std::fs`）；浏览器：通过已安装的
//!   [`crate::remote::files::FileSource`] 异步读取服务端媒体根（`/fs/roots` +
//!   `/fs/list`），不访问本机目录，保存对话框不可用；
//! - 错误显示在对话框内，不 panic；
//! - 无头/容器或显式强制内部策略时（[`crate::native_picker::forced_internal_picker`]），
//!   各页使用本选择器（含 [`FilePicker::new_save`] 保存模式）代替系统 rfd/Portal。

use crate::remote::files::{DirEntryData, FileSource, file_source};
use crate::time::{Duration, SystemTime, UNIX_EPOCH};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use eframe::egui;

use crate::state::human_bytes;
use crate::theme::Theme;
use crate::widgets;

/// 远程模式：未配置任何媒体根时的明确错误（与后端媒体根校验文案一致）。
pub const REMOTE_NO_ROOTS_ERROR: &str = "未配置媒体根（至少需要一个已存在的绝对目录）";
/// 远程模式：保存到本机不可用（Web 导出/下载由调用方处理）。
pub const REMOTE_SAVE_UNSUPPORTED_MESSAGE: &str = "无法保存到本机；导出类功能请使用下载";
/// 远程列表请求轮询间隔（加载中每帧 `request_repaint_after`）。
const REMOTE_REPAINT_INTERVAL: Duration = Duration::from_millis(50);

/// 视频扩展名。
const VIDEO_EXTS: &[&str] = &[
    "mp4", "mkv", "mov", "avi", "webm", "ts", "m2ts", "flv", "wmv", "mp4v", "m4v", "es", "mpg",
    "mpeg", "vob", "3gp", "ogv", "mxf", "rmvb", "rm", "divx", "asf", "f4v",
];

/// 音频扩展名（小写、不含点）；`FilePicker` 音频筛选与 Web 播放器 `<audio>` 元素选择共用
/// 这一份列表（单一事实来源）。
const AUDIO_EXTENSIONS: &[&str] = &[
    "mp3", "aac", "flac", "wav", "m4a", "opus", "ogg", "oga", "wma", "ape", "alac", "aiff", "aif",
    "ac3", "dts", "mka", "amr", "mid", "midi",
];

/// 扩展名（不含点；大小写不敏感）是否为音频。
///
/// `FilePicker` 的音频/常用媒体筛选与 Web 播放器的 `<audio>`/`<video>` 选择共用，避免
/// 在多处维护重复后缀表。
#[must_use]
pub fn is_audio_extension(extension: &str) -> bool {
    AUDIO_EXTENSIONS
        .iter()
        .any(|candidate| extension.eq_ignore_ascii_case(candidate))
}

/// 字幕扩展名。
const SUBTITLE_EXTS: &[&str] = &[
    "srt", "ass", "ssa", "vtt", "sup", "sub", "idx", "sbv", "lrc", "ttml", "dfxp",
];

/// 图片扩展名。
const IMAGE_EXTS: &[&str] = &[
    "jpg", "jpeg", "png", "webp", "bmp", "gif", "tif", "tiff", "avif", "jxl", "heic", "heif",
    "ico", "svg",
];

/// 选择器模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilePickerMode {
    /// 多选文件。
    OpenFiles,
    /// 选择单个文件夹（返回当前目录）。
    OpenFolder,
}

impl FilePickerMode {
    /// 窗口标题。
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            FilePickerMode::OpenFiles => "选择文件",
            FilePickerMode::OpenFolder => "选择文件夹",
        }
    }
}

/// 文件类型筛选。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileFilter {
    /// 全部文件。
    All,
    /// 视频。
    Video,
    /// 音频。
    Audio,
    /// 字幕。
    Subtitle,
    /// 图片。
    Image,
    /// 常用媒体（视频/音频/字幕/图片）。
    CommonMedia,
}

impl FileFilter {
    /// 全部筛选项。
    pub const ALL: &'static [FileFilter] = &[
        FileFilter::All,
        FileFilter::Video,
        FileFilter::Audio,
        FileFilter::Subtitle,
        FileFilter::Image,
        FileFilter::CommonMedia,
    ];

    /// 下拉框显示文本。
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            FileFilter::All => "全部文件",
            FileFilter::Video => "视频",
            FileFilter::Audio => "音频",
            FileFilter::Subtitle => "字幕",
            FileFilter::Image => "图片",
            FileFilter::CommonMedia => "常用媒体",
        }
    }

    /// 路径是否匹配该筛选（目录由调用方单独处理）。
    #[must_use]
    pub fn matches_path(self, path: &Path) -> bool {
        if self == FileFilter::All {
            return true;
        }
        let Some(extension) = path.extension().and_then(|ext| ext.to_str()) else {
            return false;
        };
        let extension = extension.to_ascii_lowercase();
        match self {
            FileFilter::All => true,
            FileFilter::Video => VIDEO_EXTS.contains(&extension.as_str()),
            FileFilter::Audio => is_audio_extension(&extension),
            FileFilter::Subtitle => SUBTITLE_EXTS.contains(&extension.as_str()),
            FileFilter::Image => IMAGE_EXTS.contains(&extension.as_str()),
            FileFilter::CommonMedia => {
                VIDEO_EXTS.contains(&extension.as_str())
                    || is_audio_extension(&extension)
                    || SUBTITLE_EXTS.contains(&extension.as_str())
                    || IMAGE_EXTS.contains(&extension.as_str())
            }
        }
    }
}

/// 选择时按下的修饰键。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SelectModifiers {
    /// Ctrl（Linux/Windows）或 Cmd（macOS）。
    pub ctrl: bool,
    /// Shift：区间选择（扩展当前选区）。
    pub shift: bool,
}

impl SelectModifiers {
    /// 无修饰键。
    pub const NONE: Self = Self {
        ctrl: false,
        shift: false,
    };
    /// 仅 Ctrl/Cmd：切换单项选中状态。
    pub const CTRL: Self = Self {
        ctrl: true,
        shift: false,
    };
    /// 仅 Shift：从锚点扩展到当前项。
    pub const SHIFT: Self = Self {
        ctrl: false,
        shift: true,
    };
}

/// 列表中的一项。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileEntry {
    /// 条目完整路径。
    pub path: PathBuf,
    /// 文件名（不含目录）。
    pub name: String,
    /// 是否为目录。
    pub is_dir: bool,
    /// 文件大小（目录为 0）。
    pub size_bytes: u64,
    /// 修改时间；取不到时为 `None`。
    pub modified: Option<SystemTime>,
}

/// 用户确认后的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePickerOutcome {
    /// 选择器模式。
    pub mode: FilePickerMode,
    /// 选中的文件；文件夹模式为当前目录。
    pub paths: Vec<PathBuf>,
}

/// 一帧渲染后的状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FilePickerAction {
    /// 选择器仍打开，等待用户操作。
    Open,
    /// 用户取消/关闭。
    Cancelled,
    /// 用户确认。
    Confirmed(FilePickerOutcome),
}

/// 远程数据源（浏览器 / 已安装 `FileSource`）：媒体根、未过滤条目与加载状态。
#[derive(Debug, Clone)]
struct RemoteState {
    /// 允许浏览的媒体根（来自 [`FileSource::roots`] 的缓存）。
    roots: Vec<PathBuf>,
    /// 服务端返回的未过滤条目（用于本地筛选/隐藏切换/目录模式过滤）。
    source: Vec<FileEntry>,
    /// 正在进行的列表请求：请求号 + 目标目录。
    pending: Option<(u64, PathBuf)>,
    /// 最近一次失败的目标目录（“重试”使用）。
    failed_target: Option<PathBuf>,
    /// 已被新导航取代、但仍可能返回结果的旧请求号（结果到达后丢弃，避免无主结果积压）。
    abandoned: Vec<u64>,
}

impl RemoteState {
    fn is_loading(&self) -> bool {
        self.pending.is_some()
    }
}

/// 当前已安装且声明为远程的 `FileSource`（未安装/本地源 → `None`，走本机实现）。
fn remote_source() -> Option<Arc<dyn FileSource>> {
    file_source().filter(|source| source.is_remote())
}

/// 路径是否位于任一媒体根内（按组件前缀比较，`/media2` 不属于 `/media`）。
#[must_use]
pub fn is_within_media_roots(roots: &[PathBuf], path: &Path) -> bool {
    roots.iter().any(|root| path.starts_with(root))
}

/// 解析/规范化远程目录请求：相对路径拼到 `current` 之后；拒绝空路径、含 `..`/NUL
/// 的非法路径、媒体根外路径与“无媒体根”。纯字符串/组件运算，不访问文件系统
/// （真正的 canonical/越界校验仍由服务端 `/fs/list` 完成）。
pub fn resolve_remote_target(
    roots: &[PathBuf],
    current: &Path,
    requested: &Path,
) -> Result<PathBuf, String> {
    if requested.as_os_str().is_empty() {
        return Err("请输入文件夹路径".to_owned());
    }
    if roots.is_empty() {
        return Err(REMOTE_NO_ROOTS_ERROR.to_owned());
    }
    // Note: `Path::is_absolute` is false for `/...` on `wasm32-unknown-unknown`
    // (std's wasm target falls back to prefix-based absoluteness), and
    // `PathBuf::join`/`push` therefore does not replace `current` for rooted
    // paths there. Use `has_root()` (POSIX root) and only join relative requests.
    let joined = if requested.has_root() || current.as_os_str().is_empty() {
        requested.to_path_buf()
    } else {
        current.join(requested)
    };
    if joined.to_string_lossy().contains('\0') {
        return Err(format!("无效路径：{}", joined.display()));
    }
    let mut normalized = PathBuf::new();
    for component in joined.components() {
        match component {
            std::path::Component::RootDir => {
                normalized.push(std::path::Component::RootDir.as_os_str());
            }
            std::path::Component::Normal(part) => normalized.push(part),
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir | std::path::Component::Prefix(_) => {
                return Err(format!("无效路径：{}", joined.display()));
            }
        }
    }
    if !normalized.has_root() {
        return Err(format!("无效路径：{}", joined.display()));
    }
    if !is_within_media_roots(roots, &normalized) {
        return Err(format!("路径不在允许的媒体根内：{}", normalized.display()));
    }
    Ok(normalized)
}

/// 把服务端条目映射为选择器条目（size/modified 来自 `/fs/list`；目录大小恒 0）。
fn file_entry_from_data(data: DirEntryData) -> FileEntry {
    let modified = data
        .modified_unix_ms
        .and_then(|millis| UNIX_EPOCH.checked_add(Duration::from_millis(millis)));
    FileEntry {
        path: data.path,
        name: data.name,
        is_dir: data.is_dir,
        size_bytes: if data.is_dir {
            0
        } else {
            data.size_bytes.unwrap_or(0)
        },
        modified,
    }
}

/// 内置文件/文件夹选择器。
#[derive(Debug, Clone)]
pub struct FilePicker {
    mode: FilePickerMode,
    current_dir: PathBuf,
    path_input: String,
    entries: Vec<FileEntry>,
    selected: BTreeSet<PathBuf>,
    anchor: Option<usize>,
    show_hidden: bool,
    filter: FileFilter,
    error: Option<String>,
    data_dir: Option<PathBuf>,
    /// `Some(文件名)` = 保存文件模式（由 [`FilePicker::new_save`] 创建；不调用 rfd）。
    save_file_name: Option<String>,
    /// 远程数据源状态（`None` = 原生 `std::fs` 路径；`Some` = 经 `FileSource` 异步加载）。
    remote: Option<RemoteState>,
}

impl FilePicker {
    /// 读取环境默认起始目录（当前工作目录，回退到 `$HOME`，再回退到根目录）。
    #[must_use]
    pub fn default_start_dir() -> PathBuf {
        // 已安装远程数据源：首个媒体根（不读本机 cwd/home）。
        if let Some(source) = remote_source() {
            if let Some(root) = source.roots().into_iter().next() {
                return root;
            }
            return PathBuf::from("/");
        }
        #[cfg(target_arch = "wasm32")]
        {
            // 浏览器没有本机当前目录/主目录；未安装 FileSource 时无根可用，选择器显示
            // “Web 适配器未安装”错误。
            PathBuf::from("/")
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            if let Ok(cwd) = std::env::current_dir()
                && cwd.is_dir()
            {
                return cwd;
            }
            if let Some(home) = home_dir() {
                return home;
            }
            PathBuf::from("/")
        }
    }

    /// 新建选择器。
    ///
    /// `start_dir` 不存在时会回退到当前工作目录/`$HOME`，并在对话框内显示错误。
    /// 已安装远程 [`FileSource`] 时改走异步媒体根模式：`start_dir` 位于媒体根内则从
    /// 该目录启动，否则回退到首个媒体根。
    #[must_use]
    pub fn new(mode: FilePickerMode, start_dir: impl Into<PathBuf>) -> Self {
        let start_dir = start_dir.into();
        if remote_source().is_some() {
            return Self::new_remote(mode, start_dir);
        }
        let (current_dir, error) = if start_dir.as_os_str().is_empty() {
            (Self::default_start_dir(), None)
        } else {
            validate_start_dir(start_dir)
        };
        let mut picker = Self {
            mode,
            path_input: current_dir.display().to_string(),
            current_dir,
            entries: Vec::new(),
            selected: BTreeSet::new(),
            anchor: None,
            show_hidden: false,
            filter: FileFilter::All,
            error,
            data_dir: None,
            save_file_name: None,
            remote: None,
        };
        if let Err(read_error) = picker.reload()
            && picker.error.is_none()
        {
            picker.error = Some(read_error);
        }
        picker
    }

    /// 远程模式构造：使用首个媒体根或给定根启动，并立即发起异步 `/fs/list` 请求。
    fn new_remote(mode: FilePickerMode, start_dir: PathBuf) -> Self {
        let roots = remote_source()
            .map(|source| source.roots())
            .unwrap_or_default();
        let mut picker = Self {
            mode,
            current_dir: PathBuf::new(),
            path_input: String::new(),
            entries: Vec::new(),
            selected: BTreeSet::new(),
            anchor: None,
            show_hidden: false,
            filter: FileFilter::All,
            error: None,
            data_dir: None,
            save_file_name: None,
            remote: Some(RemoteState {
                roots: roots.clone(),
                source: Vec::new(),
                pending: None,
                failed_target: None,
                abandoned: Vec::new(),
            }),
        };
        if roots.is_empty() {
            // 媒体根可能尚未由 `/fs/roots` 返回（HttpFileSource 会按需触发一次获取）；
            // 后续帧在 `prepare_remote_frame` 中同步到根后自动开始加载。
            let fallback = if start_dir.as_os_str().is_empty() {
                PathBuf::from("/")
            } else {
                start_dir
            };
            picker.current_dir = fallback.clone();
            picker.path_input = fallback.display().to_string();
            picker.error = Some(REMOTE_NO_ROOTS_ERROR.to_owned());
            let _ = remote_source().map(|source| source.roots());
            return picker;
        }
        let requested = if start_dir.as_os_str().is_empty() {
            roots[0].clone()
        } else {
            start_dir
        };
        let (target, fallback_error) = match resolve_remote_target(&roots, &roots[0], &requested) {
            Ok(target) => (target, None),
            Err(error) => {
                let fallback = roots[0].clone();
                (
                    fallback.clone(),
                    Some(format!("{error}（已回退到 {}）", fallback.display())),
                )
            }
        };
        picker.current_dir = target.clone();
        picker.path_input = target.display().to_string();
        picker.start_remote_load(target);
        if fallback_error.is_some() {
            picker.error = fallback_error;
        }
        picker
    }

    /// 远程保存模式构造：保存到本机不可用，不发起目录请求。
    fn new_remote_save(start_dir: PathBuf, default_file_name: String) -> Self {
        let roots = remote_source()
            .map(|source| source.roots())
            .unwrap_or_default();
        let requested = if start_dir.as_os_str().is_empty() {
            roots.first().cloned().unwrap_or_else(|| PathBuf::from("/"))
        } else {
            start_dir
        };
        let target = if roots.is_empty() {
            requested
        } else {
            resolve_remote_target(&roots, &roots[0], &requested)
                .unwrap_or_else(|_| roots[0].clone())
        };
        Self {
            mode: FilePickerMode::OpenFiles,
            current_dir: target.clone(),
            path_input: target.display().to_string(),
            entries: Vec::new(),
            selected: BTreeSet::new(),
            anchor: None,
            show_hidden: false,
            filter: FileFilter::All,
            error: Some(REMOTE_SAVE_UNSUPPORTED_MESSAGE.to_owned()),
            data_dir: None,
            save_file_name: Some(default_file_name),
            remote: Some(RemoteState {
                roots,
                source: Vec::new(),
                pending: None,
                failed_target: None,
                abandoned: Vec::new(),
            }),
        }
    }

    /// 新建“保存文件”选择器（自研，不调用 rfd）：浏览目录并输入文件名，确认返回
    /// `当前目录/文件名`（不要求文件已存在；由调用方写入）。
    /// 远程模式下明确拒绝（Web 端不支持保存到本机；导出/下载由调用方处理）。
    #[must_use]
    pub fn new_save(start_dir: impl Into<PathBuf>, default_file_name: impl Into<String>) -> Self {
        let default_file_name = default_file_name.into();
        if remote_source().is_some() {
            return Self::new_remote_save(start_dir.into(), default_file_name);
        }
        let mut picker = Self::new(FilePickerMode::OpenFiles, start_dir);
        picker.save_file_name = Some(default_file_name);
        picker
    }

    /// 是否为保存文件模式（`new_save` 创建）。
    #[must_use]
    pub fn is_save_mode(&self) -> bool {
        self.save_file_name.is_some()
    }

    /// 当前保存文件名（非保存模式为 `None`）。
    #[must_use]
    pub fn save_file_name(&self) -> Option<&str> {
        self.save_file_name.as_deref()
    }

    /// 指定「数据目录」快捷按钮（通常传 `state.data.root`）。
    /// 远程模式下无效：不加入快捷位置，也不读取/访问该本地目录。
    #[must_use]
    pub fn with_data_dir(mut self, data_dir: impl Into<PathBuf>) -> Self {
        if self.remote.is_none() {
            self.data_dir = Some(data_dir.into());
        }
        self
    }

    /// 当前模式。
    #[must_use]
    pub fn mode(&self) -> FilePickerMode {
        self.mode
    }

    /// 是否处于远程（`FileSource`）模式。
    #[must_use]
    pub fn is_remote(&self) -> bool {
        self.remote.is_some()
    }

    /// 远程列表是否正在加载；原生同步读取恒为 `false`。
    #[must_use]
    pub fn is_loading(&self) -> bool {
        self.remote.as_ref().is_some_and(RemoteState::is_loading)
    }

    /// 当前目录。
    #[must_use]
    pub fn current_dir(&self) -> &Path {
        &self.current_dir
    }

    /// 当前列表（目录在前、文件在后）。
    #[must_use]
    pub fn entries(&self) -> &[FileEntry] {
        &self.entries
    }

    /// 当前错误信息。
    #[must_use]
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// 是否显示隐藏文件。
    #[must_use]
    pub fn show_hidden(&self) -> bool {
        self.show_hidden
    }

    /// 当前类型筛选。
    #[must_use]
    pub fn filter(&self) -> FileFilter {
        self.filter
    }

    /// 已选文件数量（仅统计当前列表中可见的文件）。
    #[must_use]
    pub fn selected_count(&self) -> usize {
        self.selected_paths().len()
    }

    /// 已选文件总大小。
    #[must_use]
    pub fn selected_total_size(&self) -> u64 {
        self.entries
            .iter()
            .filter(|entry| !entry.is_dir && self.selected.contains(&entry.path))
            .map(|entry| entry.size_bytes)
            .sum()
    }

    /// 已选文件（按列表顺序）。
    #[must_use]
    pub fn selected_paths(&self) -> Vec<PathBuf> {
        self.entries
            .iter()
            .filter(|entry| !entry.is_dir && self.selected.contains(&entry.path))
            .map(|entry| entry.path.clone())
            .collect()
    }

    /// 确认按钮是否可用：文件模式需要至少选择一个文件，文件夹模式始终可用；
    /// 保存文件模式需要非空且不含路径分隔符的文件名。
    /// 远程模式：加载中/无媒体根不可确认，保存模式恒不可确认（改用下载）。
    #[must_use]
    pub fn confirm_enabled(&self) -> bool {
        // 浏览器没有保存到本机的写文件能力（无论 FileSource 是否安装）。
        #[cfg(target_arch = "wasm32")]
        if self.save_file_name.is_some() {
            return false;
        }
        if let Some(remote) = self.remote.as_ref()
            && (remote.is_loading() || remote.roots.is_empty() || self.save_file_name.is_some())
        {
            return false;
        }
        if self.save_file_name.is_some() {
            return self.save_target_path().is_some();
        }
        match self.mode {
            FilePickerMode::OpenFiles => self.selected_count() > 0,
            FilePickerMode::OpenFolder => true,
        }
    }

    /// 保存文件模式的目标路径；文件名非法/为空返回 `None`。
    fn save_target_path(&self) -> Option<PathBuf> {
        let name = self.save_file_name.as_deref()?.trim();
        if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\\']) {
            return None;
        }
        Some(self.current_dir.join(name))
    }

    /// 生成确认结果；文件模式未选择时返回 `None`；保存文件模式返回当前目录+文件名。
    #[must_use]
    pub fn confirm(&self) -> Option<FilePickerOutcome> {
        // 浏览器没有保存到本机的写文件能力（无论 FileSource 是否安装）。
        #[cfg(target_arch = "wasm32")]
        if self.save_file_name.is_some() {
            return None;
        }
        if let Some(remote) = self.remote.as_ref()
            && (remote.is_loading() || remote.roots.is_empty() || self.save_file_name.is_some())
        {
            return None;
        }
        if self.save_file_name.is_some() {
            return self.save_target_path().map(|path| FilePickerOutcome {
                mode: self.mode,
                paths: vec![path],
            });
        }
        match self.mode {
            FilePickerMode::OpenFiles => {
                let paths = self.selected_paths();
                if paths.is_empty() {
                    None
                } else {
                    Some(FilePickerOutcome {
                        mode: self.mode,
                        paths,
                    })
                }
            }
            FilePickerMode::OpenFolder => Some(FilePickerOutcome {
                mode: self.mode,
                paths: vec![self.current_dir.clone()],
            }),
        }
    }

    /// 远程错误状态重试：重新请求失败的目标目录（或当前目录）。
    ///
    /// 无媒体根（`/fs/roots` 首次获取失败/为空）时改为重新请求媒体根（`FileSource::request_roots`），
    /// 成功后下一帧自动从首个根加载。返回是否发起了新请求；原生模式、正在加载、保存模式时返回
    /// `false`。
    pub fn retry(&mut self) -> bool {
        if self.error.is_none() {
            return false;
        }
        let Some(remote) = self.remote.as_ref() else {
            return false;
        };
        if remote.is_loading() || self.save_file_name.is_some() {
            return false;
        }
        if remote.roots.is_empty() {
            // 无根：让数据源重新获取 `/fs/roots`（不再只 fetch 一次）；错误保留到根到达后
            // 由 `prepare_remote_frame` 自动开始加载并清除。
            let Some(source) = remote_source() else {
                return false;
            };
            return source.request_roots();
        }
        let target = remote
            .failed_target
            .clone()
            .unwrap_or_else(|| self.current_dir.clone());
        if !is_within_media_roots(&remote.roots, &target) {
            self.error = Some(format!("路径不在允许的媒体根内：{}", target.display()));
            return false;
        }
        self.start_remote_load(target);
        true
    }

    /// 发起一次远程目录列表请求（目标目录在校验后由调用方保证位于媒体根内）。
    fn start_remote_load(&mut self, target: PathBuf) {
        let Some(source) = remote_source() else {
            return;
        };
        let Some(remote) = self.remote.as_mut() else {
            return;
        };
        if let Some((old_id, _)) = remote.pending.take() {
            // 旧请求仍归数据源所有；结果到达后在本帧轮询中丢弃（不触发其他调用方的回调丢失）。
            remote.abandoned.push(old_id);
        }
        let request_id = source.request_list(&target);
        remote.pending = Some((request_id, target));
        remote.failed_target = None;
        self.error = None;
    }

    /// 用服务端未过滤条目重建当前可见列表（隐藏/目录模式/类型筛选均为本地过滤）。
    fn rebuild_remote_entries(&mut self) {
        let Some(remote) = self.remote.as_ref() else {
            return;
        };
        let mut entries: Vec<FileEntry> = remote
            .source
            .iter()
            .filter(|entry| self.show_hidden || !entry.name.starts_with('.'))
            .filter(|entry| self.mode != FilePickerMode::OpenFolder || entry.is_dir)
            .filter(|entry| entry.is_dir || self.filter.matches_path(&entry.path))
            .cloned()
            .collect();
        entries.sort_by(|left, right| {
            right
                .is_dir
                .cmp(&left.is_dir)
                .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
                .then_with(|| left.name.cmp(&right.name))
        });
        self.entries = entries;
        self.prune_selection();
    }

    /// 跳转到目录；失败时保留当前目录并在对话框内记录错误。
    /// 远程模式：校验通过的请求异步加载（返回 `true` 表示已发起/复用请求，结果在下一次
    /// 轮询到达后切换目录；失败保留原目录）。
    pub fn navigate_to(&mut self, path: impl AsRef<Path>) -> bool {
        let requested = path.as_ref();
        if self.remote.is_some() {
            return self.navigate_remote(requested);
        }
        if requested.as_os_str().is_empty() {
            self.error = Some("请输入文件夹路径".to_owned());
            return false;
        }
        let target = if requested.is_absolute() {
            requested.to_path_buf()
        } else {
            self.current_dir.join(requested)
        };
        match Self::read_entries(&target, self.mode, self.filter, self.show_hidden) {
            Ok(entries) => {
                self.current_dir = target;
                self.path_input = self.current_dir.display().to_string();
                self.entries = entries;
                self.selected.clear();
                self.anchor = None;
                self.error = None;
                true
            }
            Err(error) => {
                self.error = Some(error);
                false
            }
        }
    }

    /// 远程跳转：本地校验媒体根边界后发起异步 `/fs/list` 请求。
    fn navigate_remote(&mut self, requested: &Path) -> bool {
        if requested.as_os_str().is_empty() {
            self.error = Some("请输入文件夹路径".to_owned());
            return false;
        }
        let Some(remote) = self.remote.as_ref() else {
            return false;
        };
        if remote.roots.is_empty() {
            self.error = Some(REMOTE_NO_ROOTS_ERROR.to_owned());
            return false;
        }
        let target = match resolve_remote_target(&remote.roots, &self.current_dir, requested) {
            Ok(target) => target,
            Err(error) => {
                self.error = Some(error);
                return false;
            }
        };
        self.start_remote_load(target);
        true
    }

    /// 进入上一级目录。
    pub fn go_up(&mut self) {
        if let Some(remote) = self.remote.as_ref() {
            if remote.roots.is_empty() {
                self.error = Some(REMOTE_NO_ROOTS_ERROR.to_owned());
                return;
            }
            let parent = self.current_dir.parent().map(Path::to_path_buf);
            match parent {
                Some(parent) if is_within_media_roots(&remote.roots, &parent) => {
                    self.navigate_to(parent);
                }
                _ => self.error = Some("已经在根目录".to_owned()),
            }
            return;
        }
        let Some(parent) = self.current_dir.parent() else {
            self.error = Some("已经在根目录".to_owned());
            return;
        };
        if parent == self.current_dir {
            self.error = Some("已经在根目录".to_owned());
            return;
        }
        let parent = parent.to_path_buf();
        if !self.navigate_to(parent) {
            // 导航失败时保留当前位置（错误已由 navigate_to 写入）。
        }
    }

    /// 双击/激活条目：目录进入，文件直接确认。
    pub fn activate(&mut self, index: usize) -> Option<FilePickerOutcome> {
        let Some(entry) = self.entries.get(index).cloned() else {
            self.error = Some("列表项已不存在，请刷新后重试".to_owned());
            return None;
        };
        if entry.is_dir {
            self.navigate_to(entry.path);
            return None;
        }
        if self.mode == FilePickerMode::OpenFolder {
            self.error = Some("文件夹模式不能选择文件".to_owned());
            return None;
        }
        self.selected.clear();
        self.selected.insert(entry.path);
        self.anchor = Some(index);
        self.confirm()
    }

    /// 单击选择（支持 Ctrl/Cmd 切换与 Shift 区间扩展）。
    pub fn select(&mut self, index: usize, modifiers: SelectModifiers) {
        let Some(entry) = self.entries.get(index).cloned() else {
            return;
        };
        if self.mode == FilePickerMode::OpenFolder {
            // 文件夹模式不选文件，只记录锚点便于键盘/视觉反馈。
            self.anchor = Some(index);
            return;
        }
        if entry.is_dir {
            if !modifiers.ctrl && !modifiers.shift {
                self.selected.clear();
            }
            self.anchor = Some(index);
            return;
        }

        if modifiers.shift {
            let anchor = self.anchor.unwrap_or(index);
            let (start, end) = if anchor <= index {
                (anchor, index)
            } else {
                (index, anchor)
            };
            for entry in &self.entries[start..=end] {
                if !entry.is_dir {
                    self.selected.insert(entry.path.clone());
                }
            }
            if self.anchor.is_none() {
                self.anchor = Some(start);
            }
        } else if modifiers.ctrl {
            if !self.selected.remove(&entry.path) {
                self.selected.insert(entry.path.clone());
            }
            self.anchor = Some(index);
        } else {
            self.selected.clear();
            self.selected.insert(entry.path.clone());
            self.anchor = Some(index);
        }
    }

    /// 切换隐藏文件显示。
    pub fn set_show_hidden(&mut self, show: bool) {
        if self.show_hidden == show {
            return;
        }
        self.show_hidden = show;
        self.anchor = None;
        if self.remote.is_some() {
            self.rebuild_remote_entries();
            return;
        }
        match self.reload() {
            Ok(()) => self.error = None,
            Err(error) => self.error = Some(error),
        }
    }

    /// 切换类型筛选。
    pub fn set_filter(&mut self, filter: FileFilter) {
        if self.filter == filter {
            return;
        }
        self.filter = filter;
        self.anchor = None;
        if self.remote.is_some() {
            self.rebuild_remote_entries();
            return;
        }
        match self.reload() {
            Ok(()) => self.error = None,
            Err(error) => self.error = Some(error),
        }
    }

    /// 读取当前目录并刷新列表；失败时保留旧列表。
    fn reload(&mut self) -> Result<(), String> {
        if self.remote.is_some() {
            let target = self.current_dir.clone();
            self.start_remote_load(target);
            return Ok(());
        }
        let entries =
            Self::read_entries(&self.current_dir, self.mode, self.filter, self.show_hidden)?;
        self.entries = entries;
        self.prune_selection();
        Ok(())
    }

    /// 去掉列表中已不存在的选中项。
    fn prune_selection(&mut self) {
        self.selected.retain(|path| {
            self.entries
                .iter()
                .any(|entry| !entry.is_dir && entry.path == *path)
        });
        if self
            .anchor
            .is_some_and(|anchor| anchor >= self.entries.len())
        {
            self.anchor = None;
        }
    }

    /// 读取目录并按「目录在前、文件在后、组内按名称」排序。
    fn read_entries(
        dir: &Path,
        mode: FilePickerMode,
        filter: FileFilter,
        show_hidden: bool,
    ) -> Result<Vec<FileEntry>, String> {
        #[cfg(target_arch = "wasm32")]
        {
            let _ = (dir, mode, filter, show_hidden);
            // 浏览器不能读取本机目录；安装 FileSource 后由服务端 `/fs/list` 提供列表
            // （未安装时明确报适配器缺失，不退化到本机 FS）。
            return Err("文件数据源不可用，无法列出目录；请刷新页面重试".to_owned());
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let read_dir = std::fs::read_dir(dir).map_err(|error| {
                if dir.is_dir() {
                    format!("无法读取文件夹 {}：{error}", dir.display())
                } else {
                    format!("文件夹不存在：{}", dir.display())
                }
            })?;
            let mut entries = Vec::new();
            for item in read_dir {
                let Ok(item) = item else {
                    continue;
                };
                let name = item.file_name().to_string_lossy().into_owned();
                if !show_hidden && name.starts_with('.') {
                    continue;
                }
                let path = item.path();
                let Ok(metadata) = std::fs::metadata(&path) else {
                    continue;
                };
                let is_dir = metadata.is_dir();
                if mode == FilePickerMode::OpenFolder && !is_dir {
                    continue;
                }
                if !is_dir && !filter.matches_path(&path) {
                    continue;
                }
                entries.push(FileEntry {
                    path,
                    name,
                    is_dir,
                    size_bytes: if is_dir { 0 } else { metadata.len() },
                    modified: metadata.modified().ok(),
                });
            }
            entries.sort_by(|left, right| {
                right
                    .is_dir
                    .cmp(&left.is_dir)
                    .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
                    .then_with(|| left.name.cmp(&right.name))
            });
            Ok(entries)
        }
    }

    /// 路径栏「转到」。
    fn goto_path_input(&mut self) {
        let target = self.path_input.trim().to_owned();
        if target.is_empty() {
            self.error = Some("请输入文件夹路径".to_owned());
            return;
        }
        let _ = self.navigate_to(PathBuf::from(target));
    }

    /// 远程模式每帧准备：同步媒体根（`/fs/roots` 可能晚于选择器打开）并轮询列表请求。
    fn prepare_remote_frame(&mut self) {
        let current_roots = match self.remote.as_ref() {
            Some(remote) => remote.roots.clone(),
            None => return,
        };
        if let Some(source) = remote_source() {
            let roots = source.roots();
            if roots != current_roots {
                if let Some(remote) = self.remote.as_mut() {
                    remote.roots = roots.clone();
                }
                let pending = self.remote.as_ref().is_some_and(RemoteState::is_loading);
                if !pending && self.save_file_name.is_none() && !roots.is_empty() {
                    let target = if is_within_media_roots(&roots, &self.current_dir) {
                        self.current_dir.clone()
                    } else {
                        roots[0].clone()
                    };
                    self.current_dir = target.clone();
                    self.path_input = target.display().to_string();
                    self.start_remote_load(target);
                }
            }
        }
        self.poll_remote();
    }

    /// 轮询当前远程列表请求；只接受当前请求号的结果（过期结果直接忽略）。
    fn poll_remote(&mut self) {
        let Some(source) = remote_source() else {
            return;
        };
        // 丢弃被新导航取代的旧请求结果（保留仍在途的请求号，直到其完成）。
        if let Some(remote) = self.remote.as_mut() {
            remote
                .abandoned
                .retain(|id| source.poll_list(*id).is_none());
        }
        let Some(remote) = self.remote.as_ref() else {
            return;
        };
        let Some((request_id, target)) = remote.pending.clone() else {
            return;
        };
        let Some(result) = source.poll_list(request_id) else {
            return;
        };
        let still_current = self.remote.as_ref().is_some_and(|remote| {
            remote
                .pending
                .as_ref()
                .is_some_and(|(id, _)| *id == request_id)
        });
        if !still_current {
            return;
        }
        if let Some(remote) = self.remote.as_mut() {
            remote.pending = None;
        }
        match result {
            Ok(entries) => {
                if let Some(remote) = self.remote.as_mut() {
                    remote.source = entries.into_iter().map(file_entry_from_data).collect();
                    remote.failed_target = None;
                }
                self.current_dir = target.clone();
                self.path_input = target.display().to_string();
                self.selected.clear();
                self.anchor = None;
                // 成功加载不清除构造时写入的“已回退到首个媒体根”提示；普通导航在
                // `start_remote_load` 时已清空错误。
                self.rebuild_remote_entries();
            }
            Err(error) => {
                if let Some(remote) = self.remote.as_mut() {
                    remote.failed_target = Some(target);
                }
                self.error = Some(error);
            }
        }
    }

    /// 渲染选择器窗口。
    ///
    /// 返回 [`FilePickerAction`]；调用方在 `Open` 时保留选择器，在
    /// `Cancelled`/`Confirmed` 时将其从状态中移除。
    pub fn show(&mut self, ctx: &egui::Context, theme: &Theme) -> FilePickerAction {
        if self.remote.is_some() {
            self.prepare_remote_frame();
        }
        let mut action = FilePickerAction::Open;
        let mut open = true;
        let mut path_has_focus = false;
        let mut path_enter_pressed = false;

        let window_title = if self.save_file_name.is_some() {
            "保存文件"
        } else {
            self.mode.title()
        };
        let window_response = egui::Window::new(window_title)
            .id(egui::Id::unique("ffmpegfreeui-rs-file-picker"))
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .collapsible(false)
            .resizable(false)
            .default_width(760.0)
            .min_width(680.0)
            .open(&mut open)
            .frame(dialog_frame(theme))
            .show(ctx, |ui| {
                ui.set_width(720.0);
                ui.spacing_mut().item_spacing.y = 6.0;

                // ---- 当前位置 ----
                ui.horizontal(|ui| {
                    ui.label(
                        egui::RichText::new("位置")
                            .size(theme.font_small)
                            .color(theme.text_secondary),
                    );
                    let field_width = (ui.available_width() - 170.0).max(220.0);
                    let path_response = ui.add_sized(
                        [field_width, theme.control_height],
                        egui::TextEdit::singleline(&mut self.path_input)
                            .id_salt("ffmpegfreeui-rs-file-picker-path")
                            .frame(widgets::plain_text_edit_frame(
                                theme,
                                egui::Margin::symmetric(6, 4),
                            )),
                    );
                    #[cfg(feature = "e2e")]
                    crate::e2e::record_control("file_picker.path", path_response.rect);
                    path_has_focus = path_response.has_focus();
                    if path_response.lost_focus()
                        && ui.input(|input| input.key_pressed(egui::Key::Enter))
                    {
                        path_enter_pressed = true;
                        self.goto_path_input();
                    }
                    let goto = widgets::secondary_button(ui, "转到");
                    #[cfg(feature = "e2e")]
                    crate::e2e::record_control("file_picker.goto", goto.rect);
                    if goto.clicked() {
                        self.goto_path_input();
                    }
                    let go_up = widgets::secondary_button(ui, "上一级");
                    #[cfg(feature = "e2e")]
                    crate::e2e::record_control("file_picker.up", go_up.rect);
                    if go_up.clicked() {
                        self.go_up();
                    }
                });

                // ---- 快捷位置 ----
                let locations = self.quick_locations();
                ui.horizontal_wrapped(|ui| {
                    let mut target = None;
                    for (index, (label, path)) in locations.iter().enumerate() {
                        let response = widgets::secondary_button(ui, label);
                        #[cfg(feature = "e2e")]
                        crate::e2e::record_control(
                            &format!("file_picker.root.{index}"),
                            response.rect,
                        );
                        #[cfg(not(feature = "e2e"))]
                        let _ = index;
                        if response.clicked() {
                            target = Some(path.clone());
                        }
                    }
                    if let Some(target) = target {
                        self.navigate_to(target);
                    }
                });

                // ---- 保存文件模式：文件名输入 ----
                if let Some(name) = &mut self.save_file_name {
                    ui.horizontal(|ui| {
                        ui.label(
                            egui::RichText::new("文件名")
                                .size(theme.font_small)
                                .color(theme.text_secondary),
                        );
                        let field_width = (ui.available_width() - 12.0).max(220.0);
                        let save_name = ui.add_sized(
                            [field_width, theme.control_height],
                            egui::TextEdit::singleline(name)
                                .id_salt("ffmpegfreeui-rs-file-picker-save-name")
                                .frame(widgets::plain_text_edit_frame(
                                    theme,
                                    egui::Margin::symmetric(6, 4),
                                )),
                        );
                        #[cfg(feature = "e2e")]
                        crate::e2e::record_control("file_picker.save_name", save_name.rect);
                        #[cfg(not(feature = "e2e"))]
                        let _ = save_name;
                    });
                }

                // ---- 错误（红字，不 panic）----
                if let Some(error) = self.error.clone() {
                    let error_response =
                        widgets::wrapped_label(ui, error, theme.error, theme.font_small);
                    #[cfg(feature = "e2e")]
                    crate::e2e::record_control("file_picker.error", error_response.rect);
                    #[cfg(not(feature = "e2e"))]
                    let _ = error_response;
                    if self.remote.is_some() && !self.is_loading() && self.save_file_name.is_none()
                    {
                        let retry = widgets::secondary_button(ui, "重试");
                        #[cfg(feature = "e2e")]
                        crate::e2e::record_control("file_picker.retry", retry.rect);
                        if retry.clicked() {
                            self.retry();
                        }
                    }
                }
                // ---- 加载中（远程异步列表）----
                if self.is_loading() {
                    let loading = ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(
                            egui::RichText::new("正在加载目录…")
                                .size(theme.font_small)
                                .color(theme.text_secondary),
                        );
                    });
                    #[cfg(feature = "e2e")]
                    crate::e2e::record_control("file_picker.loading", loading.response.rect);
                    #[cfg(not(feature = "e2e"))]
                    let _ = loading;
                }

                ui.separator();

                // ---- 筛选工具栏 ----
                ui.horizontal(|ui| {
                    let mut show_hidden = self.show_hidden;
                    let hidden_response = ui
                        .checkbox(&mut show_hidden, "显示隐藏文件")
                        .on_hover_text("以 . 开头的文件和文件夹");
                    #[cfg(feature = "e2e")]
                    crate::e2e::record_control("file_picker.show_hidden", hidden_response.rect);
                    if hidden_response.changed() {
                        self.set_show_hidden(show_hidden);
                    }
                    if self.mode == FilePickerMode::OpenFiles {
                        ui.add_space(12.0);
                        ui.label(
                            egui::RichText::new("类型：")
                                .size(theme.font_small)
                                .color(theme.text_secondary),
                        );
                        let mut filter = self.filter;
                        let combo =
                            egui::ComboBox::from_id_salt("ffmpegfreeui-rs-file-picker-filter")
                                .width(120.0)
                                .selected_text(filter.title())
                                .show_ui(ui, |ui| {
                                    widgets::apply_popup_item_visuals(
                                        ui,
                                        &crate::theme::current(ui.ctx()),
                                    );
                                    for (index, option) in FileFilter::ALL.iter().enumerate() {
                                        let response = ui.selectable_value(
                                            &mut filter,
                                            *option,
                                            option.title(),
                                        );
                                        #[cfg(feature = "e2e")]
                                        crate::e2e::record_control(
                                            &format!("file_picker.filter_option.{index}"),
                                            response.rect,
                                        );
                                        #[cfg(not(feature = "e2e"))]
                                        let _ = (index, response);
                                    }
                                });
                        #[cfg(feature = "e2e")]
                        crate::e2e::record_control("file_picker.filter", combo.response.rect);
                        #[cfg(not(feature = "e2e"))]
                        let _ = combo;
                        if filter != self.filter {
                            self.set_filter(filter);
                        }
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        ui.label(
                            egui::RichText::new(format!("{} 项", self.entries.len()))
                                .size(theme.font_small)
                                .color(theme.text_secondary),
                        );
                    });
                });

                // ---- 文件表格 ----
                let mut clicked = None;
                let mut double_clicked = None;
                let clear_selection: bool;
                {
                    let entries = &self.entries;
                    let selected = &self.selected;
                    let modifiers = ctx.input(|input| input.modifiers);
                    // 表格内 Label 默认 selectable 会截走整行点击/双击；仅在本表渲染期间关闭。
                    let saved_style = ui.style().clone();
                    ui.style_mut().interaction.selectable_labels = false;
                    let table_area = ui.available_rect_before_wrap();
                    let row_side_inset = ui.spacing().scroll.allocated_width().max(0.0);
                    let table_layer = ui.layer_id();
                    let pointer_pos = ctx.input(|input| input.pointer.interact_pos());
                    let mut row_item_rects: Vec<egui::Rect> =
                        Vec::with_capacity(entries.len().min(256));
                    // 行高亮由本表自绘为与准备/队列/共享表一致的内缩圆角卡；关闭
                    // egui_extras 逐列铺出的零圆角整行悬停/选中底色。
                    {
                        let visuals = ui.visuals_mut();
                        visuals.widgets.hovered.bg_fill = egui::Color32::TRANSPARENT;
                        visuals.widgets.hovered.weak_bg_fill = theme.list_surface_row_hover;
                    }
                    let table = egui_extras::TableBuilder::new(ui)
                        .id_salt("ffmpegfreeui-rs-file-picker-table")
                        .striped(false)
                        .resizable(false)
                        .sense(egui::Sense::click())
                        .cell_layout(egui::Layout::left_to_right(egui::Align::Center))
                        .column(egui_extras::Column::remainder().clip(true))
                        .column(egui_extras::Column::exact(100.0))
                        .column(egui_extras::Column::exact(170.0))
                        .vscroll(true)
                        .max_scroll_height(318.0)
                        .auto_shrink([false, false]);
                    let table = table.header(theme.table_header_height, |mut header| {
                        header.col(|ui| {
                            ui.add_space(row_side_inset + widgets::DYN_TABLE_CELL_PADDING_LEFT);
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new("名称")
                                        .size(theme.font_small)
                                        .color(theme.text_secondary),
                                )
                                .truncate(),
                            );
                        });
                        header.col(|ui| {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    ui.label(
                                        egui::RichText::new("大小")
                                            .size(theme.font_small)
                                            .color(theme.text_secondary),
                                    );
                                },
                            );
                        });
                        header.col(|ui| {
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    widgets::right_aligned_cell_padding(ui);
                                    ui.label(
                                        egui::RichText::new("修改时间")
                                            .size(theme.font_small)
                                            .color(theme.text_secondary),
                                    )
                                    .on_hover_text("以 UTC 显示");
                                },
                            );
                        });
                    });
                    let body_output = table.body(|mut body| {
                        let body_viewport = body.max_rect();
                        let row_painter = body
                            .ui_mut()
                            .painter()
                            .clone()
                            .with_clip_rect(body_viewport);
                        body.rows(theme.row_height, entries.len(), |mut row| {
                            let index = row.index();
                            let Some(entry) = entries.get(index) else {
                                return;
                            };
                            let highlight_slot = row_painter.add(egui::Shape::Noop);
                            let mut row_rect = egui::Rect::NOTHING;
                            row.col(|ui| {
                                row_rect = row_rect.union(ui.max_rect());
                                ui.add_space(row_side_inset + widgets::DYN_TABLE_CELL_PADDING_LEFT);
                                let display_name = if entry.is_dir {
                                    format!("{}/", entry.name)
                                } else {
                                    entry.name.clone()
                                };
                                let color = if entry.is_dir {
                                    theme.text_strong
                                } else {
                                    theme.text
                                };
                                ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(display_name)
                                            .size(theme.font_body)
                                            .color(color),
                                    )
                                    .truncate(),
                                );
                            });
                            row.col(|ui| {
                                row_rect = row_rect.union(ui.max_rect());
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        let text = if entry.is_dir {
                                            "—".to_owned()
                                        } else {
                                            human_bytes(entry.size_bytes)
                                        };
                                        ui.label(
                                            egui::RichText::new(text)
                                                .size(theme.font_small)
                                                .color(theme.text_secondary),
                                        );
                                    },
                                );
                            });
                            row.col(|ui| {
                                row_rect = row_rect.union(ui.max_rect());
                                ui.with_layout(
                                    egui::Layout::right_to_left(egui::Align::Center),
                                    |ui| {
                                        widgets::right_aligned_cell_padding(ui);
                                        ui.label(
                                            egui::RichText::new(modified_text(entry))
                                                .size(theme.font_small)
                                                .color(theme.text_secondary),
                                        );
                                    },
                                );
                            });
                            let response = row.response();
                            let card = widgets::row_item_rect(
                                row_rect,
                                row_side_inset,
                                table_area.right(),
                            );
                            if card.is_positive() {
                                row_item_rects.push(card);
                            }
                            #[cfg(feature = "e2e")]
                            crate::e2e::record_control(
                                &format!("file_picker.row.{index}"),
                                row_rect,
                            );
                            let pointer_on_side_blank = pointer_pos.is_some_and(|pos| {
                                row_rect.y_range().contains(pos.y) && !card.contains(pos)
                            });
                            let is_selected = selected.contains(&entry.path);
                            let is_hovered = response.hovered() && !pointer_on_side_blank;
                            if row_rect.is_positive() && (is_selected || is_hovered) {
                                let fill = if is_selected {
                                    theme.list_surface_row_selected
                                } else {
                                    theme.list_surface_row_hover
                                };
                                row_painter.set(
                                    highlight_slot,
                                    egui::Shape::rect_filled(
                                        card,
                                        egui::CornerRadius::same(theme.table_row_radius),
                                        fill,
                                    ),
                                );
                            }
                            if !pointer_on_side_blank {
                                if response.double_clicked() {
                                    double_clicked = Some(index);
                                } else if response.clicked() {
                                    clicked = Some((
                                        index,
                                        modifiers.ctrl || modifiers.command,
                                        modifiers.shift,
                                    ));
                                }
                            }
                        });
                    });
                    crate::wheel::record_scroll_target(
                        ui,
                        &body_output,
                        crate::wheel::TargetKind::Rows,
                        theme.row_height,
                    );
                    clear_selection = clicked.is_none()
                        && double_clicked.is_none()
                        && widgets::body_blank_primary_clicked(
                            ctx,
                            table_layer,
                            body_output.inner_rect.intersect(egui::Rect::from_min_max(
                                egui::pos2(table_area.left(), body_output.inner_rect.top()),
                                egui::pos2(
                                    (table_area.right() - row_side_inset).max(table_area.left()),
                                    body_output.inner_rect.bottom(),
                                ),
                            )),
                            &row_item_rects,
                        );
                    ui.set_style(saved_style);
                }

                if self.entries.is_empty() {
                    ui.add_space(4.0);
                    widgets::wrapped_label(
                        ui,
                        "此文件夹中没有匹配项。",
                        theme.text_secondary,
                        theme.font_small,
                    );
                }

                if clear_selection {
                    self.selected.clear();
                    self.anchor = None;
                }
                if let Some((index, ctrl, shift)) = clicked {
                    let save_file_clicked = self.save_file_name.is_some()
                        && self.entries.get(index).is_some_and(|entry| !entry.is_dir);
                    if save_file_clicked {
                        if let Some(entry) = self.entries.get(index) {
                            self.save_file_name = Some(entry.name.clone());
                        }
                    } else {
                        self.select(index, SelectModifiers { ctrl, shift });
                    }
                }
                if let Some(index) = double_clicked {
                    let is_dir = self.entries.get(index).is_some_and(|entry| entry.is_dir);
                    if is_dir {
                        if let Some(entry) = self.entries.get(index) {
                            let path = entry.path.clone();
                            self.navigate_to(path);
                        }
                    } else if self.save_file_name.is_some() {
                        // 保存模式：双击已有文件仅填入文件名，不立即覆盖。
                        if let Some(entry) = self.entries.get(index) {
                            self.save_file_name = Some(entry.name.clone());
                        }
                    } else if let Some(outcome) = self.activate(index) {
                        action = FilePickerAction::Confirmed(outcome);
                    }
                }

                // ---- 底部：详情 + 取消/确认 ----
                ui.separator();
                ui.horizontal(|ui| {
                    let detail_width = (ui.available_width() - 260.0).max(280.0);
                    ui.vertical(|ui| {
                        ui.set_width(detail_width);
                        self.paint_details(ui, theme);
                    });
                    let mut confirmed = false;
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let selected_count = self.selected_count();
                        let confirm_text = if self.save_file_name.is_some() {
                            "保存".to_owned()
                        } else {
                            match self.mode {
                                FilePickerMode::OpenFiles => {
                                    format!("确认选择（{selected_count} 项）")
                                }
                                FilePickerMode::OpenFolder => "选择此文件夹".to_owned(),
                            }
                        };
                        let confirm_enabled = self.confirm_enabled();
                        let confirm_response = if confirm_enabled {
                            widgets::primary_button(ui, &confirm_text)
                        } else {
                            // 禁用态用灰色按钮，避免与可点击的主按钮混淆。
                            ui.add_enabled(
                                false,
                                egui::Button::new(
                                    egui::RichText::new(&confirm_text)
                                        .size(theme.font_button)
                                        .color(theme.text_secondary),
                                )
                                .min_size(egui::vec2(0.0, theme.button_height))
                                .fill(theme.button_bg)
                                .corner_radius(theme.corner_sm()),
                            )
                        };
                        #[cfg(feature = "e2e")]
                        crate::e2e::record_control("file_picker.confirm", confirm_response.rect);
                        if confirm_response.clicked() {
                            confirmed = true;
                        }
                        let cancel = widgets::secondary_button(ui, "取消");
                        #[cfg(feature = "e2e")]
                        crate::e2e::record_control("file_picker.cancel", cancel.rect);
                        if cancel.clicked() {
                            action = FilePickerAction::Cancelled;
                        }
                        ui.label(
                            egui::RichText::new("Esc 取消 · Enter 确认")
                                .size(10.5)
                                .color(theme.text_weak),
                        );
                    });
                    if confirmed && let Some(outcome) = self.confirm() {
                        action = FilePickerAction::Confirmed(outcome);
                    }
                });
            });

        #[cfg(feature = "e2e")]
        if let Some(response) = &window_response {
            crate::e2e::record_control("file_picker.window", response.response.rect);
        }
        #[cfg(not(feature = "e2e"))]
        let _ = &window_response;

        if matches!(action, FilePickerAction::Open) && !open {
            action = FilePickerAction::Cancelled;
        }
        if matches!(action, FilePickerAction::Open) {
            let escape = ctx.input(|input| input.key_pressed(egui::Key::Escape));
            let enter = ctx.input(|input| input.key_pressed(egui::Key::Enter));
            if escape {
                action = FilePickerAction::Cancelled;
            } else if enter
                && !path_has_focus
                && !path_enter_pressed
                && self.confirm_enabled()
                && let Some(outcome) = self.confirm()
            {
                action = FilePickerAction::Confirmed(outcome);
            }
        }
        if self.is_loading() {
            ctx.request_repaint_after(REMOTE_REPAINT_INTERVAL);
        }
        action
    }

    /// 快捷位置按钮。
    fn quick_locations(&self) -> Vec<(String, PathBuf)> {
        if let Some(remote) = self.remote.as_ref() {
            // 远程模式只提供媒体根（不使用本机主目录/工作目录/数据目录）。
            if remote.roots.len() == 1 {
                return vec![(
                    format!("媒体根：{}", remote.roots[0].display()),
                    remote.roots[0].clone(),
                )];
            }
            return remote
                .roots
                .iter()
                .enumerate()
                .map(|(index, root)| {
                    (
                        format!("媒体根 {}：{}", index + 1, root.display()),
                        root.clone(),
                    )
                })
                .collect();
        }
        #[cfg(target_arch = "wasm32")]
        {
            // 浏览器没有本机主目录/工作目录/数据目录；未安装 FileSource 时不提供快捷位置。
            Vec::new()
        }
        #[cfg(not(target_arch = "wasm32"))]
        {
            let mut locations = Vec::new();
            if let Some(home) = home_dir() {
                locations.push(("主目录".to_owned(), home));
            }
            locations.push(("根目录".to_owned(), PathBuf::from("/")));
            if let Ok(cwd) = std::env::current_dir()
                && cwd.is_dir()
            {
                locations.push(("当前工作目录".to_owned(), cwd));
            }
            if let Some(data_dir) = self.data_dir.as_ref()
                && data_dir.is_dir()
            {
                locations.push(("数据目录".to_owned(), data_dir.clone()));
            }
            for label in ["/mnt", "/media"] {
                let path = PathBuf::from(label);
                if path.is_dir() {
                    locations.push((label.to_owned(), path));
                }
            }
            locations
        }
    }

    /// 底部左侧详情。
    fn paint_details(&self, ui: &mut egui::Ui, theme: &Theme) {
        if let Some(name) = &self.save_file_name {
            if self.remote.is_some() {
                widgets::wrapped_label(
                    ui,
                    "无法保存到本机；导出类功能请使用下载（由调用方处理）。",
                    theme.text_secondary,
                    theme.font_small,
                );
                return;
            }
            ui.label(
                egui::RichText::new(if name.trim().is_empty() {
                    "请输入保存文件名".to_owned()
                } else {
                    format!("保存到：{}", self.current_dir.join(name.trim()).display())
                })
                .size(theme.font_body)
                .color(theme.text),
            );
            widgets::wrapped_label(
                ui,
                "保存位置为当前浏览文件夹；仅写入容器/系统可访问路径。",
                theme.text_secondary,
                theme.font_small,
            );
            return;
        }
        match self.mode {
            FilePickerMode::OpenFiles => {
                let selected = self.selected_paths();
                if selected.is_empty() {
                    widgets::wrapped_label(
                        ui,
                        "未选择文件。单击选择，Ctrl/Cmd 多选，Shift 连选；双击文件可直接确认。",
                        theme.text_secondary,
                        theme.font_small,
                    );
                } else if selected.len() == 1 {
                    let path = &selected[0];
                    let entry = self.entries.iter().find(|entry| entry.path == *path);
                    let size = entry.map_or(0, |entry| entry.size_bytes);
                    let extension = path
                        .extension()
                        .and_then(|ext| ext.to_str())
                        .map(|ext| ext.to_ascii_uppercase())
                        .unwrap_or_else(|| "无".to_owned());
                    let modified = entry
                        .and_then(|entry| entry.modified)
                        .map_or_else(|| "—".to_owned(), modified_time_text);
                    ui.label(
                        egui::RichText::new(format!("已选 1 项（{}）", human_bytes(size)))
                            .size(theme.font_body)
                            .color(theme.text),
                    );
                    widgets::wrapped_label(
                        ui,
                        format!("完整路径：{}", path.display()),
                        theme.text_secondary,
                        theme.font_small,
                    );
                    widgets::wrapped_label(
                        ui,
                        format!(
                            "大小：{} · 后缀：{extension} · 修改时间：{modified}",
                            human_bytes(size)
                        ),
                        theme.text_secondary,
                        theme.font_small,
                    );
                } else {
                    ui.label(
                        egui::RichText::new(format!(
                            "已选 {} 项（合计 {}）",
                            selected.len(),
                            human_bytes(self.selected_total_size())
                        ))
                        .size(theme.font_body)
                        .color(theme.text),
                    );
                    widgets::wrapped_label(
                        ui,
                        "双击文件可直接确认；Enter 确认当前选择。",
                        theme.text_secondary,
                        theme.font_small,
                    );
                }
            }
            FilePickerMode::OpenFolder => {
                ui.label(
                    egui::RichText::new("将选择此文件夹：")
                        .size(theme.font_body)
                        .color(theme.text),
                );
                widgets::wrapped_label(
                    ui,
                    self.current_dir.display().to_string(),
                    theme.text_secondary,
                    theme.font_small,
                );
                widgets::wrapped_label(
                    ui,
                    "确认后会递归添加其中的文件（跳过隐藏/系统项）。",
                    theme.text_secondary,
                    theme.font_small,
                );
            }
        }
    }
}

/// 主目录（`$HOME`）；浏览器端恒不可用。
#[cfg(target_arch = "wasm32")]
fn home_dir() -> Option<PathBuf> {
    None
}

/// 主目录（`$HOME`）。
#[cfg(not(target_arch = "wasm32"))]
fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_dir())
}

/// 校验/回退起始目录；浏览器端没有本机目录可校验（列表错误由 [`FilePicker::read_entries`] 给出）。
fn validate_start_dir(start_dir: PathBuf) -> (PathBuf, Option<String>) {
    #[cfg(target_arch = "wasm32")]
    {
        (start_dir, None)
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if start_dir.is_dir() {
            (start_dir, None)
        } else {
            let fallback = FilePicker::default_start_dir();
            let message = format!(
                "文件夹不存在或无法访问：{}（已回退到 {}）",
                start_dir.display(),
                fallback.display()
            );
            (fallback, Some(message))
        }
    }
}

/// 选择器窗口 Frame（使用项目主题 token）。
fn dialog_frame(theme: &Theme) -> egui::Frame {
    egui::Frame::NONE
        .fill(theme.modal_card)
        .stroke(egui::Stroke::new(1.0, theme.modal_border))
        .corner_radius(egui::CornerRadius::same(theme.radius_dialog))
        .inner_margin(egui::Margin::same(14))
        .shadow(egui::epaint::Shadow {
            offset: [0, 8],
            blur: 24,
            spread: 0,
            color: theme.shadow_modal,
        })
}

/// 列表用修改时间（UTC，避免引入时区依赖）。
fn modified_text(entry: &FileEntry) -> String {
    entry
        .modified
        .map_or_else(|| "—".to_owned(), modified_time_text)
}

/// 把 `SystemTime` 格式化为 `YYYY-MM-DD HH:MM UTC`。
fn modified_time_text(time: SystemTime) -> String {
    let Ok(duration) = time.duration_since(UNIX_EPOCH) else {
        return "—".to_owned();
    };
    let seconds = duration.as_secs();
    let days = (seconds / 86_400) as i64;
    let remainder = seconds % 86_400;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        remainder / 3_600,
        (remainder % 3_600) / 60
    )
}

/// Howard Hinnant 的 `civil_from_days`（UTC 天数 → 年月日）。
fn civil_from_days(days_since_epoch: i64) -> (i64, i64, i64) {
    let z = days_since_epoch + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (if month <= 2 { year + 1 } else { year }, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::time::{SystemTime, UNIX_EPOCH};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);

    /// 真实文件系统 fixture：唯一临时目录，Drop 时清理。
    struct TempTree {
        root: PathBuf,
    }

    impl TempTree {
        fn new(label: &str) -> Self {
            let unique = format!(
                "ffmpegfreeui-rs-picker-{label}-{}-{}-{}",
                std::process::id(),
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .expect("系统时间应晚于 UNIX_EPOCH")
                    .as_nanos(),
                NEXT_ID.fetch_add(1, Ordering::Relaxed)
            );
            let root = std::env::temp_dir().join(unique);
            std::fs::create_dir_all(&root).expect("创建临时目录");
            Self { root }
        }

        fn dir(&self, name: &str) -> PathBuf {
            let path = self.root.join(name);
            std::fs::create_dir_all(&path).expect("创建子目录");
            path
        }

        fn file(&self, name: &str, contents: &[u8]) -> PathBuf {
            let path = self.root.join(name);
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).expect("创建父目录");
            }
            std::fs::write(&path, contents).expect("写入测试文件");
            path
        }
    }

    impl Drop for TempTree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    fn new_picker(mode: FilePickerMode, tree: &TempTree) -> FilePicker {
        FilePicker::new(mode, tree.root.clone())
    }

    fn names(picker: &FilePicker) -> Vec<String> {
        picker
            .entries()
            .iter()
            .map(|entry| entry.name.clone())
            .collect()
    }

    fn index_of(picker: &FilePicker, name: &str) -> usize {
        picker
            .entries()
            .iter()
            .position(|entry| entry.name == name)
            .unwrap_or_else(|| panic!("列表里应有 {name}"))
    }

    #[test]
    fn save_mode_confirms_current_dir_and_rejects_invalid_names() {
        let tree = TempTree::new("save-mode");
        tree.file("existing.txt", b"old");
        let mut picker = FilePicker::new_save(tree.root.clone(), "export.txt");
        assert!(picker.is_save_mode());
        assert_eq!(picker.save_file_name(), Some("export.txt"));
        assert!(picker.confirm_enabled());
        let outcome = picker.confirm().expect("合法保存名应可确认");
        assert_eq!(outcome.mode, FilePickerMode::OpenFiles);
        assert_eq!(outcome.paths, vec![tree.root.join("export.txt")]);

        for invalid in ["", "   ", "../evil.txt", "dir/evil.txt"] {
            picker.save_file_name = Some(invalid.to_owned());
            assert!(
                !picker.confirm_enabled(),
                "非法保存名「{invalid}」不应可确认"
            );
            assert!(
                picker.confirm().is_none(),
                "非法保存名「{invalid}」不应产生结果"
            );
        }

        // 普通文件模式行为不变：未选择文件时不可确认、不产生结果。
        let regular = new_picker(FilePickerMode::OpenFiles, &tree);
        assert!(!regular.is_save_mode());
        assert!(!regular.confirm_enabled());
        assert!(regular.confirm().is_none());
    }

    #[test]
    fn lists_directories_before_files_sorted_by_name() {
        let tree = TempTree::new("listing");
        tree.dir("zeta");
        tree.dir("alpha");
        tree.file("beta.mkv", b"12345");
        tree.file("Alpha.mp4", b"1234567890");

        let picker = new_picker(FilePickerMode::OpenFiles, &tree);
        assert_eq!(
            names(&picker),
            vec![
                "alpha".to_owned(),
                "zeta".to_owned(),
                "Alpha.mp4".to_owned(),
                "beta.mkv".to_owned(),
            ],
            "目录在前、文件在后，组内按名称排序"
        );
        assert!(picker.entries()[0].is_dir);
        assert!(picker.entries()[1].is_dir);
        assert!(!picker.entries()[2].is_dir);
        assert_eq!(picker.entries()[2].size_bytes, 10);
        assert_eq!(picker.entries()[3].size_bytes, 5);
        assert!(!picker.entries()[0].modified.is_none());
    }

    #[test]
    fn audio_extension_helper_is_shared_with_player_audio_selection() {
        for extension in ["mp3", "MP3", "opus", "m4a", "MKA", "flac", "ogg", "wav"] {
            assert!(
                is_audio_extension(extension),
                "应识别为音频扩展名：{extension}"
            );
        }
        for extension in ["webm", "mp4", "mkv", "srt", "jpg", "txt", ""] {
            assert!(
                !is_audio_extension(extension),
                "不应识别为音频扩展名：{extension}"
            );
        }
        // FilePicker 的筛选行为与共享助手一致（不依赖重复表）。
        assert!(FileFilter::Audio.matches_path(Path::new("sound.OPUS")));
        assert!(FileFilter::CommonMedia.matches_path(Path::new("sound.m4a")));
        assert!(!FileFilter::Audio.matches_path(Path::new("clip.webm")));
    }

    #[test]
    fn extension_filters_classify_media_types() {
        let tree = TempTree::new("filters");
        tree.dir("folder");
        tree.file("clip.MP4", b"1");
        tree.file("movie.mkv", b"1");
        tree.file("song.mp3", b"1");
        tree.file("voice.flac", b"1");
        tree.file("style.ASS", b"1");
        tree.file("subs.srt", b"1");
        tree.file("cover.jpg", b"1");
        tree.file("notes.txt", b"1");

        assert!(FileFilter::Video.matches_path(Path::new("CLIP.Mp4")));
        assert!(FileFilter::Audio.matches_path(Path::new("sound.opus")));
        assert!(FileFilter::Subtitle.matches_path(Path::new("caption.VTT")));
        assert!(FileFilter::Image.matches_path(Path::new("photo.WebP")));
        assert!(!FileFilter::Video.matches_path(Path::new("notes.txt")));

        let mut picker = new_picker(FilePickerMode::OpenFiles, &tree);
        picker.set_filter(FileFilter::Video);
        assert_eq!(
            names(&picker),
            vec![
                "folder".to_owned(),
                "clip.MP4".to_owned(),
                "movie.mkv".to_owned(),
            ],
            "目录始终显示，文件按视频扩展名过滤"
        );

        picker.set_filter(FileFilter::Audio);
        assert_eq!(
            names(&picker),
            vec![
                "folder".to_owned(),
                "song.mp3".to_owned(),
                "voice.flac".to_owned(),
            ]
        );

        picker.set_filter(FileFilter::Subtitle);
        assert_eq!(
            names(&picker),
            vec![
                "folder".to_owned(),
                "style.ASS".to_owned(),
                "subs.srt".to_owned(),
            ]
        );

        picker.set_filter(FileFilter::CommonMedia);
        assert!(names(&picker).contains(&"cover.jpg".to_owned()));
        assert!(names(&picker).contains(&"song.mp3".to_owned()));
        assert!(!names(&picker).contains(&"notes.txt".to_owned()));
    }

    #[test]
    fn hidden_entries_are_hidden_by_default_and_toggle_on() {
        let tree = TempTree::new("hidden");
        tree.dir(".hidden-dir");
        tree.file(".secret.mkv", b"1");
        tree.file("visible.mkv", b"1");

        let mut picker = new_picker(FilePickerMode::OpenFiles, &tree);
        assert!(!picker.show_hidden());
        assert_eq!(names(&picker), vec!["visible.mkv".to_owned()]);
        assert!(!names(&picker).iter().any(|name| name.starts_with('.')));

        picker.set_show_hidden(true);
        assert!(picker.show_hidden());
        let visible_names = names(&picker);
        assert!(visible_names.contains(&".hidden-dir".to_owned()));
        assert!(visible_names.contains(&".secret.mkv".to_owned()));

        picker.set_show_hidden(false);
        assert_eq!(names(&picker), vec!["visible.mkv".to_owned()]);
    }

    #[test]
    fn navigation_enters_relative_subdir_and_goes_up_without_losing_root() {
        let tree = TempTree::new("navigation");
        let sub = tree.dir("sub");
        tree.file("sub/inside.mkv", b"1");
        let mut picker = new_picker(FilePickerMode::OpenFiles, &tree);

        let sub_index = index_of(&picker, "sub");
        assert!(picker.activate(sub_index).is_none(), "双击目录不产生结果");
        assert_eq!(picker.current_dir(), sub.as_path());
        assert_eq!(picker.entries().len(), 1);
        assert_eq!(names(&picker), vec!["inside.mkv".to_owned()]);

        picker.go_up();
        assert_eq!(picker.current_dir(), tree.root.as_path());
        assert!(picker.current_dir().is_absolute());

        // 相对路径应拼在当前目录之后，而不是丢掉原来的根。
        assert!(picker.navigate_to("sub"));
        assert_eq!(picker.current_dir(), sub.as_path());
        picker.go_up();
        assert_eq!(picker.current_dir(), tree.root.as_path());
    }

    #[test]
    fn file_mode_multi_select_accumulates_and_toggles() {
        let tree = TempTree::new("select-files");
        tree.file("a.mkv", b"1");
        tree.file("b.mp4", b"2");
        tree.file("c.srt", b"3");
        let mut picker = new_picker(FilePickerMode::OpenFiles, &tree);

        let a = index_of(&picker, "a.mkv");
        let b = index_of(&picker, "b.mp4");
        let c = index_of(&picker, "c.srt");

        picker.select(a, SelectModifiers::NONE);
        assert_eq!(picker.selected_count(), 1);
        picker.select(b, SelectModifiers::CTRL);
        assert_eq!(picker.selected_count(), 2);
        assert_eq!(picker.selected_total_size(), 2);
        assert_eq!(
            picker.selected_paths(),
            vec![tree.root.join("a.mkv"), tree.root.join("b.mp4")]
        );

        picker.select(b, SelectModifiers::CTRL);
        assert_eq!(picker.selected_count(), 1);
        assert_eq!(picker.selected_paths(), vec![tree.root.join("a.mkv")]);

        // Shift 连选：以当前锚点为起点扩展区间。
        picker.select(c, SelectModifiers::SHIFT);
        assert_eq!(picker.selected_count(), 3);
        assert_eq!(
            picker.confirm().expect("有选择时应可确认").paths,
            vec![
                tree.root.join("a.mkv"),
                tree.root.join("b.mp4"),
                tree.root.join("c.srt"),
            ]
        );
    }

    #[test]
    fn folder_mode_lists_only_directories_and_confirms_current_dir() {
        let tree = TempTree::new("select-folder");
        let child = tree.dir("child");
        tree.file("movie.mkv", b"1");
        let picker = new_picker(FilePickerMode::OpenFolder, &tree);

        assert!(picker.entries().iter().all(|entry| entry.is_dir));
        assert_eq!(names(&picker), vec!["child".to_owned()]);
        assert!(picker.confirm_enabled());
        let outcome = picker.confirm().expect("文件夹模式应可确认");
        assert_eq!(outcome.mode, FilePickerMode::OpenFolder);
        assert_eq!(outcome.paths, vec![tree.root.clone()]);
        assert_eq!(child, tree.root.join("child"));
    }

    #[test]
    fn confirm_is_disabled_without_file_selection() {
        let tree = TempTree::new("confirm");
        tree.file("a.mkv", b"1");
        let mut picker = new_picker(FilePickerMode::OpenFiles, &tree);
        assert!(!picker.confirm_enabled());
        assert!(picker.confirm().is_none());

        let index = index_of(&picker, "a.mkv");
        picker.select(index, SelectModifiers::NONE);
        assert!(picker.confirm_enabled());
        let outcome = picker.confirm().expect("选择后应可确认");
        assert_eq!(outcome.mode, FilePickerMode::OpenFiles);
        assert_eq!(outcome.paths, vec![tree.root.join("a.mkv")]);

        let folder = new_picker(FilePickerMode::OpenFolder, &tree);
        assert!(
            folder.confirm_enabled(),
            "文件夹模式确认的是当前目录，不受文件选择影响"
        );
    }

    #[test]
    fn invalid_navigation_reports_error_without_losing_place() {
        let tree = TempTree::new("invalid");
        tree.file("keep.mkv", b"1");
        let mut picker = new_picker(FilePickerMode::OpenFiles, &tree);
        let before = picker.current_dir().to_path_buf();
        assert!(picker.error().is_none());

        let missing = tree.root.join("does-not-exist");
        assert!(!picker.navigate_to(&missing));
        assert_eq!(picker.current_dir(), before.as_path());
        assert!(
            picker.error().is_some_and(|error| error.contains("不存在")),
            "应显示不存在的错误：{:?}",
            picker.error()
        );
        assert!(
            picker
                .entries()
                .iter()
                .any(|entry| entry.name == "keep.mkv")
        );

        // 下一次成功跳转应清除错误。
        assert!(picker.navigate_to(&before));
        assert!(picker.error().is_none());
    }

    /// 内置选择器表格中的文件名字 Label 必须 inert：点击文字中心应选中该行，
    /// 不得被默认 selectable Label 截成文本选择手势。
    #[test]
    fn table_label_click_selects_file_row_without_text_interception() {
        fn run(
            ctx: &egui::Context,
            picker: &mut FilePicker,
            theme: &Theme,
            events: Vec<egui::Event>,
        ) -> Vec<(String, egui::Pos2, egui::Vec2)> {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 760.0),
                )),
                events,
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let _ = picker.show(ui.ctx(), theme);
            });
            let mut texts = Vec::new();
            fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2, egui::Vec2)>) {
                match shape {
                    egui::Shape::Text(text) => {
                        out.push((text.galley.text().to_owned(), text.pos, text.galley.size()))
                    }
                    egui::Shape::Vec(shapes) => {
                        for shape in shapes {
                            walk(shape, out);
                        }
                    }
                    _ => {}
                }
            }
            for clipped in &output.shapes {
                walk(&clipped.shape, &mut texts);
            }
            output.textures_delta.clear();
            texts
        }

        let tree = TempTree::new("table-click");
        tree.file("pick_me.mkv", b"12345");
        let mut picker = new_picker(FilePickerMode::OpenFiles, &tree);
        let ctx = egui::Context::default();
        let theme = Theme::dark();
        theme.apply(&ctx, 1.0);
        let mut texts = Vec::new();
        for _ in 0..4 {
            texts = run(&ctx, &mut picker, &theme, Vec::new());
        }
        let (_, origin, size) = texts
            .iter()
            .find(|(text, _, _)| text == "pick_me.mkv")
            .cloned()
            .expect("选择器表格应渲染文件名 Label");
        let pos = origin + size * 0.5;
        let press = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let _ = run(
            &ctx,
            &mut picker,
            &theme,
            vec![egui::Event::PointerMoved(pos), press(true)],
        );
        let _ = run(&ctx, &mut picker, &theme, vec![press(false)]);
        assert_eq!(
            picker.selected_count(),
            1,
            "点击文件名字 Label 中心应选中该行，实际选中：{:?}",
            picker.selected_paths()
        );
        assert_eq!(picker.selected_paths(), vec![tree.root.join("pick_me.mkv")]);
    }

    #[test]
    fn file_picker_table_uses_inset_rounded_highlight_and_first_column_padding() {
        fn contrast_ratio(a: egui::Color32, b: egui::Color32) -> f64 {
            fn luminance(color: egui::Color32) -> f64 {
                fn channel(value: u8) -> f64 {
                    let value = f64::from(value) / 255.0;
                    if value <= 0.040_45 {
                        value / 12.92
                    } else {
                        ((value + 0.055) / 1.055).powf(2.4)
                    }
                }
                0.2126 * channel(color.r())
                    + 0.7152 * channel(color.g())
                    + 0.0722 * channel(color.b())
            }
            let (lighter, darker) = {
                let (a, b) = (luminance(a), luminance(b));
                if a >= b { (a, b) } else { (b, a) }
            };
            (lighter + 0.05) / (darker + 0.05)
        }

        fn collect_shapes(output: &egui::FullOutput) -> Vec<egui::epaint::RectShape> {
            fn walk(shape: &egui::Shape, out: &mut Vec<egui::epaint::RectShape>) {
                match shape {
                    egui::Shape::Rect(rect) => out.push(rect.clone()),
                    egui::Shape::Vec(shapes) => {
                        for shape in shapes {
                            walk(shape, out);
                        }
                    }
                    _ => {}
                }
            }
            let mut out = Vec::new();
            for clipped in &output.shapes {
                walk(&clipped.shape, &mut out);
            }
            out
        }
        fn text_bounds(output: &egui::FullOutput) -> Vec<(String, egui::Pos2, egui::Vec2)> {
            fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2, egui::Vec2)>) {
                match shape {
                    egui::Shape::Text(text) => {
                        out.push((text.galley.text().to_owned(), text.pos, text.galley.size()))
                    }
                    egui::Shape::Vec(shapes) => {
                        for shape in shapes {
                            walk(shape, out);
                        }
                    }
                    _ => {}
                }
            }
            let mut out = Vec::new();
            for clipped in &output.shapes {
                walk(&clipped.shape, &mut out);
            }
            out
        }
        for (tag, theme) in [("dark", Theme::dark()), ("light", Theme::light())] {
            let tree = TempTree::new("table-card");
            tree.file("first.mkv", b"12345");
            tree.file("second.mp4", b"123456");
            tree.file("third.srt", b"1");
            let mut picker = new_picker(FilePickerMode::OpenFiles, &tree);
            picker.select(0, SelectModifiers::NONE);
            let ctx = egui::Context::default();
            let mut applied = theme;
            applied.animations = false;
            applied.apply(&ctx, 1.0);
            let reserve = ctx
                .style_of(if tag == "dark" {
                    egui::Theme::Dark
                } else {
                    egui::Theme::Light
                })
                .spacing
                .scroll
                .allocated_width();
            let mut run = |events: Vec<egui::Event>| {
                let input = egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1000.0, 760.0),
                    )),
                    events,
                    ..egui::RawInput::default()
                };
                let mut output = ctx.run_ui(input, |ui| {
                    let _ = picker.show(ui.ctx(), &theme);
                });
                let shapes = collect_shapes(&output);
                let texts = text_bounds(&output);
                output.textures_delta.clear();
                (shapes, texts)
            };
            for _ in 0..4 {
                let _ = run(Vec::new());
            }
            let (shapes, texts) = run(Vec::new());
            let cards_with = |fill: egui::Color32| {
                shapes
                    .iter()
                    .filter(|shape| {
                        shape.fill == fill
                            && shape.corner_radius
                                == egui::CornerRadius::same(theme.table_row_radius)
                            && shape.rect.width() > 200.0
                    })
                    .map(|shape| shape.rect)
                    .collect::<Vec<_>>()
            };
            let selected_cards = cards_with(theme.list_surface_row_selected);
            assert_eq!(
                selected_cards.len(),
                1,
                "{tag}: 文件选择表选中行应只有一张圆角高亮卡"
            );
            let card = selected_cards[0];
            let dialog_bg = shapes
                .iter()
                .find(|shape| {
                    shape.fill == theme.modal_card
                        && shape.rect.width() > 500.0
                        && shape.rect.height() > 300.0
                })
                .map(|shape| shape.fill)
                .expect("应绘制真实文件对话框背景 Shape");
            let selected_shape = shapes
                .iter()
                .find(|shape| {
                    shape.fill == theme.list_surface_row_selected
                        && shape.corner_radius == egui::CornerRadius::same(theme.table_row_radius)
                        && shape.rect.width() > 200.0
                })
                .expect("应找到文件选择表真实选中卡 Shape");
            assert_ne!(
                selected_shape.fill, dialog_bg,
                "{tag}: 文件选择表选中卡不得与真实对话框背景同色"
            );
            assert!(
                contrast_ratio(selected_shape.fill, dialog_bg) >= 1.30,
                "{tag}: 文件选择表选中卡/对话框背景对比不足：{:.3}",
                contrast_ratio(selected_shape.fill, dialog_bg)
            );
            assert!(
                contrast_ratio(theme.table_row_text, selected_shape.fill) >= 4.5,
                "{tag}: 文件选择表选中卡正文对比度低于 AA 4.5"
            );
            let (_, first_origin, first_size) = texts
                .iter()
                .find(|(text, _, _)| text == "first.mkv")
                .cloned()
                .expect("应渲染首行文件名");
            let _ = first_size;
            assert!(
                first_origin.x - card.left() >= 6.0,
                "{tag}: 文件名应位于高亮卡左侧内边距内：text_left={} card={card:?}",
                first_origin.x
            );
            assert!(
                card.width() < 720.0 - 2.0 && card.width() > 500.0,
                "{tag}: 高亮卡不应铺满整张表宽：card={card:?}"
            );
            let table_left = card.left() - reserve;
            let table_right = table_left + 720.0;
            assert!(
                card.left() - table_left >= reserve - 0.75
                    && table_right - card.right() >= reserve - 0.75,
                "{tag}: 高亮卡左右应按滚动槽 gutter 内缩：card={card:?} table=[{table_left},{table_right}]"
            );
            let (_, second_origin, second_size) = texts
                .iter()
                .find(|(text, _, _)| text == "second.mp4")
                .cloned()
                .expect("应渲染第二行文件名");
            let hover_pos = second_origin + second_size * 0.5;
            let _ = run(vec![egui::Event::PointerMoved(hover_pos)]);
            let (shapes, _) = run(Vec::new());
            let hover_cards = shapes
                .iter()
                .filter(|shape| {
                    shape.fill == theme.list_surface_row_hover
                        && shape.corner_radius == egui::CornerRadius::same(theme.table_row_radius)
                        && shape.rect.width() > 200.0
                })
                .map(|shape| shape.rect)
                .collect::<Vec<_>>();
            assert_eq!(
                hover_cards.len(),
                1,
                "{tag}: 文件选择表未选中悬停行应有一张圆角卡"
            );
            assert!(
                contrast_ratio(theme.list_surface_row_hover, dialog_bg) >= 1.10
                    && contrast_ratio(
                        theme.list_surface_row_selected,
                        theme.list_surface_row_hover
                    ) >= 1.19,
                "{tag}: 文件选择表悬停/选中/背景对比不足"
            );
            assert!(
                hover_cards[0].left() - table_left >= reserve - 0.75
                    && table_right - hover_cards[0].right() >= reserve - 0.75,
                "{tag}: 悬停卡应与选中卡同样内缩：card={:?}",
                hover_cards[0]
            );
        }
    }

    #[test]
    fn file_picker_blank_body_click_clears_selection_only_inside_table_body() {
        fn text_bounds(output: &egui::FullOutput) -> Vec<(String, egui::Pos2, egui::Vec2)> {
            fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Pos2, egui::Vec2)>) {
                match shape {
                    egui::Shape::Text(text) => {
                        out.push((text.galley.text().to_owned(), text.pos, text.galley.size()))
                    }
                    egui::Shape::Vec(shapes) => {
                        for shape in shapes {
                            walk(shape, out);
                        }
                    }
                    _ => {}
                }
            }
            let mut out = Vec::new();
            for clipped in &output.shapes {
                walk(&clipped.shape, &mut out);
            }
            out
        }
        fn rect_shapes(output: &egui::FullOutput) -> Vec<egui::epaint::RectShape> {
            fn walk(shape: &egui::Shape, out: &mut Vec<egui::epaint::RectShape>) {
                match shape {
                    egui::Shape::Rect(rect) => out.push(rect.clone()),
                    egui::Shape::Vec(shapes) => {
                        for shape in shapes {
                            walk(shape, out);
                        }
                    }
                    _ => {}
                }
            }
            let mut out = Vec::new();
            for clipped in &output.shapes {
                walk(&clipped.shape, &mut out);
            }
            out
        }

        let tree = TempTree::new("table-blank-click");
        tree.file("first.mkv", b"12345");
        tree.file("second.mp4", b"123456");
        let mut picker = new_picker(FilePickerMode::OpenFiles, &tree);
        let ctx = egui::Context::default();
        let mut theme = Theme::dark();
        theme.animations = false;
        theme.apply(&ctx, 1.0);
        let reserve = ctx
            .style_of(egui::Theme::Dark)
            .spacing
            .scroll
            .allocated_width();
        let run = |picker: &mut FilePicker, events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 760.0),
                )),
                events,
                ..egui::RawInput::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let _ = picker.show(ui.ctx(), &theme);
            });
            let shapes = rect_shapes(&output);
            let texts = text_bounds(&output);
            output.textures_delta.clear();
            (shapes, texts)
        };
        let press = |pos: egui::Pos2, pressed: bool| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let click = |picker: &mut FilePicker, pos: egui::Pos2| {
            let _ = run(picker, vec![egui::Event::PointerMoved(pos)]);
            let _ = run(picker, vec![press(pos, true)]);
            let _ = run(picker, vec![press(pos, false)]);
        };
        for _ in 0..4 {
            let _ = run(&mut picker, Vec::new());
        }
        picker.select(0, SelectModifiers::NONE);
        let (shapes, texts) = run(&mut picker, Vec::new());
        let selected_card = shapes
            .iter()
            .find(|shape| {
                shape.fill == theme.list_surface_row_selected
                    && shape.corner_radius == egui::CornerRadius::same(theme.table_row_radius)
                    && shape.rect.width() > 200.0
            })
            .map(|shape| shape.rect)
            .expect("应找到首行选中卡以推算真实行项目带");
        let (first_origin, _) = texts
            .iter()
            .find(|(text, _, _)| text == "first.mkv")
            .map(|(_, origin, size)| (*origin, *size))
            .expect("应渲染首行文件名");
        let row_step = theme.row_height + 6.0;
        let blank = egui::pos2(
            selected_card.center().x,
            selected_card.bottom() + row_step + 24.0,
        );
        let header = egui::pos2(
            first_origin.x + 40.0,
            selected_card.top() - theme.table_header_height * 0.5,
        );
        let table_left = selected_card.left() - reserve;
        let scrollbar = egui::pos2(selected_card.right() + reserve * 0.5, blank.y);

        // 1) 先有选中 → 空白点击 → 清空。
        picker.select(0, SelectModifiers::NONE);
        click(&mut picker, blank);
        assert_eq!(
            picker.selected_count(),
            0,
            "点击文件选择表项目区空白应清空选中"
        );

        // 1b) 高亮卡左缘与表格左缘之间的窄侧条：属于表体空白，左键单击清选。
        picker.select(0, SelectModifiers::NONE);
        // 选中后详情区尺寸变化会让居中窗口重新定位；先等布局稳定再取当前高亮卡。
        let _ = run(&mut picker, Vec::new());
        let (shapes, _) = run(&mut picker, Vec::new());
        let gutter_card = shapes
            .iter()
            .find(|shape| {
                shape.fill == theme.list_surface_row_selected
                    && shape.corner_radius == egui::CornerRadius::same(theme.table_row_radius)
                    && shape.rect.width() > 200.0
                    && shape.rect.height() > 20.0
            })
            .map(|shape| shape.rect)
            .expect("应找到当前选中行高亮卡以推算左侧窄条");
        let left_gutter = egui::pos2(gutter_card.left() - reserve * 0.5, gutter_card.center().y);
        assert!(
            left_gutter.x > table_left && left_gutter.x < gutter_card.left(),
            "对照点应落在表格左缘与高亮卡左缘之间：gutter={left_gutter:?} table_left={table_left} card={gutter_card:?}"
        );
        click(&mut picker, left_gutter);
        assert_eq!(
            picker.selected_count(),
            0,
            "点击文件选择表高亮卡与表格左缘之间的侧边空白应清空选中"
        );

        // 2) 表头点击：不清选。
        picker.select(0, SelectModifiers::NONE);
        click(&mut picker, header);
        assert_eq!(picker.selected_count(), 1, "点击文件表表头不得清选");

        // 3) 滚动槽保留区点击：不清选。
        picker.select(0, SelectModifiers::NONE);
        click(&mut picker, scrollbar);
        assert_eq!(picker.selected_count(), 1, "点击文件表滚动槽不得清选");
        // 滚动槽点击可能改变滚动偏移；重读当前真实选中卡位置后再做行点击。
        let (shapes, _) = run(&mut picker, Vec::new());
        let refreshed_card = shapes
            .iter()
            .find(|shape| {
                shape.fill == theme.list_surface_row_selected
                    && shape.corner_radius == egui::CornerRadius::same(theme.table_row_radius)
                    && shape.rect.width() > 200.0
            })
            .map(|shape| shape.rect)
            .expect("重读当前选中卡");
        let current_second_center = refreshed_card.center() + egui::vec2(0.0, row_step);

        // 4) 表格左侧外区域点击：不清选。
        picker.select(0, SelectModifiers::NONE);
        click(&mut picker, egui::pos2(table_left - 8.0, blank.y));
        assert_eq!(picker.selected_count(), 1, "点击文件表之外不得清选");

        // 5) 行点击仍选中该行。
        picker.select(0, SelectModifiers::NONE);
        click(&mut picker, current_second_center);
        assert_eq!(
            picker.selected_paths(),
            vec![tree.root.join("second.mp4")],
            "点击文件行应仍选中该行"
        );

        // 6) 空白拖动不触发清选。
        picker.select(0, SelectModifiers::NONE);
        let _ = run(&mut picker, vec![egui::Event::PointerMoved(blank)]);
        let _ = run(&mut picker, vec![press(blank, true)]);
        let _ = run(
            &mut picker,
            vec![egui::Event::PointerMoved(blank + egui::vec2(36.0, 0.0))],
        );
        let _ = run(
            &mut picker,
            vec![press(blank + egui::vec2(36.0, 0.0), false)],
        );
        assert_eq!(
            picker.selected_count(),
            1,
            "在文件表空白处拖动不得当作点击清选"
        );
    }
}
