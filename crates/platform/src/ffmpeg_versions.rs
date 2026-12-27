//! 平台 FFmpeg 多版本扫描、检测与按功能解析。
//!
//! 提供 `ScanContext`、`FfmpegVersionEntry`、`scan`、`detect_directory`、
//! `resolve_feature` 与 `resolve_queue_programs`（自定义目录、功能分配与回退）。
//!
//! 行为要点：
//! - 扫描候选分为「当前目录 / 环境变量 / 自定义」三组并去重；
//! - 检测按 ffmpeg → ffprobe → ffplay 顺序运行 `-version`（5 秒/组件），最多 4 个目录并发；
//! - 取消/超时终止整个子进程树；
//! - 功能显式分配直接返回 `<目录>/<组件>`（不校验存在、不回退），否则非主要功能复用
//!   主要编码目录中存在的组件，最后走系统查找（程序目录 → PATH → 常见路径 → 裸组件名）。

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use ffmpegfreeui_rs_core::ffmpeg::{
    ALL_FFMPEG_FEATURES, FeaturePrograms, FeatureProgramsTable, FfmpegComponent, FfmpegFeature,
};
use ffmpegfreeui_rs_core::settings::FfmpegVersionSettings;

use crate::ffmpeg::{FfmpegPaths, SystemSearchDirs, is_executable_file, system_lookup_executable};
use crate::process::{
    ChildHandle, LineEvent, ProcessError, ProcessRunner, SpawnSpec, SystemProcessRunner,
};

/// 单个组件 `-version` 检测的超时。
pub const VERSION_TIMEOUT: Duration = Duration::from_secs(5);

/// 扫描候选目录的最大并发检测数。
pub const MAX_SCAN_CONCURRENCY: usize = 4;

/// 终止子进程树时的宽限期（之后升级为强杀）。
const TERMINATE_GRACE: Duration = Duration::from_millis(200);

/// 进程退出后等待输出读取线程排空管道的上限。
const READER_DRAIN_GRACE: Duration = Duration::from_secs(1);

/// 轮询子进程退出/取消标志的间隔。
const WAIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// 组件顺序固定为 ffmpeg、ffprobe、ffplay（与上游一致）。
const COMPONENT_ORDER: [FfmpegComponent; 3] = [
    FfmpegComponent::Ffmpeg,
    FfmpegComponent::Ffprobe,
    FfmpegComponent::Ffplay,
];

// ---------------------------------------------------------------------------
// 数据模型
// ---------------------------------------------------------------------------

/// 扫描结果的来源分组（显示顺序：当前目录 → 环境变量 → 自定义）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionGroup {
    /// 当前目录（`cwd`、程序目录与便携 `exe_dir/ffmpeg`）。
    CurrentDir,
    /// 进程 `PATH` 中的目录。
    Environment,
    /// 用户自定义目录（含已分配但不在自定义列表的孤儿目录）。
    Custom,
}

impl VersionGroup {
    /// 分组显示名称。
    pub fn title(self) -> &'static str {
        match self {
            Self::CurrentDir => "当前目录",
            Self::Environment => "环境变量",
            Self::Custom => "自定义",
        }
    }
}

/// 一个候选目录的扫描结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FfmpegVersionEntry {
    /// 规范化后的目录字符串（显示/匹配用；不 canonicalize）。
    pub folder: String,
    /// 来源分组。
    pub group: VersionGroup,
    /// 版本 token（`None` = 未读到版本：无组件或组件均失败）。
    pub version: Option<String>,
    /// 目录中存在的组件（ffmpeg、ffprobe、ffplay 顺序）。
    pub components: Vec<FfmpegComponent>,
    /// 是否共享构建（`--enable-shared`，不区分大小写）。
    pub shared: bool,
    /// 是否可用（等价于 `version.is_some()`）。
    pub available: bool,
}

impl FfmpegVersionEntry {
    /// 版本显示文本：无组件→「未找到组件」；有组件无版本→「无法读取版本」；否则版本 token。
    pub fn version_text(&self) -> &str {
        if self.components.is_empty() {
            "未找到组件"
        } else {
            self.version.as_deref().unwrap_or("无法读取版本")
        }
    }
}

/// 扫描上下文（生产由 [`ScanContext::from_env`] 构造；测试注入）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanContext {
    /// 进程 `PATH`（Windows 仅进程层）。
    pub env_path: Option<OsString>,
    /// 当前工作目录。
    pub cwd: PathBuf,
    /// 应用程序所在目录。
    pub exe_dir: PathBuf,
}

impl ScanContext {
    /// 从当前进程环境读取 `PATH`、当前目录与可执行文件所在目录。
    pub fn from_env() -> Self {
        let cwd = std::env::current_dir().unwrap_or_default();
        let exe_dir = std::env::current_exe()
            .ok()
            .and_then(|path| path.parent().map(Path::to_path_buf))
            .unwrap_or_default();
        Self {
            env_path: std::env::var_os("PATH"),
            cwd,
            exe_dir,
        }
    }
}

/// 扫描候选目录（有序、去重、已规范化）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanCandidate {
    /// 规范化后的目录。
    pub dir: String,
    /// 来源分组。
    pub group: VersionGroup,
}

/// 扫描整体错误（单个目录/组件失败不会产生错误）。
#[derive(Debug, thiserror::Error)]
pub enum ScanError {
    /// 扫描被取消；调用方应静默丢弃结果。
    #[error("扫描已取消")]
    Cancelled,
    /// 无法创建工作线程等极端错误。
    #[error("无法启动扫描工作线程：{0}")]
    Worker(String),
}

// ---------------------------------------------------------------------------
// 路径规范化与比较
// ---------------------------------------------------------------------------

/// 规范化文件夹路径（对应上游 `规范文件夹路径`）。
///
/// 规则：空/仅空白→`""`；trim 并去掉首尾双引号；展开环境变量（Windows `%NAME%`、
/// Unix `$NAME`/`${NAME}`，未定义保留原样，不展开 `~`）；相对路径按当前目录绝对化
/// （不要求存在）；去掉末尾目录分隔符但保留根目录；不 canonicalize 符号链接；
/// 无法绝对化时返回 `""`。
pub fn normalize_folder_path(value: &str) -> String {
    if value.trim().is_empty() {
        return String::new();
    }
    let trimmed = value.trim().trim_matches('"').trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let windows = cfg!(windows);
    let expanded = expand_env_vars(trimmed, windows, |name| std::env::var(name).ok());
    let expanded = expanded.trim();
    if expanded.is_empty() {
        return String::new();
    }
    let absolute = match std::path::absolute(expanded) {
        Ok(path) => path,
        Err(_) => return String::new(),
    };
    let text = absolute.to_string_lossy();
    if text.contains('\0') {
        return String::new();
    }
    strip_trailing_separators(&text, windows)
}

/// 展开环境变量（`windows` 显式传入便于在任意平台单测两套规则）。
fn expand_env_vars(input: &str, windows: bool, env: impl Fn(&str) -> Option<String>) -> String {
    if windows {
        expand_windows_env_vars(input, &env)
    } else {
        expand_unix_env_vars(input, &env)
    }
}

fn is_valid_unix_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(ch) if ch.is_ascii_alphabetic() || ch == '_' => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Unix：`$NAME` / `${NAME}`；未定义或非法名原样保留。
fn expand_unix_env_vars(input: &str, env: &dyn Fn(&str) -> Option<String>) -> String {
    let mut output = String::with_capacity(input.len());
    let mut index = 0usize;
    while index < input.len() {
        if !input[index..].starts_with('$') {
            let ch = input[index..].chars().next().expect("index 位于字符边界");
            output.push(ch);
            index += ch.len_utf8();
            continue;
        }
        // ${NAME}
        if input[index + 1..].starts_with('{') {
            if let Some(close_offset) = input[index + 2..].find('}') {
                let name_end = index + 2 + close_offset;
                let end = name_end + 1;
                let name = &input[index + 2..name_end];
                if is_valid_unix_env_name(name) {
                    if let Some(value) = env(name) {
                        output.push_str(&value);
                    } else {
                        output.push_str(&input[index..end]);
                    }
                } else {
                    output.push_str(&input[index..end]);
                }
                index = end;
                continue;
            }
            output.push('$');
            index += 1;
            continue;
        }
        // $NAME
        let mut end = index + 1;
        let mut first = true;
        while end < input.len() {
            let ch = input[end..].chars().next().expect("index 位于字符边界");
            let valid = if first {
                ch.is_ascii_alphabetic() || ch == '_'
            } else {
                ch.is_ascii_alphanumeric() || ch == '_'
            };
            if !valid {
                break;
            }
            first = false;
            end += ch.len_utf8();
        }
        if end == index + 1 {
            output.push('$');
            index += 1;
            continue;
        }
        let name = &input[index + 1..end];
        if let Some(value) = env(name) {
            output.push_str(&value);
        } else {
            output.push_str(&input[index..end]);
        }
        index = end;
    }
    output
}

/// Windows：`%NAME%`；未定义原样保留，空名 `%%` 原样保留。
fn expand_windows_env_vars(input: &str, env: &dyn Fn(&str) -> Option<String>) -> String {
    let mut output = String::with_capacity(input.len());
    let mut index = 0usize;
    while index < input.len() {
        if !input[index..].starts_with('%') {
            let ch = input[index..].chars().next().expect("index 位于字符边界");
            output.push(ch);
            index += ch.len_utf8();
            continue;
        }
        if let Some(close_offset) = input[index + 1..].find('%') {
            let name_end = index + 1 + close_offset;
            let end = name_end + 1;
            let name = &input[index + 1..name_end];
            if !name.is_empty() {
                if let Some(value) = env(name) {
                    output.push_str(&value);
                } else {
                    output.push_str(&input[index..end]);
                }
            } else {
                output.push_str(&input[index..end]);
            }
            index = end;
            continue;
        }
        output.push('%');
        index += 1;
    }
    output
}

/// 去掉末尾目录分隔符，但保留根目录（`/`、`C:\`、UNC 共享根）。
fn strip_trailing_separators(path: &str, windows: bool) -> String {
    let is_separator = |ch: char| ch == '/' || (windows && ch == '\\');
    let mut end = path.len();
    while end > 0 {
        let Some(ch) = path[..end].chars().next_back() else {
            break;
        };
        if !is_separator(ch) || is_root_prefix(&path[..end], windows) {
            break;
        }
        end -= ch.len_utf8();
    }
    path[..end].to_owned()
}

fn is_root_prefix(prefix: &str, windows: bool) -> bool {
    if !windows {
        return prefix == "/";
    }
    if prefix == "\\" || prefix == "/" {
        return true;
    }
    let bytes = prefix.as_bytes();
    if bytes.len() == 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
    {
        return true;
    }
    let is_unc = prefix.starts_with("\\\\") || prefix.starts_with("//");
    if is_unc {
        // 去掉末尾分隔符后，`\\server\share` 形态（共享根）应保留末尾分隔符。
        let without_trailing = prefix.trim_end_matches(['\\', '/']);
        let rest = without_trailing.trim_start_matches(['\\', '/']);
        let separators = rest.chars().filter(|ch| *ch == '\\' || *ch == '/').count();
        return separators == 1;
    }
    false
}

/// 目录比较键：Unix 精确比较；Windows 忽略大小写并统一分隔符（上游 OrdinalIgnoreCase 适配）。
fn folder_key(dir: &str, windows: bool) -> String {
    let trimmed = dir.trim();
    if windows {
        trimmed.replace('/', "\\").to_lowercase()
    } else {
        trimmed.to_owned()
    }
}

fn folder_eq(left: &str, right: &str, windows: bool) -> bool {
    folder_key(left, windows) == folder_key(right, windows)
}

fn path_text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

/// 目录中含有的可执行组件（按 ffmpeg → ffprobe → ffplay 顺序）。
fn components_in_dir(dir: &Path) -> Vec<FfmpegComponent> {
    COMPONENT_ORDER
        .iter()
        .copied()
        .filter(|component| is_executable_file(&dir.join(component.file_name())))
        .collect()
}

// ---------------------------------------------------------------------------
// 自定义目录识别
// ---------------------------------------------------------------------------

/// 识别用户添加/拖入的路径（对应上游 `识别自定义目录`）。
///
/// 每个输入可为目录或文件（文件取父目录）；检查 `<目录>` 与 `<目录>/bin`，
/// 只收集实际含可执行组件的目录；去重并保持输入顺序；不检查版本/可用性。
pub fn identify_custom_dirs(paths: &[String]) -> Vec<String> {
    let windows = cfg!(windows);
    let mut seen: Vec<String> = Vec::new();
    let mut identified: Vec<String> = Vec::new();
    for value in paths {
        let normalized = normalize_folder_path(value);
        if normalized.is_empty() {
            continue;
        }
        let mut directory = PathBuf::from(&normalized);
        if directory.is_file() {
            match directory.parent() {
                Some(parent) => directory = parent.to_path_buf(),
                None => continue,
            }
        }
        if !directory.is_dir() {
            continue;
        }
        for candidate in [directory.clone(), directory.join("bin")] {
            if components_in_dir(&candidate).is_empty() {
                continue;
            }
            let text = normalize_folder_path(&path_text(&candidate));
            if text.is_empty() {
                continue;
            }
            if seen
                .iter()
                .any(|existing| folder_eq(existing, &text, windows))
            {
                continue;
            }
            seen.push(text.clone());
            identified.push(text);
        }
    }
    identified
}

// ---------------------------------------------------------------------------
// 扫描候选
// ---------------------------------------------------------------------------

/// 构造有序、去重的扫描候选（对应上游「当前目录 / 环境变量 / 自定义」三组）。
///
/// 分组覆盖规则严格对齐上游 `添加候选目录`：同一目录只出现一次；`custom_dirs` 来源
/// 覆盖分组为 `true`，因此同目录在 cwd/程序目录/PATH 与自定义列表中都出现时改为自定义；
/// 已分配但不在自定义列表的孤儿目录覆盖分组为 `false`，不改变已有分组，新目录归自定义组
/// 并排在自定义列表之后（稳定顺序=功能枚举顺序）。
pub fn scan_candidates(
    settings: &FfmpegVersionSettings,
    context: &ScanContext,
) -> Vec<ScanCandidate> {
    let windows = cfg!(windows);
    let mut raw: Vec<ScanCandidate> = Vec::new();
    let mut add_candidate =
        |value: &str, group: VersionGroup, keep_empty: bool, override_group: bool| {
            let dir = normalize_folder_path(value);
            if dir.is_empty() {
                return;
            }
            if !keep_empty && components_in_dir(Path::new(&dir)).is_empty() {
                return;
            }
            if let Some(existing) = raw
                .iter_mut()
                .find(|candidate| folder_eq(&candidate.dir, &dir, windows))
            {
                // 上游 `添加候选目录`：仅当新来源为自定义且 `覆盖分组` 为真时改为自定义；
                // 孤儿分配（`override_group=false`）不改变已有分组。
                if group == VersionGroup::Custom && override_group {
                    existing.group = VersionGroup::Custom;
                }
                return;
            }
            raw.push(ScanCandidate { dir, group });
        };

    // 1) 当前目录：cwd、exe_dir，以及便携布局 exe_dir/ffmpeg（仅当含组件）。
    add_candidate(
        &path_text(&context.cwd),
        VersionGroup::CurrentDir,
        false,
        true,
    );
    add_candidate(
        &path_text(&context.exe_dir),
        VersionGroup::CurrentDir,
        false,
        true,
    );
    if !context.exe_dir.as_os_str().is_empty() {
        add_candidate(
            &path_text(&context.exe_dir.join("ffmpeg")),
            VersionGroup::CurrentDir,
            false,
            true,
        );
    }

    // 2) 环境变量：进程 PATH（Windows 仅进程层），只保留含组件的目录。
    if let Some(env_path) = &context.env_path {
        for dir in std::env::split_paths(env_path) {
            add_candidate(&path_text(&dir), VersionGroup::Environment, false, true);
        }
    }

    // 3) 自定义：custom_dirs 顺序（保留空/不存在目录）；再追加已分配孤儿目录。
    for dir in &settings.custom_dirs {
        add_candidate(dir, VersionGroup::Custom, true, true);
    }
    for feature in ALL_FFMPEG_FEATURES {
        if let Some(dir) = settings.assigned_dir(feature) {
            add_candidate(dir, VersionGroup::Custom, true, false);
        }
    }

    // 排序：非自定义保持候选加入顺序；自定义按 custom_dirs 顺序，孤儿目录排在最后。
    let custom_order: Vec<String> = settings
        .custom_dirs
        .iter()
        .map(|dir| normalize_folder_path(dir))
        .filter(|dir| !dir.is_empty())
        .collect();
    let mut non_custom = Vec::new();
    let mut custom = Vec::new();
    for candidate in raw {
        if candidate.group == VersionGroup::Custom {
            custom.push(candidate);
        } else {
            non_custom.push(candidate);
        }
    }
    custom.sort_by_key(|candidate| {
        custom_order
            .iter()
            .position(|dir| folder_eq(dir, &candidate.dir, windows))
            .unwrap_or(usize::MAX)
    });
    non_custom.extend(custom);
    non_custom
}

// ---------------------------------------------------------------------------
// 目录检测
// ---------------------------------------------------------------------------

/// 在合并输出中匹配行首 `^(?:ffmpeg|ffprobe|ffplay) version\s+(\S+)`，返回版本 token。
fn parse_version_token(output: &str) -> Option<&str> {
    let prefixes = ["ffmpeg version", "ffprobe version", "ffplay version"];
    let mut line_start = 0usize;
    loop {
        let line = &output[line_start..];
        for prefix in prefixes {
            if let Some(rest) = line.strip_prefix(prefix)
                && rest.starts_with(char::is_whitespace)
            {
                let trimmed = rest.trim_start_matches(char::is_whitespace);
                if let Some(token) = trimmed.split_whitespace().next() {
                    return Some(token);
                }
            }
        }
        match output[line_start..].find('\n') {
            Some(offset) => line_start += offset + 1,
            None => break,
        }
    }
    None
}

fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|flag| flag.load(Ordering::Relaxed))
}

/// 排空一个输出通道；返回通道是否已断开（读取线程结束且管道 EOF）。
fn drain_events(receiver: &Receiver<LineEvent>, output: &mut String) -> bool {
    loop {
        match receiver.try_recv() {
            Ok(event) => {
                output.push_str(event.text());
                output.push('\n');
            }
            Err(TryRecvError::Empty) => return false,
            Err(TryRecvError::Disconnected) => return true,
        }
    }
}

/// Unix：向子进程所在的独立进程组补一次 SIGKILL（清理包装器留下的后代）。
#[cfg(unix)]
fn force_kill_process_group(pid: u32) {
    // SAFETY: kill(2) 是异步信号安全系统调用；负 pid 表示向进程组发送 SIGKILL。
    unsafe {
        let _ = libc::kill(-(pid as i32), libc::SIGKILL);
    }
}

/// Windows：子进程退出后由 `ChildHandle` 的 Job Object（KILL_ON_JOB_CLOSE）回收后代。
#[cfg(not(unix))]
fn force_kill_process_group(_pid: u32) {}

fn terminate_and_cleanup(child: &mut ChildHandle, pid: u32) {
    let _ = child.terminate_tree(TERMINATE_GRACE);
    force_kill_process_group(pid);
}

/// 启动失败是否属于「目标文件正被写入」的短暂状态（Unix `ETXTBSY`）。
///
/// 例如外部安装器正在替换二进制，或多测试并行时 fork 出的子进程短暂继承了夹具
/// 写入 fd；在超时预算内重试即可，不改变组件不可用/超时的既有语义。
fn spawn_is_transiently_busy(error: &ProcessError) -> bool {
    match error {
        ProcessError::Spawn { source, .. } => {
            #[cfg(unix)]
            {
                source.raw_os_error() == Some(libc::ETXTBSY)
            }
            #[cfg(not(unix))]
            {
                let _ = source;
                false
            }
        }
        _ => false,
    }
}

/// 运行 `<program> -version`；仅当进程退出码为 0 且未超时/取消时返回合并输出。
fn run_version_command(
    program: &Path,
    cancel: Option<&AtomicBool>,
    timeout: Duration,
) -> Option<String> {
    if is_cancelled(cancel) {
        return None;
    }
    let deadline = Instant::now() + timeout;
    let runner = SystemProcessRunner;
    let mut child = loop {
        match runner.spawn(SpawnSpec::new(program).arg("-version")) {
            Ok(child) => break child,
            Err(error) if spawn_is_transiently_busy(&error) => {
                if is_cancelled(cancel) || Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(WAIT_POLL_INTERVAL);
            }
            Err(_) => return None,
        }
    };
    let pid = child.pid();
    let mut stdout = String::new();
    let mut stderr = String::new();
    let mut stdout_closed = false;
    let mut stderr_closed = false;
    let status = loop {
        stdout_closed |= drain_events(child.stdout_lines(), &mut stdout);
        stderr_closed |= drain_events(child.stderr_events(), &mut stderr);
        if is_cancelled(cancel) {
            terminate_and_cleanup(&mut child, pid);
            return None;
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {}
            Err(_) => {
                terminate_and_cleanup(&mut child, pid);
                return None;
            }
        }
        if Instant::now() >= deadline {
            terminate_and_cleanup(&mut child, pid);
            return None;
        }
        std::thread::sleep(WAIT_POLL_INTERVAL);
    };
    // 等待读取线程把剩余输出送入通道（有界等待，避免包装器后代持有管道时卡住）。
    let drain_deadline = Instant::now() + READER_DRAIN_GRACE;
    loop {
        stdout_closed |= drain_events(child.stdout_lines(), &mut stdout);
        stderr_closed |= drain_events(child.stderr_events(), &mut stderr);
        if stdout_closed && stderr_closed {
            break;
        }
        if Instant::now() >= drain_deadline {
            break;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    // 根进程已退出：结束检测时清理可能残留的后代（Unix 进程组；Windows 在 drop 时关闭 Job）。
    force_kill_process_group(pid);
    if is_cancelled(cancel) {
        return None;
    }
    if !status.success() {
        return None;
    }
    stdout.push('\n');
    stdout.push_str(&stderr);
    Some(stdout)
}

/// 检测单个候选目录的版本、组件、共享构建与可用性。
///
/// 按 ffmpeg → ffprobe → ffplay 顺序运行 `-version`；超时/取消/失败只放弃当前组件
/// （取消时终止子进程树并尽快结束）。单组件超时使用 `timeout`（生产为 [`VERSION_TIMEOUT`]）。
pub fn detect_directory(
    candidate: &ScanCandidate,
    cancel: Option<&AtomicBool>,
    timeout: Duration,
) -> FfmpegVersionEntry {
    let dir = PathBuf::from(&candidate.dir);
    let components = components_in_dir(&dir);
    let mut entry = FfmpegVersionEntry {
        folder: candidate.dir.clone(),
        group: candidate.group,
        version: None,
        components,
        shared: false,
        available: false,
    };
    if entry.components.is_empty() {
        return entry;
    }
    for component in entry.components.clone() {
        if is_cancelled(cancel) {
            break;
        }
        let program = dir.join(component.file_name());
        let Some(output) = run_version_command(&program, cancel, timeout) else {
            continue;
        };
        let Some(token) = parse_version_token(&output) else {
            continue;
        };
        entry.version = Some(token.to_owned());
        entry.shared = output.to_ascii_lowercase().contains("--enable-shared");
        entry.available = true;
        break;
    }
    entry
}

// ---------------------------------------------------------------------------
// 并发扫描
// ---------------------------------------------------------------------------

/// 扫描全部候选目录（`-version` 超时 [`VERSION_TIMEOUT`]，最多 [`MAX_SCAN_CONCURRENCY`] 个并发）。
pub fn scan(
    settings: &FfmpegVersionSettings,
    context: &ScanContext,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<FfmpegVersionEntry>, ScanError> {
    scan_with_timeout(settings, context, cancel, VERSION_TIMEOUT)
}

/// 与 [`scan`] 相同，但可注入单组件超时（测试用；生产必须使用 [`VERSION_TIMEOUT`]）。
pub fn scan_with_timeout(
    settings: &FfmpegVersionSettings,
    context: &ScanContext,
    cancel: Option<&AtomicBool>,
    timeout: Duration,
) -> Result<Vec<FfmpegVersionEntry>, ScanError> {
    let candidates = scan_candidates(settings, context);
    if is_cancelled(cancel) {
        return Err(ScanError::Cancelled);
    }
    if candidates.is_empty() {
        return Ok(Vec::new());
    }
    let results: Mutex<Vec<(usize, FfmpegVersionEntry)>> = Mutex::new(Vec::new());
    let next = AtomicUsize::new(0);
    let internal_cancel = AtomicBool::new(false);
    let worker_count = candidates.len().min(MAX_SCAN_CONCURRENCY);
    let mut spawn_error: Option<String> = None;
    std::thread::scope(|scope| {
        for worker_index in 0..worker_count {
            let builder = std::thread::Builder::new().name(format!("ffmpeg-scan-{worker_index}"));
            let spawned = builder.spawn_scoped(scope, || {
                loop {
                    if is_cancelled(cancel) || internal_cancel.load(Ordering::Relaxed) {
                        break;
                    }
                    let index = next.fetch_add(1, Ordering::Relaxed);
                    if index >= candidates.len() {
                        break;
                    }
                    let entry = detect_directory(&candidates[index], cancel, timeout);
                    let mut guard = results
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    guard.push((index, entry));
                }
            });
            if let Err(error) = spawned {
                spawn_error = Some(error.to_string());
                internal_cancel.store(true, Ordering::Relaxed);
                break;
            }
        }
    });
    if is_cancelled(cancel) {
        return Err(ScanError::Cancelled);
    }
    if let Some(error) = spawn_error {
        return Err(ScanError::Worker(error));
    }
    let mut results = results
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    results.sort_by_key(|(index, _)| *index);
    Ok(results.into_iter().map(|(_, entry)| entry).collect())
}

// ---------------------------------------------------------------------------
// 按功能解析
// ---------------------------------------------------------------------------

/// 解析某个组件在指定功能下的路径。
fn resolve_component(
    settings: &FfmpegVersionSettings,
    exe_dir: &Path,
    feature: FfmpegFeature,
    component: FfmpegComponent,
    search: &SystemSearchDirs,
) -> PathBuf {
    // 1) 显式分配：直接返回 `<目录>/<组件>`，不检查存在性、不回退。
    if let Some(dir) = settings.assigned_dir(feature) {
        return PathBuf::from(dir).join(component.file_name());
    }
    // 2) 非主要功能：复用主要编码任务目录中存在的组件；缺失则继续系统查找。
    if feature != FfmpegFeature::PrimaryEncode
        && let Some(primary_dir) = settings.assigned_dir(FfmpegFeature::PrimaryEncode)
    {
        let candidate = PathBuf::from(primary_dir).join(component.file_name());
        if is_executable_file(&candidate) {
            return candidate;
        }
    }
    // 3) 系统查找（程序目录 → PATH → 常见路径）；找不到返回裸组件名。
    system_lookup_executable(component, exe_dir, search)
}

/// 按功能解析三个组件路径（永不因“未找到/不可执行”返回错误）。
///
/// `ffplay` 始终解析为 `Some`（可能为裸名或不存在）；调用方需要判断可用性时应检查
/// 可执行性/启动错误，不能仅凭 `Some` 判断。
pub fn resolve_feature(
    settings: &FfmpegVersionSettings,
    exe_dir: &Path,
    feature: FfmpegFeature,
) -> FfmpegPaths {
    let search = SystemSearchDirs::from_env();
    resolve_feature_with_search(settings, exe_dir, feature, &search)
}

/// 与 [`resolve_feature`] 相同，但可注入系统搜索目录（测试用）。
pub fn resolve_feature_with_search(
    settings: &FfmpegVersionSettings,
    exe_dir: &Path,
    feature: FfmpegFeature,
    search: &SystemSearchDirs,
) -> FfmpegPaths {
    let ffmpeg = resolve_component(settings, exe_dir, feature, FfmpegComponent::Ffmpeg, search);
    let ffprobe = resolve_component(settings, exe_dir, feature, FfmpegComponent::Ffprobe, search);
    let ffplay = resolve_component(settings, exe_dir, feature, FfmpegComponent::Ffplay, search);
    FfmpegPaths {
        ffmpeg,
        ffprobe,
        ffplay: Some(ffplay),
    }
}

/// 解析 8 个功能的 ffmpeg/ffprobe 路径表（队列/引擎/计划端口使用）。
pub fn resolve_queue_programs(
    settings: &FfmpegVersionSettings,
    exe_dir: &Path,
) -> FeatureProgramsTable {
    let search = SystemSearchDirs::from_env();
    resolve_queue_programs_with_search(settings, exe_dir, &search)
}

/// 与 [`resolve_queue_programs`] 相同，但可注入系统搜索目录（测试用）。
pub fn resolve_queue_programs_with_search(
    settings: &FfmpegVersionSettings,
    exe_dir: &Path,
    search: &SystemSearchDirs,
) -> FeatureProgramsTable {
    let mut table = FeatureProgramsTable::all_same(
        PathBuf::from(FfmpegComponent::Ffmpeg.file_name()),
        PathBuf::from(FfmpegComponent::Ffprobe.file_name()),
    );
    for feature in ALL_FFMPEG_FEATURES {
        table.set(
            feature,
            FeaturePrograms {
                ffmpeg: resolve_component(
                    settings,
                    exe_dir,
                    feature,
                    FfmpegComponent::Ffmpeg,
                    search,
                ),
                ffprobe: resolve_component(
                    settings,
                    exe_dir,
                    feature,
                    FfmpegComponent::Ffprobe,
                    search,
                ),
            },
        );
    }
    table
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expand_env_vars_unix_and_windows_semantics() {
        let env = |name: &str| match name {
            "FOO" => Some("/opt/foo".to_owned()),
            "EMPTY" => Some(String::new()),
            _ => None,
        };
        assert_eq!(expand_env_vars("$FOO/bin", false, env), "/opt/foo/bin");
        assert_eq!(expand_env_vars("${FOO}/bin", false, env), "/opt/foo/bin");
        assert_eq!(expand_env_vars("$NOPE/bin", false, env), "$NOPE/bin");
        assert_eq!(expand_env_vars("${NOPE}/bin", false, env), "${NOPE}/bin");
        assert_eq!(expand_env_vars("$1/$/bin", false, env), "$1/$/bin");
        assert_eq!(expand_env_vars("$EMPTY/x", false, env), "/x");
        assert_eq!(expand_env_vars("${FOO", false, env), "${FOO");
        assert_eq!(expand_env_vars("${}/$FOO", false, env), "${}//opt/foo");
        assert_eq!(expand_env_vars("$$FOO", false, env), "$/opt/foo");

        assert_eq!(expand_env_vars("%FOO%\\bin", true, env), "/opt/foo\\bin");
        assert_eq!(expand_env_vars("%NOPE%\\bin", true, env), "%NOPE%\\bin");
        assert_eq!(expand_env_vars("%%\\%", true, env), "%%\\%");
        assert_eq!(expand_env_vars("%EMPTY%x", true, env), "x");
        assert_eq!(expand_env_vars("%FOO", true, env), "%FOO");
        assert_eq!(expand_env_vars("~/%FOO%", true, env), "~//opt/foo");
    }

    #[test]
    fn strip_trailing_separators_keeps_roots_and_strips_others() {
        assert_eq!(strip_trailing_separators("/tmp/a/", false), "/tmp/a");
        assert_eq!(strip_trailing_separators("/tmp/a///", false), "/tmp/a");
        assert_eq!(strip_trailing_separators("/", false), "/");
        assert_eq!(strip_trailing_separators("/tmp/a", false), "/tmp/a");

        assert_eq!(
            strip_trailing_separators("C:\\tools\\ffmpeg\\", true),
            "C:\\tools\\ffmpeg"
        );
        assert_eq!(strip_trailing_separators("C:\\", true), "C:\\");
        assert_eq!(strip_trailing_separators("C:/", true), "C:/");
        assert_eq!(
            strip_trailing_separators("\\\\server\\share\\", true),
            "\\\\server\\share\\"
        );
        assert_eq!(
            strip_trailing_separators("\\\\server\\share\\tools\\", true),
            "\\\\server\\share\\tools"
        );
        assert_eq!(strip_trailing_separators("\\", true), "\\");
        assert_eq!(
            strip_trailing_separators("C:\\tools/ffmpeg/", true),
            "C:\\tools/ffmpeg"
        );
    }

    #[test]
    fn folder_path_equality_platform_rules() {
        assert!(folder_eq("/opt/ffmpeg", "/opt/ffmpeg", false));
        assert!(!folder_eq("/opt/ffmpeg", "/opt/FFmpeg", false));
        assert!(folder_eq("C:\\Tools\\FFmpeg", "c:/tools/ffmpeg", true));
        assert!(!folder_eq("C:\\Tools", "C:\\Tools2", true));
    }

    #[test]
    fn parse_version_token_matches_line_start_prefix() {
        assert_eq!(
            parse_version_token("ffmpeg version 8.1.3 Copyright (c) 2000-2026"),
            Some("8.1.3")
        );
        assert_eq!(
            parse_version_token("ffprobe version 7.1.2-static Copyright"),
            Some("7.1.2-static")
        );
        assert_eq!(
            parse_version_token("first line\nffplay version 9.0 Copyright"),
            Some("9.0")
        );
        assert_eq!(
            parse_version_token("ffmpeg version\t8.0.1 Copyright"),
            Some("8.0.1")
        );
        assert_eq!(
            parse_version_token("  ffmpeg version 8.1.3 Copyright"),
            None
        );
        assert_eq!(parse_version_token("prefix ffmpeg version 8.1.3"), None);
        assert_eq!(parse_version_token("ffmpeg version"), None);
        assert_eq!(parse_version_token("ffmpeg version   "), None);
        assert_eq!(
            parse_version_token("ffmpeg version\n8.0.2 Copyright"),
            Some("8.0.2")
        );
        assert_eq!(parse_version_token("not ffmpeg output"), None);
        assert_eq!(parse_version_token(""), None);
    }
}
