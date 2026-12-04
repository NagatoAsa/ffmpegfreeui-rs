//! ffprobe 命令行参数构造（Task 17）。
//!
//! 与 3FUI 对齐的三种探测命令：
//! - [`media_info_args`]：媒体信息页/抽流预检（format + streams + chapters，JSON）；
//! - [`packets_args`]：比特率可视化的包数据（compact 文本，流式解析）；
//! - [`streams_for_extract_args`]：抽流界面的流清单（format 时长 + 流字段 + 流标签）。
//!
//! 额外提供 [`duration_args`]：与 3FUI `FFprobe获取时长` 阶段一致的纯时长命令，
//! 输出单行秒数，交给 [`super::parse_duration_seconds_stdout`] 解析。
//!
//! 约定：这些函数只返回**参数列表**（不含 `ffprobe` 可执行文件名），
//! 便于上层用任意路径的 ffprobe 启动，也便于单测逐项断言。

use std::path::Path;

/// `-show_entries` 中抽流界面需要的流字段（3FUI `Form_v6_集成工具_抽流.vb` 原样）。
pub const EXTRACT_STREAM_ENTRIES: &str = "index,codec_type,codec_name,codec_long_name,width,height,r_frame_rate,avg_frame_rate,bit_rate,sample_rate,channels,channel_layout";

/// `-show_entries` 中包数据需要的字段（比特率可视化核心）。
pub const PACKET_ENTRIES: &str = "stream_index,pts_time,dts_time,duration_time,size,flags";

/// 媒体信息页命令：`ffprobe -v error -show_format -show_streams -show_chapters -of json <path>`。
pub fn media_info_args(path: impl AsRef<Path>) -> Vec<String> {
    args_with_path(
        &[
            "-v",
            "error",
            "-show_format",
            "-show_streams",
            "-show_chapters",
            "-of",
            "json",
        ],
        path.as_ref(),
    )
}

/// 包数据命令：`ffprobe -v error -show_packets -show_entries packet=... -of compact=p=0:nk=0 <path>`。
pub fn packets_args(path: impl AsRef<Path>) -> Vec<String> {
    args_with_path(
        &[
            "-v",
            "error",
            "-show_packets",
            "-show_entries",
            &format!("packet={PACKET_ENTRIES}"),
            "-of",
            "compact=p=0:nk=0",
        ],
        path.as_ref(),
    )
}

/// 抽流界面流清单命令：
/// `ffprobe -v error -show_entries format=duration:stream=...:stream_tags=... -of json <path>`。
pub fn streams_for_extract_args(path: impl AsRef<Path>) -> Vec<String> {
    args_with_path(
        &[
            "-v",
            "error",
            "-show_entries",
            &format!(
                "format=duration:stream={EXTRACT_STREAM_ENTRIES}:stream_tags=language,title,filename,mimetype"
            ),
            "-of",
            "json",
        ],
        path.as_ref(),
    )
}

/// 纯时长命令：
/// `ffprobe -v error -show_entries format=duration -of default=noprint_wrappers=1:nokey=1 <path>`。
///
/// 对应 3FUI 的 `FFprobe获取时长` 阶段（输出一行秒数）。
pub fn duration_args(path: impl AsRef<Path>) -> Vec<String> {
    args_with_path(
        &[
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ],
        path.as_ref(),
    )
}

/// 拼装参数 + 路径（路径用 lossy UTF-8；Linux 文件名可为任意字节，此处与 3FUI 口径一致）。
fn args_with_path(args: &[&str], path: &Path) -> Vec<String> {
    let mut result: Vec<String> = args.iter().map(|arg| (*arg).to_string()).collect();
    result.push(path.to_string_lossy().into_owned());
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duration_args_are_stable() {
        assert_eq!(
            duration_args(Path::new("/媒体/a.mkv")),
            vec![
                "-v",
                "error",
                "-show_entries",
                "format=duration",
                "-of",
                "default=noprint_wrappers=1:nokey=1",
                "/媒体/a.mkv",
            ]
        );
    }

    #[test]
    fn entries_constants_do_not_drift() {
        // 3FUI 比特率核心使用的包字段；改动会破坏紧凑解析契约。
        assert_eq!(
            PACKET_ENTRIES,
            "stream_index,pts_time,dts_time,duration_time,size,flags"
        );
        assert!(EXTRACT_STREAM_ENTRIES.contains("codec_long_name"));
        assert!(EXTRACT_STREAM_ENTRIES.contains("channel_layout"));
    }
}
