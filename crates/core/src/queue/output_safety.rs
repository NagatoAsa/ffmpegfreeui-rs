//! 输出路径比较与失败清理安全谓词。
//!
//! 本模块只包含纯逻辑（不启动进程、不写文件、不执行清理），是「输出路径与失败
//! 清理安全」的唯一谓词入口；引擎在启动前预留输出与阶段失败/停止清理时消费。
//!
//! 路径比较键（[`output_compare_key_for`]）统一用于「输出==输入」「同输出互斥」
//! 「自动命名避让保留集合」与「清理前检查其它任务」：
//! - 绝对化并做词法规范化（`.`/`..`、重复与尾部路径分隔符）；
//! - 原生平台优先用文件系统解析符号链接；目标尚不存在时解析最近的已存在祖先目录再
//!   拼回剩余组件（Unix 符号链接目录下的未创建输出也能与真实路径比较相等）；
//! - Windows 规则忽略大小写，把 `/` 与 `\`、盘符、UNC 与 `\\?\` 扩展长度前缀视为等价；
//! - Unix 规则大小写敏感，反斜杠是普通文件名字符；
//! - 无法访问文件系统时回退到词法规范化结果（纯函数可测，且不会因解析失败而崩溃）。

use std::ffi::OsString;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::preset::{CommandStage, OutputFileParamUsage, PresetV6};
use crate::queue::{Task, TaskId, TaskState};
use crate::settings::FailedOutputDelete;

/// 路径比较规则。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PathFlavor {
    /// Unix 规则：大小写敏感，只有 `/` 是路径分隔符，反斜杠是普通文件名字符。
    Unix,
    /// Windows 规则：大小写不敏感，`/` 与 `\` 都是路径分隔符，支持盘符、UNC 与
    /// `\\?\` 扩展长度前缀，忽略尾部路径分隔符。
    Windows,
}

impl PathFlavor {
    /// 当前宿主平台的路径比较规则。
    pub const fn native() -> Self {
        #[cfg(windows)]
        {
            Self::Windows
        }
        #[cfg(not(windows))]
        {
            Self::Unix
        }
    }
}

/// 按当前平台规则返回用于比较的输出路径键。
pub fn output_compare_key(path: &Path) -> PathBuf {
    output_compare_key_for(path, PathFlavor::native())
}

/// 按指定平台规则返回用于比较的输出路径键。
///
/// 注入 [`PathFlavor`] 让 Windows 的大小写/分隔符/UNC/相对路径规则可在 Linux 上单测；
/// 只有与宿主平台一致的规则才会读文件系统解析符号链接，避免把宿主路径语义混入另一
/// 平台的比较。空路径返回空键（不视作任何真实文件）。
pub fn output_compare_key_for(path: &Path, flavor: PathFlavor) -> PathBuf {
    if path.as_os_str().is_empty() {
        return PathBuf::new();
    }
    let cwd = std::env::current_dir().ok();
    let resolved = if flavor == PathFlavor::native() {
        resolve_native_path(path)
    } else {
        None
    };
    let raw = resolved.as_deref().unwrap_or(path);
    let raw = raw.to_string_lossy();
    match flavor {
        PathFlavor::Unix => normalize_unix(&raw, cwd.as_deref()),
        PathFlavor::Windows => normalize_windows(&raw, cwd.as_deref()),
    }
}

/// 输出路径与输入路径是否指向同一文件（按当前平台比较键比较）。
pub fn output_equals_input(output: &Path, input: &Path) -> bool {
    output_equals_input_for(output, input, PathFlavor::native())
}

/// 按指定平台规则判断输出路径与输入路径是否指向同一文件。
pub fn output_equals_input_for(output: &Path, input: &Path, flavor: PathFlavor) -> bool {
    output_compare_key_for(output, flavor) == output_compare_key_for(input, flavor)
}

/// 计算某阶段失败/停止时允许清理的输出候选（3FUI `获取本阶段清理候选`）。
///
/// 条件逐项如下：
/// - 设置 `任务失败自动删除输出文件` 为「什么都不做」→ 无候选；
/// - 无预设、输出参数用法非「正常使用」或「完全自己写」非空 → 无候选；
/// - 仅「普通单次」与「二次编码第二遍」产生候选（探测/二压第一遍失败不清理）；
/// - 输出非空、`.mp4`（忽略大小写）、绝对路径、且不等于输入；
/// - 阶段开始时输出必须不存在（`fs::metadata` 返回 `NotFound`）；已存在或无法确认
///   不存在（权限错误、父路径是普通文件等）一律放弃清理，避免误删用户已有文件。
///
/// 本函数只读文件系统判断存在性，不删除任何文件；实际清理与三态决策由引擎在失败/
/// 停止收尾时执行。
pub fn cleanup_candidate_for_stage(
    preset: Option<&PresetV6>,
    failed_output_delete: FailedOutputDelete,
    stage: CommandStage,
    output: &Path,
    input: &Path,
) -> Option<PathBuf> {
    if failed_output_delete == FailedOutputDelete::DoNothing {
        return None;
    }
    let preset = preset?;
    if preset.output_file_param_usage != OutputFileParamUsage::Normal
        || !preset.custom_full_command.trim().is_empty()
    {
        return None;
    }
    if !matches!(
        stage,
        CommandStage::NormalSingle | CommandStage::TwoPassSecond
    ) {
        return None;
    }
    if output.as_os_str().is_empty()
        || !output
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("mp4"))
        || !output.is_absolute()
        || output_equals_input(output, input)
    {
        return None;
    }
    match fs::metadata(output) {
        Ok(_) => None,
        Err(error) if error.kind() == ErrorKind::NotFound => {
            // 悬空符号链接在 `metadata` 下同样表现为 `NotFound`，但它是阶段开始前
            // 已存在的目录项，不能当作「本阶段新建」而删除。
            if fs::symlink_metadata(output).is_ok() {
                return None;
            }
            // 父路径是普通文件时各平台 metadata 的错误分类不一致；保守地视作
            // 「无法确认不存在」，放弃清理。
            let parent_is_file = output
                .parent()
                .is_some_and(|parent| fs::metadata(parent).is_ok_and(|meta| !meta.is_dir()));
            if parent_is_file {
                return None;
            }
            Some(output.to_path_buf())
        }
        Err(_) => None,
    }
}

/// 清理前检查：除当前任务外，是否还有别的任务仍在使用该输出文件。
///
/// 对应 3FUI `有其他任务使用输出`：
/// - 跳过当前任务本身；候选为空或其它任务输出为空不阻止；
/// - 其它任务输出与候选路径比较键相等（平台大小写/分隔符/符号链接规则）；
/// - 且其它任务「正在执行」、或「恢复进程仍在运行」（`disconnected`）、或状态为已完成。
///
/// 已停止/错误且不在执行中的其它任务、待启动任务均不阻止清理。
pub fn other_task_uses_output(tasks: &[Task], current: &TaskId, candidate: &Path) -> bool {
    other_task_uses_output_for(tasks, current, candidate, PathFlavor::native())
}

/// 按指定平台路径比较规则执行 [`other_task_uses_output`]（测试可注入 Windows 规则）。
pub fn other_task_uses_output_for(
    tasks: &[Task],
    current: &TaskId,
    candidate: &Path,
    flavor: PathFlavor,
) -> bool {
    if candidate.as_os_str().is_empty() {
        return false;
    }
    let candidate_key = output_compare_key_for(candidate, flavor);
    tasks.iter().any(|task| {
        &task.id != current
            && !task.output.as_os_str().is_empty()
            && (task.is_executing() || task.disconnected || task.state == TaskState::Completed)
            && output_compare_key_for(&task.output, flavor) == candidate_key
    })
}

/// 原生平台的文件系统解析：已存在路径直接 `canonicalize`；目标不存在时逐级向上找到
/// 最近的已存在祖先做 `canonicalize`，再把剩余组件原样拼回。失败返回 `None`，由调用
/// 方回退到词法规范化。
fn resolve_native_path(path: &Path) -> Option<PathBuf> {
    if let Ok(canonical) = fs::canonicalize(path) {
        return Some(canonical);
    }
    let mut cursor = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(path)
    };
    let mut tail: Vec<OsString> = Vec::new();
    loop {
        if let Ok(canonical) = fs::canonicalize(&cursor) {
            let mut resolved = canonical;
            for part in tail.iter().rev() {
                resolved.push(part);
            }
            return Some(resolved);
        }
        let name = cursor.file_name()?.to_os_string();
        let parent = cursor.parent()?.to_path_buf();
        if parent == cursor {
            return None;
        }
        tail.push(name);
        cursor = parent;
    }
}

/// 词法解析组件：跳过空段与 `.`；`..` 在可回退范围内弹出上一段，根路径之上忽略；
/// 相对路径保留前导 `..`。`min_len` 保护不可弹出的前缀（UNC 的 server/share）。
fn resolve_components(
    mut output: Vec<String>,
    parts: impl IntoIterator<Item = String>,
    min_len: usize,
    rooted: bool,
) -> Vec<String> {
    for part in parts {
        match part.as_str() {
            "" | "." => {}
            ".." => {
                if output.len() > min_len {
                    output.pop();
                } else if !rooted {
                    output.push(part);
                }
            }
            _ => output.push(part),
        }
    }
    output
}

/// Unix 规则规范化：仅 `/` 分隔，大小写保持。
fn normalize_unix(raw: &str, cwd: Option<&Path>) -> PathBuf {
    if raw.starts_with('/') {
        let components = resolve_components(Vec::new(), raw.split('/').map(str::to_owned), 0, true);
        return PathBuf::from(format!("/{}", components.join("/")));
    }
    if let Some(cwd) = cwd {
        let cwd = cwd.to_string_lossy();
        if cwd.starts_with('/') {
            let base = cwd
                .split('/')
                .filter(|part| !part.is_empty())
                .map(str::to_owned)
                .collect::<Vec<_>>();
            let components = resolve_components(base, raw.split('/').map(str::to_owned), 0, true);
            return PathBuf::from(format!("/{}", components.join("/")));
        }
    }
    let components = resolve_components(Vec::new(), raw.split('/').map(str::to_owned), 0, false);
    PathBuf::from(components.join("/"))
}

/// Windows 规则规范化：`/` 与 `\` 等价，忽略大小写，支持盘符/UNC/扩展长度前缀。
fn normalize_windows(raw: &str, cwd: Option<&Path>) -> PathBuf {
    let stripped = strip_windows_verbatim(raw);
    let raw = stripped.as_str();
    if raw.starts_with("//") || raw.starts_with(r"\\") {
        // UNC：前两段 server/share 视为根，`..` 不得越过共享根。
        let components: Vec<String> = raw[2..]
            .split(['/', '\\'])
            .filter(|part| !part.is_empty())
            .map(str::to_owned)
            .collect();
        let protected = components.len().min(2);
        let head = components[..protected].to_vec();
        let rest = components[protected..].iter().cloned();
        let components = resolve_components(head, rest, protected, true);
        return PathBuf::from(format!("//{}", components.join("/")).to_lowercase());
    }
    if is_windows_drive(raw) {
        let drive = raw[..1].to_ascii_lowercase();
        let rest = &raw[2..];
        if rest.is_empty() {
            return PathBuf::from(format!("{drive}:"));
        }
        if rest.starts_with('/') || rest.starts_with('\\') {
            let components = resolve_components(
                Vec::new(),
                rest[1..].split(['/', '\\']).map(str::to_owned),
                0,
                true,
            );
            return PathBuf::from(format!("{drive}:/{}", components.join("/")).to_lowercase());
        }
        // 盘符相对路径（`C:foo`）：保留盘符，不当作绝对路径，也不拼接宿主 cwd。
        let components = resolve_components(
            Vec::new(),
            rest.split(['/', '\\']).map(str::to_owned),
            0,
            false,
        );
        return PathBuf::from(format!("{drive}:{}", components.join("/")).to_lowercase());
    }
    if raw.starts_with('/') || raw.starts_with('\\') {
        let components = resolve_components(
            Vec::new(),
            raw[1..].split(['/', '\\']).map(str::to_owned),
            0,
            true,
        );
        return PathBuf::from(format!("/{}", components.join("/")).to_lowercase());
    }
    if let Some(cwd) = cwd {
        let cwd_key = normalize_windows(&cwd.to_string_lossy(), None);
        let cwd_key = cwd_key.to_string_lossy();
        if cwd_key.starts_with('/') || is_windows_drive(&cwd_key) {
            let joined = format!("{cwd_key}/{raw}");
            return normalize_windows(&joined, None);
        }
    }
    let components = resolve_components(
        Vec::new(),
        raw.split(['/', '\\']).map(str::to_owned),
        0,
        false,
    );
    PathBuf::from(components.join("/").to_lowercase())
}

/// 去掉 Windows 扩展长度/设备前缀：`\\?\C:\...`、`\\.\C:\...`、`\\?\UNC\...`。
fn strip_windows_verbatim(raw: &str) -> String {
    let mut current = raw;
    if let Some(rest) = current
        .strip_prefix(r"\\?\")
        .or_else(|| current.strip_prefix("//?/"))
    {
        let bytes = rest.as_bytes();
        if bytes.len() >= 4
            && (bytes[..4].eq_ignore_ascii_case(b"UNC\\")
                || bytes[..4].eq_ignore_ascii_case(b"UNC/"))
        {
            return format!("//{}", &rest[4..]);
        }
        current = rest;
    } else if let Some(rest) = current
        .strip_prefix(r"\\.\")
        .or_else(|| current.strip_prefix("//./"))
    {
        current = rest;
    }
    current.to_owned()
}

/// 是否为 Windows 盘符前缀（`X:`；绝对/相对由冒号后是否有分隔符决定）。
fn is_windows_drive(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// 每测试独立临时目录（避免并行测试互相清理）。
    fn temp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-output-safety-{}-{tag}-{id}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 满足清理候选条件的预设：正常使用输出、无完全自己写参数。
    fn base_preset() -> PresetV6 {
        PresetV6 {
            output_file_param_usage: OutputFileParamUsage::Normal,
            custom_full_command: String::new(),
            ..PresetV6::default()
        }
    }

    #[test]
    fn output_compare_key_handles_windows_case_separator_and_trailing_variants() {
        let base = output_compare_key_for(Path::new(r"C:\Media\Out\Clip.MP4"), PathFlavor::Windows);
        for variant in [
            r"c:/media/out/clip.mp4",
            r"C:\Media\Out\.\Clip.MP4",
            r"C:\Media\Out\Clip.MP4\\",
            r"C:\Media\Out\Extra\..\Clip.MP4",
            r"C:/Media//Out/Clip.MP4",
            r"\\?\C:\Media\Out\Clip.MP4",
        ] {
            assert_eq!(
                output_compare_key_for(Path::new(variant), PathFlavor::Windows),
                base,
                "Windows 路径变体应比较相等：{variant}"
            );
        }
        assert_ne!(
            base,
            output_compare_key_for(Path::new(r"C:\Media\Out\Other.MP4"), PathFlavor::Windows)
        );
        // 盘符根与尾分隔变体。
        assert_eq!(
            output_compare_key_for(Path::new(r"C:\"), PathFlavor::Windows),
            output_compare_key_for(Path::new("c:/"), PathFlavor::Windows)
        );
        assert_eq!(
            output_compare_key_for(Path::new(r"C:\Media\Out\"), PathFlavor::Windows),
            output_compare_key_for(Path::new(r"C:\Media\Out"), PathFlavor::Windows)
        );
        // UNC（含扩展长度前缀）与正斜杠写法等价。
        let unc = output_compare_key_for(
            Path::new(r"\\Server\Share\Dir\File.MP4"),
            PathFlavor::Windows,
        );
        for variant in [
            r"//server/share/dir/file.mp4",
            r"\\SERVER\share\dir\FILE.MP4\",
            r"\\?\UNC\Server\Share\Dir\File.MP4",
        ] {
            assert_eq!(
                output_compare_key_for(Path::new(variant), PathFlavor::Windows),
                unc,
                "UNC 路径变体应比较相等：{variant}"
            );
        }
        // 相对路径按当前目录绝对化，且大小写/分隔符不敏感。
        let cwd = std::env::current_dir().unwrap();
        let relative = output_compare_key_for(Path::new(r"out\Clip.MP4"), PathFlavor::Windows);
        let absolute =
            output_compare_key_for(&cwd.join("out").join("Clip.mp4"), PathFlavor::Windows);
        assert_eq!(relative, absolute, "Windows 相对路径应按当前目录绝对化");
        assert_eq!(
            output_compare_key_for(Path::new(r".\out\.\..\OUT\clip.mp4"), PathFlavor::Windows),
            output_compare_key_for(Path::new(r"out\clip.mp4"), PathFlavor::Windows)
        );
    }

    #[test]
    fn output_compare_key_unix_is_case_sensitive() {
        let base = output_compare_key_for(Path::new("/Media/Out/clip.mp4"), PathFlavor::Unix);
        assert_ne!(
            base,
            output_compare_key_for(Path::new("/Media/Out/Clip.mp4"), PathFlavor::Unix),
            "Unix 路径比较必须区分大小写"
        );
        // Unix 下反斜杠是普通文件名字符，不是分隔符。
        assert_ne!(
            output_compare_key_for(Path::new(r"C:\Media\out.mp4"), PathFlavor::Unix),
            output_compare_key_for(Path::new("C:/Media/out.mp4"), PathFlavor::Unix)
        );
        // 尾分隔、`.`、`..` 与重复分隔符按词法规范化。
        for variant in [
            "/Media/Out/clip.mp4/",
            "/Media/Out/./clip.mp4",
            "/Media/Out/Extra/../clip.mp4",
            "//Media//Out/clip.mp4",
        ] {
            assert_eq!(
                output_compare_key_for(Path::new(variant), PathFlavor::Unix),
                base,
                "Unix 路径变体应比较相等：{variant}"
            );
        }
        assert_eq!(
            output_compare_key_for(Path::new("./media/clip.mp4"), PathFlavor::Unix),
            output_compare_key_for(Path::new("media/clip.mp4"), PathFlavor::Unix)
        );
        #[cfg(unix)]
        {
            let cwd = std::env::current_dir().unwrap();
            let absolute = cwd.join("media").join("clip.mp4");
            assert_eq!(
                output_compare_key_for(&absolute, PathFlavor::Unix),
                output_compare_key_for(Path::new("media/clip.mp4"), PathFlavor::Unix),
                "Unix 相对路径应按当前目录绝对化"
            );
        }
        #[cfg(not(windows))]
        assert_eq!(
            output_compare_key(Path::new("/Media/Out/clip.mp4")),
            base,
            "原生平台比较键应默认使用 Unix 规则"
        );
    }

    #[cfg(unix)]
    #[test]
    fn output_compare_key_unix_resolves_symlinks_for_existing_and_missing_outputs() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("unix-symlink");
        let real = dir.join("real");
        fs::create_dir_all(&real).unwrap();
        let link = dir.join("link");
        symlink(&real, &link).unwrap();

        // 已存在文件：canonicalize 解析符号链接。
        fs::write(real.join("clip.mp4"), b"x").unwrap();
        assert_eq!(
            output_compare_key_for(&link.join("clip.mp4"), PathFlavor::Unix),
            output_compare_key_for(&real.join("clip.mp4"), PathFlavor::Unix)
        );
        // 尚不存在的新输出：解析最近的已存在祖先，避免通过符号链接目录绕过
        // 「输出==输入 / 同输出 / 清理前检查」。
        assert_eq!(
            output_compare_key_for(&link.join("new.mp4"), PathFlavor::Unix),
            output_compare_key_for(&real.join("new.mp4"), PathFlavor::Unix)
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn output_equals_input_uses_compare_key() {
        // Windows 规则：大小写、分隔符、尾分隔、`..` 变体都等同于同一文件。
        assert!(output_equals_input_for(
            Path::new(r"C:\Media\Clip.MP4"),
            Path::new("c:/media/clip.mp4"),
            PathFlavor::Windows,
        ));
        assert!(output_equals_input_for(
            Path::new(r"C:\Media\Clip.MP4"),
            Path::new(r"C:\Media\Sub\..\Clip.MP4"),
            PathFlavor::Windows,
        ));
        assert!(!output_equals_input_for(
            Path::new(r"C:\Media\Clip.MP4"),
            Path::new(r"C:\Media\Other.MP4"),
            PathFlavor::Windows,
        ));
        // Unix 规则保持大小写敏感。
        assert!(!output_equals_input_for(
            Path::new("/media/clip.mp4"),
            Path::new("/media/Clip.mp4"),
            PathFlavor::Unix,
        ));

        // 原生比较入口：字面不同（经 `sub/..`）仍判定为输入文件本身。
        let dir = temp_dir("equals-input");
        let sub = dir.join("sub");
        fs::create_dir_all(&sub).unwrap();
        let input = dir.join("in.mp4");
        fs::write(&input, b"input").unwrap();
        assert!(output_equals_input(&sub.join("..").join("in.mp4"), &input));
        let missing = dir.join("missing.mp4");
        assert!(output_equals_input(
            &sub.join("..").join("missing.mp4"),
            &missing
        ));
        assert!(!output_equals_input(&dir.join("out.mp4"), &input));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_candidate_only_normal_single_or_second_pass_second() {
        let dir = temp_dir("cleanup-stage");
        let output = dir.join("out.mp4");
        let input = dir.join("in.mp4");
        let preset = base_preset();
        for action in [
            FailedOutputDelete::RecycleBin,
            FailedOutputDelete::Permanently,
        ] {
            for stage in [CommandStage::NormalSingle, CommandStage::TwoPassSecond] {
                assert_eq!(
                    cleanup_candidate_for_stage(Some(&preset), action, stage, &output, &input),
                    Some(output.clone()),
                    "普通单次/二压第二遍应产生候选：{action:?}/{stage:?}"
                );
            }
            for stage in [CommandStage::ProbeDuration, CommandStage::TwoPassFirst] {
                assert_eq!(
                    cleanup_candidate_for_stage(Some(&preset), action, stage, &output, &input),
                    None,
                    "探测/二压第一遍不得产生清理候选：{action:?}/{stage:?}"
                );
            }
        }
        // DoNothing（设置值 > 1）不产生候选，任何阶段都不清理。
        for stage in [CommandStage::NormalSingle, CommandStage::TwoPassSecond] {
            assert_eq!(
                cleanup_candidate_for_stage(
                    Some(&preset),
                    FailedOutputDelete::DoNothing,
                    stage,
                    &output,
                    &input
                ),
                None
            );
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_candidate_requires_preset_normal_usage_and_no_custom_full_command() {
        let dir = temp_dir("cleanup-preset");
        let output = dir.join("out.mp4");
        let input = dir.join("in.mp4");
        let stage = CommandStage::NormalSingle;
        assert_eq!(
            cleanup_candidate_for_stage(
                None,
                FailedOutputDelete::RecycleBin,
                stage,
                &output,
                &input
            ),
            None,
            "无预设（命令行任务）不产生清理候选"
        );
        let mut preset = base_preset();
        for usage in [
            OutputFileParamUsage::NoAttach,
            OutputFileParamUsage::DeclareDiscardOutput,
        ] {
            preset.output_file_param_usage = usage;
            assert_eq!(
                cleanup_candidate_for_stage(
                    Some(&preset),
                    FailedOutputDelete::RecycleBin,
                    stage,
                    &output,
                    &input
                ),
                None,
                "非正常输出用法不产生清理候选：{usage:?}"
            );
        }
        preset.output_file_param_usage = OutputFileParamUsage::Normal;
        preset.custom_full_command = "-c copy".to_owned();
        assert_eq!(
            cleanup_candidate_for_stage(
                Some(&preset),
                FailedOutputDelete::RecycleBin,
                stage,
                &output,
                &input
            ),
            None,
            "完全自己写参数不产生清理候选"
        );
        // 仅空白与引擎「完全自己写」判定一致：视为空。
        preset.custom_full_command = "   \t".to_owned();
        assert_eq!(
            cleanup_candidate_for_stage(
                Some(&preset),
                FailedOutputDelete::RecycleBin,
                stage,
                &output,
                &input
            ),
            Some(output.clone())
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cleanup_candidate_requires_absent_absolute_mp4_non_input() {
        let dir = temp_dir("cleanup-paths");
        let input = dir.join("in.mp4");
        let preset = base_preset();
        let candidate = |output: &Path| {
            cleanup_candidate_for_stage(
                Some(&preset),
                FailedOutputDelete::Permanently,
                CommandStage::NormalSingle,
                output,
                &input,
            )
        };
        // 阶段开始时不存在的绝对 `.mp4` 输出 → 候选。
        let output = dir.join("out.mp4");
        assert_eq!(candidate(&output), Some(output.clone()));
        // 扩展名大小写不敏感。
        let upper = dir.join("out.MP4");
        assert_eq!(candidate(&upper), Some(upper.clone()));
        // 非 `.mp4`、空输出、相对路径 → 无候选。
        assert_eq!(candidate(&dir.join("out.mkv")), None);
        assert_eq!(candidate(Path::new("")), None);
        assert_eq!(candidate(Path::new("relative.mp4")), None);
        // 输出 == 输入（用 `sub/..` 字面变体证明走比较键）→ 无候选。
        let sub = dir.join("sub");
        fs::create_dir_all(&sub).unwrap();
        let same_input = dir.join("same.mp4");
        assert_eq!(
            cleanup_candidate_for_stage(
                Some(&preset),
                FailedOutputDelete::Permanently,
                CommandStage::NormalSingle,
                &sub.join("..").join("same.mp4"),
                &same_input,
            ),
            None,
            "输出==输入不得产生清理候选"
        );
        // 阶段开始时已存在（文件或同名目录）→ 无候选。
        fs::write(&output, b"exists").unwrap();
        assert_eq!(candidate(&output), None);
        let dir_output = dir.join("dir.mp4");
        fs::create_dir_all(&dir_output).unwrap();
        assert_eq!(candidate(&dir_output), None);
        // 父路径是普通文件：无法确认不存在 → 保守无候选。
        let parent_file = dir.join("not-a-dir");
        fs::write(&parent_file, b"x").unwrap();
        assert_eq!(candidate(&parent_file.join("out.mp4")), None);
        // 输入文件在 temp dir 中不存在也不影响判定（仅比较路径）。
        assert!(!same_input.exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn cleanup_candidate_rejects_pre_existing_broken_symlink() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("cleanup-broken-link");
        let input = dir.join("in.mp4");
        let output = dir.join("out.mp4");
        let preset = base_preset();
        symlink(dir.join("missing-target.mp4"), &output).unwrap();
        assert!(!output.exists(), "悬空链接的 metadata 应不存在");
        assert_eq!(
            cleanup_candidate_for_stage(
                Some(&preset),
                FailedOutputDelete::Permanently,
                CommandStage::NormalSingle,
                &output,
                &input,
            ),
            None,
            "阶段开始前已存在的悬空符号链接不得成为清理候选"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    fn task_with_output(id: &str, output: impl Into<PathBuf>) -> Task {
        let mut task = Task::new_preset("/videos/in.mp4", PresetV6::default());
        task.id = TaskId::from_string(id);
        task.output = output.into();
        task
    }

    #[test]
    fn other_task_uses_output_ignores_current_pending_and_other_paths() {
        let candidate = Path::new("/out/clip.mp4");
        let current_id = TaskId::from_string("current");
        let mut current = task_with_output("current", "/out/clip.mp4");
        assert!(current.begin_execution().is_valid());
        let tasks = vec![current, task_with_output("pending", "/out/clip.mp4")];
        assert!(
            !other_task_uses_output(&tasks, &current_id, candidate),
            "当前任务本身与待启动任务不得阻止清理"
        );
        let unrelated = vec![
            task_with_output("other", "/out/other.mp4"),
            task_with_output("empty", ""),
        ];
        assert!(!other_task_uses_output(&unrelated, &current_id, candidate));
        assert!(!other_task_uses_output(
            &unrelated,
            &current_id,
            Path::new("")
        ));
    }

    #[test]
    fn other_task_uses_output_blocks_completed_and_executing_tasks() {
        let candidate = Path::new("/out/clip.mp4");
        let current_id = TaskId::from_string("current");
        // 比较键变体：`.`、`..`、尾分隔符与重复分隔符都指向同一输出。
        for variant in [
            "/out/./clip.mp4",
            "/out/sub/../clip.mp4",
            "/out/clip.mp4/",
            "/out//clip.mp4",
        ] {
            let mut completed = task_with_output("done", variant);
            completed.state = TaskState::Completed;
            assert!(
                other_task_uses_output(std::slice::from_ref(&completed), &current_id, candidate),
                "已完成任务占用输出：{variant}"
            );
        }
        // 其它任务正在执行（正在处理/已暂停）→ 阻止。
        for paused in [false, true] {
            let mut running = task_with_output("run", "/out/clip.mp4");
            assert!(running.begin_execution().is_valid());
            if paused {
                assert!(running.pause());
            }
            assert!(
                other_task_uses_output(std::slice::from_ref(&running), &current_id, candidate),
                "执行中任务不得被清理：paused={paused}"
            );
        }
        // 恢复进程仍在运行（disconnected）→ 阻止。
        let mut disconnected = task_with_output("disc", "/out/clip.mp4");
        assert!(disconnected.begin_execution().is_valid());
        disconnected.disconnected = true;
        assert!(other_task_uses_output(
            std::slice::from_ref(&disconnected),
            &current_id,
            candidate
        ));
        // 已停止/错误且不在执行 → 不阻止。
        let mut stopped = task_with_output("stopped", "/out/clip.mp4");
        let token = stopped.begin_execution();
        assert!(stopped.request_stop());
        assert!(stopped.finish_execution(token));
        assert_eq!(stopped.state, TaskState::Stopped);
        let mut error = task_with_output("error", "/out/clip.mp4");
        let token = error.begin_execution();
        assert!(error.mark_failed());
        assert!(error.finish_execution(token));
        assert_eq!(error.state, TaskState::Error);
        assert!(
            !other_task_uses_output(&[stopped, error], &current_id, candidate),
            "已停止/错误任务不得阻止清理"
        );
    }

    #[test]
    fn other_task_uses_output_uses_native_case_rules() {
        let current_id = TaskId::from_string("current");
        #[cfg(not(windows))]
        {
            let mut completed = task_with_output("done", "/out/CLIP.mp4");
            completed.state = TaskState::Completed;
            assert!(
                !other_task_uses_output(
                    std::slice::from_ref(&completed),
                    &current_id,
                    Path::new("/out/clip.mp4")
                ),
                "Unix 比较必须区分大小写"
            );
        }
        #[cfg(windows)]
        {
            let mut completed = task_with_output("done", r"C:\Out\CLIP.MP4");
            completed.state = TaskState::Completed;
            assert!(
                other_task_uses_output(
                    std::slice::from_ref(&completed),
                    &current_id,
                    Path::new(r"c:/out/clip.mp4")
                ),
                "Windows 比较必须忽略大小写与分隔符"
            );
        }
    }

    #[test]
    fn other_task_uses_output_windows_flavor_variants() {
        let current = TaskId::from_string("current");
        let mut completed = task_with_output("done", r"C:\Media\Out\Clip.MP4");
        completed.state = TaskState::Completed;
        for variant in [
            r"c:/media/out/clip.mp4",
            r"C:\Media\.\Out\Clip.mp4\\",
            r"C:\Media\Out\Extra\..\Clip.mp4",
            r"\\?\C:\Media\Out\Clip.MP4",
        ] {
            assert!(
                other_task_uses_output_for(
                    std::slice::from_ref(&completed),
                    &current,
                    Path::new(variant),
                    PathFlavor::Windows
                ),
                "Windows 比较变体应命中同一输出：{variant}"
            );
        }
        assert!(!other_task_uses_output_for(
            std::slice::from_ref(&completed),
            &current,
            Path::new(r"C:\Media\Out\Other.mp4"),
            PathFlavor::Windows
        ));
        // Unix 注入：大小写敏感，`.` 变体仍相等。
        let mut unix_completed = task_with_output("unix", "/Media/Out/clip.mp4");
        unix_completed.state = TaskState::Completed;
        assert!(other_task_uses_output_for(
            std::slice::from_ref(&unix_completed),
            &current,
            Path::new("/Media/Out/./clip.mp4"),
            PathFlavor::Unix
        ));
        assert!(!other_task_uses_output_for(
            std::slice::from_ref(&unix_completed),
            &current,
            Path::new("/Media/Out/Clip.mp4"),
            PathFlavor::Unix
        ));
    }

    #[test]
    fn other_task_uses_output_compares_relative_and_absolute_paths() {
        let cwd = std::env::current_dir().unwrap();
        let absolute = cwd.join("ffmpegfreeui-rs-other-task-output.mp4");
        let mut completed = task_with_output("done", absolute);
        completed.state = TaskState::Completed;
        assert!(
            other_task_uses_output(
                std::slice::from_ref(&completed),
                &TaskId::from_string("current"),
                Path::new("ffmpegfreeui-rs-other-task-output.mp4")
            ),
            "相对路径与绝对路径应比较为同一输出"
        );
    }

    #[cfg(unix)]
    #[test]
    fn other_task_uses_output_resolves_symlinked_directory() {
        use std::os::unix::fs::symlink;

        let dir = temp_dir("other-task-symlink");
        let real = dir.join("real");
        fs::create_dir_all(&real).unwrap();
        let link = dir.join("link");
        symlink(&real, &link).unwrap();
        let mut completed = task_with_output("done", real.join("out.mp4"));
        completed.state = TaskState::Completed;
        assert!(other_task_uses_output(
            std::slice::from_ref(&completed),
            &TaskId::from_string("current"),
            &link.join("out.mp4")
        ));
        let _ = fs::remove_dir_all(&dir);
    }
}
