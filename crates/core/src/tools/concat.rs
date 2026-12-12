//! 合并工具（Task 34）：concat demuxer + `-c copy` 无损拼接。
//!
//! 对照 3FUI `Form_v6_集成工具_合并.vb`：
//! ```text
//! # <数据目录>/ffmpeg_concat_demuxer_v6_<GUID>.txt: file '<escaped path>'
//! ffmpeg -hide_banner -nostdin -f concat -safe 0 -i "<list.txt>" -c copy "<out>" -y
//! ```
//! 3FUI 把清单写到程序目录且不清理；[`new_concat_manifest_path`] 按同一命名规则
//! 在调用方给出的数据目录生成 GUID 清单路径。清单转义复刻 3FUI
//! [`escape_concat_path`]（反斜杠 `\\`，首部 UNC 特殊处理，单引号 `'\''`）。
//! [`check_consistency`] 为可选增强（3FUI 无此校验），只用于展示，不阻断默认流程。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::probe::MediaInfo;

use super::{path_arg, ToolCommand, ToolError, ToolProgram};

/// 构造合并命令（清单文件由调用方提前写入）。
///
/// `list_path` 是 concat 清单路径，`output` 为输出文件；
/// 输入为空、输出与某个输入相同、清单与输出相同都会返回 [`ToolError`]。
pub fn build_concat_command(
    files: &[PathBuf],
    output: &Path,
    list_path: &Path,
) -> Result<ToolCommand, ToolError> {
    if files.is_empty() {
        return Err(ToolError::InvalidArgument(
            "合并至少需要一个输入文件".to_string(),
        ));
    }
    let output_text = path_arg(output);
    if files.iter().any(|file| path_arg(file) == output_text) {
        return Err(ToolError::InvalidArgument(
            "输出文件不能与任何一个输入文件相同".to_string(),
        ));
    }
    if path_arg(list_path) == output_text {
        return Err(ToolError::InvalidArgument(
            "concat 清单路径不能与输出文件相同".to_string(),
        ));
    }
    let argv: Vec<String> = vec![
        "-hide_banner".to_string(),
        "-nostdin".to_string(),
        "-f".to_string(),
        "concat".to_string(),
        "-safe".to_string(),
        "0".to_string(),
        "-i".to_string(),
        path_arg(list_path),
        "-c".to_string(),
        "copy".to_string(),
        output_text,
        "-y".to_string(),
    ];
    let description = format!("合并：{} 个文件 → {}", files.len(), output.display());
    Ok(ToolCommand::new(
        ToolProgram::Ffmpeg,
        argv,
        description,
        Some(output.to_path_buf()),
    ))
}

/// 生成 concat 清单文本：`file '<escaped path>'` 每行一个（3FUI 用 CRLF）。
pub fn build_concat_list(files: &[PathBuf]) -> String {
    let lines: Vec<String> = files
        .iter()
        .map(|file| format!("file '{}'", escape_concat_path(file)))
        .collect();
    lines.join("\r\n")
}

/// concat 清单里的路径转义（3FUI `转义Concat清单路径`）：
/// 反斜杠写成 `\\`；首部 UNC `\\\\` 按 3FUI 的特例处理；单引号写成 `'\''`。
pub fn escape_concat_path(path: &Path) -> String {
    let escaped = path_arg(path).replace('\\', "\\\\");
    let escaped = if let Some(rest) = escaped.strip_prefix("\\\\\\\\") {
        format!("\\{rest}")
    } else {
        escaped
    };
    escaped.replace('\'', "'\\''")
}

/// 3FUI 清单文件名（GUID 由调用方给 32 位十六进制文本）。
pub fn concat_manifest_file_name(id: &str) -> String {
    format!("ffmpeg_concat_demuxer_v6_{id}.txt")
}

/// 在指定目录生成 3FUI 风格 GUID 清单路径。
///
/// 3FUI 写到 `Application.StartupPath`；本移植使用调用方给出的数据目录。
pub fn new_concat_manifest_path(data_dir: &Path, id: impl Into<String>) -> PathBuf {
    data_dir.join(concat_manifest_file_name(&id.into()))
}

/// 生成 32 位十六进制 GUID 文本（无 uuid 依赖：时间纳秒 + pid + 进程内计数）。
pub fn new_manifest_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::SeqCst);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(counter);
    let pid = u64::from(std::process::id());
    format!(
        "{:016x}{:08x}{:08x}",
        nanos,
        pid,
        (nanos >> 32) as u32 ^ counter as u32
    )
}

/// 合并参数校验（3FUI `验证任务参数`，按原版顺序返回第一个错误）。
///
/// `Ok(())` 表示可以提交；错误文案逐字对齐 3FUI。
pub fn validate_concat_request(files: &[PathBuf], output: &Path) -> Result<(), ToolError> {
    if files.is_empty() {
        return Err(ToolError::InvalidArgument(
            "请先添加要合并的文件".to_string(),
        ));
    }
    if files.len() < 2 {
        return Err(ToolError::InvalidArgument(
            "合并至少需要两个文件".to_string(),
        ));
    }
    for file in files {
        if !file.is_file() {
            return Err(ToolError::InvalidArgument(format!(
                "文件不存在：{}",
                file.display()
            )));
        }
    }
    if path_arg(output).trim().is_empty() {
        return Err(ToolError::InvalidArgument("请设置输出目标文件".to_string()));
    }
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() && !parent.is_dir() {
            return Err(ToolError::InvalidArgument("输出目录不存在".to_string()));
        }
    }
    Ok(())
}

/// 比较多个媒体信息是否可无损拼接，返回中文问题列表（空 Vec = 一致）。
///
/// 以第一个文件为基准比较：视频/音频/字幕流数量、视频编码、分辨率、帧率、时基、
/// 音频编码（research §合并 要求校验 codec/分辨率/帧率/时基/流数）。
pub fn check_consistency(infos: &[MediaInfo]) -> Vec<String> {
    let mut problems = Vec::new();
    let Some(reference) = infos.first() else {
        return problems;
    };
    let reference_name = display_name(reference);
    for info in infos.iter().skip(1) {
        let name = display_name(info);
        compare_stream_counts(reference, info, &name, &mut problems);
        compare_video_properties(reference, info, &name, &mut problems);
        compare_audio_codecs(reference, info, &name, &mut problems);
    }
    if !problems.is_empty() {
        problems.insert(
            0,
            format!(
                "以「{reference_name}」为基准，共 {} 个文件存在 {} 处不一致：",
                infos.len() - 1,
                problems.len()
            ),
        );
    }
    problems
}

fn compare_stream_counts(
    reference: &MediaInfo,
    info: &MediaInfo,
    name: &str,
    problems: &mut Vec<String>,
) {
    let pairs = [
        (
            "视频流",
            reference.video_streams().count(),
            info.video_streams().count(),
        ),
        (
            "音频流",
            reference.audio_streams().count(),
            info.audio_streams().count(),
        ),
        (
            "字幕流",
            reference.subtitle_streams().count(),
            info.subtitle_streams().count(),
        ),
    ];
    for (label, expected, actual) in pairs {
        if expected != actual {
            problems.push(format!(
                "「{name}」{label}数量不一致：基准 {expected}，实际 {actual}"
            ));
        }
    }
}

fn compare_video_properties(
    reference: &MediaInfo,
    info: &MediaInfo,
    name: &str,
    problems: &mut Vec<String>,
) {
    let reference_video = reference.video_streams().next();
    let Some(video) = info.video_streams().next() else {
        return;
    };
    let Some(reference_video) = reference_video else {
        return;
    };
    let codec = |stream: &crate::probe::StreamInfo| {
        stream
            .codec_name
            .clone()
            .unwrap_or_else(|| "(未知)".to_string())
    };
    if codec(reference_video) != codec(video) {
        problems.push(format!(
            "「{name}」视频编码不一致：基准 {}，实际 {}",
            codec(reference_video),
            codec(video)
        ));
    }
    if reference_video.width != video.width || reference_video.height != video.height {
        problems.push(format!(
            "「{name}」分辨率不一致：基准 {}，实际 {}",
            reference_video
                .resolution()
                .unwrap_or_else(|| "(未知)".to_string()),
            video.resolution().unwrap_or_else(|| "(未知)".to_string())
        ));
    }
    let reference_fps = reference_video.frame_rate();
    let fps = video.frame_rate();
    if !same_float(reference_fps, fps) {
        problems.push(format!(
            "「{name}」帧率不一致：基准 {}，实际 {}",
            format_float(reference_fps),
            format_float(fps)
        ));
    }
    if reference_video.time_base != video.time_base {
        problems.push(format!(
            "「{name}」视频时基不一致：基准 {}，实际 {}",
            reference_video.time_base.as_deref().unwrap_or("(未知)"),
            video.time_base.as_deref().unwrap_or("(未知)")
        ));
    }
}

fn compare_audio_codecs(
    reference: &MediaInfo,
    info: &MediaInfo,
    name: &str,
    problems: &mut Vec<String>,
) {
    let reference_audio = reference.audio_streams().next();
    let Some(audio) = info.audio_streams().next() else {
        return;
    };
    let Some(reference_audio) = reference_audio else {
        return;
    };
    if reference_audio.codec_name != audio.codec_name {
        problems.push(format!(
            "「{name}」音频编码不一致：基准 {}，实际 {}",
            reference_audio.codec_name.as_deref().unwrap_or("(未知)"),
            audio.codec_name.as_deref().unwrap_or("(未知)")
        ));
    }
    if reference_audio.sample_rate != audio.sample_rate {
        problems.push(format!(
            "「{name}」音频采样率不一致：基准 {}，实际 {}",
            reference_audio.sample_rate.unwrap_or(0),
            audio.sample_rate.unwrap_or(0)
        ));
    }
    if reference_audio.channels != audio.channels {
        problems.push(format!(
            "「{name}」音频声道数不一致：基准 {}，实际 {}",
            reference_audio.channels.unwrap_or(0),
            audio.channels.unwrap_or(0)
        ));
    }
}

fn display_name(media: &MediaInfo) -> String {
    media
        .format
        .filename
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or("(未命名文件)")
        .to_string()
}

fn same_float(left: Option<f64>, right: Option<f64>) -> bool {
    match (left, right) {
        (Some(left), Some(right)) => (left - right).abs() <= 1e-6,
        (None, None) => true,
        _ => false,
    }
}

fn format_float(value: Option<f64>) -> String {
    match value {
        Some(value) => format!("{value:.3}"),
        None => "(未知)".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join(name);
        std::fs::read_to_string(&path).unwrap_or_else(|err| panic!("读取 {name} 失败：{err}"))
    }

    fn media(name: &str) -> MediaInfo {
        crate::probe::parse_media_info_json(&fixture(name)).expect("fixture 应可解析")
    }

    #[test]
    fn concat_command_matches_3fui_template() {
        let files = vec![
            PathBuf::from("/videos/一.mkv"),
            PathBuf::from("/videos/二.mkv"),
        ];
        let command = build_concat_command(
            &files,
            Path::new("/outputs/合并 输出.mkv"),
            Path::new("/tmp/ffmpegfreeui-rs/concat.txt"),
        )
        .expect("应生成合并命令");
        assert_eq!(command.program, ToolProgram::Ffmpeg);
        assert_eq!(
            command.argv,
            vec![
                "-hide_banner",
                "-nostdin",
                "-f",
                "concat",
                "-safe",
                "0",
                "-i",
                "/tmp/ffmpegfreeui-rs/concat.txt",
                "-c",
                "copy",
                "/outputs/合并 输出.mkv",
                "-y",
            ]
        );
        assert!(command.description().contains("合并"));
    }

    #[test]
    fn concat_list_escapes_paths() {
        let list = build_concat_list(&[
            PathBuf::from("/videos/普通.mkv"),
            PathBuf::from("/videos/带 空格 和'引号.mkv"),
        ]);
        assert_eq!(
            list,
            "file '/videos/普通.mkv'\r\nfile '/videos/带 空格 和'\\''引号.mkv'"
        );
        // 3FUI：反斜杠一律写成 `\\\\`，避免 concat demuxer 把 `\\` 当转义符。
        assert_eq!(
            escape_concat_path(Path::new("C:\\videos\\a.mkv")),
            "C:\\\\videos\\\\a.mkv"
        );
        assert_eq!(
            escape_concat_path(Path::new(r"\\server\share\a.mkv")),
            r"\server\\share\\a.mkv"
        );
    }

    #[test]
    fn concat_manifest_path_uses_3fui_guid_name() {
        let id = new_manifest_id();
        assert_eq!(id.len(), 32);
        assert!(id.chars().all(|ch| ch.is_ascii_hexdigit()), "id={id}");
        let path = new_concat_manifest_path(Path::new("/data"), &id);
        assert_eq!(
            path,
            PathBuf::from(format!("/data/ffmpeg_concat_demuxer_v6_{id}.txt"))
        );
        assert_eq!(
            concat_manifest_file_name("abc"),
            "ffmpeg_concat_demuxer_v6_abc.txt"
        );
        assert_ne!(new_manifest_id(), new_manifest_id());
    }

    #[test]
    fn concat_validation_matches_3fui_messages() {
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-concat-validate-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).expect("创建临时目录");
        let first = dir.join("a.mkv");
        let second = dir.join("b.mkv");
        std::fs::write(&first, b"x").expect("写文件");
        std::fs::write(&second, b"x").expect("写文件");

        assert_eq!(
            validate_concat_request(&[], &dir.join("out.mkv"))
                .unwrap_err()
                .to_string(),
            "参数无效：请先添加要合并的文件"
        );
        assert_eq!(
            validate_concat_request(std::slice::from_ref(&first), &dir.join("out.mkv"))
                .unwrap_err()
                .to_string(),
            "参数无效：合并至少需要两个文件"
        );
        assert_eq!(
            validate_concat_request(
                &[first.clone(), dir.join("missing.mkv")],
                &dir.join("out.mkv")
            )
            .unwrap_err()
            .to_string(),
            format!(
                "参数无效：文件不存在：{}",
                dir.join("missing.mkv").display()
            )
        );
        assert_eq!(
            validate_concat_request(&[first.clone(), second.clone()], Path::new(""))
                .unwrap_err()
                .to_string(),
            "参数无效：请设置输出目标文件"
        );
        assert_eq!(
            validate_concat_request(
                &[first.clone(), second.clone()],
                &dir.join("no-such-dir").join("out.mkv")
            )
            .unwrap_err()
            .to_string(),
            "参数无效：输出目录不存在"
        );
        assert!(validate_concat_request(&[first, second], &dir.join("out.mkv")).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn concat_rejects_output_collisions() {
        let err = build_concat_command(
            &[PathBuf::from("/v/a.mkv")],
            Path::new("/v/a.mkv"),
            Path::new("/tmp/list.txt"),
        )
        .expect_err("输出等于输入应报错");
        assert!(matches!(err, ToolError::InvalidArgument(_)));
        assert!(build_concat_command(&[], Path::new("/o.mkv"), Path::new("/l.txt")).is_err());
    }

    #[test]
    fn concat_consistency_flags_mismatch() {
        let reference = media("probe_media_info.json");
        // 一致：同一份媒体信息。
        assert!(check_consistency(&[reference.clone(), reference.clone()]).is_empty());

        // 不一致：编码/分辨率/帧率/时基/流数。
        let mut changed = reference.clone();
        changed.format.filename = "/videos/另一个.mkv".to_string();
        changed.streams[0].codec_name = Some("h264".to_string());
        changed.streams[0].width = Some(1280);
        changed.streams[0].height = Some(720);
        changed.streams[0].avg_frame_rate = Some("30/1".to_string());
        changed.streams[0].r_frame_rate = Some("30/1".to_string());
        changed.streams[0].fps = Some(30.0);
        changed.streams[0].time_base = Some("1/90000".to_string());
        changed.streams[1].sample_rate = Some(48_000);
        changed.streams.truncate(1); // 少一条音频流

        let problems = check_consistency(&[reference, changed]);
        assert!(!problems.is_empty());
        let joined = problems.join("\n");
        assert!(joined.contains("音频流数量不一致"), "{joined}");
        assert!(joined.contains("视频编码不一致"), "{joined}");
        assert!(joined.contains("分辨率不一致"), "{joined}");
        assert!(joined.contains("帧率不一致"), "{joined}");
        assert!(joined.contains("时基不一致"), "{joined}");
        assert!(problems[0].contains("基准"), "首行应为汇总：{joined}");
    }
}
