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

/// 从 ffmpeg 可执行文件及其同目录的 libavfilter/libvmaf 运行库中提取内置 VMAF 模型名。
///
/// 与 3FUI 6.5.x 的实现一致：`ffmpeg -h filter=libvmaf` 只给出默认模型，
/// 模型列表需要扫描二进制中的模型字符串；Linux 下动态构建还可能把模型表放在
/// `libavfilter.so*` / `libvmaf.so*` 中，因此一并扫描。
///
/// 识别规则（与 3FUI 正则等价，纯字节扫描避免额外依赖）：
/// - 前缀 `vmaf_` 或 `hdr_vmaf_`（前面不能是字母/数字/下划线）；
/// - 名称中包含 `vX.Y.Z` 版本段（因此 `vmaf_neg`、`vmaf_saliency_map` 等不会误入）；
/// - 允许版本后继续跟 `_xxx` 后缀（如 `vmaf_v1.0.16_3d0h`）。
///
/// 结果去重、按名称排序；文件不存在/不可读/超过 256MB 时跳过。
pub fn vmaf_model_names(ffmpeg: &Path) -> Vec<String> {
    const MAX_FILE_SIZE: u64 = 256 * 1024 * 1024;
    let mut files: Vec<PathBuf> = Vec::new();
    if ffmpeg.is_file() {
        files.push(ffmpeg.to_path_buf());
    }
    if let Some(dir) = ffmpeg.parent() {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                let lower = name.to_ascii_lowercase();
                let looks_like_library =
                    lower.starts_with("libavfilter") || lower.starts_with("libvmaf");
                let dynamic =
                    lower.contains(".so") || lower.ends_with(".dll") || lower.ends_with(".dylib");
                if looks_like_library && dynamic {
                    files.push(path);
                }
            }
        }
    }
    let mut models: Vec<String> = Vec::new();
    for path in files {
        let Ok(meta) = std::fs::metadata(&path) else {
            continue;
        };
        if !meta.is_file() || meta.len() == 0 || meta.len() > MAX_FILE_SIZE {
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
    models.sort_by_key(|name| name.to_ascii_lowercase());
    models
}

/// 当前 ffmpeg 的 libvmaf 是否可能支持 HDR 模型（需要 zimg 做 PQ/HLG 转换）。
///
/// 有些构建把 HDR 模型名编进了二进制，但 libvmaf 未启用 zimg，运行时 HDR 模型会
/// 报 `libvmaf was built without zimg support`。这里通过扫描运行库中的该错误字符串
/// 判断（与 3FUI 的模型名扫描同一思路），避免自动选到不可用的 HDR 模型。
#[must_use]
pub fn vmaf_hdr_models_supported(ffmpeg: &Path) -> bool {
    const MAX_FILE_SIZE: u64 = 256 * 1024 * 1024;
    let mut files: Vec<PathBuf> = Vec::new();
    if ffmpeg.is_file() {
        files.push(ffmpeg.to_path_buf());
    }
    if let Some(dir) = ffmpeg.parent() {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
                    continue;
                };
                let lower = name.to_ascii_lowercase();
                if (lower.starts_with("libavfilter") || lower.starts_with("libvmaf"))
                    && (lower.contains(".so")
                        || lower.ends_with(".dll")
                        || lower.ends_with(".dylib"))
                {
                    files.push(path);
                }
            }
        }
    }
    let needle = b"libvmaf was built without zimg support";
    for path in files {
        let Ok(metadata) = std::fs::metadata(&path) else {
            continue;
        };
        if !metadata.is_file() || metadata.len() == 0 || metadata.len() > MAX_FILE_SIZE {
            continue;
        }
        if let Ok(bytes) = std::fs::read(&path) {
            if bytes.windows(needle.len()).any(|window| window == needle) {
                return false;
            }
        }
    }
    true
}

/// 在二进制内容里扫描 VMAF 模型名（见 [`vmaf_model_names`] 的规则）。
fn scan_model_names(bytes: &[u8]) -> Vec<String> {
    const PREFIX: &[u8] = b"vmaf_";
    const HDR_PREFIX: &[u8] = b"hdr_vmaf_";
    let mut found: Vec<String> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        let (prefix_len, start) = if bytes[i..].starts_with(HDR_PREFIX) {
            (HDR_PREFIX.len(), i)
        } else if bytes[i..].starts_with(PREFIX) {
            // `hdr_vmaf_` 内部的 `vmaf_` 不重复识别（上面已作为独立前缀处理）。
            let in_hdr = i >= 4 && &bytes[i - 4..i] == b"hdr_";
            if in_hdr {
                i += PREFIX.len();
                continue;
            }
            (PREFIX.len(), i)
        } else {
            i += 1;
            continue;
        };
        let boundary_ok = start == 0 || {
            let prev = bytes[start - 1];
            !(prev.is_ascii_alphanumeric() || prev == b'_')
        };
        if !boundary_ok {
            i += prefix_len;
            continue;
        }
        let mut end = i + prefix_len;
        while end < bytes.len()
            && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_' || bytes[end] == b'.')
            && end - i < 96
        {
            end += 1;
        }
        if end > i + prefix_len {
            if let Ok(candidate) = std::str::from_utf8(&bytes[i..end]) {
                if let Some(model) = normalize_model_name(candidate) {
                    if !found.iter().any(|m| m == &model) {
                        found.push(model);
                    }
                }
            }
        }
        i = end.max(i + 1);
    }
    found
}

/// 把二进制中命中的候选名规范化为 3FUI 正则实际匹配的模型名。
///
/// 例如字节里出现 `vmaf_v0.6.1.json` 时，3FUI 正则只匹配到 `vmaf_v0.6.1`；
/// 版本号后只允许 `_xxx` 组后缀（`vmaf_v1.0.16_3d0h`），遇到 `.` 等字符即截断。
/// 不含完整 `vX.Y.Z` 版本段的候选（`vmaf_neg`、`vmaf_saliency_map`）返回 `None`。
fn normalize_model_name(name: &str) -> Option<String> {
    let bytes = name.as_bytes();
    let mut index = 0usize;
    while index < bytes.len() {
        if bytes[index] != b'v' && bytes[index] != b'V' {
            index += 1;
            continue;
        }
        let mut cursor = index + 1;
        let mut digits = 0;
        let mut groups = 0;
        while cursor < bytes.len() {
            if bytes[cursor].is_ascii_digit() {
                digits += 1;
                cursor += 1;
            } else if bytes[cursor] == b'.' && digits > 0 && groups < 2 {
                groups += 1;
                digits = 0;
                cursor += 1;
            } else {
                break;
            }
        }
        if groups != 2 || digits == 0 {
            index += 1;
            continue;
        }
        // 版本号后先允许直接粘连的字母数字（如 `vmaf_v0.6.1neg`），再允许若干 `_xxx` 组
        // （如 `vmaf_v1.0.16_3d0h`）；遇到 `.` 等字符即截断（与 3FUI 正则等价）。
        let mut end = cursor;
        while end < bytes.len() && bytes[end].is_ascii_alphanumeric() {
            end += 1;
        }
        loop {
            if end >= bytes.len() || bytes[end] != b'_' {
                break;
            }
            let mut run = end + 1;
            while run < bytes.len() && bytes[run].is_ascii_alphanumeric() {
                run += 1;
            }
            if run == end + 1 {
                break;
            }
            end = run;
        }
        return Some(name[..end].to_owned());
    }
    None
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
mod tests {
    use super::test_support::{write_fake_exe, TempDir};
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

    #[test]
    fn vmaf_hdr_support_detects_missing_zimg() {
        let dir =
            std::env::temp_dir().join(format!("ffmpegfreeui-rs-vmaf-hdr-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("创建目录");
        let ffmpeg = dir.join("ffmpeg");
        std::fs::write(&ffmpeg, b"\x00libvmaf was built without zimg support\x00")
            .expect("写假 ffmpeg");
        assert!(!vmaf_hdr_models_supported(&ffmpeg));
        std::fs::write(&ffmpeg, b"\x00libvmaf with zimg\x00").expect("写假 ffmpeg");
        assert!(vmaf_hdr_models_supported(&ffmpeg));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vmaf_model_names_reads_fake_ffmpeg_binary() {
        let dir =
            std::env::temp_dir().join(format!("ffmpegfreeui-rs-vmaf-scan-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("创建目录");
        let ffmpeg = dir.join("ffmpeg");
        std::fs::write(
            &ffmpeg,
            b"\x00vmaf_v0.6.1\x00vmaf_v1.0.16_3d0h\x00hdr_vmaf_v1.1.8_3d0h\x00",
        )
        .expect("写假 ffmpeg");
        let models = vmaf_model_names(&ffmpeg);
        assert!(models.iter().any(|model| model == "vmaf_v1.0.16_3d0h"));
        assert!(models.iter().any(|model| model == "hdr_vmaf_v1.1.8_3d0h"));
        // 排序结果稳定（忽略大小写）。
        let mut sorted = models.clone();
        sorted.sort_by_key(|name| name.to_ascii_lowercase());
        assert_eq!(models, sorted);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 可选真机测试：`FFMPEGFREEUI_RS_TEST_VMAF_FFMPEG=/path/to/ffmpeg` 时扫描真实构建。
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
