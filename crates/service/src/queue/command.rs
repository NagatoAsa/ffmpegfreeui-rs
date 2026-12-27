//! 队列命令行/参数展示：功能程序表快照与任务「实际命令行」重建（自 app `queue_wiring`
//! 迁移，语义保持不变）。

use std::path::Path;

use ffmpegfreeui_rs_core::command::CommandStage;
use ffmpegfreeui_rs_core::command::segment::generate_preview_plan;
use ffmpegfreeui_rs_core::ffmpeg::{FeatureProgramsTable, FfmpegFeature};
use ffmpegfreeui_rs_core::queue::{TaskId, TaskSummary, format_process_name};
use ffmpegfreeui_rs_core::settings::Settings;
use ffmpegfreeui_rs_platform::ffmpeg::resolve_queue_programs;

/// 命令行/查看参数展示所需的设置快照：按功能解析出的 ffmpeg/ffprobe 路径表。
///
/// 显示名取对应功能路径字符串（3FUI `获取FFmpeg进程文件名`，经
/// `format_process_name` 处理空白引号）；不再保存单独的手动进程名。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandSettings {
    /// 8 个功能的 ffmpeg/ffprobe 路径表。
    pub feature_programs: FeatureProgramsTable,
}

impl CommandSettings {
    /// 由设置 + 可执行文件目录按功能解析构造。
    pub fn from_settings(settings: &Settings, exe_dir: &Path) -> Self {
        Self {
            feature_programs: resolve_queue_programs(&settings.ffmpeg_versions, exe_dir),
        }
    }

    /// 直接由功能表构造（测试/兼容）。
    pub fn from_programs(feature_programs: FeatureProgramsTable) -> Self {
        Self { feature_programs }
    }

    /// 某功能对应阶段的进程显示名（路径字符串经 `format_process_name`）。
    pub fn program_display(&self, feature: FfmpegFeature, stage: CommandStage) -> String {
        let programs = self.feature_programs.get(feature);
        let program = if stage == CommandStage::ProbeDuration {
            &programs.ffprobe
        } else {
            &programs.ffmpeg
        };
        format_process_name(&program.to_string_lossy())
    }
}

impl Default for CommandSettings {
    fn default() -> Self {
        Self::from_programs(FeatureProgramsTable::all_same("ffmpeg", "ffprobe"))
    }
}

/// 当前可执行文件目录（解析程序路径的搜索起点；不可用时为空路径）。
#[cfg(test)]
pub(crate) fn current_exe_dir() -> std::path::PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
        .unwrap_or_default()
}

/// 按 3FUI `获取任务执行命令行文本` 生成一个任务的「实际命令行」：
///
/// - 已有步骤：直接用步骤快照（引擎已按实际进程名填充，未启动步骤按当前设置生成）；
/// - 预设任务：按当前输入/输出实时生成阶段化命令行（输出未分配时按预设计算）；
///   与参数面板命令行模板共用 `generate_preview_plan`（分段任务显示扫描/分段/合并
///   阶段模板与占位符，冲突或关闭分段时回退普通 `generate_plan`）；
/// - 命令行任务：进程名（设置）+ argv。
pub fn task_command_text(summary: &TaskSummary, settings: &CommandSettings) -> String {
    if !summary.step_commands.is_empty() {
        return summary.step_commands.join("\n");
    }
    if let Some(preset) = summary.preset.as_ref() {
        let output = if summary.output.as_os_str().is_empty() {
            ffmpegfreeui_rs_core::command::output::compute_output_path(
                preset,
                &summary.input,
                &std::collections::HashSet::new(),
                std::time::SystemTime::now(),
            )
        } else {
            summary.output.clone()
        };
        let plan = generate_preview_plan(preset, &summary.input, &output, None, "");
        let lines: Vec<String> = plan
            .stages
            .iter()
            .map(|stage| {
                format_actual_command(settings, summary.feature, stage.stage, &stage.display)
            })
            .collect();
        return lines.join("\n");
    }
    if let Some(argv) = summary.command_line_args.as_ref() {
        let display = ffmpegfreeui_rs_core::queue::display_argv(argv);
        return format_actual_command(
            settings,
            summary.feature,
            CommandStage::NormalSingle,
            &display,
        );
    }
    String::new()
}

/// 3FUI `格式化实际执行命令行`：进程显示名 + 实际参数文本。
fn format_actual_command(
    settings: &CommandSettings,
    feature: FfmpegFeature,
    stage: CommandStage,
    display: &str,
) -> String {
    let program = settings.program_display(feature, stage);
    let args = display.trim();
    if args.is_empty() {
        program
    } else {
        format!("{program} {args}")
    }
}

/// 任务 id 列表 → 引擎 [`TaskId`] 列表。
pub(crate) fn to_task_ids(ids: &[String]) -> Vec<TaskId> {
    ids.iter().map(TaskId::from_string).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use ffmpegfreeui_rs_core::ffmpeg::{FeatureProgramsTable, FfmpegFeature};
    use ffmpegfreeui_rs_core::preset::{PresetV6, VideoEncoderType};
    use ffmpegfreeui_rs_core::queue::{
        StepState, TaskId, TaskState, TaskSummary, progress::Progress,
    };
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::Duration;

    /// `CommandSettings` 持有按功能解析出的程序表，不再保存单一路径/显示名。
    #[test]
    fn command_settings_use_feature_programs_table() {
        let mut settings = Settings::default();
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::PrimaryEncode, Some("/opt/primary"));
        settings
            .ffmpeg_versions
            .set_feature_dir(FfmpegFeature::Quality, Some("/opt/quality"));
        let command_settings = CommandSettings::from_settings(&settings, Path::new("/opt/exe"));
        let primary = command_settings
            .feature_programs
            .get(FfmpegFeature::PrimaryEncode);
        assert_eq!(primary.ffmpeg, PathBuf::from("/opt/primary/ffmpeg"));
        assert_eq!(primary.ffprobe, PathBuf::from("/opt/primary/ffprobe"));
        let quality = command_settings
            .feature_programs
            .get(FfmpegFeature::Quality);
        assert_eq!(quality.ffmpeg, PathBuf::from("/opt/quality/ffmpeg"));
        assert_eq!(quality.ffprobe, PathBuf::from("/opt/quality/ffprobe"));
        // 未显式分配的其它功能沿用主功能目录（该目录组件存在时按解析规则；此处仅验证
        // 主功能显式路径未被混入别的功能表项）。
        assert_eq!(
            command_settings
                .program_display(FfmpegFeature::PrimaryEncode, CommandStage::NormalSingle),
            "/opt/primary/ffmpeg"
        );
        assert_eq!(
            command_settings
                .program_display(FfmpegFeature::PrimaryEncode, CommandStage::ProbeDuration),
            "/opt/primary/ffprobe"
        );

        let defaults = CommandSettings::default();
        assert_eq!(
            defaults.feature_programs,
            FeatureProgramsTable::all_same("ffmpeg", "ffprobe")
        );
        assert_eq!(
            defaults.program_display(FfmpegFeature::PrimaryEncode, CommandStage::NormalSingle),
            "ffmpeg"
        );
    }

    /// 队列「查看参数/复制命令行」的预设任务使用分段预览模板（与参数面板
    /// 命令行模板同一 `generate_preview_plan` API）；
    /// 冲突预设回退普通计划，已有步骤（运行/失败/恢复）沿用步骤，重置清空后回到预览。
    #[test]
    fn task_command_text_uses_segment_preview_and_fallback() {
        // 无冲突分段预设：视频重编码 + 正常输出 + 分段 1 分钟。
        let mut preset = PresetV6::default();
        preset.video_encoder_type = VideoEncoderType::Video;
        preset.video_encoder_codec = "libx264".to_owned();
        preset.video_encoder_preset = "medium".to_owned();
        preset.video_quality_control_mode = ffmpegfreeui_rs_core::preset::QualityControlMode::Crf;
        preset.video_quality_param_name = "crf".to_owned();
        preset.video_quality_value = "23".to_owned();
        preset.audio_encoder_id = "aac.native".to_owned();
        preset.video_segment_minutes = 1;
        preset.output_container = "mkv".to_owned();
        let mut summary = TaskSummary {
            input: PathBuf::from("/videos/输入 片段.mp4"),
            output: PathBuf::from("/videos/输出 片段.mkv"),
            preset: Some(Arc::new(preset.clone())),
            ..summary_for_text_test()
        };
        let settings =
            CommandSettings::from_programs(FeatureProgramsTable::all_same("ffmpeg", "ffprobe"));
        let text = task_command_text(&summary, &settings);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "分段预览应为扫描/分段/合并 3 阶段：{text}");
        assert!(
            lines[0].starts_with("ffprobe ") && lines[0].contains("packet=pts_time"),
            "第 1 步应为 ffprobe 原片扫描：{}",
            lines[0]
        );
        assert!(
            lines[1].starts_with("ffmpeg ")
                && lines[1].contains("<分段>.mp4")
                && lines[1].contains("-ss <起点秒>")
                && lines[1].contains("-frames:v <帧数>")
                && lines[1].contains("-r <帧率>")
                && lines[1].contains("-video_track_timescale <时间基分母>"),
            "第 2 步应为分段编码模板且占位符原样保留：{}",
            lines[1]
        );
        assert!(
            lines[2].starts_with("ffmpeg ")
                && lines[2].contains("<分段清单>.ffconcat")
                && lines[2].contains("/videos/输出 片段.mkv"),
            "第 3 步应为带 <分段清单> 的合并命令：{}",
            lines[2]
        );

        // 最低时长 > 0：最前多一个「FFprobe 获取时长」阶段。
        preset.video_segment_min_minutes = 10;
        summary.preset = Some(Arc::new(preset.clone()));
        let text = task_command_text(&summary, &settings);
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 4, "最低时长探测 + 扫描 + 分段 + 合并：{text}");
        assert!(
            lines[0].starts_with("ffprobe ")
                && lines[0].contains("-show_entries format=duration")
                && lines[0].contains("输入 片段.mp4"),
            "第 1 步应为获取媒体总时长：{}",
            lines[0]
        );
        assert!(lines[1].contains("packet=pts_time"));
        assert!(lines[2].contains("<分段>.mp4"));
        assert!(lines[3].contains("<分段清单>.ffconcat"));

        // 冲突预设（剪辑区间）：命令行模板回退普通阶段，不显示分段占位符。
        let mut conflict_preset = preset.clone();
        conflict_preset.clip_method = ffmpegfreeui_rs_core::preset::EditMethod::Rough;
        conflict_preset.video_segment_min_minutes = 0;
        summary.preset = Some(Arc::new(conflict_preset.clone()));
        let fallback = task_command_text(&summary, &settings);
        assert!(
            !fallback.contains("<分段>") && !fallback.contains("<起点秒>"),
            "冲突预设必须回退普通计划：{fallback}"
        );
        let mut plain = conflict_preset.clone();
        plain.video_segment_minutes = 0;
        summary.preset = Some(Arc::new(plain));
        assert_eq!(
            fallback,
            task_command_text(&summary, &settings),
            "冲突回退结果应与关闭分段的普通计划一致"
        );

        // 已有步骤：显示真实步骤命令，不用预览；清空步骤（重置）后恢复预览。
        let mut preview_preset = preset.clone();
        preview_preset.video_segment_min_minutes = 0;
        summary.preset = Some(Arc::new(preview_preset));
        let preview = task_command_text(&summary, &settings);
        summary.step_commands = vec![
            "ffprobe -v error -i 片段.mp4".to_owned(),
            "ffmpeg -i 片段.mp4 -c:v libx264 分段.mp4".to_owned(),
            "ffmpeg -i 视频.ffconcat 输出.mkv".to_owned(),
        ];
        assert_eq!(
            task_command_text(&summary, &settings),
            summary.step_commands.join("\n"),
            "已有步骤（运行中/失败/停止恢复/完成后合并步）必须沿用步骤命令"
        );
        summary.step_commands.clear();
        assert_eq!(
            task_command_text(&summary, &settings),
            preview,
            "重置清空步骤后应恢复显示分段预览"
        );
    }

    /// `task_command_text` 测试用最小任务摘要（只关心预设/输入/输出/步骤）。
    fn summary_for_text_test() -> TaskSummary {
        TaskSummary {
            id: TaskId::from_string("task-preview"),
            name: "分段预览".to_owned(),
            input: PathBuf::new(),
            output: PathBuf::new(),
            output_auto_named: false,
            feature: FfmpegFeature::PrimaryEncode,
            state: TaskState::Pending,
            progress: Progress::default(),
            current_step: -1,
            step_count: 0,
            step_display: String::new(),
            step_state: StepState::Pending,
            allow_auto_start: false,
            manual_stop: false,
            disconnected: false,
            input_size: 0,
            elapsed: Duration::from_secs(0),
            executing: false,
            pid: None,
            revision: 0,
            step_commands: Vec::new(),
            preset: None,
            failure: None,
            command_line_args: None,
        }
    }
}
