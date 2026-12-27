//! 六工具统一规划：把 [`ToolRequestDto`] 转为 core 命令/元数据。
//!
//! **纯规划**：`plan_tool` 只依赖请求与注入的 [`PlanContext`] 数据——不读写文件系统、不探测
//! 媒体/可执行文件、不启动子进程、不写文件/不入队；需要探测的事实（媒体信息、ffmpeg 滤镜、
//! VMAF 模型列表、输出统计目录、本地模型校验结果、路径存在性校验）由 `prepare`/`run` 负责
//! 注入（见 `host::ToolService::{plan_prepared, run}`），`plan` 保持纯函数。
//!
//! [`super::host::ToolService::plan`] 返回冻结的 [`ToolPlanDto`]；[`plan_tool`] 返回内部
//! [`PlannedTool`]（含 core 命令/辅助文件/运行参数）供 `run` 复用，保证
//! plan/run 使用同一套命令构建逻辑（DRY）。

use std::collections::HashSet;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use ffmpegfreeui_rs_core::ffmpeg::FfmpegFeature;
use ffmpegfreeui_rs_core::tools::ToolCommand;
use ffmpegfreeui_rs_core::tools::concat::{
    build_concat_command, build_concat_list, new_concat_manifest_path,
};
use ffmpegfreeui_rs_core::tools::mux::{
    MuxDefaults, MuxInput, MuxStreamKind, MuxStreamRef, build_mux_command,
};
use ffmpegfreeui_rs_core::tools::tool_task_name;
use sha2::{Digest, Sha256};

use crate::api::tools::{
    ConcatRequest, MuxInputDto, MuxRequest, ToolCommandDto, ToolKind, ToolPlanDto, ToolProgramDto,
    ToolRequestDto,
};

use super::ToolExtraFile;
use super::bitrate::BitratePlan;
use super::extract::ExtractPlan;
use super::quality::QualityPlan;
use super::whisper::WhisperPlan;

/// 纯规划上下文：只承载已探测/已校验的数据（不含 I/O/进程能力）。
///
/// - `plan`（纯）使用 `tmp_dir` 与 `PlanContext::default()` 的其余字段（不探测/不读盘）；
/// - `plan_prepared`/`run` 先探测并把媒体信息、滤镜集合、VMAF 模型列表、统计目录与校验结果
///   注入本上下文，再调用同一个纯 [`plan_tool`]（保证命令构建逻辑一致）。
#[derive(Debug, Clone, Default)]
pub struct PlanContext {
    /// 工具运行时临时目录根（concat 清单/质量统计目录的路径基准；纯规划不访问该目录）。
    pub tmp_dir: PathBuf,
    /// 当前 ffmpeg 可用滤镜（Whisper 能力校验；`None` = 纯规划未注入，按具备 whisper 规划）。
    pub filters: Option<HashSet<String>>,
    /// 注入的 VMAF 模型名（Quality AUTO 选型用；`None` = 纯规划按默认模型规划）。
    pub vmaf_models: Option<Vec<String>>,
    /// 注入的 `libvmaf_cuda` 可用性（Quality AUTO 选型用）。
    pub vmaf_cuda: Option<bool>,
    /// 质量评测统计目录（`None` = 纯规划使用确定性占位目录，不创建）。
    pub quality_stats_dir: Option<PathBuf>,
    /// 本地 VMAF 模型校验失败原因（由 prepare 校验后注入；纯规划不检查文件）。
    pub quality_model_error: Option<String>,
    /// 抽流输出路径（由 prepare 按旧工具页多选语义注入：已存在文件/批内重复追加 `_1`…；
    /// `None` = 纯规划按批内去重命名，不检查已存在文件）。
    pub extract_outputs: Option<Vec<PathBuf>>,
}

/// 六工具内部规划结果（含 core 类型，供 `run` 复用）。
#[derive(Debug, Clone, Default)]
pub struct PlannedTool {
    /// 工具种类。
    pub tool: Option<ToolKind>,
    /// 建议任务名（队列工具：3FUI 风格任务名；非队列工具：工具名 + 时间）。
    pub name: String,
    /// 规划出的 core 命令（含程序/argv/显示文本/输出）。
    pub commands: Vec<ToolCommand>,
    /// 非阻断警告（简体中文）。
    pub warnings: Vec<String>,
    /// 阻断错误（非空时拒绝运行）。
    pub errors: Vec<String>,
    /// 入队前需写入的辅助文件（concat 清单）。
    pub extra_files: Vec<ToolExtraFile>,
    /// 队列/运行使用的 FFmpeg 功能。
    pub feature: Option<FfmpegFeature>,
    /// 队列任务输入文件。
    pub input: Option<PathBuf>,
    /// 是否允许参与自动调度（Whisper=true；混流/合并=false）。
    pub allow_auto_start: bool,
    /// 抽流规划（source/commands/warnings/errors）。
    pub extract: Option<ExtractPlan>,
    /// 质量评测规划（job/commands/note）。
    pub quality: Option<QualityPlan>,
    /// 比特率规划（files/precision/view/commands）。
    pub bitrate: Option<BitratePlan>,
    /// Whisper 规划（options/command/task_name）。
    pub whisper: Option<WhisperPlan>,
}

impl PlannedTool {
    /// 是否可运行（无阻断错误）。
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.errors.is_empty()
    }
}

/// core 命令 → API DTO。
pub fn command_dto(command: &ToolCommand) -> ToolCommandDto {
    ToolCommandDto {
        program: match command.program {
            ffmpegfreeui_rs_core::tools::ToolProgram::Ffmpeg => ToolProgramDto::Ffmpeg,
            ffmpegfreeui_rs_core::tools::ToolProgram::Ffprobe => ToolProgramDto::Ffprobe,
        },
        argv: command.argv.clone(),
        display: command.display().to_owned(),
        output: command
            .output
            .as_ref()
            .map(|output| output.to_string_lossy().into_owned()),
    }
}

/// 内部规划 → 冻结 `ToolPlanDto`。
pub fn plan_dto(planned: &PlannedTool) -> ToolPlanDto {
    ToolPlanDto {
        name: planned.name.clone(),
        commands: planned.commands.iter().map(command_dto).collect(),
        warnings: planned.warnings.clone(),
        errors: planned.errors.clone(),
    }
}

/// 校验 `tool` 与请求标签一致（不一致返回中文错误）。
pub fn check_tool_match(tool: ToolKind, request: &ToolRequestDto) -> Result<(), String> {
    let actual = request.tool();
    if actual != tool {
        return Err(format!(
            "工具类型与请求不匹配：请求 {}，路由 {}",
            actual.as_str(),
            tool.as_str()
        ));
    }
    Ok(())
}

/// 去掉 core 参数校验错误前缀（UI 展示/计划错误使用可读文本）。
pub(super) fn trim_invalid_argument(error: &str) -> String {
    error.trim_start_matches("参数无效：").to_owned()
}

/// 确定性 concat 清单路径：对输入/输出路径做 SHA-256（不读取文件、不使用时钟/GUID），
/// 保证纯规划可复现且 plan/run 引用同一清单路径。
fn concat_manifest_path(tmp_dir: &Path, files: &[PathBuf], output: &Path) -> PathBuf {
    let mut hasher = Sha256::new();
    for file in files {
        hasher.update(file.to_string_lossy().as_bytes());
        hasher.update([0]);
    }
    hasher.update(output.to_string_lossy().as_bytes());
    let digest = hasher.finalize();
    let mut id = String::with_capacity(32);
    for byte in &digest[..16] {
        let _ = write!(id, "{byte:02x}");
    }
    new_concat_manifest_path(tmp_dir, id)
}

/// 纯规划合并（concat）：结构校验 + 命令/清单内容生成；不检查文件存在性/不写清单。
fn plan_concat(context: &PlanContext, request: &ConcatRequest) -> PlannedTool {
    let files: Vec<PathBuf> = request
        .files
        .iter()
        .map(|path| path.trim())
        .filter(|path| !path.is_empty())
        .map(PathBuf::from)
        .collect();
    let output = PathBuf::from(request.output.trim());
    let mut planned = PlannedTool {
        tool: Some(ToolKind::Concat),
        name: tool_task_name("合并任务"),
        feature: Some(FfmpegFeature::Concat),
        input: files.first().cloned(),
        allow_auto_start: false,
        ..PlannedTool::default()
    };
    // 纯结构校验（文件存在性/输出目录存在性由 prepare/run 校验）。
    if files.is_empty() {
        planned.errors.push("请先添加要合并的文件".to_owned());
        return planned;
    }
    if files.len() < 2 {
        planned.errors.push("合并至少需要两个文件".to_owned());
        return planned;
    }
    if output.as_os_str().is_empty() {
        planned.errors.push("请设置输出目标文件".to_owned());
        return planned;
    }
    let manifest = concat_manifest_path(&context.tmp_dir, &files, &output);
    match build_concat_command(&files, &output, &manifest) {
        Ok(command) => {
            planned.commands.push(command);
            planned.extra_files.push(ToolExtraFile {
                path: manifest,
                contents: build_concat_list(&files),
            });
        }
        Err(error) => planned
            .errors
            .push(trim_invalid_argument(&error.to_string())),
    }
    planned
}

/// API 混流输入 → core `MuxInput`（纯结构校验；保留流映射的显式输入序号）。
pub(super) fn mux_inputs_from_request(request: &MuxRequest) -> Result<Vec<MuxInput>, Vec<String>> {
    if request.files.is_empty() {
        return Err(vec!["请先添加要混流的文件".to_owned()]);
    }
    let mut inputs = Vec::with_capacity(request.files.len());
    for (index, file) in request.files.iter().enumerate() {
        let path = file.path.trim();
        if path.is_empty() {
            return Err(vec![format!("第 {} 个输入文件路径为空", index + 1)]);
        }
        inputs.push(mux_input_from_dto(file));
    }
    Ok(inputs)
}

fn mux_input_from_dto(file: &MuxInputDto) -> MuxInput {
    let map = |refs: &[crate::api::tools::MuxStreamRefDto]| -> Vec<MuxStreamRef> {
        refs.iter()
            .map(|reference| MuxStreamRef {
                input: reference.input,
                index: reference.index,
            })
            .collect()
    };
    MuxInput {
        path: PathBuf::from(file.path.trim()),
        media: file.media.clone(),
        video: map(&file.video),
        audio: map(&file.audio),
        subtitle: map(&file.subtitle),
    }
}

/// 纯规划混流：结构校验 + 基于请求内媒体信息的非阻断警告 + 命令生成；不检查文件存在性
///（文件/输出目录存在性由 prepare/run 校验）。
fn plan_mux(request: &MuxRequest) -> PlannedTool {
    let mut planned = PlannedTool {
        tool: Some(ToolKind::Mux),
        name: tool_task_name("混流任务"),
        feature: Some(FfmpegFeature::Mux),
        input: request
            .files
            .first()
            .map(|file| PathBuf::from(file.path.trim())),
        allow_auto_start: false,
        ..PlannedTool::default()
    };
    let inputs = match mux_inputs_from_request(request) {
        Ok(inputs) => inputs,
        Err(errors) => {
            planned.errors = errors;
            return planned;
        }
    };
    let output = PathBuf::from(request.output.trim());
    let mut mapped = 0usize;
    for input in &inputs {
        for kind in [
            MuxStreamKind::Video,
            MuxStreamKind::Audio,
            MuxStreamKind::Subtitle,
        ] {
            for reference in input.streams(kind) {
                mapped += 1;
                if let Some(media) = &input.media {
                    let type_count = media
                        .streams
                        .iter()
                        .filter(|stream| stream.codec_type == kind.codec_type())
                        .count();
                    if reference.index >= type_count {
                        planned.warnings.push(format!(
                            "{}：{}流索引 {} 不存在（-map 带 ?，缺失时将被忽略）",
                            input.path.display(),
                            kind.label(),
                            reference.index
                        ));
                    }
                }
            }
        }
    }
    if output.as_os_str().is_empty() {
        planned.errors.push("请设置输出目标文件".to_owned());
    }
    if mapped == 0 {
        planned
            .errors
            .push("请至少指定一个要混流的媒体流".to_owned());
    }
    if request
        .chapters_from
        .is_some_and(|index| index >= inputs.len())
    {
        planned.warnings.push(format!(
            "章节来源输入序号越界（共 {} 个输入）",
            inputs.len()
        ));
    }
    if request
        .metadata_from
        .is_some_and(|index| index >= inputs.len())
    {
        planned.warnings.push(format!(
            "元数据来源输入序号越界（共 {} 个输入）",
            inputs.len()
        ));
    }
    if !planned.errors.is_empty() {
        return planned;
    }
    match build_mux_command(
        &inputs,
        &output,
        request.chapters_from,
        request.metadata_from,
        &MuxDefaults {
            video: request.default_video,
            audio: request.default_audio,
            subtitle: request.default_subtitle,
        },
    ) {
        Ok(command) => planned.commands.push(command),
        Err(error) => planned.errors.push(error.to_string()),
    }
    planned
}

/// 纯规划六工具请求：只依赖请求与注入的 [`PlanContext`] 数据；不读盘/不探测/不启动进程/
/// 不写文件/不入队。
pub fn plan_tool(
    context: &PlanContext,
    tool: ToolKind,
    request: &ToolRequestDto,
) -> Result<PlannedTool, String> {
    check_tool_match(tool, request)?;
    let mut planned = match request {
        ToolRequestDto::Concat(request) => plan_concat(context, request),
        ToolRequestDto::Mux(request) => plan_mux(request),
        ToolRequestDto::Extract(request) => {
            let extract = super::extract::plan_extract(request, context.extract_outputs.as_deref());
            PlannedTool {
                tool: Some(ToolKind::Extract),
                name: tool_task_name("抽流任务"),
                commands: extract.commands.clone(),
                warnings: extract.warnings.clone(),
                errors: extract.errors.clone(),
                feature: Some(FfmpegFeature::Extract),
                input: (!extract.source.as_os_str().is_empty()).then(|| extract.source.clone()),
                allow_auto_start: false,
                extract: Some(extract),
                ..PlannedTool::default()
            }
        }
        ToolRequestDto::Quality(request) => {
            let quality = super::quality::plan_quality(context, request);
            PlannedTool {
                tool: Some(ToolKind::Quality),
                name: tool_task_name("质量评测任务"),
                commands: quality
                    .commands
                    .iter()
                    .map(|command| command.command.clone())
                    .collect(),
                warnings: quality.warnings.clone(),
                errors: quality.errors.clone(),
                feature: Some(FfmpegFeature::Quality),
                input: (!quality.job.reference.as_os_str().is_empty())
                    .then(|| quality.job.reference.clone()),
                allow_auto_start: false,
                quality: Some(quality),
                ..PlannedTool::default()
            }
        }
        ToolRequestDto::Bitrate(request) => {
            let bitrate = super::bitrate::plan_bitrate(request);
            PlannedTool {
                tool: Some(ToolKind::Bitrate),
                name: tool_task_name("比特率分析任务"),
                commands: bitrate.commands.clone(),
                warnings: bitrate.warnings.clone(),
                errors: bitrate.errors.clone(),
                feature: Some(FfmpegFeature::Bitrate),
                input: None,
                allow_auto_start: false,
                bitrate: Some(bitrate),
                ..PlannedTool::default()
            }
        }
        ToolRequestDto::Whisper(request) => {
            let whisper = super::whisper::plan_whisper(request, context.filters.as_ref());
            PlannedTool {
                tool: Some(ToolKind::Whisper),
                name: whisper.task_name.clone(),
                commands: whisper.command.iter().cloned().collect(),
                warnings: whisper.warnings.clone(),
                errors: whisper.errors.clone(),
                feature: Some(FfmpegFeature::PrimaryEncode),
                input: whisper.input.clone(),
                allow_auto_start: true,
                whisper: Some(whisper),
                ..PlannedTool::default()
            }
        }
    };
    // 校验失败时不得暴露命令/辅助文件（调用方只按 errors 拒绝；避免误提交）。
    if !planned.errors.is_empty() {
        planned.commands.clear();
        planned.extra_files.clear();
    }
    Ok(planned)
}
