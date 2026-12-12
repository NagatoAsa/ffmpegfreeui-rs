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

use std::path::{Path, PathBuf};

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
        /// 显示名称（`AviSynth` / `VapourSynth`）。
        kind: &'static str,
        /// 解析后的模板路径。
        path: PathBuf,
    },
    /// 读取模板失败。
    #[error("读取 {kind} 脚本模板失败：{source}")]
    ReadTemplate {
        /// 显示名称（`AviSynth` / `VapourSynth`）。
        kind: &'static str,
        /// IO 错误。
        source: std::io::Error,
    },
    /// 无法从输入文件派生脚本路径。
    #[error("无法从输入文件派生 {kind} 脚本路径（输入文件为空）")]
    DerivePath {
        /// 显示名称（`AviSynth` / `VapourSynth`）。
        kind: &'static str,
    },
    /// 写入脚本失败。
    #[error("写入 {kind} 脚本失败：{source}")]
    WriteScript {
        /// 显示名称（`AviSynth` / `VapourSynth`）。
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
pub fn generate_frameserver_scripts(
    preset: &PresetV6,
    input_file: &Path,
    task_suffix: &str,
    template_base_dir: &Path,
) -> Result<Vec<FrameserverScript>, FrameserverError> {
    let input_text = input_file.to_string_lossy().into_owned();
    let mut scripts = Vec::new();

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
    Ok(scripts)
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
    std::fs::write(&path, content.as_bytes())
        .map_err(|source| FrameserverError::WriteScript { kind, source })?;
    Ok(FrameserverScript { path, content })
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
            std::process::id()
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
        assert!(scripts[1]
            .content
            .contains(&input.to_string_lossy().into_owned()));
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

        // 模板扩展名不是 .vpy 时沿用模板扩展名（3FUI Path.GetExtension）。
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
        assert!(generate_frameserver_scripts(&disabled, &input, "id", &dir)
            .expect("未启用")
            .is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
