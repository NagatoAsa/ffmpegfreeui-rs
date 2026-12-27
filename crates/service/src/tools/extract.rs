//! 抽流工具：规划（输出命名/校验/命令构建）与后台执行（进度/取消/输出上报）。
//!
//! 规划输出路径规则与桌面抽流页多选一致：`suggest_output_name(source, target)` 自动命名；
//! 纯规划仅做批内去重（[`unique_output_path_in_batch`]，不读盘）；`prepare`/`run` 按旧工具页
//! 多选语义用 [`unique_output_path_existing`] 检查已存在文件并追加 `_1`、`_2`…后注入纯规划
//! （[`prepare_output_paths`]，不覆盖已有文件）。单目标在桌面由另存对话框确认覆盖（命令由
//! UI 构建后传入 `start_extract`）；Web 自动命名一律不覆盖已有文件。

use std::collections::HashSet;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::mpsc;

use ffmpegfreeui_rs_core::tools::extract::{
    ExtractTarget, build_extract_command, extract_percent, parse_progress_time,
    suggest_output_name, validate_extract,
};
use ffmpegfreeui_rs_core::tools::{ToolCommand, ToolProgram};
use ffmpegfreeui_rs_platform::ffmpeg::FfmpegPaths;

use crate::api::tools::{ExtractRequest, ExtractTargetDto};
use crate::events::{NoticeLevel, ServiceEvent, ServiceEventBus};

use super::last_stderr_error;
use super::runs::{ExtractSink, ProcessSpec, ProcessStdio, RunHandle, ToolProcess};

/// 抽流规划结果（不写文件、不入队）。
#[derive(Debug, Clone, Default)]
pub struct ExtractPlan {
    /// 源文件路径（已去除首尾空白）。
    pub source: PathBuf,
    /// 逐目标生成的抽流命令。
    pub commands: Vec<ToolCommand>,
    /// 非阻断警告（`validate_extract` 文本）。
    pub warnings: Vec<String>,
    /// 阻断错误（非空时不应运行）。
    pub errors: Vec<String>,
}

/// 3FUI `获取唯一输出路径`（纯规划版）：仅在本轮批内已占用时追加 `_1`、`_2`…；
/// 不访问文件系统（纯 `plan` 使用；已存在文件由 prepare 注入唯一路径，见
/// [`unique_output_path_existing`]）。
pub fn unique_output_path_in_batch(path: &Path, used: &mut HashSet<PathBuf>) -> PathBuf {
    let next = |path: &Path, used: &HashSet<PathBuf>| -> Option<PathBuf> {
        if used.contains(path) {
            return None;
        }
        Some(path.to_path_buf())
    };
    if let Some(candidate) = next(path, used) {
        used.insert(candidate.clone());
        return candidate;
    }
    let extension = path
        .extension()
        .map(|extension| format!(".{}", extension.to_string_lossy()))
        .unwrap_or_default();
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "stream".to_owned());
    let mut counter = 1;
    loop {
        let candidate = path.with_file_name(format!("{stem}_{counter}{extension}"));
        if !used.contains(&candidate) {
            used.insert(candidate.clone());
            return candidate;
        }
        counter += 1;
    }
}

/// 旧工具页多选 `获取唯一输出路径`：文件已存在或本轮已占用时追加 `_1`、`_2`…（读盘；
/// 仅 prepare/run 使用，确保 Web 自动命名不覆盖已有文件）。
pub(crate) fn unique_output_path_existing(path: &Path, used: &mut HashSet<PathBuf>) -> PathBuf {
    if !path.exists() && !used.contains(path) {
        used.insert(path.to_path_buf());
        return path.to_path_buf();
    }
    let extension = path
        .extension()
        .map(|extension| format!(".{}", extension.to_string_lossy()))
        .unwrap_or_default();
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_else(|| "stream".to_owned());
    let mut counter = 1;
    loop {
        let candidate = path.with_file_name(format!("{stem}_{counter}{extension}"));
        if !candidate.exists() && !used.contains(&candidate) {
            used.insert(candidate.clone());
            return candidate;
        }
        counter += 1;
    }
}

/// prepare 用：按旧工具页多选语义计算抽流输出路径（检查已存在文件/批内重复并追加 `_1`…）。
pub(crate) fn prepare_output_paths(request: &ExtractRequest) -> Vec<PathBuf> {
    let source = PathBuf::from(request.source.trim());
    let output_dir = resolved_output_dir(&request.output_dir, &source);
    let mut used = HashSet::new();
    request
        .targets
        .iter()
        .map(|dto| {
            let target = target_from_dto(dto);
            let name = suggest_output_name(&source, &target);
            unique_output_path_existing(&output_dir.join(name), &mut used)
        })
        .collect()
}

/// 输出目录：空/“输出到原目录” → 源文件所在目录。
pub(super) fn resolved_output_dir(output_dir: &str, source: &Path) -> PathBuf {
    let text = output_dir.trim();
    if text.is_empty() || text == "输出到原目录" || text == "浏览 ..." {
        return source.parent().map(Path::to_path_buf).unwrap_or_default();
    }
    PathBuf::from(text)
}

/// API 抽流目标 DTO → core 目标。
pub fn target_from_dto(dto: &ExtractTargetDto) -> ExtractTarget {
    ExtractTarget {
        stream: dto.stream.clone(),
        type_index: dto.type_index,
    }
}

/// 纯规划抽流请求（不读盘/不探测/不写文件/不入队；源/输出目录存在性与已存在输出由
/// prepare/run 校验并以 `preferred_outputs` 注入，未注入时只做批内去重）。
pub fn plan_extract(
    request: &ExtractRequest,
    preferred_outputs: Option<&[PathBuf]>,
) -> ExtractPlan {
    let mut plan = ExtractPlan::default();
    let source_text = request.source.trim();
    if source_text.is_empty() {
        plan.errors.push("请先选择媒体文件".to_owned());
        return plan;
    }
    let source = PathBuf::from(source_text);
    plan.source = source.clone();
    if request.targets.is_empty() {
        plan.errors.push("请先勾选要提取的流".to_owned());
        return plan;
    }
    let output_dir = resolved_output_dir(&request.output_dir, &source);
    let preferred = preferred_outputs.filter(|outputs| outputs.len() == request.targets.len());
    let mut used = HashSet::new();
    let mut commands = Vec::with_capacity(request.targets.len());
    for (index, dto) in request.targets.iter().enumerate() {
        let target = target_from_dto(dto);
        let output = match preferred {
            Some(outputs) => outputs[index].clone(),
            None => {
                let name = suggest_output_name(&source, &target);
                unique_output_path_in_batch(&output_dir.join(name), &mut used)
            }
        };
        plan.warnings
            .extend(validate_extract(&source, &target, &output));
        if output == source {
            plan.errors.push("输出文件不能覆盖源文件".to_owned());
            continue;
        }
        match build_extract_command(&source, &target, &output) {
            Ok(command) => commands.push(command),
            Err(error) => plan.errors.push(
                error
                    .to_string()
                    .trim_start_matches("参数无效：")
                    .to_owned(),
            ),
        }
    }
    if plan.errors.is_empty() {
        plan.commands = commands;
    }
    plan
}

/// 抽流进度百分比：完成 `completed` 个流时的总进度（0–100）。
fn completed_percent(completed: usize, total: usize) -> f64 {
    if total == 0 {
        100.0
    } else {
        (completed as f64 / total as f64 * 100.0).clamp(0.0, 100.0)
    }
}

/// 运行抽流命令（后台线程；逐条执行、上报进度/输出、支持取消）。
#[allow(clippy::too_many_arguments)]
pub(crate) fn run_extract_commands(
    process: &ToolProcess,
    paths: &FfmpegPaths,
    handle: RunHandle,
    sink: Option<Arc<dyn ExtractSink>>,
    source: &Path,
    commands: &[ToolCommand],
    duration: f64,
    events: &ServiceEventBus,
) {
    let total = commands.len();
    let notify = |level: NoticeLevel, text: String| {
        events.publish(ServiceEvent::Notice {
            level,
            text,
            key: None,
        });
    };
    if let Some(sink) = &sink {
        sink.extract_begin(total);
    }
    handle.set_running(Some(0.0), Some(String::new()));
    for (index, command) in commands.iter().enumerate() {
        if handle.is_cancelled() {
            if let Some(sink) = &sink {
                sink.extract_finish(true);
            }
            handle.mark_cancelled();
            notify(NoticeLevel::Info, "抽流已取消".to_owned());
            return;
        }
        let output_name = command
            .output
            .as_ref()
            .and_then(|output| output.file_name())
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| command.description().to_owned());
        let percent = extract_percent(index, total, None, duration);
        if let Some(sink) = &sink {
            sink.extract_begin_stream(index, output_name.clone(), percent);
        }
        handle.set_running(Some(percent), Some(output_name));
        let program = match command.program {
            ToolProgram::Ffmpeg => paths.ffmpeg.clone(),
            ToolProgram::Ffprobe => paths.ffprobe.clone(),
        };
        let spec = ProcessSpec::spawn(
            program.clone(),
            command.argv.clone(),
            ProcessStdio::Null,
            ProcessStdio::Null,
            ProcessStdio::Piped,
            false,
        );
        let mut child = match process.spawn(&spec) {
            Ok(child) => child,
            Err(error) => {
                let message = format!("无法执行 {}：{error}", program.display());
                if let Some(sink) = &sink {
                    sink.extract_fail(message.clone());
                }
                handle.fail(message.clone());
                notify(NoticeLevel::Error, message);
                return;
            }
        };
        let Some(stderr) = child.stderr.take() else {
            if let Some(sink) = &sink {
                sink.extract_fail("无法读取 ffmpeg 输出".to_owned());
            }
            handle.fail("无法读取 ffmpeg 输出");
            return;
        };
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let reader = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-extract-stderr".to_owned())
            .spawn(move || {
                let mut reader = BufReader::new(stderr);
                let mut buffer = [0u8; 8192];
                loop {
                    match reader.read(&mut buffer) {
                        Ok(0) | Err(_) => break,
                        Ok(count) => {
                            if tx.send(buffer[..count].to_vec()).is_err() {
                                break;
                            }
                        }
                    }
                }
            });
        let mut stderr_text = String::new();
        let mut exit_status = None;
        let mut cancelled = false;
        loop {
            if handle.is_cancelled() {
                cancelled = true;
                let _ = child.kill();
                break;
            }
            if let Ok(Some(status)) = child.try_wait() {
                exit_status = Some(status);
                break;
            }
            while let Ok(chunk) = rx.try_recv() {
                stderr_text.push_str(&String::from_utf8_lossy(&chunk));
                if let Some(seconds) = parse_progress_time(&stderr_text) {
                    let percent = extract_percent(index, total, Some(seconds), duration);
                    if let Some(sink) = &sink {
                        sink.extract_set_percent(percent);
                    }
                    handle.set_running(Some(percent), None);
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(80));
        }
        if let Ok(handle) = reader {
            let _ = handle.join();
        }
        let _ = child.wait();
        while let Ok(chunk) = rx.try_recv() {
            stderr_text.push_str(&String::from_utf8_lossy(&chunk));
        }
        if cancelled {
            if let Some(sink) = &sink {
                sink.extract_finish(true);
            }
            handle.mark_cancelled();
            notify(NoticeLevel::Info, "抽流已取消".to_owned());
            return;
        }
        if exit_status.map(|status| status.success()).unwrap_or(false) {
            let completed = index + 1;
            if let Some(sink) = &sink {
                sink.extract_finish_stream(completed);
            }
            handle.set_running(Some(completed_percent(completed, total)), None);
        } else {
            let message = last_stderr_error(&stderr_text);
            if let Some(sink) = &sink {
                sink.extract_fail(message.clone());
            }
            handle.fail(message.clone());
            notify(
                NoticeLevel::Error,
                format!("抽流失败（{}）：{message}", source.display()),
            );
            return;
        }
    }
    if let Some(sink) = &sink {
        sink.extract_finish(false);
    }
    let outputs: Vec<PathBuf> = commands
        .iter()
        .filter_map(|command| command.output.clone())
        .collect();
    handle.complete(outputs);
    notify(
        NoticeLevel::Info,
        format!("抽流完成：{} 个流", commands.len()),
    );
}
