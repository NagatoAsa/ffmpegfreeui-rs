//! ffmpeg / ffprobe / ffplay 定位、版本与能力探测。
//!
//! 定位优先级：
//! 1. 设置里的显式路径；
//! 2. 程序目录手动放置：`exe_dir/ffmpeg/ffmpeg[.exe]`、`exe_dir/ffmpeg[.exe]`；
//! 3. `PATH`；
//! 4. 常见系统路径 `/usr/bin`、`/usr/local/bin`、`/snap/bin`。
//!
//! `ffprobe` / `ffplay` 先取 ffmpeg 同目录，再走与 ffmpeg 相同的优先级。
//! 能力探测运行 `-version` / `-encoders` / `-filters` / `-hwaccels` / `-formats`，
//! 版本 < 8 标记为 legacy 并给出中文升级提示；结果可经 [`CapabilitiesCache`]
//! 按「路径 + mtime + 大小」缓存到 `data_dir/cache`。

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Stdio;

use serde::{Deserialize, Serialize};

pub use ffmpegfreeui_rs_core::settings::PathSettings;

/// 常见系统安装路径（优先级最低；避免误用发行版自带低版本 ffmpeg 时也在这一档）。
pub const COMMON_FFMPEG_DIRS: &[&str] = &["/usr/bin", "/usr/local/bin", "/snap/bin"];

/// 支持的最低 ffmpeg 大版本；低于它标记 legacy 并提示升级（Spec：9.x 优先、8.x 必须可用）。
pub const MIN_SUPPORTED_MAJOR: u32 = 8;

/// 缓存文件格式版本；结构变化时自增使旧缓存失效。
const CAPABILITIES_CACHE_FORMAT: u32 = 1;

// ---------------------------------------------------------------------------
// 路径
// ---------------------------------------------------------------------------

/// 解析完成的三个可执行文件路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegPaths {
    /// ffmpeg 可执行文件。
    pub ffmpeg: PathBuf,
    /// ffprobe 可执行文件。
    pub ffprobe: PathBuf,
    /// ffplay 可执行文件（可选；没有也能正常使用，仅调试播放器不可用）。
    pub ffplay: Option<PathBuf>,
}

impl FfmpegPaths {
    /// 供 UI/日志显示的 ffmpeg 路径文本。
    pub fn ffmpeg_display(&self) -> String {
        self.ffmpeg.to_string_lossy().into_owned()
    }

    /// 供 UI/日志显示的 ffprobe 路径文本。
    pub fn ffprobe_display(&self) -> String {
        self.ffprobe.to_string_lossy().into_owned()
    }
}

/// 定位与探测过程中的错误（消息为简体中文、包含可操作提示）。
#[derive(Debug, thiserror::Error)]
pub enum FfmpegError {
    /// 四个优先级全部落空。
    #[error(
        "未找到 ffmpeg 可执行文件。请安装 ffmpeg，或在「设置 → 路径」中指定 ffmpeg 路径，\
         或把 ffmpeg 放到程序目录（可用 ffmpeg/ 子目录）。已检查：设置路径、程序目录、PATH、/usr/bin 等常见路径"
    )]
    NotFound,
    /// 显式配置或候选文件不可执行。
    #[error("ffmpeg/ffprobe 路径不可执行：{path}。请确认文件存在且具有执行权限")]
    NotExecutable {
        /// 出问题的路径。
        path: PathBuf,
    },
    /// ffmpeg 找到了但 ffprobe 没找到。
    #[error(
        "未找到 ffprobe（ffmpeg 位于 {ffmpeg}）。请把 ffprobe 与 ffmpeg 放在同一目录，\
         或加入 PATH / 系统路径"
    )]
    FfprobeNotFound {
        /// 已找到的 ffmpeg 路径。
        ffmpeg: PathBuf,
    },
    /// 启动 ffmpeg 失败（例如动态库缺失、权限异常）。
    #[error("无法启动 ffmpeg（{path}）：{source}")]
    Spawn {
        /// 可执行文件路径。
        path: PathBuf,
        /// 底层 IO 错误。
        #[source]
        source: std::io::Error,
    },
    /// ffmpeg 子命令退出码非 0。
    #[error("ffmpeg 命令执行失败（{command}，状态：{status}）：{stderr}")]
    CommandFailed {
        /// 出错的命令标签（如 `ffmpeg -encoders`）。
        command: &'static str,
        /// 退出状态文本。
        status: String,
        /// stderr 的最后一行（便于定位原因）。
        stderr: String,
    },
    /// `-version` 输出里没有可解析的版本号（例如 git 构建 `-g...`）。
    #[error("无法解析 ffmpeg 版本号；`-version` 首行：{first_line}。请使用官方发行版 8.x/9.x")]
    VersionUnparsable {
        /// `-version` 输出的首行。
        first_line: String,
    },
    /// 能力缓存读写失败。
    #[error("ffmpeg 能力缓存读写失败（{path}）：{reason}")]
    Cache {
        /// 缓存文件路径。
        path: PathBuf,
        /// 底层 IO / JSON 错误描述。
        reason: String,
    },
}

// ---------------------------------------------------------------------------
// 定位
// ---------------------------------------------------------------------------

/// 按优先级解析 ffmpeg / ffprobe / ffplay。
///
/// `settings` 来自设置页（可为默认空值）；`exe_dir` 是程序自身所在目录
/// （用于"用户手动放置 ffmpeg"的便携用法）。
pub fn resolve(settings: &PathSettings, exe_dir: &Path) -> Result<FfmpegPaths, FfmpegError> {
    let search = SearchDirs::from_env();
    resolve_with_search(settings, exe_dir, &search)
}

/// 可测试的搜索目录集合（PATH 与常见路径可注入）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SearchDirs {
    path_dirs: Vec<PathBuf>,
    common_dirs: Vec<PathBuf>,
}

impl SearchDirs {
    fn from_env() -> Self {
        let path_dirs = std::env::var_os("PATH")
            .map(|value| std::env::split_paths(&value).collect())
            .unwrap_or_default();
        let common_dirs = COMMON_FFMPEG_DIRS.iter().map(PathBuf::from).collect();
        Self {
            path_dirs,
            common_dirs,
        }
    }
}

fn resolve_with_search(
    settings: &PathSettings,
    exe_dir: &Path,
    search: &SearchDirs,
) -> Result<FfmpegPaths, FfmpegError> {
    // 1) ffmpeg：显式设置 > 程序目录 > PATH > 常见路径。
    let ffmpeg = resolve_main_executable(settings, exe_dir, search)?;

    // 2) ffprobe：显式设置 > ffmpeg 同目录 > 程序目录 > PATH > 常见路径（必需）。
    let ffprobe =
        resolve_companion_executable(settings.ffprobe.trim(), &ffmpeg, "ffprobe", exe_dir, search)?
            .ok_or_else(|| FfmpegError::FfprobeNotFound {
                ffmpeg: ffmpeg.clone(),
            })?;

    // 3) ffplay：可选，找不到是正常情况（仅影响调试播放器）。
    let ffplay =
        resolve_companion_executable(settings.ffplay.trim(), &ffmpeg, "ffplay", exe_dir, search)?;

    Ok(FfmpegPaths {
        ffmpeg,
        ffprobe,
        ffplay,
    })
}

/// 解析 ffmpeg：显式设置优先（无效即报错），否则按「程序目录 → PATH → 常见路径」搜索。
fn resolve_main_executable(
    settings: &PathSettings,
    exe_dir: &Path,
    search: &SearchDirs,
) -> Result<PathBuf, FfmpegError> {
    if let Some(path) = explicit_executable(settings.ffmpeg.trim())? {
        return Ok(path);
    }
    search_candidates(exe_dir, "ffmpeg", search).ok_or(FfmpegError::NotFound)
}

/// 解析 ffprobe/ffplay：显式设置 > ffmpeg 同目录 > 同优先级搜索链。
fn resolve_companion_executable(
    explicit: &str,
    ffmpeg: &Path,
    name: &str,
    exe_dir: &Path,
    search: &SearchDirs,
) -> Result<Option<PathBuf>, FfmpegError> {
    if let Some(path) = explicit_executable(explicit)? {
        return Ok(Some(path));
    }
    if let Some(path) = companion_candidates(ffmpeg, name)
        .into_iter()
        .find(|path| is_executable_file(path))
    {
        return Ok(Some(path));
    }
    Ok(search_candidates(exe_dir, name, search))
}

/// 显式设置路径：非空时必须是可执行文件，否则报错（不回退，避免用户误以为设置生效）。
fn explicit_executable(explicit: &str) -> Result<Option<PathBuf>, FfmpegError> {
    if explicit.is_empty() {
        return Ok(None);
    }
    let path = PathBuf::from(explicit);
    if is_executable_file(&path) {
        Ok(Some(path))
    } else {
        Err(FfmpegError::NotExecutable { path })
    }
}

/// 程序目录 → PATH → 常见路径。
fn search_candidates(exe_dir: &Path, name: &str, search: &SearchDirs) -> Option<PathBuf> {
    let mut candidates = program_dir_candidates(exe_dir, name);
    for dir in search.path_dirs.iter().chain(search.common_dirs.iter()) {
        candidates.push(dir.join(name));
        candidates.push(dir.join(format!("{name}.exe")));
    }
    candidates.into_iter().find(|path| is_executable_file(path))
}

/// 程序目录候选：`exe_dir/ffmpeg/<name>[.exe]` 优先，其次 `exe_dir/<name>[.exe]`。
fn program_dir_candidates(exe_dir: &Path, name: &str) -> Vec<PathBuf> {
    let subdir = exe_dir.join("ffmpeg");
    let mut candidates = Vec::with_capacity(4);
    candidates.push(subdir.join(name));
    candidates.push(subdir.join(format!("{name}.exe")));
    candidates.push(exe_dir.join(name));
    candidates.push(exe_dir.join(format!("{name}.exe")));
    candidates
}

/// ffmpeg 同目录下的同名候选（优先无后缀，兼容 Windows 的 .exe）。
fn companion_candidates(ffmpeg: &Path, name: &str) -> Vec<PathBuf> {
    let mut candidates = Vec::with_capacity(2);
    if let Some(dir) = ffmpeg.parent() {
        candidates.push(dir.join(name));
        candidates.push(dir.join(format!("{name}.exe")));
    }
    candidates
}

#[cfg(unix)]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    match std::fs::metadata(path) {
        Ok(metadata) => metadata.is_file() && metadata.permissions().mode() & 0o111 != 0,
        Err(_) => false,
    }
}

#[cfg(not(unix))]
fn is_executable_file(path: &Path) -> bool {
    path.is_file()
}

// ---------------------------------------------------------------------------
// 版本
// ---------------------------------------------------------------------------

/// ffmpeg 版本号（major.minor.patch），也兼容 git/nightly 构建（如 `-g17a4a474f4`）。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FfmpegVersion {
    /// 大版本（如 8；git 构建为 0）。
    pub major: u32,
    /// 小版本（如 1）。
    pub minor: u32,
    /// 补丁号（如 3）。
    pub patch: u32,
    /// git/nightly 构建的原始版本标记（如 `-g17a4a474f4-20261030`）；正式版为 `None`。
    #[serde(default)]
    pub git: Option<String>,
}

impl FfmpegVersion {
    /// 构造正式版本号。
    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
            git: None,
        }
    }

    /// 构造 git/nightly 版本（保留原始标记用于展示与排序）。
    pub fn nightly(raw: impl Into<String>) -> Self {
        Self {
            major: 0,
            minor: 0,
            patch: 0,
            git: Some(raw.into()),
        }
    }

    /// 是否为 git/nightly 构建。
    #[must_use]
    pub fn is_nightly(&self) -> bool {
        self.git.is_some()
    }

    /// 从 `ffmpeg -version` 输出（或其中一行）解析版本号。
    ///
    /// 兼容 `ffmpeg version 8.1.3 Copyright ...`、`ffmpeg version n7.1 ...`、
    /// `ffmpeg version 6.0.1-1.fc38 ...`；git 构建 `-g...` 无版本号返回 `None`。
    pub fn parse(output: &str) -> Option<Self> {
        let marker = "ffmpeg version";
        let line = output.lines().find(|line| line.contains(marker))?;
        let start = line.find(marker)? + marker.len();
        let token = line[start..].split_whitespace().next()?;
        // git/nightly 构建：`-g17a4a474f4-20261030` / `git-...` / `n-...`。
        let looks_like_git = token.starts_with("N-")
            || token.starts_with("n-")
            || token.starts_with("git-")
            || token.starts_with("GIT-");
        if looks_like_git {
            return Some(Self::nightly(token));
        }
        let token = token
            .strip_prefix('n')
            .or_else(|| token.strip_prefix('N'))
            .unwrap_or(token);
        // 只取开头的 `<数字>.<数字>...`，忽略 `-1.fc38`、`-git` 等后缀。
        let numeric: String = token
            .chars()
            .take_while(|ch| ch.is_ascii_digit() || *ch == '.')
            .collect();
        let numeric = numeric.trim_end_matches('.');
        if numeric.is_empty() {
            return None;
        }
        let mut parts = numeric.split('.');
        let major = parts.next()?.parse::<u32>().ok()?;
        let minor = parts
            .next()
            .map_or(Some(0), |part| part.parse::<u32>().ok())?;
        let patch = parts
            .next()
            .map_or(Some(0), |part| part.parse::<u32>().ok())?;
        Some(Self {
            major,
            minor,
            patch,
            git: None,
        })
    }

    /// 是否低于支持的大版本（< 8 标记 legacy，UI 应给出升级提示）。
    pub fn is_legacy(&self) -> bool {
        !self.is_nightly() && self.major < MIN_SUPPORTED_MAJOR
    }
}

impl std::fmt::Display for FfmpegVersion {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(git) = &self.git {
            return write!(formatter, "{git}");
        }
        write!(formatter, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

impl PartialOrd for FfmpegVersion {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for FfmpegVersion {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // nightly/git 构建视为比任何正式版更新（同类型时按原始标记比较）。
        match (self.is_nightly(), other.is_nightly()) {
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            (true, true) => self.git.cmp(&other.git),
            (false, false) => {
                (self.major, self.minor, self.patch).cmp(&(other.major, other.minor, other.patch))
            }
        }
    }
}

// ---------------------------------------------------------------------------
// VMAF 模型探测
// ---------------------------------------------------------------------------

/// 同目录 VMAF 模型扫描文件的大小上限（3FUI：`256L * 1024L * 1024L`）。
const VMAF_SCAN_MAX_FILE_SIZE: u64 = 256 * 1024 * 1024;

/// Scoop `.shim` 元数据文件大小上限（正常仅数十字节；避免误读异常大文件）。
const SCOOP_SHIM_METADATA_MAX_SIZE: u64 = 64 * 1024;

/// 解析 Scoop `.shim` 元数据中的 `path = "..."`（键大小写不敏感，忽略 BOM/空行/其它键）。
///
/// 允许双引号包裹或裸路径、首尾空白、相对路径原文；未闭合引号、空路径及嵌入引号等坏行
/// 返回 `None`，由调用方继续尝试下一个元数据候选。路径存在性与可执行性由调用方验证。
fn parse_scoop_shim_path(contents: &str) -> Option<String> {
    for raw_line in contents.lines() {
        let line = raw_line.trim_start_matches('\u{feff}').trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        if !key.trim().eq_ignore_ascii_case("path") {
            continue;
        }
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        let raw = if let Some(rest) = value.strip_prefix('"') {
            let Some(inner) = rest.strip_suffix('"') else {
                continue;
            };
            if inner.contains('"') {
                continue;
            }
            inner
        } else {
            if value.ends_with('"') {
                continue;
            }
            value
        };
        let raw = raw.trim();
        if !raw.is_empty() {
            return Some(raw.to_owned());
        }
    }
    None
}

/// 文件物理身份键：优先 canonicalize（解析 symlink/junction/reparse），Windows 忽略大小写。
fn file_identity_key(path: &Path) -> String {
    let resolved = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let text = resolved.to_string_lossy().into_owned();
    if cfg!(windows) {
        text.to_ascii_lowercase()
    } else {
        text
    }
}

/// launcher 同目录下可能的 Scoop 元数据文件：`<stem>.shim`（如 `ffmpeg.shim`）与
/// `<完整文件名>.shim`（如 `ffmpeg.exe.shim`），文件名比较忽略 ASCII 大小写。
fn scoop_shim_metadata_candidates(ffmpeg: &Path) -> Vec<PathBuf> {
    let Some(dir) = ffmpeg.parent() else {
        return Vec::new();
    };
    let Some(file_name) = ffmpeg.file_name().and_then(|name| name.to_str()) else {
        return Vec::new();
    };
    let stem = ffmpeg
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or(file_name);
    let stem_shim = format!("{stem}.shim");
    let full_shim = format!("{file_name}.shim");
    let mut wanted = vec![stem_shim];
    if !full_shim.eq_ignore_ascii_case(&wanted[0]) {
        wanted.push(full_shim);
    }
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return wanted
            .into_iter()
            .map(|name| dir.join(name))
            .filter(|path| path.is_file())
            .collect();
    };
    let entries: Vec<PathBuf> = read_dir.flatten().map(|entry| entry.path()).collect();
    let mut candidates = Vec::new();
    for wanted_name in wanted {
        let found = entries.iter().find(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.eq_ignore_ascii_case(&wanted_name))
        });
        if let Some(path) = found
            && path.is_file()
        {
            candidates.push(path.clone());
        }
    }
    candidates
}

/// 从 launcher 同目录的 Scoop `.shim` 解析实际可执行目标（仅用于运行库扫描）。
///
/// 相对 `path` 以 `.shim` 所在目录为基准；目标须存在且为可执行文件，随后 canonicalize
/// 跟随 symlink/junction/reparse。任一坏元数据/缺失目标都会继续尝试下一候选。
fn resolve_scoop_shim_target(ffmpeg: &Path) -> Option<PathBuf> {
    for metadata_path in scoop_shim_metadata_candidates(ffmpeg) {
        let Ok(metadata) = std::fs::metadata(&metadata_path) else {
            continue;
        };
        if !metadata.is_file()
            || metadata.len() == 0
            || metadata.len() > SCOOP_SHIM_METADATA_MAX_SIZE
        {
            continue;
        }
        let Ok(contents) = std::fs::read_to_string(&metadata_path) else {
            continue;
        };
        let Some(raw) = parse_scoop_shim_path(&contents) else {
            continue;
        };
        let candidate = PathBuf::from(raw);
        let candidate = if candidate.is_absolute() {
            candidate
        } else {
            let Some(parent) = metadata_path.parent() else {
                continue;
            };
            parent.join(candidate)
        };
        if !is_executable_file(&candidate) {
            continue;
        }
        let Ok(canonical) = std::fs::canonicalize(&candidate) else {
            continue;
        };
        if is_executable_file(&canonical) {
            return Some(canonical);
        }
    }
    None
}

/// 运行库扫描可跟随的实际可执行目标：原路径 canonicalize（symlink/junction/reparse）
/// 与 Scoop `.shim` 指向目标。结果去重，且绝不替换调用方实际启动/显示的 ffmpeg 路径。
fn resolved_vmaf_targets(ffmpeg: &Path) -> Vec<PathBuf> {
    let mut targets = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |path: PathBuf| {
        if !is_executable_file(&path) {
            return;
        }
        let canonical = std::fs::canonicalize(&path).unwrap_or(path);
        if is_executable_file(&canonical) && seen.insert(file_identity_key(&canonical)) {
            targets.push(canonical);
        }
    };
    if let Ok(canonical) = std::fs::canonicalize(ffmpeg) {
        push(canonical);
    }
    if let Some(shim_target) = resolve_scoop_shim_target(ffmpeg) {
        push(shim_target);
    }
    targets
}

/// 3FUI 仅跳过空文件与超过 256 MiB 的文件（恰好 256 MiB 仍扫描）。
fn vmaf_scan_file_size_allowed(len: u64) -> bool {
    len > 0 && len <= VMAF_SCAN_MAX_FILE_SIZE
}

/// 运行库文件名是否参与 VMAF 模型/zimg 字符串扫描。
///
/// - Windows 与 3FUI `从FFmpeg运行库提取Vmaf模型列表` 一致，大小写不敏感地匹配
///   `avfilter*.dll`、`libavfilter*.dll`、`libvmaf*.dll`（模型表常静态链入
///   不带 `lib` 前缀的 `avfilter-10.dll` / `avfilter-11.dll`）。
/// - 非 Windows 保留原有 `libavfilter*` / `libvmaf*` 动态库规则（`.so*` / `.dylib`，
///   以及原先也接受的 `.dll`）。
fn is_vmaf_library_name(name: &str, windows: bool) -> bool {
    let lower = name.to_ascii_lowercase();
    if windows {
        lower.ends_with(".dll")
            && (lower.starts_with("avfilter")
                || lower.starts_with("libavfilter")
                || lower.starts_with("libvmaf"))
    } else {
        (lower.starts_with("libavfilter") || lower.starts_with("libvmaf"))
            && (lower.contains(".so") || lower.ends_with(".dll") || lower.ends_with(".dylib"))
    }
}

/// 实际扫描候选文件名：Windows 的 `.dll` 规则在所有宿主始终生效（与 3FUI 运行库命名兼容，
/// 也避免复制到非 Windows 环境的 Windows 运行库或跨平台测试夹具被漏扫）；非 Windows 额外
/// 保留 `libavfilter*` / `libvmaf*` 的 `.so*` / `.dylib` / `.dll` 规则。
fn is_vmaf_scan_library_name_for(name: &str, windows: bool) -> bool {
    is_vmaf_library_name(name, true) || (!windows && is_vmaf_library_name(name, false))
}

fn is_vmaf_scan_library_name(name: &str) -> bool {
    is_vmaf_scan_library_name_for(name, cfg!(windows))
}

/// 收集待扫描文件：原始 ffmpeg 本体 + 其同目录匹配运行库，加上实际目标（canonicalize 后的
/// symlink/reparse 或 Scoop `.shim` 指向目标）本体 + 目标同目录匹配运行库。
///
/// ffmpeg 路径不存在/不是文件时与 3FUI 一致直接返回空；目录读取失败仍保留 ffmpeg 本体。
/// 按物理文件身份去重（不同目录下的同名库/同名 ffmpeg 均保留），不扫描无关目录。
/// 大小、可读性与文件类型由具体扫描函数逐文件检查并跳过不合格项。
fn vmaf_library_files(ffmpeg: &Path) -> Vec<PathBuf> {
    if !ffmpeg.is_file() {
        return Vec::new();
    }
    let mut roots = vec![ffmpeg.to_path_buf()];
    roots.extend(resolved_vmaf_targets(ffmpeg));
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    for root in roots {
        if root.is_file() && seen.insert(file_identity_key(&root)) {
            files.push(root.clone());
        }
        let Some(dir) = root.parent() else {
            continue;
        };
        let Ok(entries) = std::fs::read_dir(dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            if !is_vmaf_scan_library_name(name) || !path.is_file() {
                continue;
            }
            if seen.insert(file_identity_key(&path)) {
                files.push(path);
            }
        }
    }
    files
}

/// 从 ffmpeg 可执行文件及其同目录的滤镜/VMAF 运行库中提取内置 VMAF 模型名。
///
/// 与 3FUI `从FFmpeg运行库提取Vmaf模型列表` 对齐：`ffmpeg -h filter=libvmaf` 只给出
/// 默认模型，模型列表需要扫描二进制中的模型字符串。Windows 共享构建把滤镜与模型表放在
/// `avfilter*.dll` / `libavfilter*.dll` / `libvmaf*.dll`；非 Windows 扫描
/// `libavfilter*.so*`、`libvmaf*.so*` 等动态库。文件发现见 [`vmaf_library_files`]。
///
/// 识别规则（与 3FUI 正则等价，纯字节扫描避免额外依赖）：
/// - 前缀 `vmaf_` 或 `hdr_vmaf_`（大小写不敏感，前面不能是字母/数字/下划线）；
/// - 前缀后到版本段之间仅允许 ASCII 字母/数字/下划线；
/// - 包含 `vX.Y.Z` 版本段（因此 `vmaf_neg`、`vmaf_saliency_map` 等不会误入）；
/// - 版本段后允许粘连字母数字（如 `v0.6.1neg`）及若干 `_xxx` 组后缀。
///
/// 结果忽略大小写去重、按名称升序；文件不存在/不可读/为空/超过 256MB 时跳过。
pub fn vmaf_model_names(ffmpeg: &Path) -> Vec<String> {
    let mut models: Vec<String> = Vec::new();
    for path in vmaf_library_files(ffmpeg) {
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() || !vmaf_scan_file_size_allowed(meta.len()) {
            continue;
        }
        let Ok(bytes) = std::fs::read(&path) else {
            continue;
        };
        for model in scan_model_names(&bytes) {
            if !models
                .iter()
                .any(|existing| existing.eq_ignore_ascii_case(&model))
            {
                models.push(model);
            }
        }
    }
    // 与 .NET `StringComparer.OrdinalIgnoreCase` 对 ASCII 名称的排序一致（大写序数，
    // 因此字母排在下划线之前；小写序数会得到相反顺序）。
    models.sort_by_key(|name| name.to_ascii_uppercase());
    models
}

/// 当前 ffmpeg 的 libvmaf 是否可能支持 HDR 模型（需要 zimg 做 PQ/HLG 转换）。
///
/// 有些构建把 HDR 模型名编进了二进制，但 libvmaf 未启用 zimg，运行时 HDR 模型会
/// 报 `libvmaf was built without zimg support`。这里与模型名扫描共用
/// [`vmaf_library_files`]（Windows 同样包含 `avfilter*.dll`），避免滤镜 DLL 内的错误
/// 字符串被漏扫而误判 HDR 可用。
#[must_use]
pub fn vmaf_hdr_models_supported(ffmpeg: &Path) -> bool {
    let needle = b"libvmaf was built without zimg support";
    for path in vmaf_library_files(ffmpeg) {
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if !metadata.is_file() || !vmaf_scan_file_size_allowed(metadata.len()) {
            continue;
        }
        if let Ok(bytes) = std::fs::read(&path)
            && bytes.windows(needle.len()).any(|window| window == needle)
        {
            return false;
        }
    }
    true
}

fn ascii_word(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_'
}

fn starts_with_ignore_ascii_case(bytes: &[u8], needle: &[u8]) -> bool {
    bytes
        .get(..needle.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(needle))
}

/// 从 `v` 开始匹配 `v\d+\.\d+\.\d+[A-Za-z0-9]*(?:_[A-Za-z0-9]+)*`，返回匹配终点。
fn vmaf_value_end_from_version(bytes: &[u8], start: usize) -> Option<usize> {
    if start >= bytes.len() || !(bytes[start] == b'v' || bytes[start] == b'V') {
        return None;
    }
    let mut cursor = start + 1;
    for component in 0..3 {
        let digits_start = cursor;
        while cursor < bytes.len() && bytes[cursor].is_ascii_digit() {
            cursor += 1;
        }
        if cursor == digits_start {
            return None;
        }
        if component < 2 {
            if cursor >= bytes.len() || bytes[cursor] != b'.' {
                return None;
            }
            cursor += 1;
        }
    }
    // `[A-Za-z0-9]*`（不含下划线）后接零或多个 `_` + 非空字母数字组。
    while cursor < bytes.len() && bytes[cursor].is_ascii_alphanumeric() {
        cursor += 1;
    }
    loop {
        if cursor < bytes.len()
            && bytes[cursor] == b'_'
            && cursor + 1 < bytes.len()
            && bytes[cursor + 1].is_ascii_alphanumeric()
        {
            cursor += 1;
            while cursor < bytes.len() && bytes[cursor].is_ascii_alphanumeric() {
                cursor += 1;
            }
        } else {
            break;
        }
    }
    Some(cursor)
}

/// 在 `start` 处按 3FUI 正则匹配 `(?<![A-Za-z0-9_])(?:hdr_)?vmaf_[A-Za-z0-9_]*v\d+\.\d+\.\d+[A-Za-z0-9]*(?:_[A-Za-z0-9]+)*`。
///
/// 返回完整匹配的终点（含前面的 `hdr_`/`vmaf_`）；不匹配返回 `None`。
fn vmaf_match_end_at(bytes: &[u8], start: usize) -> Option<usize> {
    const HDR_PREFIX: &[u8] = b"hdr_vmaf_";
    const VMAF_PREFIX: &[u8] = b"vmaf_";
    let prefix_len = if starts_with_ignore_ascii_case(&bytes[start..], HDR_PREFIX) {
        HDR_PREFIX.len()
    } else if starts_with_ignore_ascii_case(&bytes[start..], VMAF_PREFIX) {
        VMAF_PREFIX.len()
    } else {
        return None;
    };
    let body_start = start + prefix_len;
    // 正则的 `[A-Za-z0-9_]*` 不能跨过 `.`；版本段的 `v` 必须位于前缀后的首段
    // 字母数字下划线串中。贪婪量词从最右的可行 `v` 开始（失败时向左回溯）。
    let mut run_end = body_start;
    while run_end < bytes.len() && ascii_word(bytes[run_end]) {
        run_end += 1;
    }
    for version_start in (body_start..run_end).rev() {
        if let Some(end) = vmaf_value_end_from_version(bytes, version_start) {
            return Some(end);
        }
    }
    None
}

/// 在二进制内容里扫描 VMAF 模型名（见 [`vmaf_model_names`] 的规则）。
fn scan_model_names(bytes: &[u8]) -> Vec<String> {
    let mut found: Vec<String> = Vec::new();
    let mut index = 0usize;
    while index < bytes.len() {
        let boundary_ok = index == 0 || !ascii_word(bytes[index - 1]);
        if boundary_ok && let Some(end) = vmaf_match_end_at(bytes, index) {
            if let Ok(model) = std::str::from_utf8(&bytes[index..end])
                && !found
                    .iter()
                    .any(|existing| existing.eq_ignore_ascii_case(model))
            {
                found.push(model.to_owned());
            }
            // 与 Regex.Matches 的非重叠扫描一致。
            index = end;
        } else {
            index += 1;
        }
    }
    found
}

// ---------------------------------------------------------------------------
// 能力探测
// ---------------------------------------------------------------------------

/// 一次能力探测的结果（启动时探测一次并缓存）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FfmpegCapabilities {
    /// 解析出的版本号。
    pub version: FfmpegVersion,
    /// `-version` 中带版本号的整行原文（UI 展示用）。
    pub raw_version: String,
    /// 可用编码器名集合（`-encoders` 的 name 列）。
    pub encoders: HashSet<String>,
    /// 可用滤镜名集合（`-filters` 的 name 列）。
    pub filters: HashSet<String>,
    /// 硬件加速方式集合（`-hwaccels`）。
    pub hwaccels: HashSet<String>,
    /// 容器/格式名集合（`-formats`，逗号分隔名已拆分）。
    pub formats: HashSet<String>,
    /// 探测时间（Unix 秒）。
    pub probed_at: u64,
    /// 探测使用的 ffmpeg 路径（缓存键的一部分）。
    pub executable: PathBuf,
}

impl FfmpegCapabilities {
    /// 是否旧版（< 8）。
    pub fn is_legacy(&self) -> bool {
        self.version.is_legacy()
    }

    /// 旧版本的中文提示（新版本返回 `None`）。
    pub fn legacy_notice(&self) -> Option<String> {
        self.is_legacy().then(|| {
            format!(
                "检测到 ffmpeg {}（低于 8.0）：部分 8.x/9.x 参数与滤镜不可用，\
                 建议升级到 ffmpeg 8 或更新版本；界面中不支持的项会置灰并标注。",
                self.version
            )
        })
    }

    /// 本机是否支持某个编码器（如 `libsvtav1`）。
    pub fn has_encoder(&self, name: &str) -> bool {
        self.encoders.contains(name)
    }

    /// 本机是否支持某个滤镜（如 `libvmaf`）。
    pub fn has_filter(&self, name: &str) -> bool {
        self.filters.contains(name)
    }

    /// 本机是否支持某个硬件加速方式（如 `vaapi`、`vulkan`）。
    pub fn has_hwaccel(&self, name: &str) -> bool {
        self.hwaccels.contains(name)
    }

    /// 本机是否支持某个容器/格式名（如 `matroska`）。
    pub fn has_format(&self, name: &str) -> bool {
        self.formats.contains(name)
    }
}

/// 运行 `-version` / `-encoders` / `-filters` / `-hwaccels` / `-formats` 并解析为能力集合。
pub fn probe(paths: &FfmpegPaths) -> Result<FfmpegCapabilities, FfmpegError> {
    let version_output = run_ffmpeg(&paths.ffmpeg, &["-version"], "ffmpeg -version")?;
    let version_line = version_output
        .lines()
        .find(|line| line.contains("ffmpeg version"))
        .map(str::trim)
        .unwrap_or("");
    let version =
        FfmpegVersion::parse(&version_output).ok_or_else(|| FfmpegError::VersionUnparsable {
            first_line: version_output
                .lines()
                .next()
                .unwrap_or("")
                .trim()
                .to_string(),
        })?;
    let encoders = parse_encoders_output(&run_ffmpeg(
        &paths.ffmpeg,
        &["-hide_banner", "-encoders"],
        "ffmpeg -encoders",
    )?);
    let filters = parse_filters_output(&run_ffmpeg(
        &paths.ffmpeg,
        &["-hide_banner", "-filters"],
        "ffmpeg -filters",
    )?);
    let hwaccels = parse_hwaccels_output(&run_ffmpeg(
        &paths.ffmpeg,
        &["-hide_banner", "-hwaccels"],
        "ffmpeg -hwaccels",
    )?);
    let formats = parse_formats_output(&run_ffmpeg(
        &paths.ffmpeg,
        &["-hide_banner", "-formats"],
        "ffmpeg -formats",
    )?);
    Ok(FfmpegCapabilities {
        version,
        raw_version: version_line.to_string(),
        encoders,
        filters,
        hwaccels,
        formats,
        probed_at: unix_now_secs(),
        executable: paths.ffmpeg.clone(),
    })
}

/// 运行 ffmpeg 子命令并返回 stdout+stderr 合并文本。
fn run_ffmpeg(
    executable: &Path,
    args: &[&str],
    command: &'static str,
) -> Result<String, FfmpegError> {
    let output = crate::command::new(executable)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|source| FfmpegError::Spawn {
            path: executable.to_path_buf(),
            source,
        })?;
    // 不同构建/包装脚本可能把列表写 stderr，合并解析更稳。
    let mut text = String::from_utf8_lossy(&output.stdout).into_owned();
    text.push_str(&String::from_utf8_lossy(&output.stderr));
    if !output.status.success() {
        let stderr_line = text
            .lines()
            .map(str::trim)
            .rfind(|line| !line.is_empty())
            .unwrap_or("")
            .to_string();
        return Err(FfmpegError::CommandFailed {
            command,
            status: output.status.to_string(),
            stderr: stderr_line,
        });
    }
    Ok(text)
}

/// 解析 `ffmpeg -encoders` 输出为编码器名集合。
pub fn parse_encoders_output(output: &str) -> HashSet<String> {
    let mut encoders = HashSet::new();
    let mut in_section = false;
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("Encoders:") {
            in_section = true;
            continue;
        }
        if !in_section {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(flags) = parts.next() else {
            continue;
        };
        if !is_encoder_flags(flags) {
            continue;
        }
        let Some(name) = parts.next() else {
            continue;
        };
        if name.starts_with('=') || name == "=" {
            continue;
        }
        encoders.insert(name.to_string());
    }
    encoders
}

/// 编码器 flags 列：类型（V/A/S/D/T）+ 5 个能力位。
fn is_encoder_flags(token: &str) -> bool {
    let bytes = token.as_bytes();
    bytes.len() == 6
        && matches!(bytes[0], b'V' | b'A' | b'S' | b'D' | b'T')
        && bytes[1..]
            .iter()
            .all(|byte| matches!(byte, b'.' | b'F' | b'S' | b'X' | b'B' | b'D'))
}

/// 解析 `ffmpeg -filters` 输出为滤镜名集合。
///
/// ffmpeg 8.x 的 flags 列宽为 2（`TS`/`..`），旧版本为 3（`TSC`/`..C`），两者都兼容。
pub fn parse_filters_output(output: &str) -> HashSet<String> {
    let mut filters = HashSet::new();
    let mut in_section = false;
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("Filters:") {
            in_section = true;
            continue;
        }
        if !in_section {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(flags) = parts.next() else {
            continue;
        };
        if !is_filter_flags(flags) {
            continue;
        }
        let (Some(name), Some(io)) = (parts.next(), parts.next()) else {
            continue;
        };
        if name.starts_with('=') || !io.contains("->") {
            continue;
        }
        filters.insert(name.to_string());
    }
    filters
}

/// 滤镜 flags 列：时间线 T / 切片线程 S / 命令支持 C（宽度 2 或 3）。
fn is_filter_flags(token: &str) -> bool {
    let bytes = token.as_bytes();
    (2..=3).contains(&bytes.len())
        && bytes
            .iter()
            .all(|byte| matches!(byte, b'.' | b'T' | b'S' | b'C'))
}

/// 解析 `ffmpeg -hwaccels` 输出为硬件加速方式集合。
pub fn parse_hwaccels_output(output: &str) -> HashSet<String> {
    output
        .lines()
        .map(str::trim)
        .filter(|line| {
            !line.is_empty()
                && !line.starts_with('-')
                && !line.contains(char::is_whitespace)
                && !line.ends_with(':')
        })
        .map(str::to_string)
        .collect()
}

/// 解析 `ffmpeg -formats` 输出为格式名集合（逗号分隔的名字会拆分）。
pub fn parse_formats_output(output: &str) -> HashSet<String> {
    let mut formats = HashSet::new();
    let mut in_section = false;
    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with("Formats:") || trimmed.starts_with("File formats:") {
            in_section = true;
            continue;
        }
        if !in_section {
            continue;
        }
        let mut parts = trimmed.split_whitespace();
        let Some(flags) = parts.next() else {
            continue;
        };
        if !is_formats_flags(flags) {
            continue;
        }
        let Some(name) = parts.next() else {
            continue;
        };
        if name == "=" || name.starts_with('=') {
            continue;
        }
        for format in name.split(',') {
            let format = format.trim();
            if !format.is_empty() {
                formats.insert(format.to_string());
            }
        }
    }
    formats
}

/// 格式 flags 列：D（解复用）/ E（复用）/ . / d（设备），宽度 1~3。
fn is_formats_flags(token: &str) -> bool {
    let bytes = token.as_bytes();
    (1..=3).contains(&bytes.len())
        && bytes
            .iter()
            .all(|byte| matches!(byte, b'.' | b'D' | b'E' | b'd'))
}

// ---------------------------------------------------------------------------
// 能力缓存
// ---------------------------------------------------------------------------

/// 能力探测的磁盘缓存：键 = 可执行文件路径 + mtime + 大小。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapabilitiesCache {
    /// 缓存文件路径。
    pub path: PathBuf,
}

/// 缓存文件结构。
#[derive(Debug, Serialize, Deserialize)]
struct CacheFile {
    /// 缓存格式版本。
    format: u32,
    /// 可执行文件签名（路径 + mtime + 大小）。
    signature: CacheSignature,
    /// 能力探测结果。
    capabilities: FfmpegCapabilities,
}

/// 可执行文件签名。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct CacheSignature {
    path: String,
    mtime_nanos: u64,
    size: u64,
}

impl CapabilitiesCache {
    /// 指定缓存文件路径（通常为 `data_dir/cache/ffmpeg-capabilities.json`）。
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self { path: path.into() }
    }

    /// 缓存文件路径。
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// 读取缓存；可执行文件路径/mtime/大小任一变化或文件损坏时返回 `None`。
    pub fn load(&self, executable: &Path) -> Option<FfmpegCapabilities> {
        let current = signature_of(executable)?;
        let text = std::fs::read_to_string(&self.path).ok()?;
        let cache: CacheFile = serde_json::from_str(&text).ok()?;
        if cache.format != CAPABILITIES_CACHE_FORMAT || cache.signature != current {
            return None;
        }
        Some(cache.capabilities)
    }

    /// 写入缓存（原子写：同目录临时文件 + rename）。
    pub fn store(&self, capabilities: &FfmpegCapabilities) -> Result<(), FfmpegError> {
        let signature =
            signature_of(&capabilities.executable).ok_or_else(|| FfmpegError::Cache {
                path: self.path.clone(),
                reason: format!(
                    "无法读取 {} 的元数据（文件可能已不存在）",
                    capabilities.executable.display()
                ),
            })?;
        let cache = CacheFile {
            format: CAPABILITIES_CACHE_FORMAT,
            signature,
            capabilities: capabilities.clone(),
        };
        let text = serde_json::to_string_pretty(&cache).map_err(|err| FfmpegError::Cache {
            path: self.path.clone(),
            reason: err.to_string(),
        })?;
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|err| FfmpegError::Cache {
                path: self.path.clone(),
                reason: err.to_string(),
            })?;
        }
        let temp_path = self.path.with_extension("json.tmp");
        std::fs::write(&temp_path, text).map_err(|err| FfmpegError::Cache {
            path: temp_path.clone(),
            reason: err.to_string(),
        })?;
        std::fs::rename(&temp_path, &self.path).map_err(|err| {
            let _ = std::fs::remove_file(&temp_path);
            FfmpegError::Cache {
                path: self.path.clone(),
                reason: err.to_string(),
            }
        })
    }

    /// 命中缓存则返回；否则真实探测并写缓存（写缓存失败不影响本次结果）。
    pub fn get_or_probe(&self, paths: &FfmpegPaths) -> Result<FfmpegCapabilities, FfmpegError> {
        if let Some(capabilities) = self.load(&paths.ffmpeg) {
            return Ok(capabilities);
        }
        let capabilities = probe(paths)?;
        if let Err(err) = self.store(&capabilities) {
            // 缓存写失败只降级为"每次启动重新探测"，不阻塞使用。
            eprintln!("[ffmpegfreeui-rs] 警告：{err}");
        }
        Ok(capabilities)
    }
}

/// 计算文件签名（路径 + mtime 纳秒 + 大小）。
fn signature_of(executable: &Path) -> Option<CacheSignature> {
    let metadata = std::fs::metadata(executable).ok()?;
    if !metadata.is_file() {
        return None;
    }
    let modified = metadata.modified().ok()?;
    let mtime_nanos = modified
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_nanos() as u64;
    Some(CacheSignature {
        path: executable.to_string_lossy().into_owned(),
        mtime_nanos,
        size: metadata.len(),
    })
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// 测试辅助（其它 platform 模块的单元测试共用）
// ---------------------------------------------------------------------------

#[cfg(test)]
pub(crate) mod test_support {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    /// 自动清理的临时目录（不引入 tempfile 依赖）。
    ///
    /// **测试专用**（`#[cfg(test)] mod test_support`，仅被本 crate 的单元测试使用）：
    /// 因此这里允许用系统临时目录（`std::env::temp_dir()`），不作为便携化对象。
    /// 运行时临时文件一律走 `crate::cleanup::runtime_temp_dir()`（= `<数据目录>/tmp`，
    /// 见 `ffmpegfreeui_rs_core::settings::runtime_tmp_dir`）。
    pub(crate) struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        pub(crate) fn new(tag: &str) -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let mut path = std::env::temp_dir();
            path.push(format!(
                "ffmpegfreeui-rs-platform-{tag}-{}-{unique}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("创建临时目录失败");
            Self { path }
        }

        pub(crate) fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// 写一个可执行的伪造 ffmpeg/ffprobe（只有 shebang，不实际探测）。
    #[cfg(unix)]
    pub(crate) fn write_fake_exe(dir: &Path, name: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;

        let path = dir.join(name);
        std::fs::write(&path, "#!/bin/sh\nexit 0\n").expect("写伪造可执行文件失败");
        let mut permissions = std::fs::metadata(&path)
            .expect("读元数据失败")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&path, permissions).expect("设置执行权限失败");
        path
    }
}

// ---------------------------------------------------------------------------
// 单元测试（内部搜索逻辑 / 解析边界）
// ---------------------------------------------------------------------------

#[cfg(all(test, unix))]
mod unix_tests {
    use super::test_support::{TempDir, write_fake_exe};
    use super::*;

    #[test]
    fn resolve_not_found_when_all_priorities_empty() {
        let exe_dir = TempDir::new("empty");
        let search = SearchDirs::default();
        let err = resolve_with_search(&PathSettings::default(), exe_dir.path(), &search)
            .expect_err("没有 ffmpeg 时应报 NotFound");
        assert!(matches!(err, FfmpegError::NotFound));
        assert!(err.to_string().contains("ffmpeg"));
    }

    #[test]
    fn resolve_prefers_program_dir_candidates() {
        let exe_dir = TempDir::new("program");
        let fake_ffmpeg = write_fake_exe(exe_dir.path(), "ffmpeg");
        let fake_ffprobe = write_fake_exe(exe_dir.path(), "ffprobe");
        let search = SearchDirs::default();
        let paths = resolve_with_search(&PathSettings::default(), exe_dir.path(), &search)
            .expect("应找到程序目录里的伪造可执行文件");
        assert_eq!(paths.ffmpeg, fake_ffmpeg);
        assert_eq!(paths.ffprobe, fake_ffprobe);
        assert_eq!(paths.ffplay, None);
    }

    #[test]
    fn ffmpeg_subdirectory_is_supported() {
        // 用户把三个可执行文件放进 `exe_dir/ffmpeg/` 子目录（便携用法）。
        let exe_dir = TempDir::new("subdir");
        let sub = exe_dir.path().join("ffmpeg");
        std::fs::create_dir_all(&sub).unwrap();
        let sub_ffmpeg = write_fake_exe(&sub, "ffmpeg");
        let sub_ffprobe = write_fake_exe(&sub, "ffprobe");
        let paths = resolve_with_search(
            &PathSettings::default(),
            exe_dir.path(),
            &SearchDirs::default(),
        )
        .expect("ffmpeg/ 子目录应被识别");
        assert_eq!(paths.ffmpeg, sub_ffmpeg);
        assert_eq!(paths.ffprobe, sub_ffprobe);
    }

    #[test]
    fn ffprobe_comes_from_ffmpeg_directory_first() {
        // ffmpeg 显式放在 A 目录，程序目录 B 里也有 ffprobe → 应取 A/ffprobe。
        let a = TempDir::new("ffmpeg-dir");
        let b = TempDir::new("program-dir");
        let explicit_ffmpeg = write_fake_exe(a.path(), "ffmpeg");
        let companion_ffprobe = write_fake_exe(a.path(), "ffprobe");
        let _other_ffprobe = write_fake_exe(b.path(), "ffprobe");
        let settings = PathSettings {
            ffmpeg: explicit_ffmpeg.to_string_lossy().into_owned(),
            ..PathSettings::default()
        };
        let paths = resolve_with_search(&settings, b.path(), &SearchDirs::default()).unwrap();
        assert_eq!(paths.ffmpeg, explicit_ffmpeg);
        assert_eq!(paths.ffprobe, companion_ffprobe);
    }

    #[test]
    fn ffplay_is_optional_but_found_when_present() {
        let exe_dir = TempDir::new("ffplay");
        let _ = write_fake_exe(exe_dir.path(), "ffmpeg");
        let _ = write_fake_exe(exe_dir.path(), "ffprobe");
        let paths = resolve_with_search(
            &PathSettings::default(),
            exe_dir.path(),
            &SearchDirs::default(),
        )
        .expect("应解析成功");
        assert_eq!(paths.ffplay, None, "没有 ffplay 是正常情况");

        let ffplay = write_fake_exe(exe_dir.path(), "ffplay");
        let paths = resolve_with_search(
            &PathSettings::default(),
            exe_dir.path(),
            &SearchDirs::default(),
        )
        .expect("应解析成功");
        assert_eq!(paths.ffplay, Some(ffplay));
    }

    #[test]
    fn path_and_common_dirs_used_as_fallback() {
        let path_dir = TempDir::new("path-dir");
        let _ = write_fake_exe(path_dir.path(), "ffmpeg");
        let _ = write_fake_exe(path_dir.path(), "ffprobe");
        let search = SearchDirs {
            path_dirs: vec![path_dir.path().to_path_buf()],
            common_dirs: Vec::new(),
        };
        let empty = TempDir::new("empty-exe");
        let paths = resolve_with_search(&PathSettings::default(), empty.path(), &search)
            .expect("PATH 兜底应成功");
        assert_eq!(paths.ffmpeg, path_dir.path().join("ffmpeg"));

        // 常见路径（/usr/bin 等）作为最后兜底。
        let common_dir = TempDir::new("common-dir");
        let _ = write_fake_exe(common_dir.path(), "ffmpeg");
        let _ = write_fake_exe(common_dir.path(), "ffprobe");
        let search = SearchDirs {
            path_dirs: Vec::new(),
            common_dirs: vec![common_dir.path().to_path_buf()],
        };
        let paths = resolve_with_search(&PathSettings::default(), empty.path(), &search)
            .expect("常见路径兜底应成功");
        assert_eq!(paths.ffmpeg, common_dir.path().join("ffmpeg"));
    }

    #[test]
    fn explicit_ffprobe_beats_companion() {
        let a = TempDir::new("ffmpeg-dir");
        let b = TempDir::new("explicit");
        let _ = write_fake_exe(a.path(), "ffmpeg");
        let _ = write_fake_exe(a.path(), "ffprobe");
        let explicit_ffprobe = write_fake_exe(b.path(), "my-ffprobe");
        let settings = PathSettings {
            ffmpeg: a.path().join("ffmpeg").to_string_lossy().into_owned(),
            ffprobe: explicit_ffprobe.to_string_lossy().into_owned(),
            ..PathSettings::default()
        };
        let paths = resolve_with_search(&settings, a.path(), &SearchDirs::default()).unwrap();
        assert_eq!(paths.ffprobe, explicit_ffprobe);
    }

    #[test]
    fn missing_ffprobe_reports_readable_error() {
        let exe_dir = TempDir::new("no-ffprobe");
        let _ = write_fake_exe(exe_dir.path(), "ffmpeg");
        let err = resolve_with_search(
            &PathSettings::default(),
            exe_dir.path(),
            &SearchDirs::default(),
        )
        .expect_err("缺 ffprobe 应报错");
        assert!(matches!(err, FfmpegError::FfprobeNotFound { .. }));
        assert!(err.to_string().contains("ffprobe"));
    }

    #[test]
    fn version_ordering_and_parse_edge_cases() {
        assert!(FfmpegVersion::new(7, 1, 1) < FfmpegVersion::new(8, 0, 0));
        assert_eq!(
            FfmpegVersion::parse("ffmpeg version 8.1 Copyright"),
            Some(FfmpegVersion::new(8, 1, 0))
        );
        assert_eq!(
            FfmpegVersion::parse("  ffmpeg version 9.0.1-static Copyright"),
            Some(FfmpegVersion::new(9, 0, 1))
        );
        // 每日构建（nightly/git）也必须有版本信息：用户反馈 -... 被误报“无法解析版本号”。
        let nightly =
            FfmpegVersion::parse("ffmpeg version N-128212-g17a4a474f4-20261030 Copyright (c) 2000-2026 the FFmpeg developers")
                .expect("nightly 构建应能解析");
        assert!(nightly.is_nightly(), "应标记为 nightly/git 构建");
        assert!(
            nightly.to_string().contains("N-128212"),
            "nightly 显示应保留原始版本标记：{nightly}"
        );
        let release = FfmpegVersion::parse("ffmpeg version 8.1 Copyright").expect("正式版");
        assert!(nightly > release, "nightly 应视为比正式版更新");
        assert_eq!(FfmpegVersion::parse("ffmpeg version"), None);
        assert_eq!(
            FfmpegVersion::parse("ffmpeg version 8.1.3-1.fc44 Copyright"),
            Some(FfmpegVersion::new(8, 1, 3))
        );
    }
}

// ---------------------------------------------------------------------------
// VMAF 模型探测测试（跨平台；Windows 共享 FFmpeg 的 avfilter*.dll 为重点）
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::test_support::TempDir;
    use super::*;
    use ffmpegfreeui_rs_core::tools::quality::{build_vmaf_model_items, select_auto_vmaf_model};

    fn write_fixture(dir: &TempDir, name: &str, bytes: &[u8]) -> PathBuf {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).expect("写测试文件失败");
        path
    }

    fn write_nested_fixture(root: &Path, relative: &str, bytes: &[u8]) -> PathBuf {
        let path = root.join(relative);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("创建测试子目录失败");
        }
        std::fs::write(&path, bytes).expect("写测试文件失败");
        path
    }

    fn mark_executable(path: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(path)
                .expect("读测试文件元数据失败")
                .permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(path, permissions).expect("设置测试文件执行权限失败");
        }
        #[cfg(not(unix))]
        {
            let _ = path;
        }
    }

    #[test]
    fn vmaf_model_scan_finds_v1_and_hdr_models() {
        let sample = b"\x00\x01 vmaf_v0.6.1 \x00 libvmaf model=version=vmaf_v1.0.16_3d0h \x00hdr_vmaf_v1.1.8_hfr_3d0h_2160\x00vmaf_float_v0.6.1\x00vmaf_v0.6.1neg\x00vmaf_b_v0.6.3\x00vmaf_neg\x00vmaf_saliency_map\x00libvmaf was built without zimg support\x00";
        let models = scan_model_names(sample);
        for expected in [
            "vmaf_v0.6.1",
            "vmaf_v1.0.16_3d0h",
            "hdr_vmaf_v1.1.8_hfr_3d0h_2160",
            "vmaf_float_v0.6.1",
            "vmaf_v0.6.1neg",
            "vmaf_b_v0.6.3",
        ] {
            assert!(
                models.iter().any(|model| model == expected),
                "应识别 {expected}，实际：{models:?}"
            );
        }
        assert!(!models.iter().any(|model| model == "vmaf_neg"));
        assert!(!models.iter().any(|model| model == "vmaf_saliency_map"));
        // 版本号后缀的 `.json` 等字符应被截断（与 3FUI 正则一致）。
        let with_path = scan_model_names(b"vmaf_v0.6.1.json");
        assert_eq!(with_path, vec!["vmaf_v0.6.1".to_owned()]);
        // 内嵌于 hdr_ 前缀内的字符串不应被误识别成 vmaf_ 开头的重复项。
        assert_eq!(
            models
                .iter()
                .filter(|model| model.as_str() == "vmaf_v1.1.8_hfr_3d0h_2160")
                .count(),
            0
        );
    }

    /// 与上游 RegexOptions.IgnoreCase 一致；版本段必须完整，且不能跨过杂字符/孤立下划线。
    #[test]
    fn vmaf_model_scan_matches_upstream_regex_boundaries_and_case() {
        let models = scan_model_names(
            b"\x00VMAF_V1.0.16_1D5H_2160\x00HDR_VMAF_V1.1.8_HFR_3D0H_2160\x00\
              vmaf_abc_v2.3.4neg_v5\x00vmaf_v1.0\x00vmaf_v1.2.3.foo\x00\
              xvmaf_v9.0.0\x00_vmaf_v9.0.1\x00vmaf_v1.foo_v2.0.0\x00\
              vmaf_v1.0.16_3d0h_\x00vmaf_v0.6.1.json\x00",
        );
        assert_eq!(
            models,
            vec![
                "VMAF_V1.0.16_1D5H_2160".to_owned(),
                "HDR_VMAF_V1.1.8_HFR_3D0H_2160".to_owned(),
                "vmaf_abc_v2.3.4neg_v5".to_owned(),
                // `.foo` 不是合法后缀，正则只取值到版本段末尾（与 `.json` 截断同理）。
                "vmaf_v1.2.3".to_owned(),
                "vmaf_v1.0.16_3d0h".to_owned(),
                "vmaf_v0.6.1".to_owned(),
            ],
            "实际：{models:?}"
        );
        assert_eq!(
            scan_model_names(b"vmaf_neg\x00vmaf_saliency_map\x00vmaf_bad\x00"),
            Vec::<String>::new()
        );
        // 3FUI 正则没有长度上限；长后缀应完整保留。
        let long = format!("vmaf_v1.0.16_{}", "a".repeat(120));
        assert_eq!(scan_model_names(long.as_bytes()), vec![long]);
    }

    /// 差分边界（期望值由上游 VB 正则直接匹配得到）：可选 `hdr_` 只能出现一次，
    /// 且其位置必须在 `vmaf_` 之前且满足负向后顾；不能在剥掉任意 `hdr_` 后仍接受 body。
    #[test]
    fn vmaf_model_scan_rejects_misplaced_or_repeated_hdr_prefix_like_upstream_regex() {
        let no_match = |text: &[u8]| {
            assert_eq!(
                scan_model_names(text),
                Vec::<String>::new(),
                "上游正则应不命中 {:?}",
                String::from_utf8_lossy(text)
            );
        };
        // 多写一层 hdr_：第二段 hdr_vmaf_ 前驱是下划线 `_`，负向后顾拒绝。
        no_match(b"hdr_hdr_vmaf_v1.0.0");
        no_match(b"hdr_hdr_hdr_vmaf_v1.0.0");
        no_match(b"HDR_HDR_VMAF_V1.0.0");
        // hdr_ 与 vmaf_ 之间夹了别的内容，或顺序颠倒：都不是 `(?:hdr_)?vmaf_`。
        no_match(b"hdr_x_vmaf_v1.0.0");
        no_match(b"hdr_vmaf_rubbish");
        // 前驱为字母/数字/下划线时也不得从中间截取。
        no_match(b"xhdr_vmaf_v1.0.0");
        no_match(b"_hdr_vmaf_v1.0.0");
        no_match(b"hdr_hdr_vmaf_v1.0.0\x00_hdr_vmaf_v1.0.1");

        // 正确前缀仍按上游整段模式命中。
        assert_eq!(
            scan_model_names(b"hdr_vmaf_v1.0.0"),
            vec!["hdr_vmaf_v1.0.0".to_owned()]
        );
        assert_eq!(
            scan_model_names(b"vmaf_v1.0.0"),
            vec!["vmaf_v1.0.0".to_owned()]
        );
        assert_eq!(
            scan_model_names(b"HDR_VMAF_V1.0.0\x00VMAF_V1.0.1"),
            vec!["HDR_VMAF_V1.0.0".to_owned(), "VMAF_V1.0.1".to_owned()]
        );
        // 非单词分隔符后的独立正确名称仍要命中；嵌套在首个合法前缀 body 内则整串命中。
        assert_eq!(
            scan_model_names(b"hdr_hdr_vmaf_v1.0.0\x00vmaf_v1.0.0"),
            vec!["vmaf_v1.0.0".to_owned()]
        );
        assert_eq!(
            scan_model_names(b"hdr_vmaf_hdr_vmaf_v1.0.0"),
            vec!["hdr_vmaf_hdr_vmaf_v1.0.0".to_owned()]
        );
        // 正确前缀之后的内容属于 `[A-Za-z0-9_]*`，所以 body 内出现 hdr/vmaf 词样
        // 仍应由上游整体模式整串命中（不是把中间 `vmaf_` 当作新前缀）。
        for ambiguous in [
            b"hdr_vmaf_hdr_v1.0.0".as_slice(),
            b"hdr_vmaf_vmaf_v1.0.0".as_slice(),
            b"vmaf_hdr_vmaf_v1.0.0".as_slice(),
        ] {
            assert_eq!(
                scan_model_names(ambiguous),
                vec![String::from_utf8(ambiguous.to_vec()).expect("ASCII")]
            );
        }
    }

    #[test]
    fn vmaf_library_filename_rules_cover_windows_and_unix() {
        assert!(!vmaf_scan_file_size_allowed(0));
        assert!(vmaf_scan_file_size_allowed(1));
        assert!(vmaf_scan_file_size_allowed(256 * 1024 * 1024));
        assert!(!vmaf_scan_file_size_allowed(256 * 1024 * 1024 + 1));
        for name in [
            "avfilter-10.dll",
            "avfilter-11.dll",
            "avfilter.dll",
            "AVFILTER-12.DLL",
            "AvFilter-x64.dll",
            "libavfilter-10.dll",
            "LIBAVFILTER-11.DLL",
            "libvmaf-3.dll",
            "LIBVMAF.DLL",
        ] {
            assert!(is_vmaf_library_name(name, true), "Windows 应匹配 {name}");
        }
        for name in [
            "ffmpeg.exe",
            "avfilter-11.dll.bak",
            "xavfilter-11.dll",
            "avfilter-11.so",
            "libvmaf.txt",
            "libavfilter.dllx",
            "avcodec-62.dll",
            "",
        ] {
            assert!(!is_vmaf_library_name(name, true), "Windows 不应匹配 {name}");
        }
        // 非 Windows 保留 libavfilter*/libvmaf* 动态库规则（.so* / .dylib / 原有 .dll）。
        for name in [
            "libavfilter.so",
            "libavfilter.so.12",
            "libavfilter.so.12.1.0",
            "LIBAVFILTER.SO.12",
            "libvmaf.so.3.0.0",
            "libavfilter.10.dylib",
            "libvmaf.3.dylib",
            "libavfilter-10.dll",
        ] {
            assert!(
                is_vmaf_library_name(name, false),
                "非 Windows 应匹配 {name}"
            );
        }
        for name in [
            "avfilter-11.dll",
            "avfilter-11.so",
            "libvmaf.txt",
            "other.so",
            "libavfilter",
            "libvmaf",
        ] {
            assert!(
                !is_vmaf_library_name(name, false),
                "非 Windows 不应匹配 {name}"
            );
        }
    }

    #[test]
    fn vmaf_scan_library_rules_keep_windows_dlls_on_every_host() {
        for name in [
            "avfilter-10.dll",
            "avfilter-11.dll",
            "AVFILTER-12.DLL",
            "AvFilter-x64.dll",
            "libavfilter-10.dll",
            "LIBAVFILTER-11.DLL",
            "libvmaf-3.dll",
            "LIBVMAF.DLL",
        ] {
            for windows in [true, false] {
                assert!(
                    is_vmaf_scan_library_name_for(name, windows),
                    "windows={windows} 也始终应扫描 Windows DLL 命名：{name}"
                );
            }
        }
        for name in [
            "ffmpeg.exe",
            "avfilter-11.dll.bak",
            "avfilter-11.so",
            "libvmaf.txt",
            "avcodec-62.dll",
            "",
        ] {
            for windows in [true, false] {
                assert!(
                    !is_vmaf_scan_library_name_for(name, windows),
                    "windows={windows} 不应误扫：{name}"
                );
            }
        }
        // 非 Windows 宿主仍保留 libavfilter*/libvmaf* 的 .so*/.dylib；Windows 宿主保持严格。
        for name in [
            "libavfilter.so",
            "libavfilter.so.12",
            "libvmaf.so.3.0.0",
            "libavfilter.10.dylib",
            "libvmaf.3.dylib",
        ] {
            assert!(
                is_vmaf_scan_library_name_for(name, false),
                "非 Windows 应扫描 {name}"
            );
            assert!(
                !is_vmaf_scan_library_name_for(name, true),
                "Windows 不应把 Unix 动态库当候选：{name}"
            );
        }
    }

    #[test]
    fn vmaf_model_names_scans_each_windows_library_pattern_and_ffmpeg_body() {
        let dir = TempDir::new("vmaf-win-patterns");
        let ffmpeg = write_fixture(&dir, "ffmpeg.exe", b"\x00vmaf_v1.0.16_3d0h\x00");
        let found = vmaf_model_names(&ffmpeg);
        assert_eq!(found, vec!["vmaf_v1.0.16_3d0h".to_owned()]);

        for (file, model) in [
            ("avfilter-10.dll", "vmaf_v1.0.16_3d0h_2160"),
            ("avfilter-11.dll", "vmaf_v1.0.16_hfr_3d0h"),
            ("AVFILTER-12.DLL", "vmaf_v1.0.16_hfr_5d0h"),
            ("libavfilter-10.dll", "vmaf_v1.0.16_5d0h"),
            ("LIBAVFILTER-11.DLL", "vmaf_v1.0.16_1d5h_2160"),
            ("libvmaf-3.dll", "vmaf_v1.0.16_3d0h_2160"),
            ("LIBVMAF.DLL", "vmaf_v4k_v0.6.1neg"),
        ] {
            let dir = TempDir::new("vmaf-win-one-lib");
            let ffmpeg = write_fixture(&dir, "ffmpeg.exe", b"\x00no model here\x00");
            write_fixture(
                &dir,
                file,
                format!("\x00x\x00{model}\x00vmaf_neg\x00").as_bytes(),
            );
            assert_eq!(
                vmaf_model_names(&ffmpeg),
                vec![model.to_owned()],
                "应扫描 {file}"
            );
        }
    }

    #[test]
    fn vmaf_model_names_dedupes_sorts_and_skips_invalid_candidates() {
        let dir = TempDir::new("vmaf-win-dedupe");
        let ffmpeg = write_fixture(
            &dir,
            "ffmpeg.exe",
            b"\x00vmaf_v0.6.1\x00vmaf_v1.0.16_3d0h\x00vmaf_neg\x00vmaf_saliency_map\x00vmaf_v1.0\x00",
        );
        write_fixture(
            &dir,
            "avfilter-11.dll",
            b"\x00VMAF_V1.0.16_3D0H\x00hdr_vmaf_v1.1.8_3d0h_2160\x00vmaf_4k_v0.6.1neg\x00",
        );
        write_fixture(&dir, "libvmaf-3.dll", b"\x00vmaf_v0.6.1neg\x00");
        // 非目标文件、空文件、同名目录都不应参与扫描或导致失败。
        write_fixture(&dir, "ignore-avfilter-11.dll", b"\x00vmaf_v9.9.9\x00");
        write_fixture(&dir, "name.dll", b"\x00vmaf_v8.8.8\x00");
        write_fixture(&dir, "avfilter-empty.dll", b"");
        std::fs::create_dir(dir.path().join("libvmaf-dir.dll")).expect("建目录");
        std::fs::create_dir(dir.path().join("avfilter-dir.dll")).expect("建目录");

        let models = vmaf_model_names(&ffmpeg);
        assert_eq!(
            models,
            vec![
                "hdr_vmaf_v1.1.8_3d0h_2160".to_owned(),
                "vmaf_4k_v0.6.1neg".to_owned(),
                "vmaf_v0.6.1".to_owned(),
                "vmaf_v0.6.1neg".to_owned(),
                "vmaf_v1.0.16_3d0h".to_owned(),
            ]
        );
        let mut lower: Vec<String> = models.iter().map(|m| m.to_ascii_lowercase()).collect();
        lower.sort();
        assert_eq!(
            models
                .iter()
                .map(|m| m.to_ascii_lowercase())
                .collect::<Vec<_>>(),
            lower,
            "应按 OrdinalIgnoreCase 升序"
        );
        assert_eq!(
            models
                .iter()
                .filter(|m| m.eq_ignore_ascii_case("vmaf_v1.0.16_3d0h"))
                .count(),
            1,
            "跨文件大小写不同的同名模型只保留一个"
        );
    }

    #[test]
    fn vmaf_model_names_sort_uses_ordinal_ignore_case_not_lowercase() {
        let dir = TempDir::new("vmaf-win-ordinal-sort");
        let ffmpeg = write_fixture(
            &dir,
            "ffmpeg.exe",
            b"\x00vmaf_v1.0.0_b\x00vmaf_v1.0.0neg\x00",
        );
        // .NET OrdinalIgnoreCase: 'N'(78) < '_'(95)；小写排序会错误地先放 `_b`。
        assert_eq!(
            vmaf_model_names(&ffmpeg),
            vec!["vmaf_v1.0.0neg".to_owned(), "vmaf_v1.0.0_b".to_owned()]
        );
    }

    #[test]
    fn vmaf_model_scan_ignores_missing_ffmpeg_and_unreadable_targets() {
        let dir = TempDir::new("vmaf-win-missing");
        write_fixture(&dir, "avfilter-11.dll", b"\x00vmaf_v1.0.16_3d0h\x00");
        let missing = dir.path().join("not-there-ffmpeg.exe");
        assert!(vmaf_model_names(&missing).is_empty());
        assert!(vmaf_hdr_models_supported(&missing));

        let ffmpeg = write_fixture(&dir, "ffmpeg.exe", b"MZ");
        assert_eq!(
            vmaf_model_names(&ffmpeg),
            vec!["vmaf_v1.0.16_3d0h".to_owned()]
        );
    }

    #[test]
    fn vmaf_hdr_support_scans_windows_avfilter_dll_for_zimg_flag() {
        let dir = TempDir::new("vmaf-win-zimg");
        let ffmpeg = write_fixture(&dir, "ffmpeg.exe", b"\x00ffmpeg\x00");
        // 只有不带 lib 前缀的滤镜 DLL 带有 zimg 缺失标记：同样必须识别为不支持 HDR。
        write_fixture(
            &dir,
            "avfilter-11.dll",
            b"\x00hdr_vmaf_v1.1.8_3d0h\x00libvmaf was built without zimg support\x00",
        );
        assert!(!vmaf_hdr_models_supported(&ffmpeg));

        write_fixture(
            &dir,
            "avfilter-11.dll",
            b"\x00hdr_vmaf_v1.1.8_3d0h\x00libvmaf with zimg\x00",
        );
        assert!(vmaf_hdr_models_supported(&ffmpeg));

        write_fixture(
            &dir,
            "LIBAVFILTER-12.DLL",
            b"\x00libvmaf was built without zimg support\x00",
        );
        assert!(!vmaf_hdr_models_supported(&ffmpeg));
    }

    /// 4K AUTO 原始 bug 复现：只放 avfilter-11.dll，模型表必须被发现并选中 4K V1。
    #[test]
    fn vmaf_avfilter_dll_only_resolves_4k_auto_v1_like_3fui() {
        let dir = TempDir::new("vmaf-win-4k-v1");
        let ffmpeg = write_fixture(&dir, "ffmpeg.exe", b"\x00no model strings in exe\x00");
        write_fixture(
            &dir,
            "avfilter-11.dll",
            b"\x00libvmaf=version=vmaf_v0.6.1:model=vmaf_v1.0.16_3d0h\x00\
              vmaf_v1.0.16_5d0h\x00vmaf_v1.0.16_1d5h_2160\x00vmaf_v1.0.16_3d0h_2160\x00\
              vmaf_v1.0.16_hfr_3d0h_2160\x00vmaf_4k_v0.6.1neg\x00vmaf_neg\x00",
        );
        let names = vmaf_model_names(&ffmpeg);
        assert!(names.iter().any(|m| m == "vmaf_v1.0.16_1d5h_2160"));
        assert!(names.iter().any(|m| m == "vmaf_4k_v0.6.1neg"));

        let items = build_vmaf_model_items(&names, false);
        let (selected, note) = select_auto_vmaf_model(&items, 3840, 2160, 25.0, false)
            .expect("仅 avfilter-11.dll 提供 4K V1 时 AUTO 应成功");
        assert_eq!(selected.model.label, "vmaf_v1.0.16_1d5h_2160");
        assert_eq!(selected.display_text(), "V1 · 4K · 1.5H");
        assert_eq!(note, "AUTO → V1 · 4K · 1.5H（vmaf_v1.0.16_1d5h_2160）");
    }

    /// 确无 4K V1 时按 3FUI 回退同档 V0 NEG（并保留 notes），不改用非 4K 模型。
    #[test]
    fn vmaf_avfilter_dll_only_4k_auto_falls_back_to_4k_v0_neg() {
        let dir = TempDir::new("vmaf-win-4k-neg");
        let ffmpeg = write_fixture(&dir, "ffmpeg.exe", b"\x00ffmpeg\x00");
        write_fixture(
            &dir,
            "avfilter-11.dll",
            b"\x00vmaf_v0.6.1\x00vmaf_v0.6.1neg\x00vmaf_4k_v0.6.1neg\x00\
              vmaf_v1.0.16_3d0h\x00vmaf_v1.0.16_hfr_3d0h\x00",
        );
        let names = vmaf_model_names(&ffmpeg);
        let items = build_vmaf_model_items(&names, false);
        let (selected, note) = select_auto_vmaf_model(&items, 3840, 2160, 25.0, false)
            .expect("同档无 V1 应回退 4K V0 NEG");
        assert_eq!(selected.model.label, "vmaf_4k_v0.6.1neg");
        assert_eq!(
            note,
            "AUTO → V0 · 4K（vmaf_4k_v0.6.1neg）；同分辨率缺少适用 V1，已回退 V0 NEG"
        );

        // 只有非 4K 模型时保持报错，不擅自放宽到非 4K 档。
        let dir = TempDir::new("vmaf-win-no-4k");
        let ffmpeg = write_fixture(&dir, "ffmpeg.exe", b"\x00ffmpeg\x00");
        write_fixture(
            &dir,
            "avfilter-11.dll",
            b"\x00vmaf_v0.6.1neg\x00vmaf_v1.0.16_3d0h\x00vmaf_v1.0.16_hfr_3d0h\x00",
        );
        let items = build_vmaf_model_items(&vmaf_model_names(&ffmpeg), false);
        let error = select_auto_vmaf_model(&items, 3840, 2160, 25.0, false)
            .expect_err("没有同档模型应保持失败");
        assert_eq!(
            error,
            "未找到4K档适用的 V1 或 V0 NEG 模型。请刷新模型列表、更新 FFmpeg 或手动选择模型。"
        );
    }

    #[test]
    fn scoop_shim_metadata_parser_handles_quotes_whitespace_relative_and_bad_lines() {
        assert_eq!(
            parse_scoop_shim_path(
                "\u{feff}  PATH = \"  C:\\Program Files\\FFmpeg 8\\bin\\ffmpeg.exe  \"  \r\nargs = \"-version\"\r\n"
            ),
            Some("C:\\Program Files\\FFmpeg 8\\bin\\ffmpeg.exe".to_owned())
        );
        assert_eq!(
            parse_scoop_shim_path(" \tPaTh\t=\t../bin with space/ffmpeg.exe  \n"),
            Some("../bin with space/ffmpeg.exe".to_owned())
        );
        assert_eq!(
            parse_scoop_shim_path(
                "not a key value line\nbad.path = \"wrong.exe\"\npath = \"ok.exe\"\n"
            ),
            Some("ok.exe".to_owned())
        );
        for bad in [
            "",
            "args = \"ffmpeg.exe\"\n",
            "path = \"\"\n",
            "path = \"   \"\n",
            "path = \"unterminated\n",
            "path = C:\\no-closing-quote\"\n",
            "path = \"C:\\bad\"quote.exe\"\n",
            "path = \n",
        ] {
            assert_eq!(
                parse_scoop_shim_path(bad),
                None,
                "坏元数据应安全忽略：{bad:?}"
            );
        }
    }

    #[test]
    fn vmaf_scoop_shim_scans_original_and_target_models_for_4k_auto_and_hdr() {
        let dir = TempDir::new("vmaf-scoop-shim");
        let shims = dir.path().join("shims");
        let shim_exe = write_nested_fixture(&shims, "ffmpeg.exe", b"MZ shim launcher, no models");
        mark_executable(&shim_exe);
        // 原始 launcher 同目录的模型也必须保留扫描，不能被同名目标的库覆盖/去重掉。
        write_nested_fixture(&shims, "avfilter-shim-only.dll", b"\x00vmaf_b_v0.6.3\x00");
        let target = write_nested_fixture(
            dir.path(),
            "apps/ffmpeg/current/bin/ffmpeg.exe",
            b"MZ target\x00vmaf_v1.0.16_1d5h_2160\x00",
        );
        mark_executable(&target);
        let target_lib = write_nested_fixture(
            dir.path(),
            "apps/ffmpeg/current/bin/avfilter-11.dll",
            b"\x00vmaf_v1.0.16_3d0h\x00vmaf_4k_v0.6.1neg\x00",
        );
        write_nested_fixture(
            &shims,
            "ffmpeg.shim",
            format!("path = \"{}\"\r\nargs = \"\"\r\n", target.display()).as_bytes(),
        );

        let names = vmaf_model_names(&shim_exe);
        assert_eq!(
            names,
            vec![
                "vmaf_4k_v0.6.1neg".to_owned(),
                "vmaf_b_v0.6.3".to_owned(),
                "vmaf_v1.0.16_1d5h_2160".to_owned(),
                "vmaf_v1.0.16_3d0h".to_owned(),
            ],
            "应合并原始 launcher 目录、目标 exe 与目标目录模型库"
        );
        let items = build_vmaf_model_items(&names, false);
        let (selected, note) = select_auto_vmaf_model(&items, 3840, 2160, 25.0, false)
            .expect("shim 解析到目标后应可选 4K V1");
        assert_eq!(selected.model.label, "vmaf_v1.0.16_1d5h_2160");
        assert_eq!(selected.display_text(), "V1 · 4K · 1.5H");
        assert_eq!(note, "AUTO → V1 · 4K · 1.5H（vmaf_v1.0.16_1d5h_2160）");

        // vmaf_hdr_models_supported 必须与模型扫描共用根：目标目录 DLL 的 zimg 标记不能被漏扫。
        assert!(vmaf_hdr_models_supported(&shim_exe));
        std::fs::write(
            &target_lib,
            b"\x00vmaf_4k_v0.6.1neg\x00libvmaf was built without zimg support\x00",
        )
        .unwrap();
        assert!(!vmaf_hdr_models_supported(&shim_exe));
    }

    #[test]
    fn vmaf_scoop_shim_can_fall_back_to_4k_v0_neg_from_target_library() {
        let dir = TempDir::new("vmaf-scoop-neg");
        let shims = dir.path().join("shims");
        let shim_exe = write_nested_fixture(&shims, "ffmpeg.exe", b"MZ launcher");
        mark_executable(&shim_exe);
        let target = write_nested_fixture(
            dir.path(),
            "apps/ffmpeg/bin/ffmpeg.exe",
            b"MZ target without model table",
        );
        mark_executable(&target);
        write_nested_fixture(
            dir.path(),
            "apps/ffmpeg/bin/avfilter-11.dll",
            b"\x00vmaf_v0.6.1\x00vmaf_v1.0.16_3d0h\x00vmaf_4k_v0.6.1neg\x00",
        );
        std::fs::write(
            shims.join("ffmpeg.exe.shim"),
            format!("path = \"{}\"\n", target.display()),
        )
        .unwrap();

        let names = vmaf_model_names(&shim_exe);
        assert_eq!(
            names,
            vec![
                "vmaf_4k_v0.6.1neg".to_owned(),
                "vmaf_v0.6.1".to_owned(),
                "vmaf_v1.0.16_3d0h".to_owned(),
            ]
        );
        let items = build_vmaf_model_items(&names, false);
        let (selected, note) = select_auto_vmaf_model(&items, 3840, 2160, 25.0, false)
            .expect("没有 4K V1 时应从 shim 目标库回退 4K V0 NEG");
        assert_eq!(selected.model.label, "vmaf_4k_v0.6.1neg");
        assert_eq!(
            note,
            "AUTO → V0 · 4K（vmaf_4k_v0.6.1neg）；同分辨率缺少适用 V1，已回退 V0 NEG"
        );
    }

    #[test]
    fn vmaf_scoop_shim_accepts_relative_spaced_quoted_path_and_filename_shim_fallback() {
        let dir = TempDir::new("vmaf-scoop-format");
        let shims = dir.path().join("shims");
        let shim_exe = write_nested_fixture(&shims, "ffmpeg.exe", b"MZ launcher");
        mark_executable(&shim_exe);
        let target = write_nested_fixture(
            dir.path(),
            "apps/ffmpeg 8/bin with spaces/ffmpeg.exe",
            b"\x00vmaf_v1.0.16_5d0h\x00",
        );
        mark_executable(&target);
        let relative = Path::new("..")
            .join("apps")
            .join("ffmpeg 8")
            .join("bin with spaces")
            .join("ffmpeg.exe");
        std::fs::write(
            shims.join("ffmpeg.shim"),
            format!(
                "\u{feff}  # scoop shim\r\nPATH = \"{}\"\r\n",
                relative.display()
            ),
        )
        .unwrap();
        assert_eq!(
            vmaf_model_names(&shim_exe),
            vec!["vmaf_v1.0.16_5d0h".to_owned()],
            "相对路径应以 launcher/.shim 所在目录为基准解析"
        );

        std::fs::remove_file(shims.join("ffmpeg.shim")).unwrap();
        std::fs::write(
            shims.join("FFMPEG.EXE.SHIM"),
            format!("path =   {}\n", target.display()),
        )
        .unwrap();
        assert_eq!(
            vmaf_model_names(&shim_exe),
            vec!["vmaf_v1.0.16_5d0h".to_owned()],
            "ffmpeg.exe.shim 别名元数据应可用"
        );
    }

    #[test]
    fn vmaf_scoop_shim_ignores_missing_malformed_or_non_executable_targets() {
        let dir = TempDir::new("vmaf-scoop-bad");
        let shims = dir.path().join("shims");
        let shim_exe = write_nested_fixture(&shims, "ffmpeg.exe", b"MZ launcher");
        mark_executable(&shim_exe);
        let missing = dir.path().join("apps/missing/ffmpeg.exe");
        std::fs::write(
            shims.join("ffmpeg.shim"),
            format!("path = \"{}\"\n", missing.display()),
        )
        .unwrap();
        assert!(vmaf_model_names(&shim_exe).is_empty());

        let not_a_file = dir.path().join("apps/directory-only/ffmpeg.exe");
        std::fs::create_dir_all(&not_a_file).unwrap();
        write_nested_fixture(&not_a_file, "avfilter-11.dll", b"\x00vmaf_v9.9.9\x00");
        std::fs::write(
            shims.join("ffmpeg.shim"),
            format!("path = \"{}\"\n", not_a_file.display()),
        )
        .unwrap();
        assert!(
            vmaf_model_names(&shim_exe).is_empty(),
            "目录不能当作可执行目标"
        );

        for malformed in [
            "path = \"".to_owned() + &missing.display().to_string(),
            "path = \"\"\nother = 1\n".to_owned(),
            "not a valid line\n".to_owned(),
        ] {
            std::fs::write(shims.join("ffmpeg.shim"), malformed).unwrap();
            assert!(
                vmaf_model_names(&shim_exe).is_empty(),
                "坏 shim 应安全回退为只扫描原始 launcher"
            );
            assert!(vmaf_hdr_models_supported(&shim_exe));
        }
    }

    #[test]
    fn vmaf_model_scan_follows_symlink_alias_to_runtime_directory() {
        let dir = TempDir::new("vmaf-symlink");
        let real_bin = dir.path().join("real-bin");
        let real_exe =
            write_nested_fixture(&real_bin, "ffmpeg.exe", b"\x00vmaf_v1.0.16_3d0h_2160\x00");
        mark_executable(&real_exe);
        write_nested_fixture(&real_bin, "avfilter-11.dll", b"\x00vmaf_4k_v0.6.1neg\x00");
        let alias_dir = dir.path().join("alias-bin");
        let alias = alias_dir.join("ffmpeg.exe");
        #[cfg(unix)]
        {
            std::fs::create_dir_all(&alias_dir).unwrap();
            std::os::unix::fs::symlink(&real_exe, &alias).expect("创建 Unix symlink 失败");
        }
        #[cfg(windows)]
        {
            std::fs::create_dir_all(&alias_dir).unwrap();
            if let Err(file_error) = std::os::windows::fs::symlink_file(&real_exe, &alias) {
                // 无 symlink 权限时改用无需管理员的目录 junction（reparse point）验证 canonicalize。
                std::fs::remove_dir_all(&alias_dir).unwrap();
                let created = std::process::Command::new("cmd")
                    .args(["/C", "mklink", "/J"])
                    .arg(&alias_dir)
                    .arg(&real_bin)
                    .status()
                    .is_ok_and(|status| status.success());
                if !created {
                    eprintln!(
                        "跳过 symlink/junction 集成断言：无法创建测试链接（symlink: {file_error}）"
                    );
                    return;
                }
            }
        }
        assert_eq!(
            vmaf_model_names(&alias),
            vec![
                "vmaf_4k_v0.6.1neg".to_owned(),
                "vmaf_v1.0.16_3d0h_2160".to_owned(),
            ],
            "symlink 别名应解析到真实目标目录并扫描其运行库"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn vmaf_model_names_scans_unix_shared_libraries() {
        for (file, model) in [
            ("libavfilter.so.12", "vmaf_v1.0.16_3d0h_2160"),
            ("libvmaf.so.3.0.0", "vmaf_4k_v0.6.1neg"),
            ("libavfilter.10.dylib", "hdr_vmaf_v1.1.8_3d0h_2160"),
            ("libvmaf.3.dylib", "vmaf_v1.0.16_5d0h"),
        ] {
            let dir = TempDir::new("vmaf-unix-lib");
            let ffmpeg = write_fixture(&dir, "ffmpeg", b"\x00ffmpeg\x00");
            write_fixture(&dir, file, format!("\x00{model}\x00").as_bytes());
            assert_eq!(
                vmaf_model_names(&ffmpeg),
                vec![model.to_owned()],
                "非 Windows 应扫描 {file}"
            );
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn vmaf_hdr_support_scans_unix_shared_library_for_zimg_flag() {
        let dir = TempDir::new("vmaf-unix-zimg");
        let ffmpeg = write_fixture(&dir, "ffmpeg", b"\x00ffmpeg\x00");
        write_fixture(
            &dir,
            "libavfilter.so.12",
            b"\x00libvmaf was built without zimg support\x00",
        );
        assert!(!vmaf_hdr_models_supported(&ffmpeg));
    }

    /// 可选真机测试：`FFMPEGFREEUI_RS_TEST_VMAF_FFMPEG=/path/to/ffmpeg` 时扫描真实新构建。
    #[test]
    fn vmaf_models_from_real_ffmpeg_if_configured() {
        let Ok(path) = std::env::var("FFMPEGFREEUI_RS_TEST_VMAF_FFMPEG") else {
            eprintln!("跳过：未设置 FFMPEGFREEUI_RS_TEST_VMAF_FFMPEG");
            return;
        };
        let path = PathBuf::from(path);
        let models = vmaf_model_names(&path);
        eprintln!("扫描到 {} 个 VMAF 模型：{:?}", models.len(), models);
        assert!(
            !models.is_empty(),
            "未从 {} 扫描到 VMAF 模型",
            path.display()
        );
        assert!(
            models.iter().any(|model| model.contains("v1.")),
            "应包含 VMAF v1 模型，实际：{models:?}"
        );
        assert!(
            models.iter().any(|model| model.starts_with("hdr_vmaf_")),
            "应包含 HDR VMAF 模型，实际：{models:?}"
        );
    }

    /// 可选真机诊断（兼容较旧共享构建）：`FFMPEGFREEUI_RS_TEST_VMAF_FFMPEG_DIAGNOSTIC`。
    #[test]
    fn vmaf_models_from_real_ffmpeg_diagnostic_if_configured() {
        let Ok(path) = std::env::var("FFMPEGFREEUI_RS_TEST_VMAF_FFMPEG_DIAGNOSTIC") else {
            eprintln!("跳过：未设置 FFMPEGFREEUI_RS_TEST_VMAF_FFMPEG_DIAGNOSTIC");
            return;
        };
        let path = PathBuf::from(path);
        let models = vmaf_model_names(&path);
        eprintln!(
            "诊断：{} → {} 个模型：{:?}；HDR zimg 支持={}",
            path.display(),
            models.len(),
            models,
            vmaf_hdr_models_supported(&path)
        );
        assert!(!models.is_empty(), "未扫描到任何 VMAF 模型");
    }
}
