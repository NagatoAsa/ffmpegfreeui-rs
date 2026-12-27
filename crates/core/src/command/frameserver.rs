//! 帧服务器脚本生成（3FUI `编码任务_v6.vb:810-826` `生成帧服务器脚本`）。
//!
//! 任务执行前按模板生成 `<输入词干>.<任务ID>.avs/.vpy`：
//! - 模板路径：绝对路径原样使用，相对路径按应用启动目录解析
//!   （3FUI `解析帧服务器模板路径`，这里由调用方传入 `template_base_dir`）；
//! - 内容：读取模板文本并替换全部 `<FilePath>` 为输入文件路径；
//! - 输出路径：复用 [`crate::command::derive_script_path`]（任务 ID 作为脚本后缀），
//!   VapourSynth 扩展名取模板文件名扩展名（`Path.GetExtension` 语义）。
//!
//! 模板不存在时返回错误（3FUI 抛 `FileNotFoundException`，任务进入错误状态）。
//!
//! 写入方式：先写同目录唯一临时文件，再 `rename` 到目标路径（同一文件系统内原子替换）。
//! 任何一步失败都删除临时文件并返回 [`FrameserverError::WriteScript`]——不会在目标路径
//! 留下半截脚本；生成中途失败的回滚逻辑仍覆盖此前已成功写出的脚本。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::preset::PresetV6;

use super::{derive_script_path, vapoursynth_script_extension};

/// 生成成功的一个帧服务器脚本。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FrameserverScript {
    /// 脚本写入路径。
    pub path: PathBuf,
    /// 写出的完整文本（模板替换 `<FilePath>` 后）。
    pub content: String,
}

/// 帧服务器脚本生成错误。
#[derive(Debug, thiserror::Error)]
pub enum FrameserverError {
    /// 模板文件不存在。
    #[error("{kind} 脚本模板文件不存在：{path}")]
    TemplateMissing {
        /// 显示名称(`AviSynth` / `VapourSynth`)。
        kind: &'static str,
        /// 解析后的模板路径。
        path: PathBuf,
    },
    /// 读取模板失败。
    #[error("读取 {kind} 脚本模板失败：{source}")]
    ReadTemplate {
        /// 显示名称(`AviSynth` / `VapourSynth`)。
        kind: &'static str,
        /// IO 错误。
        source: std::io::Error,
    },
    /// 无法从输入文件派生脚本路径。
    #[error("无法从输入文件派生 {kind} 脚本路径（输入文件为空）")]
    DerivePath {
        /// 显示名称(`AviSynth` / `VapourSynth`)。
        kind: &'static str,
    },
    /// 写入脚本失败。
    #[error("写入 {kind} 脚本失败：{source}")]
    WriteScript {
        /// 显示名称(`AviSynth` / `VapourSynth`)。
        kind: &'static str,
        /// IO 错误。
        source: std::io::Error,
    },
}

/// 解析帧服务器模板路径（3FUI `解析帧服务器模板路径`）：
/// 去首尾空白；空串原样返回；绝对路径原样；相对路径拼到 `base_dir` 后规范化。
pub fn resolve_template_path(template: &str, base_dir: &Path) -> PathBuf {
    let raw = template.trim();
    if raw.is_empty() {
        return PathBuf::new();
    }
    let path = Path::new(raw);
    if path.is_absolute() {
        return path.to_path_buf();
    }
    let joined = base_dir.join(path);
    joined.canonicalize().unwrap_or(joined)
}

/// 渲染脚本内容：把模板中的全部 `<FilePath>` 替换为输入文件路径。
pub fn render_script(template_content: &str, input_file: &str) -> String {
    template_content.replace("<FilePath>", input_file)
}

/// 生成任务帧服务器脚本（AVS 在前、VPY 在后，与 3FUI 一致）。
///
/// `task_suffix` 为任务 ID（3FUI `帧服务器脚本后缀:=task.ID`）；空后缀时脚本名为
/// `<输入词干>.input.avs/.vpy`（3FUI `清理二次编码日志文件名` 的 `input` 兜底）。
///
/// 生成中途失败（例如 AVS 已写出、VPY 模板缺失）时回滚本次已写出的脚本：
/// 3FUI `编码任务_v6.vb:541` 的 `Finally` 会统一 `清理帧服务器缓存`，本函数在
/// 任务甚至没启动成功时也不能留下残留文件。
pub fn generate_frameserver_scripts(
    preset: &PresetV6,
    input_file: &Path,
    task_suffix: &str,
    template_base_dir: &Path,
) -> Result<Vec<FrameserverScript>, FrameserverError> {
    let input_text = input_file.to_string_lossy().into_owned();
    let mut scripts = Vec::new();

    let result: Result<(), FrameserverError> = (|| {
        if preset.frameserver_use_avisynth {
            scripts.push(generate_one(
                "AviSynth",
                &preset.frameserver_avs_script,
                ".avs",
                &input_text,
                task_suffix,
                template_base_dir,
            )?);
        }
        if preset.frameserver_use_vapoursynth {
            let extension = vapoursynth_script_extension(&preset.frameserver_vpy_script);
            scripts.push(generate_one(
                "VapourSynth",
                &preset.frameserver_vpy_script,
                &extension,
                &input_text,
                task_suffix,
                template_base_dir,
            )?);
        }
        Ok(())
    })();
    if let Err(error) = result {
        // 回滚本次已写出的脚本（都是本函数刚创建的文件，不涉及用户文件）。
        for script in &scripts {
            let _ = std::fs::remove_file(&script.path);
        }
        return Err(error);
    }
    Ok(scripts)
}

/// 派生本任务会生成的帧服务器脚本路径（纯函数：不读模板、不写文件）。
///
/// 与 [`generate_frameserver_scripts`] 写出的路径一一对应（AVS 在前、VPY 在后），
/// 供队列引擎在恢复/清理时按任务 ID 重算残留脚本位置；模板为空等无法派生的情况跳过。
pub fn frameserver_script_paths(
    preset: &PresetV6,
    input_file: &Path,
    task_suffix: &str,
) -> Vec<PathBuf> {
    let input_text = input_file.to_string_lossy().into_owned();
    let mut paths = Vec::new();
    if preset.frameserver_use_avisynth {
        push_script_path(&mut paths, &input_text, ".avs", task_suffix);
    }
    if preset.frameserver_use_vapoursynth {
        let extension = vapoursynth_script_extension(&preset.frameserver_vpy_script);
        push_script_path(&mut paths, &input_text, &extension, task_suffix);
    }
    paths
}

fn push_script_path(
    paths: &mut Vec<PathBuf>,
    input_text: &str,
    extension: &str,
    task_suffix: &str,
) {
    let derived = derive_script_path(input_text, extension, task_suffix);
    if !derived.trim().is_empty() {
        paths.push(PathBuf::from(derived));
    }
}

/// 清理本任务残留的帧服务器脚本（恢复/退出后残留清理用，返回删除数量）。
///
/// **只删除内容与「当前模板渲染结果」完全一致的文件**——这是本任务当初写出的内容，
/// 可证明文件由本项目生成；以下情况一律保留，避免误删用户文件：
/// - 模板缺失/不可读（无法证明归属）；
/// - 目标文件不存在或内容不同（用户文件，或模板在任务结束后被修改）；
/// - 路径无法从输入派生。
///
/// 3FUI 等价语义：`编码任务_v6.vb:541,878,922-928` 在任务结束/释放资源时删除
/// `AviSynthCachePath`/`VapourSynthCachePath`；本函数用于 Detach 后「下次恢复」清理残留。
pub fn cleanup_generated_scripts(
    preset: &PresetV6,
    input_file: &Path,
    task_suffix: &str,
    template_base_dir: &Path,
) -> usize {
    let input_text = input_file.to_string_lossy().into_owned();
    let mut removed = 0;
    if preset.frameserver_use_avisynth {
        removed += cleanup_one(
            &preset.frameserver_avs_script,
            ".avs",
            &input_text,
            task_suffix,
            template_base_dir,
        );
    }
    if preset.frameserver_use_vapoursynth {
        let extension = vapoursynth_script_extension(&preset.frameserver_vpy_script);
        removed += cleanup_one(
            &preset.frameserver_vpy_script,
            &extension,
            &input_text,
            task_suffix,
            template_base_dir,
        );
    }
    removed
}

fn cleanup_one(
    template: &str,
    extension: &str,
    input_text: &str,
    task_suffix: &str,
    template_base_dir: &Path,
) -> usize {
    let template_path = resolve_template_path(template, template_base_dir);
    let Ok(template_content) = std::fs::read_to_string(&template_path) else {
        return 0;
    };
    let expected = render_script(&template_content, input_text);
    let derived = derive_script_path(input_text, extension, task_suffix);
    if derived.trim().is_empty() {
        return 0;
    }
    let path = PathBuf::from(derived);
    if std::fs::read_to_string(&path).ok().as_deref() != Some(expected.as_str()) {
        return 0;
    }
    usize::from(std::fs::remove_file(&path).is_ok())
}

fn generate_one(
    kind: &'static str,
    template: &str,
    extension: &str,
    input_file: &str,
    task_suffix: &str,
    template_base_dir: &Path,
) -> Result<FrameserverScript, FrameserverError> {
    let template_path = resolve_template_path(template, template_base_dir);
    if !template_path.is_file() {
        return Err(FrameserverError::TemplateMissing {
            kind,
            path: template_path,
        });
    }
    let template_content = std::fs::read_to_string(&template_path)
        .map_err(|source| FrameserverError::ReadTemplate { kind, source })?;
    let content = render_script(&template_content, input_file);
    let derived = derive_script_path(input_file, extension, task_suffix);
    if derived.trim().is_empty() {
        return Err(FrameserverError::DerivePath { kind });
    }
    let path = PathBuf::from(derived);
    write_script_atomically(&path, kind, &content)?;
    Ok(FrameserverScript { path, content })
}

/// 原子写入：同目录唯一临时文件 → `write_all`/`flush` → `rename` 到目标路径。
///
/// - 临时文件与目标同目录，保证 `rename` 在同一文件系统内原子替换（Unix 覆盖已有文件；
///   Windows `std::fs::rename` 使用 `MoveFileExW(MOVEFILE_REPLACE_EXISTING)` 同样覆盖）；
/// - 任一步失败都删除临时文件，目标路径不会出现半截内容；
/// - 临时文件名含进程 id + 单调计数，避免并发写出时互相覆盖；若残留同名临时文件
///   （上次崩溃 + PID 复用）则换下一个计数重试，最多 `TEMP_FILE_ATTEMPTS` 次。
fn write_script_atomically(
    path: &Path,
    kind: &'static str,
    content: &str,
) -> Result<(), FrameserverError> {
    use std::io::Write as _;

    /// 临时文件名冲突时的重试次数（冲突来自上次崩溃残留 + PID 复用，概率极低）。
    const TEMP_FILE_ATTEMPTS: u32 = 32;
    static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "frameserver-script".to_owned());

    let mut attempt = 0;
    loop {
        let counter = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let temp_path = parent.join(format!(
            ".{file_name}.{}.{counter}.tmp",
            crate::runtime::process_id()
        ));
        let mut file = match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp_path)
        {
            Ok(file) => file,
            Err(error)
                if error.kind() == std::io::ErrorKind::AlreadyExists
                    && attempt < TEMP_FILE_ATTEMPTS =>
            {
                attempt += 1;
                continue;
            }
            Err(source) => return Err(FrameserverError::WriteScript { kind, source }),
        };
        let write_result = (|| -> std::io::Result<()> {
            file.write_all(content.as_bytes())?;
            file.flush()?;
            drop(file);
            std::fs::rename(&temp_path, path)
        })();
        if let Err(source) = write_result {
            // 写失败/改名失败都不留下临时文件或半截脚本（目标路径保持原状）。
            let _ = std::fs::remove_file(&temp_path);
            return Err(FrameserverError::WriteScript { kind, source });
        }
        return Ok(());
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 逐字段构造 3FUI 预设，可读性更好。

    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn temp_dir(tag: &str) -> PathBuf {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-frameserver-{}-{tag}-{id}",
            crate::runtime::process_id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn render_replaces_all_file_path_occurrences() {
        let template =
            "LoadPlugin(\"x\")\nA = DirectShowSource(\"<FilePath>\")\nB = \"<FilePath>\"";
        assert_eq!(
            render_script(template, "/videos/输入 测试.mp4"),
            "LoadPlugin(\"x\")\nA = DirectShowSource(\"/videos/输入 测试.mp4\")\nB = \"/videos/输入 测试.mp4\""
        );
    }

    #[test]
    fn resolve_template_path_handles_absolute_and_relative() {
        let base = Path::new("/opt/3fui");
        assert_eq!(
            resolve_template_path(" templates/a.avs ", base),
            PathBuf::from("/opt/3fui/templates/a.avs")
        );
        assert_eq!(
            resolve_template_path("/abs/a.vpy", base),
            PathBuf::from("/abs/a.vpy")
        );
        assert_eq!(resolve_template_path("   ", base), PathBuf::new());
    }

    #[test]
    fn generates_avs_and_vpy_with_task_id_suffix() {
        let dir = temp_dir("generate");
        let input = dir.join("in.mp4");
        std::fs::write(&input, b"x").unwrap();
        let avs_template = dir.join("template.avs");
        let vpy_template = dir.join("template.vpy");
        std::fs::write(&avs_template, "FFVideoSource(\"<FilePath>\")").unwrap();
        std::fs::write(&vpy_template, "clip = core.ffms2.Source(\"<FilePath>\")").unwrap();

        let mut preset = PresetV6::default();
        preset.frameserver_use_avisynth = true;
        preset.frameserver_avs_script = avs_template.to_string_lossy().into_owned();
        preset.frameserver_use_vapoursynth = true;
        preset.frameserver_vpy_script = vpy_template.to_string_lossy().into_owned();

        let scripts =
            generate_frameserver_scripts(&preset, &input, "0123456789abcdef", &dir).expect("生成");
        assert_eq!(scripts.len(), 2);
        assert_eq!(scripts[0].path, dir.join("in.0123456789abcdef.avs"));
        assert_eq!(
            scripts[0].content,
            format!("FFVideoSource(\"{}\")", input.to_string_lossy())
        );
        assert_eq!(scripts[1].path, dir.join("in.0123456789abcdef.vpy"));
        assert!(
            scripts[1]
                .content
                .contains(&input.to_string_lossy().into_owned())
        );
        // 实际写出且为 UTF-8 无 BOM。
        let written = std::fs::read(&scripts[0].path).unwrap();
        assert_eq!(written, scripts[0].content.as_bytes());

        // 空任务后缀 → `.input` 兜底（3FUI `清理二次编码日志文件名`）。
        let fallback = generate_frameserver_scripts(&preset, &input, "  ", &dir).expect("空后缀");
        assert_eq!(fallback[0].path, dir.join("in.input.avs"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn vapoursynth_extension_comes_from_template_file_name() {
        let dir = temp_dir("vpy-ext");
        let input = dir.join("in.mp4");
        std::fs::write(&input, b"x").unwrap();
        // 目录名带点、文件名无扩展名 → 回退 .vpy（Path.GetExtension 只看文件名）。
        let scripts_dir = dir.join("a.b");
        std::fs::create_dir_all(&scripts_dir).unwrap();
        let template = scripts_dir.join("script");
        std::fs::write(&template, "x").unwrap();
        let mut preset = PresetV6::default();
        preset.frameserver_use_vapoursynth = true;
        preset.frameserver_vpy_script = template.to_string_lossy().into_owned();
        let scripts = generate_frameserver_scripts(&preset, &input, "id", &dir).expect("生成");
        assert_eq!(scripts[0].path, dir.join("in.id.vpy"));

        // 模板扩展名不是 .vpy 时沿用模板扩展名(3FUI Path.GetExtension)。
        let custom = dir.join("custom.vpyx");
        std::fs::write(&custom, "x").unwrap();
        preset.frameserver_vpy_script = custom.to_string_lossy().into_owned();
        let scripts = generate_frameserver_scripts(&preset, &input, "id", &dir).expect("生成");
        assert_eq!(scripts[0].path, dir.join("in.id.vpyx"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_template_is_reported_and_disabled_is_noop() {
        let dir = temp_dir("missing");
        let input = dir.join("in.mp4");
        std::fs::write(&input, b"x").unwrap();
        let mut preset = PresetV6::default();
        preset.frameserver_use_avisynth = true;
        preset.frameserver_avs_script = dir.join("missing.avs").to_string_lossy().into_owned();
        let error = generate_frameserver_scripts(&preset, &input, "id", &dir).expect_err("缺模板");
        assert!(matches!(
            error,
            FrameserverError::TemplateMissing {
                kind: "AviSynth",
                ..
            }
        ));
        assert!(error.to_string().contains("AviSynth 脚本模板文件不存在"));

        let disabled = PresetV6::default();
        assert!(
            generate_frameserver_scripts(&disabled, &input, "id", &dir)
                .expect("未启用")
                .is_empty()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 派生路径必须与真实生成路径一致（恢复/清理按任务 ID 重算依赖此约定）。
    #[test]
    fn script_paths_match_generated_paths() {
        let dir = temp_dir("paths");
        let input = dir.join("in.mp4");
        std::fs::write(&input, b"x").unwrap();
        let avs_template = dir.join("template.avs");
        let vpy_template = dir.join("template.vpy");
        std::fs::write(&avs_template, "x").unwrap();
        std::fs::write(&vpy_template, "y").unwrap();

        let mut preset = PresetV6::default();
        preset.frameserver_use_avisynth = true;
        preset.frameserver_avs_script = avs_template.to_string_lossy().into_owned();
        preset.frameserver_use_vapoursynth = true;
        preset.frameserver_vpy_script = vpy_template.to_string_lossy().into_owned();

        let paths = frameserver_script_paths(&preset, &input, "id");
        let generated: Vec<PathBuf> = generate_frameserver_scripts(&preset, &input, "id", &dir)
            .expect("生成")
            .iter()
            .map(|script| script.path.clone())
            .collect();
        assert_eq!(paths, generated);
        assert_eq!(paths, vec![dir.join("in.id.avs"), dir.join("in.id.vpy")]);
        // 未启用帧服务器时不派生任何路径。
        assert!(frameserver_script_paths(&PresetV6::default(), &input, "id").is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 生成中途失败（AVS 已写出、VPY 模板缺失）必须回滚已写脚本，不留残留。
    #[test]
    fn partial_generation_failure_rolls_back_written_scripts() {
        let dir = temp_dir("rollback");
        let input = dir.join("in.mp4");
        std::fs::write(&input, b"x").unwrap();
        let avs_template = dir.join("template.avs");
        std::fs::write(&avs_template, "FFVideoSource(\"<FilePath>\")").unwrap();
        let mut preset = PresetV6::default();
        preset.frameserver_use_avisynth = true;
        preset.frameserver_avs_script = avs_template.to_string_lossy().into_owned();
        preset.frameserver_use_vapoursynth = true;
        preset.frameserver_vpy_script = dir.join("missing.vpy").to_string_lossy().into_owned();

        let error =
            generate_frameserver_scripts(&preset, &input, "id", &dir).expect_err("缺 VPY 模板");
        assert!(matches!(
            error,
            FrameserverError::TemplateMissing {
                kind: "VapourSynth",
                ..
            }
        ));
        assert!(
            !dir.join("in.id.avs").exists(),
            "已写出的 AVS 必须回滚，不能残留"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 恢复清理只删除「内容等于当前模板渲染结果」的文件，用户文件与模板缺失时保留。
    #[test]
    fn cleanup_generated_scripts_only_removes_own_rendered_files() {
        let dir = temp_dir("cleanup");
        let input = dir.join("in.mp4");
        std::fs::write(&input, b"x").unwrap();
        let avs_template = dir.join("template.avs");
        std::fs::write(&avs_template, "FFVideoSource(\"<FilePath>\")").unwrap();
        let mut preset = PresetV6::default();
        preset.frameserver_use_avisynth = true;
        preset.frameserver_avs_script = avs_template.to_string_lossy().into_owned();

        // 本任务生成 → 恢复清理应删除（内容与模板渲染一致）。
        let scripts = generate_frameserver_scripts(&preset, &input, "id", &dir).expect("生成");
        assert!(scripts[0].path.exists());
        assert_eq!(cleanup_generated_scripts(&preset, &input, "id", &dir), 1);
        assert!(!scripts[0].path.exists());

        // 同名文件内容不同（用户文件）→ 不得删除。
        let path = dir.join("in.id.avs");
        std::fs::write(&path, "用户自己的脚本").unwrap();
        assert_eq!(cleanup_generated_scripts(&preset, &input, "id", &dir), 0);
        assert!(path.exists(), "内容不同（用户文件）不得删除");

        // 模板缺失（无法证明归属）→ 保留。
        std::fs::remove_file(&avs_template).unwrap();
        assert_eq!(cleanup_generated_scripts(&preset, &input, "id", &dir), 0);
        assert!(path.exists(), "模板缺失时不得删除无法证明归属的文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 临时文件名里带 `.tmp` 的残留（原子写入失败时必须清理）。
    fn temp_leftovers(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .expect("读目录")
            .flatten()
            .map(|entry| entry.path())
            .filter(|path| {
                path.file_name()
                    .map(|name| name.to_string_lossy().contains(".tmp"))
                    .unwrap_or(false)
            })
            .collect()
    }

    /// 原子写入成功：目标内容完整，且不留下临时文件。
    #[test]
    fn generation_writes_atomically_without_temp_leftovers() {
        let dir = temp_dir("atomic-ok");
        let input = dir.join("in.mp4");
        std::fs::write(&input, b"x").unwrap();
        let template = dir.join("template.avs");
        std::fs::write(&template, "FFVideoSource(\"<FilePath>\")").unwrap();
        let preset = PresetV6 {
            frameserver_use_avisynth: true,
            frameserver_avs_script: template.to_string_lossy().into_owned(),
            ..PresetV6::default()
        };

        let scripts = generate_frameserver_scripts(&preset, &input, "id", &dir).expect("生成");
        assert_eq!(
            std::fs::read_to_string(&scripts[0].path).expect("读脚本"),
            scripts[0].content
        );
        assert!(temp_leftovers(&dir).is_empty(), "成功写入不得留下临时文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 写入失败（脚本目录不存在）不留下半截脚本或临时文件，返回 WriteScript 错误。
    #[test]
    fn write_failure_leaves_no_partial_script() {
        let dir = temp_dir("atomic-write-fail");
        let template = dir.join("template.avs");
        std::fs::write(&template, "FFVideoSource(\"<FilePath>\")").unwrap();
        // 输入位于不存在的子目录 → 同目录临时文件创建必然失败（与 root 权限无关）。
        let missing_dir = dir.join("missing-sub");
        let input = missing_dir.join("in.mp4");
        let preset = PresetV6 {
            frameserver_use_avisynth: true,
            frameserver_avs_script: template.to_string_lossy().into_owned(),
            ..PresetV6::default()
        };

        let error =
            generate_frameserver_scripts(&preset, &input, "id", &dir).expect_err("写入应失败");
        assert!(matches!(
            error,
            FrameserverError::WriteScript {
                kind: "AviSynth",
                ..
            }
        ));
        assert!(!missing_dir.exists(), "失败不得创建脚本目录/半截脚本");
        assert!(temp_leftovers(&dir).is_empty(), "写入失败不得留下临时文件");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 改名失败（目标位置是同名目录）时清理临时文件，且不破坏原目标。
    #[test]
    fn rename_failure_keeps_target_and_cleans_temp_file() {
        let dir = temp_dir("atomic-rename-fail");
        let input = dir.join("in.mp4");
        std::fs::write(&input, b"x").unwrap();
        let template = dir.join("template.avs");
        std::fs::write(&template, "FFVideoSource(\"<FilePath>\")").unwrap();
        // 目标路径预先被同名目录占用：临时文件能写出，但 rename 不能覆盖目录。
        let target = dir.join("in.id.avs");
        std::fs::create_dir(&target).unwrap();
        let preset = PresetV6 {
            frameserver_use_avisynth: true,
            frameserver_avs_script: template.to_string_lossy().into_owned(),
            ..PresetV6::default()
        };

        let error =
            generate_frameserver_scripts(&preset, &input, "id", &dir).expect_err("改名应失败");
        assert!(matches!(error, FrameserverError::WriteScript { .. }));
        assert!(target.is_dir(), "改名失败不得破坏原目标");
        assert!(temp_leftovers(&dir).is_empty(), "改名失败必须清理临时文件");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
