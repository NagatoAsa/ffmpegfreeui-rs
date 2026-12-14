//! 命令行参数解析（ffmpegfreeui-rs 自有选项 + 3FUI 兼容启动参数）。
//!
//! 解析分两层：
//! 1. [`Cli::parse`]：识别 ffmpegfreeui-rs 自有选项（`--data-dir`/`--screenshot`/`--page`/
//!    `--self-test`/`--ffmpeg`/`--ffprobe`/`--ffplay`/`--help`/`--version`），其余参数原样收进
//!    [`Cli::startup_args`]；
//! 2. [`parse_startup_args`]：把 3FUI 兼容启动参数翻译成 [`StartupArgs`]
//!    （`-i`、`--preset-file`、`-ffmpeg`、`-test`、`fullscreen`、剪辑入出点）。
//!
//! `-ffmpeg` 语义与 3FUI `启动参数响应_v6.处理FFmpeg参数` 一致：
//! - 既支持多个独立参数，也支持把整条命令行作为**单个参数**传入（按 Windows 引号规则切分）；
//! - 去掉开头的 `ffmpeg` / `ffmpeg.exe`（队列会自己启动 ffmpeg，可执行名只用于兼容格式）；
//! - 记录 `-i` 后的文件名作为任务名（3FUI `独立命令行任务名`）。
//!
//! 入出点(`--in-point` / `--out-point`)写入参数面板
//! 并**强制粗剪**（3FUI `剪辑方法.粗剪`）。

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use ffmpegfreeui_rs_core::preset::EditMethod;
use ffmpegfreeui_rs_core::{PRODUCT_NAME, VERSION};
use ffmpegfreeui_rs_ui::FfmpegPathOverrides;

/// 解析后的命令行参数。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cli {
    /// `--data-dir`：数据目录根（优先于环境变量与可执行文件目录/data）。
    pub data_dir: Option<PathBuf>,
    /// `--screenshot`：渲染后截图保存为 PNG 并退出（用于自动化验收）。
    pub screenshot: Option<PathBuf>,
    /// `--self-test`：运行无窗口端到端自检（使用指定工作目录，不读写用户数据目录）。
    pub self_test: Option<PathBuf>,
    /// `--self-test` 未给出目录（便携版不设默认工作目录：自检产物只写在调用方指定目录）。
    self_test_without_value: bool,
    /// `--page`：启动时打开的页面 id。
    pub page: Option<String>,
    /// `--ffmpeg`：显式指定 ffmpeg 可执行文件。
    pub ffmpeg: Option<PathBuf>,
    /// `--ffprobe`：显式指定 ffprobe 可执行文件。
    pub ffprobe: Option<PathBuf>,
    /// `--ffplay`：显式指定 ffplay 可执行文件。
    pub ffplay: Option<PathBuf>,
    /// 未识别的启动参数（保持原顺序，供 3FUI 兼容启动参数解析）。
    pub startup_args: Vec<String>,
    /// `--help` / `-h`：打印中文帮助后退出。
    pub help: bool,
    /// `--version` / `-V`：打印版本后退出。
    pub version: bool,
}

impl Cli {
    /// 解析参数（不含程序名，例如 `std::env::args_os.skip(1)`）。
    pub fn parse<I, S>(args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        let mut cli = Self::default();
        let mut args = args.into_iter().map(Into::into).peekable();

        while let Some(arg) = args.next() {
            let text = arg.to_string_lossy().into_owned();
            let (flag, inline_value) = match text.split_once('=') {
                Some((flag, value)) if flag.starts_with("--") => (flag, Some(value)),
                _ => (text.as_str(), None),
            };

            match flag {
                "--data-dir" => {
                    if let Some(value) = take_value(&mut args, inline_value) {
                        cli.data_dir = Some(PathBuf::from(value));
                    }
                }
                "--screenshot" => {
                    if let Some(value) = take_value(&mut args, inline_value) {
                        cli.screenshot = Some(PathBuf::from(value));
                    }
                }
                "--self-test" => {
                    match take_value(&mut args, inline_value) {
                        Some(value) => cli.self_test = Some(PathBuf::from(value)),
                        // 便携版：不提供默认工作目录，缺目录按用法错误处理（见 `self_test_directory`）。
                        None => cli.self_test_without_value = true,
                    }
                }
                "--page" => {
                    if let Some(value) = take_value(&mut args, inline_value) {
                        cli.page = Some(value.to_string_lossy().into_owned());
                    }
                }
                "--ffmpeg" => {
                    if let Some(value) = take_value(&mut args, inline_value) {
                        cli.ffmpeg = Some(PathBuf::from(value));
                    }
                }
                "--ffprobe" => {
                    if let Some(value) = take_value(&mut args, inline_value) {
                        cli.ffprobe = Some(PathBuf::from(value));
                    }
                }
                "--ffplay" => {
                    if let Some(value) = take_value(&mut args, inline_value) {
                        cli.ffplay = Some(PathBuf::from(value));
                    }
                }
                "--help" | "-h" => cli.help = true,
                "--version" | "-V" => cli.version = true,
                // 未知参数（含单个短横线的 3FUI 启动参数）原样保留。
                _ => cli.startup_args.push(text.clone()),
            }
        }

        cli
    }

    /// 解析 `--self-test` 目录。
    ///
    /// 自检只使用指定目录、**不读写用户数据目录**；因此与 `--data-dir`/`--screenshot`
    /// 同时出现时给出明确的中文错误（而不是静默选择一个）。
    ///
    /// 便携版不提供默认工作目录（默认目录会落到系统临时目录，留下 `%TEMP%` 残留），
    /// `--self-test` 必须显式给出目录；缺目录直接报用法错误。
    pub fn self_test_directory(&self) -> Result<Option<&Path>, String> {
        if self.self_test_without_value {
            return Err(
                "--self-test 需要显式目录参数（例：--self-test <目录>）：便携版不设默认工作目录，\
                 自检产物只写在指定目录下"
                    .to_owned(),
            );
        }
        let Some(directory) = self.self_test.as_deref() else {
            return Ok(None);
        };
        if self.data_dir.is_some() {
            return Err(
                "--self-test 与 --data-dir 不能同时使用：自检只使用 --self-test 指定的目录，不读写用户数据目录"
                    .to_owned(),
            );
        }
        if self.screenshot.is_some() {
            return Err(
                "--self-test 与 --screenshot 不能同时使用：自检本身即无窗口模式".to_owned(),
            );
        }
        Ok(Some(directory))
    }

    /// 解析会话级 ffmpeg 路径覆盖(`--ffmpeg` / `--ffprobe` / `--ffplay`)。
    ///
    /// 语义：
    /// - 覆盖只作用于**本次运行**（不写回 `Settings.json`），覆盖优先于设置路径；
    /// - 未提供的参数保持设置原值（返回 `None`）；
    /// - 显式覆盖必须指向存在且可执行的文件：非法路径返回中文错误，调用方应启动即失败。
    ///   这样显式 `--ffmpeg` 不会被静默忽略而实际运行另一份 ffmpeg。
    pub fn ffmpeg_path_overrides(&self) -> Result<FfmpegPathOverrides, String> {
        Ok(FfmpegPathOverrides::new(
            validate_override_path("--ffmpeg", self.ffmpeg.as_deref())?,
            validate_override_path("--ffprobe", self.ffprobe.as_deref())?,
            validate_override_path("--ffplay", self.ffplay.as_deref())?,
        ))
    }
}

/// 校验一条 CLI 路径覆盖：未提供返回 `Ok(None)`；要求文件存在且可执行。
///
/// 判定语义与 `platform::ffmpeg` 的显式路径解析一致（Unix 要求可执行位；其它平台要求是文件）。
fn validate_override_path(flag: &str, path: Option<&Path>) -> Result<Option<PathBuf>, String> {
    let Some(path) = path else {
        return Ok(None);
    };
    if is_executable_file(path) {
        Ok(Some(path.to_path_buf()))
    } else {
        Err(format!(
            "{flag} 指定的路径不存在或不可执行：{}（会话级覆盖需要可执行文件；\
             不传该参数时按设置/PATH 自动探测）",
            path.display()
        ))
    }
}

/// 是否为可执行文件（与 `platform::ffmpeg` 的显式路径判定保持一致；该函数未对外公开）。
fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    // 非 Unix：Windows 的「可执行」由扩展名/PE 决定，此处只要求是普通文件。
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

/// 取选项值：优先内联 `--opt=value`，否则消费下一个参数（下一个参数是另一个
/// `--选项` 时视为缺值，避免把选项名当路径）。
fn take_value<I: Iterator<Item = OsString>>(
    args: &mut std::iter::Peekable<I>,
    inline_value: Option<&str>,
) -> Option<OsString> {
    if let Some(value) = inline_value.filter(|value| !value.is_empty()) {
        return Some(OsString::from(value));
    }
    match args.peek() {
        Some(next) if !next.to_string_lossy().starts_with("--") => args.next(),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// 3FUI 兼容启动参数
// ---------------------------------------------------------------------------

/// 3FUI 兼容启动参数的解析结果。
///
/// 对应 VB `启动参数响应_v6.接收参数状态` + `处理接收的参数`：
/// 独立命令行任务优先于"输入文件 + 预设"任务；只有入出点时仅写参数面板。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartupArgs {
    /// `-i <文件>`：输入文件。
    pub input: Option<PathBuf>,
    /// `--preset-file <预设文件/名称>`：预设文件路径或预设显示名。
    pub preset: Option<String>,
    /// `-ffmpeg <参数...>`：独立命令行任务参数（已去掉开头 ffmpeg 可执行名）。
    pub ffmpeg_args: Vec<String>,
    /// 独立命令行任务的命令行文本（Windows 引号规则重建，用于日志/复制）。
    pub ffmpeg_command_line: String,
    /// 独立命令行任务名（3FUI 取 `-i` 后的文件名；为空时由队列侧生成默认名）。
    pub ffmpeg_task_name: Option<String>,
    /// `--in-point <时间>`：入点。
    pub in_point: Option<String>,
    /// `--out-point <时间>`：出点。
    pub out_point: Option<String>,
    /// 存在入/出点时应强制使用的剪辑方法（3FUI `剪辑方法.粗剪`）。
    pub clip_edit_method: Option<EditMethod>,
    /// `-test`：测试弹窗（3FUI `MsgBox（"哔哔", Information）`；本实现转为阻塞式信息模态）。
    pub test_dialog: bool,
    /// `fullscreen`：无边框最大化启动(3FUI `FormBorderStyle.None` + `WindowState.Maximized`)。
    pub fullscreen: bool,
}

/// 启动参数要求执行的操作（队列/参数面板后续接线消费）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartupRequest {
    /// 独立命令行任务(`-ffmpeg`)。
    CommandLine {
        /// 已切分好的 ffmpeg 参数（不含可执行文件）。
        argv: Vec<String>,
        /// 任务名（None 时由队列生成默认名）。
        task_name: Option<String>,
    },
    /// 输入文件 + 预设任务(`-i` + `--preset-file`)。
    PresetTask {
        /// 输入文件。
        input: PathBuf,
        /// 预设文件路径或名称。
        preset: String,
        /// 入点。
        in_point: Option<String>,
        /// 出点。
        out_point: Option<String>,
        /// 入/出点存在时的剪辑方法（粗剪）。
        clip_edit_method: Option<EditMethod>,
    },
}

/// 写入参数面板的剪辑区间补丁。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelPatch {
    /// 入点文本（3FUI 原样字符串）。
    pub in_point: Option<String>,
    /// 出点文本。
    pub out_point: Option<String>,
    /// 剪辑方法（有入/出点时为粗剪）。
    pub clip_edit_method: EditMethod,
}

impl StartupArgs {
    /// 是否没有任何有效启动参数。
    pub fn is_empty(&self) -> bool {
        self.input.is_none()
            && self.preset.is_none()
            && self.ffmpeg_args.is_empty()
            && self.in_point.is_none()
            && self.out_point.is_none()
            && !self.test_dialog
            && !self.fullscreen
    }

    /// 是否有入/出点。
    pub fn has_clip_points(&self) -> bool {
        self.in_point.is_some() || self.out_point.is_some()
    }

    /// 需要写入参数面板的剪辑区间补丁（无入/出点时返回 None）。
    pub fn panel_patch(&self) -> Option<PanelPatch> {
        self.has_clip_points().then(|| PanelPatch {
            in_point: self.in_point.clone(),
            out_point: self.out_point.clone(),
            clip_edit_method: self.clip_edit_method.unwrap_or(EditMethod::Rough),
        })
    }

    /// 需要加入编码队列的操作（独立命令行优先，其次输入文件+预设；都没有时 None）。
    ///
    /// 注意：只有入/出点、没有 `-i`/`--preset-file` 时返回 None（仅写参数面板）。
    pub fn queue_request(&self) -> Option<StartupRequest> {
        if !self.ffmpeg_args.is_empty() {
            return Some(StartupRequest::CommandLine {
                argv: self.ffmpeg_args.clone(),
                task_name: self.ffmpeg_task_name.clone(),
            });
        }
        match (&self.input, &self.preset) {
            (Some(input), Some(preset)) => Some(StartupRequest::PresetTask {
                input: input.clone(),
                preset: preset.clone(),
                in_point: self.in_point.clone(),
                out_point: self.out_point.clone(),
                clip_edit_method: self.clip_edit_method,
            }),
            _ => None,
        }
    }

    /// 中文摘要（启动日志/报告用）。
    pub fn summary(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        if let Some(request) = self.queue_request() {
            match request {
                StartupRequest::CommandLine { argv, task_name } => parts.push(format!(
                    "独立命令行任务{}：{} 个参数「{}」",
                    task_name
                        .map(|name| format!("（{name}）"))
                        .unwrap_or_default(),
                    argv.len(),
                    self.ffmpeg_command_line
                )),
                StartupRequest::PresetTask {
                    input,
                    preset,
                    in_point,
                    out_point,
                    ..
                } => {
                    let mut text = format!("预设任务：输入={} 预设={preset}", input.display());
                    if let Some(in_point) = in_point {
                        text.push_str(&format!(" 入点={in_point}"));
                    }
                    if let Some(out_point) = out_point {
                        text.push_str(&format!(" 出点={out_point}"));
                    }
                    parts.push(text);
                }
            }
        }
        if let Some(patch) = self.panel_patch() {
            parts.push(format!(
                "参数面板剪辑区间：入点={} 出点={}（{}）",
                patch.in_point.as_deref().unwrap_or(""),
                patch.out_point.as_deref().unwrap_or(""),
                patch.clip_edit_method.as_3fui_name()
            ));
        }
        if self.test_dialog {
            parts.push("测试弹窗（-test）".to_string());
        }
        if self.fullscreen {
            parts.push("全屏启动（fullscreen）".to_string());
        }
        parts.join("；")
    }
}

/// 解析 3FUI 兼容启动参数（顺序与 VB `处理接收的参数` 一致）。
///
/// `-ffmpeg` 会消费其后的全部参数（与 3FUI `Exit While` 一致）。
pub fn parse_startup_args(args: &[String]) -> StartupArgs {
    let mut result = StartupArgs::default();
    let mut index = 0;
    while index < args.len() {
        // 新式长参数支持 `--opt=value`；旧版单短横线别名只支持空格分隔取值。
        let (flag, inline_value) = match args[index].split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => (flag, Some(value)),
            _ => (args[index].as_str(), None),
        };
        match flag {
            "-ffmpeg" => {
                let raw: Vec<String> = args[index + 1..].to_vec();
                let ffmpeg_args = split_ffmpeg_arguments(raw);
                result.ffmpeg_task_name = find_input_name(&ffmpeg_args);
                result.ffmpeg_command_line = join_command_line(&ffmpeg_args);
                result.ffmpeg_args = ffmpeg_args;
                // -ffmpeg 之后全部属于 ffmpeg 命令行，停止解析。
                break;
            }
            "-test" => result.test_dialog = true,
            "-i" => {
                if let Some(value) = take_startup_value(args, &mut index, inline_value) {
                    result.input = Some(PathBuf::from(value));
                }
            }
            // 旧版 `-3fui_*` 仅作为不写入帮助的兼容别名。
            "--preset-file" | "-3fui_file" => {
                if let Some(value) = take_startup_value(args, &mut index, inline_value) {
                    result.preset = Some(value);
                }
            }
            "--in-point" | "-3fuiVideoHelperInPointTime" => {
                if let Some(value) = take_startup_value(args, &mut index, inline_value) {
                    result.in_point = Some(value);
                }
            }
            "--out-point" | "-3fuiVideoHelperOutPointTime" => {
                if let Some(value) = take_startup_value(args, &mut index, inline_value) {
                    result.out_point = Some(value);
                }
            }
            "fullscreen" => result.fullscreen = true,
            _ => {}
        }
        index += 1;
    }
    if result.has_clip_points() {
        // 带入/出点的启动参数强制粗剪。
        result.clip_edit_method = Some(EditMethod::Rough);
    }
    result
}

/// 取启动参数值：优先内联 `--opt=value`，否则消费下一个参数（缺失时忽略）。
fn take_startup_value(
    args: &[String],
    index: &mut usize,
    inline_value: Option<&str>,
) -> Option<String> {
    if let Some(value) = inline_value {
        return Some(value.to_owned());
    }
    let value = args.get(*index + 1)?.clone();
    *index += 1;
    Some(value)
}

/// `-ffmpeg` 参数处理：单参数整条命令时先切分，再去掉开头的 ffmpeg 可执行名。
fn split_ffmpeg_arguments(raw: Vec<String>) -> Vec<String> {
    let mut args = raw;
    if args.len() == 1 {
        let parsed = tokenize_command_line(&args[0]);
        // 与 3FUI 一致：切分结果多于 1 个，或只有一个且是 ffmpeg 可执行文件名时才替换。
        if parsed.len() > 1 || (parsed.len() == 1 && is_ffmpeg_executable(&parsed[0])) {
            args = parsed;
        }
    }
    if args.first().is_some_and(|arg| is_ffmpeg_executable(arg)) {
        args.remove(0);
    }
    args
}

/// 参数是否为 ffmpeg / ffmpeg.exe（允许带 Windows/Unix 目录前缀）。
pub fn is_ffmpeg_executable(value: &str) -> bool {
    let file_name = value.trim().rsplit(['/', '\\']).next().unwrap_or_default();
    file_name.eq_ignore_ascii_case("ffmpeg") || file_name.eq_ignore_ascii_case("ffmpeg.exe")
}

/// 从 ffmpeg 参数中找到 `-i` 后的文件名（3FUI `独立命令行任务名`）。
fn find_input_name(args: &[String]) -> Option<String> {
    let position = args.iter().position(|arg| arg == "-i")?;
    let value = args.get(position + 1)?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    let file_name = trimmed.rsplit(['/', '\\']).next().unwrap_or(trimmed);
    (!file_name.is_empty()).then(|| file_name.to_string())
}

/// 按 Windows 引号规则重建命令行文本（3FUI `转命令行参数文本` 逐字符移植）。
pub fn join_command_line(args: &[String]) -> String {
    args.iter()
        .map(|arg| quote_windows_argument(arg))
        .collect::<Vec<_>>()
        .join(" ")
}

/// 单个参数按 Windows 规则加引号（无空白/引号时原样返回）。
pub fn quote_windows_argument(argument: &str) -> String {
    if !argument.is_empty() && !argument.chars().any(|ch| ch.is_whitespace() || ch == '"') {
        return argument.to_string();
    }
    let mut result = String::with_capacity(argument.len() + 2);
    result.push('"');
    let mut backslashes = 0usize;
    for ch in argument.chars() {
        match ch {
            '\\' => backslashes += 1,
            '"' => {
                result.push_str(&"\\".repeat(backslashes * 2 + 1));
                result.push('"');
                backslashes = 0;
            }
            _ => {
                result.push_str(&"\\".repeat(backslashes));
                result.push(ch);
                backslashes = 0;
            }
        }
    }
    result.push_str(&"\\".repeat(backslashes * 2));
    result.push('"');
    result
}

/// 按 Windows 命令行规则切分（3FUI `拆分命令行` 逐字符移植）。
///
/// 规则：空白分隔参数（引号内除外）；引号切换"在引号内"状态且不进入结果；
/// 反斜杠只有紧邻引号时才参与转义（`n` 个反斜杠 + `"` 的行为与
/// `CommandLineToArgvW` 一致），否则按字面保留。
pub fn tokenize_command_line(command_line: &str) -> Vec<String> {
    let mut result = Vec::new();
    if command_line.trim().is_empty() {
        return result;
    }
    let chars: Vec<char> = command_line.chars().collect();
    let mut index = 0usize;
    while index < chars.len() {
        while index < chars.len() && chars[index].is_whitespace() {
            index += 1;
        }
        if index >= chars.len() {
            break;
        }
        let mut current = String::new();
        let mut in_quotes = false;
        while index < chars.len() {
            let ch = chars[index];
            if ch.is_whitespace() && !in_quotes {
                break;
            }
            if ch != '\\' {
                if ch == '"' {
                    in_quotes = !in_quotes;
                } else {
                    current.push(ch);
                }
                index += 1;
                continue;
            }
            // 统计连续反斜杠。
            let mut backslashes = 0usize;
            while index < chars.len() && chars[index] == '\\' {
                backslashes += 1;
                index += 1;
            }
            if index < chars.len() && chars[index] == '"' {
                current.push_str(&"\\".repeat(backslashes / 2));
                if backslashes.is_multiple_of(2) {
                    in_quotes = !in_quotes;
                } else {
                    current.push('"');
                }
                index += 1;
            } else {
                current.push_str(&"\\".repeat(backslashes));
            }
        }
        result.push(current);
    }
    result
}

// ---------------------------------------------------------------------------
// 帮助 / 版本
// ---------------------------------------------------------------------------

/// 写 stdout 并忽略 `EPIPE`（`--help | head` 等管道场景不 panic）。
fn write_stdout(text: &str) {
    use std::io::Write as _;
    let mut stdout = std::io::stdout().lock();
    let _ = stdout.write_all(text.as_bytes());
    let _ = stdout.flush();
}

/// 中文帮助文本（供 `--help` 输出与测试断言共用）。
fn help_text() -> String {
    let mut out = String::new();

    out.push_str(&format!(
        "{PRODUCT_NAME} —— {}",
        ffmpegfreeui_rs_ui::PRODUCT_SUBTITLE
    ));
    out.push('\n');
    out.push('\n');
    out.push_str("用法: ffmpegfreeui-rs [选项] [启动参数...]");
    out.push('\n');
    out.push('\n');
    out.push_str("ffmpegfreeui-rs 选项（双短横线，支持 --opt=value 写法）:");
    out.push('\n');
    out.push_str("  --data-dir <目录>    数据目录根（默认：可执行文件同目录 data/）");
    out.push('\n');
    out.push_str("                       优先级：--data-dir > 环境变量 FFMPEGFREEUI_RS_DATA_DIR > 可执行文件目录/data");
    out.push('\n');
    out.push_str("  --screenshot <文件>  渲染首帧后截图保存为 PNG 并退出（自动化验收用）");
    out.push('\n');
    out.push_str("  --self-test <目录>   无窗口端到端自检（只使用指定目录，不写用户数据目录；全通过 exit 0）");
    out.push('\n');
    out.push_str("                       队列数据固定在 <目录>/self-test/data，每次运行会清理该目录上次的队列；");
    out.push('\n');
    out.push_str("                       该目录不是自检创建且非空时拒绝运行（避免误删用户队列）");
    out.push('\n');
    out.push_str("  --page <页面id>      启动时打开的页面，例如 start / queue / prepare");
    out.push('\n');
    out.push_str("  --ffmpeg <路径>      显式指定 ffmpeg（仅本次运行，优先于设置路径）");
    out.push('\n');
    out.push_str("  --ffprobe <路径>     显式指定 ffprobe（仅本次运行，优先于设置路径）");
    out.push('\n');
    out.push_str("  --ffplay <路径>      显式指定 ffplay（仅本次运行，优先于设置路径）");
    out.push('\n');
    out.push_str("                       三个路径覆盖都只作用于本次运行，不写入设置文件");
    out.push('\n');
    out.push_str("  -h, --help           显示本帮助并退出");
    out.push('\n');
    out.push_str("  -V, --version        显示版本并退出");
    out.push('\n');
    out.push('\n');
    out.push_str("启动参数:");
    out.push('\n');
    out.push_str("  -i <文件>                           输入文件（配合 --preset-file 加入队列）");
    out.push('\n');
    out.push_str("  --preset-file <预设文件/名称>       预设文件或预设名称");
    out.push('\n');
    out.push_str("  --in-point <时间>                   入点（写入参数面板并强制粗剪）");
    out.push('\n');
    out.push_str("  --out-point <时间>                  出点（写入参数面板并强制粗剪）");
    out.push('\n');
    out.push_str("  -ffmpeg <参数...>                   独立命令行任务（可传整条命令行文本）");
    out.push('\n');
    out.push_str("  -test                               测试弹窗");
    out.push('\n');
    out.push_str("  fullscreen                          全屏无边框启动");
    out.push('\n');
    out.push('\n');
    out.push_str("环境变量:");
    out.push('\n');
    out.push_str(
        "  FFMPEGFREEUI_RS_DATA_DIR            数据目录根（低于 --data-dir、高于可执行文件目录/data）",
    );
    out.push('\n');
    out.push_str(
        "  FFMPEGFREEUI_RS_SOCKET_PATH         单实例 Unix socket 路径（Linux；默认 /tmp/ffmpegfreeui-rs-<uid>.sock）",
    );
    out.push('\n');
    out.push_str(
        "  FFMPEGFREEUI_RS_SINGLE_INSTANCE_PORT 单实例回环端口（Windows；1-65535，默认按用户名派生，非法值回退默认）",
    );
    out.push('\n');
    out.push_str("  FFMPEGFREEUI_RS_NO_SINGLE_INSTANCE  设为任意值禁用单实例（允许多开）");
    out.push('\n');
    out.push_str(
        "  FFMPEGFREEUI_RS_ATTACH_CONSOLE      设为任意值时 GUI 启动也接回父控制台（Windows，调试用）",
    );
    out.push('\n');
    out
}

/// 打印中文帮助。
pub fn print_help() {
    write_stdout(&help_text());
}

/// 打印版本。
pub fn print_version() {
    let mut out = String::new();

    out.push_str(&format!("{PRODUCT_NAME} {VERSION}"));
    out.push('\n');

    write_stdout(&out);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn parse(args: &[&str]) -> Cli {
        Cli::parse(args.iter().copied())
    }

    #[test]
    fn parses_ffmpegfreeui_rs_options_in_both_forms() {
        let cli = parse(&[
            "--data-dir",
            "/tmp/ffmpegfreeui-rs-data",
            "--screenshot=/tmp/a.png",
            "--page",
            "queue",
            "--ffmpeg",
            "/usr/bin/ffmpeg",
            "--ffprobe=/usr/bin/ffprobe",
            "--ffplay",
            "/usr/bin/ffplay",
        ]);
        assert_eq!(
            cli.data_dir,
            Some(PathBuf::from("/tmp/ffmpegfreeui-rs-data"))
        );
        assert_eq!(cli.screenshot, Some(PathBuf::from("/tmp/a.png")));
        assert_eq!(cli.page.as_deref(), Some("queue"));
        assert_eq!(cli.ffmpeg, Some(PathBuf::from("/usr/bin/ffmpeg")));
        assert_eq!(cli.ffprobe, Some(PathBuf::from("/usr/bin/ffprobe")));
        assert_eq!(cli.ffplay, Some(PathBuf::from("/usr/bin/ffplay")));
        assert!(cli.startup_args.is_empty());
    }

    #[test]
    fn self_test_option_and_directory_conflicts() {
        let cli = parse(&["--self-test", "/tmp/self-test", "--page", "queue"]);
        assert_eq!(cli.self_test, Some(PathBuf::from("/tmp/self-test")));
        assert_eq!(
            cli.self_test_directory().expect("合法自检参数"),
            Some(Path::new("/tmp/self-test"))
        );

        let cli = parse(&["--self-test=/tmp/self-test"]);
        assert_eq!(cli.self_test, Some(PathBuf::from("/tmp/self-test")));

        // 与用户数据目录/截图互斥：给出明确中文错误
        let cli = parse(&["--self-test", "/tmp/self-test", "--data-dir", "/tmp/data"]);
        assert!(
            cli.self_test_directory()
                .expect_err("应拒绝 --data-dir 冲突")
                .contains("--data-dir")
        );
        let cli = parse(&[
            "--self-test",
            "/tmp/self-test",
            "--screenshot",
            "/tmp/a.png",
        ]);
        assert!(
            cli.self_test_directory()
                .expect_err("应拒绝 --screenshot 冲突")
                .contains("--screenshot")
        );
        // 未指定时 Ok(None)
        assert_eq!(parse(&[]).self_test_directory().expect("无自检"), None);
    }

    /// 便携版：`--self-test` 必须显式给目录，缺目录不能被当成「未启用自检」而静默启动 GUI。
    #[test]
    fn self_test_requires_explicit_directory() {
        let cli = parse(&["--self-test"]);
        let message = cli.self_test_directory().expect_err("缺目录应报错");
        assert!(message.contains("--self-test"), "{message}");
        assert!(message.contains("目录"), "{message}");

        // 内联空值同样视为缺目录。
        let cli = parse(&["--self-test="]);
        assert!(cli.self_test_directory().is_err());

        // 下一个参数是另一个选项时不能把它当目录；该选项仍照常解析。
        let cli = parse(&["--self-test", "--page", "queue"]);
        assert!(cli.self_test_directory().is_err());
        assert_eq!(cli.page.as_deref(), Some("queue"));
    }

    #[test]
    fn unknown_args_are_preserved_for_startup_parser() {
        let cli = parse(&[
            "-i",
            "输入 文件.mkv",
            "--preset-file",
            "预设A",
            "fullscreen",
            "--unknown=1",
            "-test",
        ]);
        assert_eq!(
            cli.startup_args,
            vec![
                "-i".to_string(),
                "输入 文件.mkv".to_string(),
                "--preset-file".to_string(),
                "预设A".to_string(),
                "fullscreen".to_string(),
                "--unknown=1".to_string(),
                "-test".to_string(),
            ]
        );
        assert!(!cli.help);
    }

    #[test]
    fn help_and_version_flags() {
        assert!(parse(&["--help"]).help);
        assert!(parse(&["-h"]).help);
        assert!(parse(&["--version"]).version);
        assert!(parse(&["-V"]).version);
        assert!(!parse(&["--help"]).version);
    }

    #[test]
    fn help_lists_neutral_startup_flags_only() {
        let help = help_text();
        for flag in ["--preset-file", "--in-point", "--out-point"] {
            assert!(help.contains(flag), "帮助应包含 {flag}：\n{help}");
        }
        for legacy in [
            "-3fui_",
            "-3fuiVideoHelper",
            "3FUI",
            "FFmpegFreeUI",
            "LakeUI",
            "复刻",
            "原版",
            "支持者",
            "原作者",
        ] {
            assert!(
                !help.contains(legacy),
                "帮助不应包含旧项目字样「{legacy}」：\n{help}"
            );
        }
        // 通用/独立参数保持不变。
        for flag in [
            "-i",
            "-ffmpeg",
            "-test",
            "fullscreen",
            "--ffmpeg",
            "--ffprobe",
            "--ffplay",
        ] {
            assert!(help.contains(flag), "帮助应保留通用参数 {flag}");
        }
    }

    #[test]
    fn missing_option_value_is_tolerated() {
        let cli = parse(&["--page"]);
        assert_eq!(cli.page, None);
        assert!(cli.startup_args.is_empty());
    }

    // ------------------------------------------------------------------
    // Windows 命令行切分/重建
    // ------------------------------------------------------------------

    #[test]
    fn tokenizes_windows_command_lines() {
        assert_eq!(
            tokenize_command_line(r#"ffmpeg -i "输入 文件.mkv" -c:v libsvtav1 "输出 文件.mkv""#),
            vec![
                "ffmpeg",
                "-i",
                "输入 文件.mkv",
                "-c:v",
                "libsvtav1",
                "输出 文件.mkv"
            ]
        );
        // 连续空白与空引号。
        assert_eq!(
            tokenize_command_line(r#"  a   ""  b  "#),
            vec!["a", "", "b"]
        );
        // 引号内空白不切分；转义引号。
        assert_eq!(
            tokenize_command_line(r#"a "b c" "d\"e""#),
            vec!["a", "b c", "d\"e"]
        );
        // 无空白/空串。
        assert!(tokenize_command_line("").is_empty());
        assert!(tokenize_command_line("   ").is_empty());
    }

    #[test]
    fn quote_roundtrips_tokenize() {
        let args = vec![
            "simple".to_string(),
            "带 空格".to_string(),
            "含\"引号".to_string(),
            "反斜杠\\结尾\\".to_string(),
            String::new(),
        ];
        let line = join_command_line(&args);
        assert_eq!(tokenize_command_line(&line), args);
        // 无特殊字符时原样输出。
        assert_eq!(quote_windows_argument("C:/videos/a.mkv"), "C:/videos/a.mkv");
        assert_eq!(quote_windows_argument("a b"), "\"a b\"");
    }

    #[test]
    fn detects_ffmpeg_executables() {
        assert!(is_ffmpeg_executable("ffmpeg"));
        assert!(is_ffmpeg_executable("ffmpeg.exe"));
        assert!(is_ffmpeg_executable("FFMPEG.EXE"));
        assert!(is_ffmpeg_executable(r"C:\tools\ffmpeg\ffmpeg.exe"));
        assert!(is_ffmpeg_executable("/usr/bin/ffmpeg"));
        assert!(!is_ffmpeg_executable("ffprobe"));
        assert!(!is_ffmpeg_executable("my-ffmpeg"));
        assert!(!is_ffmpeg_executable(""));
    }

    // ------------------------------------------------------------------
    // -ffmpeg 独立命令行任务
    // ------------------------------------------------------------------

    #[test]
    fn parse_startup_ffmpeg_args_strips_executable() {
        // 形式 1：多个独立参数，首项是 ffmpeg 可执行文件。
        let args = vec![
            "-ffmpeg".to_string(),
            "ffmpeg".to_string(),
            "-i".to_string(),
            "in.mkv".to_string(),
            "-c:v".to_string(),
            "libsvtav1".to_string(),
            "out.mkv".to_string(),
        ];
        let startup = parse_startup_args(&args);
        assert_eq!(
            startup.ffmpeg_args,
            vec!["-i", "in.mkv", "-c:v", "libsvtav1", "out.mkv"]
        );
        assert_eq!(startup.ffmpeg_task_name.as_deref(), Some("in.mkv"));
        assert_eq!(
            startup.ffmpeg_command_line,
            "-i in.mkv -c:v libsvtav1 out.mkv"
        );
        assert!(matches!(
            startup.queue_request(),
            Some(StartupRequest::CommandLine { argv, task_name })
                if argv.len() == 5 && task_name.as_deref() == Some("in.mkv")
        ));

        // 形式 2：整条命令行作为单个参数（Windows 引号规则切分 + 去可执行名）。
        let args = vec![
            "-ffmpeg".to_string(),
            r#"C:\tools\ffmpeg.exe -i "输入 文件.mkv" -c:v libsvtav1 "输出 文件.mkv""#.to_string(),
        ];
        let startup = parse_startup_args(&args);
        assert_eq!(
            startup.ffmpeg_args,
            vec!["-i", "输入 文件.mkv", "-c:v", "libsvtav1", "输出 文件.mkv"]
        );
        assert_eq!(startup.ffmpeg_task_name.as_deref(), Some("输入 文件.mkv"));
        assert!(startup.ffmpeg_command_line.contains("\"输入 文件.mkv\""));
        // 重建的命令行可以再次切分回原参数。
        assert_eq!(
            tokenize_command_line(&startup.ffmpeg_command_line),
            startup.ffmpeg_args
        );

        // 形式 3：没有可执行名时原样保留。
        let startup =
            parse_startup_args(&["-ffmpeg".to_string(), "-i".to_string(), "b.mkv".to_string()]);
        assert_eq!(startup.ffmpeg_args, vec!["-i", "b.mkv"]);
        assert_eq!(startup.ffmpeg_task_name.as_deref(), Some("b.mkv"));
    }

    #[test]
    fn parse_startup_ffmpeg_stops_parsing_after_command() {
        // -ffmpeg 之后的 --preset-file 属于 ffmpeg 命令行，不能当启动参数解析。
        let args = vec![
            "-ffmpeg".to_string(),
            "-i".to_string(),
            "in.mkv".to_string(),
            "--preset-file".to_string(),
            "x".to_string(),
            "out.mkv".to_string(),
        ];
        let startup = parse_startup_args(&args);
        assert!(startup.preset.is_none());
        assert_eq!(
            startup.ffmpeg_args.last().map(String::as_str),
            Some("out.mkv")
        );
    }

    // ------------------------------------------------------------------
    // 输入/预设/入出点
    // ------------------------------------------------------------------

    #[test]
    fn parse_in_out_points() {
        let args = vec![
            "-i".to_string(),
            "视频 文件.mp4".to_string(),
            "--preset-file".to_string(),
            "预设A".to_string(),
            "--in-point".to_string(),
            "00:00:05.000".to_string(),
            "--out-point".to_string(),
            "00:00:10.500".to_string(),
        ];
        let startup = parse_startup_args(&args);
        assert_eq!(startup.input, Some(PathBuf::from("视频 文件.mp4")));
        assert_eq!(startup.preset.as_deref(), Some("预设A"));
        assert_eq!(startup.in_point.as_deref(), Some("00:00:05.000"));
        assert_eq!(startup.out_point.as_deref(), Some("00:00:10.500"));
        assert_eq!(startup.clip_edit_method, Some(EditMethod::Rough));
        let patch = startup.panel_patch().expect("应产生参数面板补丁");
        assert_eq!(patch.clip_edit_method, EditMethod::Rough);
        assert_eq!(patch.in_point.as_deref(), Some("00:00:05.000"));
        assert!(matches!(
            startup.queue_request(),
            Some(StartupRequest::PresetTask {
                clip_edit_method: Some(EditMethod::Rough),
                ..
            })
        ));
    }

    #[test]
    fn parse_long_flags_support_inline_values() {
        let startup = parse_startup_args(&[
            "--preset-file=预设A".to_string(),
            "--in-point=00:00:01.000".to_string(),
            "--out-point=00:00:02.500".to_string(),
        ]);
        assert_eq!(startup.preset.as_deref(), Some("预设A"));
        assert_eq!(startup.in_point.as_deref(), Some("00:00:01.000"));
        assert_eq!(startup.out_point.as_deref(), Some("00:00:02.500"));
        assert_eq!(startup.clip_edit_method, Some(EditMethod::Rough));
    }

    #[test]
    fn legacy_startup_flags_still_parse_as_aliases() {
        // 旧版 `-3fui_*` 不写入帮助，但继续静默解析（第二实例转发兼容）。
        let startup = parse_startup_args(&[
            "-i".to_string(),
            "a.mkv".to_string(),
            "-3fui_file".to_string(),
            "p".to_string(),
            "-3fuiVideoHelperInPointTime".to_string(),
            "1".to_string(),
            "-3fuiVideoHelperOutPointTime".to_string(),
            "2".to_string(),
        ]);
        assert_eq!(startup.input.as_deref(), Some(Path::new("a.mkv")));
        assert_eq!(startup.preset.as_deref(), Some("p"));
        assert_eq!(startup.in_point.as_deref(), Some("1"));
        assert_eq!(startup.out_point.as_deref(), Some("2"));
        assert_eq!(startup.clip_edit_method, Some(EditMethod::Rough));
    }

    #[test]
    fn parse_points_only_writes_panel_not_queue() {
        let startup = parse_startup_args(&["--in-point".to_string(), "5".to_string()]);
        assert!(
            startup.queue_request().is_none(),
            "没有 -i/--preset-file 时只写面板"
        );
        assert!(startup.panel_patch().is_some());
        assert_eq!(startup.clip_edit_method, Some(EditMethod::Rough));

        // 无入出点时不强制粗剪。
        let startup = parse_startup_args(&[
            "-i".to_string(),
            "a.mkv".to_string(),
            "--preset-file".to_string(),
            "p".to_string(),
        ]);
        assert!(startup.panel_patch().is_none());
        assert_eq!(startup.clip_edit_method, None);
        assert!(matches!(
            startup.queue_request(),
            Some(StartupRequest::PresetTask {
                clip_edit_method: None,
                ..
            })
        ));
    }

    #[test]
    fn parse_flags_and_empty_args() {
        assert!(parse_startup_args(&[]).is_empty());
        let startup = parse_startup_args(&["-test".to_string(), "fullscreen".to_string()]);
        assert!(startup.test_dialog);
        assert!(startup.fullscreen);
        assert!(!startup.is_empty());
    }

    #[test]
    fn missing_values_are_tolerated() {
        // 与 3FUI 一致：带值选项会盲目取下一个参数（即使它长得像另一个选项），
        // 末尾没有可取值时忽略而不 panic。
        let startup = parse_startup_args(&[
            "-i".to_string(),
            "--preset-file".to_string(),
            "--in-point".to_string(),
        ]);
        assert_eq!(startup.input.as_deref(), Some(Path::new("--preset-file")));
        assert!(startup.preset.is_none());
        assert!(startup.in_point.is_none());

        let startup = parse_startup_args(&[
            "-i".to_string(),
            "--preset-file".to_string(),
            "p".to_string(),
            "--in-point".to_string(),
        ]);
        // "--preset-file" 被 -i 当作输入文件吃掉，随后的 "p" 不是已识别选项。
        assert_eq!(startup.input.as_deref(), Some(Path::new("--preset-file")));
        assert!(startup.preset.is_none());
        assert!(startup.in_point.is_none());
    }

    #[test]
    fn summary_mentions_pending_actions() {
        let startup = parse_startup_args(&[
            "-i".to_string(),
            "a.mkv".to_string(),
            "--preset-file".to_string(),
            "p".to_string(),
            "--out-point".to_string(),
            "10".to_string(),
        ]);
        let summary = startup.summary();
        assert!(summary.contains("预设任务"));
        assert!(summary.contains("粗剪"));
        assert!(summary.contains("出点=10"));
    }

    /// 帮助不再包含已移除的 UDP 开关，并说明路径覆盖是会话级。
    #[test]
    fn help_text_drops_udp_and_describes_session_path_overrides() {
        let help = help_text();
        assert!(help.contains("启动参数:"), "帮助应保留启动参数段：\n{help}");
        assert!(help.contains("-i <文件>"), "帮助应列出 -i：\n{help}");
        assert!(
            help.contains("fullscreen"),
            "帮助应列出 fullscreen：\n{help}"
        );
        for flag in ["--ffmpeg", "--ffprobe", "--ffplay"] {
            assert!(help.contains(flag), "帮助应列出 {flag}：\n{help}");
        }
        assert!(
            help.contains("仅本次运行"),
            "帮助应说明路径覆盖是会话级：\n{help}"
        );
        for removed in ["NO_UDP", "UDP", "3FUI 兼容启动参数"] {
            assert!(
                !help.contains(removed),
                "帮助不应再包含已移除的「{removed}」：\n{help}"
            );
        }
    }

    /// CLI 路径覆盖要求存在且可执行；未提供保持 None；非法路径给出中文错误。
    #[test]
    fn ffmpeg_path_overrides_validate_executable_paths() {
        // 未提供任何覆盖 → 全部 None（保持设置原值）。
        assert!(
            parse(&[])
                .ffmpeg_path_overrides()
                .expect("无覆盖")
                .is_empty()
        );

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let root = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-cli-override-{}-{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).expect("建临时目录");
        let executable = root.join("ffmpeg");
        std::fs::write(&executable, b"#!/bin/sh\nexit 0\n").expect("写可执行文件");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mut permissions = std::fs::metadata(&executable)
                .expect("元数据")
                .permissions();
            permissions.set_mode(0o755);
            std::fs::set_permissions(&executable, permissions).expect("设置可执行权限");
        }

        let cli = parse(&[
            "--ffmpeg",
            executable.to_str().expect("路径"),
            "--ffprobe",
            executable.to_str().expect("路径"),
        ]);
        let overrides = cli.ffmpeg_path_overrides().expect("合法覆盖");
        assert_eq!(overrides.ffmpeg.as_deref(), Some(executable.as_path()));
        assert_eq!(overrides.ffprobe.as_deref(), Some(executable.as_path()));
        assert_eq!(overrides.ffplay, None, "未覆盖项保持 None");
        assert!(!overrides.is_empty());

        // 缺失路径：启动即失败并给出中文错误（不静默回退）。
        let missing = root.join("missing-ffmpeg");
        let error = parse(&["--ffmpeg", missing.to_str().expect("路径")])
            .ffmpeg_path_overrides()
            .expect_err("缺失路径应报错");
        assert!(error.contains("--ffmpeg"), "错误应指明参数：{error}");
        assert!(error.contains("不可执行"), "错误应说明原因：{error}");
        assert!(
            error.contains(missing.to_str().expect("路径")),
            "错误应包含路径：{error}"
        );

        // 目录不是可执行文件。
        let error = parse(&["--ffplay", root.to_str().expect("路径")])
            .ffmpeg_path_overrides()
            .expect_err("目录应报错");
        assert!(error.contains("--ffplay"), "错误应指明参数：{error}");

        // 不可执行位(Unix)：普通文件被拒绝。
        #[cfg(unix)]
        {
            let plain = root.join("plain-file");
            std::fs::write(&plain, b"x").expect("写普通文件");
            let error = parse(&["--ffprobe", plain.to_str().expect("路径")])
                .ffmpeg_path_overrides()
                .expect_err("不可执行文件应报错");
            assert!(error.contains("不可执行"), "错误应说明原因：{error}");
        }

        let _ = std::fs::remove_dir_all(&root);
    }
}
