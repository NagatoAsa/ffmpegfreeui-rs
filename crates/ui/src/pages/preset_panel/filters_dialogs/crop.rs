//! 画面区域选择 / 画面裁剪交互弹窗。
//!
//! 对齐 3FUI `Form_v6_参数面板_画面区域选择窗口`（Designer 操作栏顺序 + `.vb` 行为）：
//! - 操作栏：打开 70×32 → 完成 70×32 → 裁剪参数 168×32 → 预览时间戳 150×32 →
//!   裁剪比例 100×32 → 居中复选；
//! - 「打开」选择视频/图片（系统原生选择器），也支持拖放文件；图片直接解码显示，
//!   视频用「主要编码任务」功能解析的 ffmpeg 路径（`AppState` 运行时路径表 /
//!   `runtime_ffmpeg_executable`，测试钩子兜底 `FFMPEGFREEUI_RS_FFMPEG`）抽取指定时间戳的一帧
//!   （后台线程 + 20 秒超时；临时 PNG 用后删除）；
//! - 预览区按等比适配显示真实画面，鼠标拖拽创建/移动/右下角缩放选区；
//!   选区与 `宽:高:左上X:左上Y` 文本双向同步，越界按 3FUI 规则约束到图像；
//! - 预览时间戳（默认第 10 秒/第一帧/1/2/3/5/10 分钟/自定义）、裁剪比例
//!   （自由、21:9、16:9、3:2、2:1、4:3、1:1，也可输入 `16:9`、`16/9`、`1.777`）、
//!   居中裁剪框按 3FUI 语义生效；
//! - 预览框可 Tab 聚焦：方向键移动选区（Shift 步进 10px），Ctrl+方向键缩放。
//!
//! 有意差异：预览按窗口等比适配，未实现 `PixelPictureBox` 的缩放/滚动浏览。

use crate::time::Duration;
#[cfg(not(target_arch = "wasm32"))]
use crate::time::Instant;
#[cfg(not(target_arch = "wasm32"))]
use std::ffi::OsStr;
#[cfg(not(target_arch = "wasm32"))]
use std::io::Read;
use std::path::{Path, PathBuf};
#[cfg(not(target_arch = "wasm32"))]
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
#[cfg(not(target_arch = "wasm32"))]
use std::sync::mpsc;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex};

use ffmpegfreeui_rs_core::preset::PresetV6;

#[cfg(target_arch = "wasm32")]
use crate::file_picker::{FilePicker, FilePickerAction, FilePickerMode};
use crate::image_scale::{display_pixels, downscale_cubic, fit_within};
use crate::remote::probe::ProbeBackend;
use crate::theme;
use crate::widgets;

use super::{dialog_button, hint, record_layout, record_marker};

/// 预览纹理最长边（超出时等比缩小纹理，选区仍使用原始图像坐标）。
const MAX_PREVIEW_SIDE: u32 = 2048;
/// 预览显示纹理目标尺寸量化步长（向上取整到 32px，抑制逐帧重采样）。
const TEXTURE_TARGET_QUANTUM: u32 = 32;
/// 新目标超过缓存 25% 时重采样；迟滞区间内沿用旧纹理（GPU LINEAR 过渡缩放）。
const RESAMPLE_GROW_RATIO: f32 = 1.25;
/// 新目标小于缓存 75% 时重采样。
const RESAMPLE_SHRINK_RATIO: f32 = 0.75;
/// 3FUI `PPB_画面区域预览` 设计尺寸（732×462）作为预览区上限。
const PREVIEW_MAX_WIDTH: f32 = 732.0;
/// 预览区最大高度(Designer 462)。
const PREVIEW_MAX_HEIGHT: f32 = 462.0;
/// 操作栏控件间距（Designer `JustEmptyControl` 间隔 11）。
const OPERATION_GAP: f32 = 11.0;
/// ffmpeg 截帧超时（仅桌面本地截帧）。
#[cfg(not(target_arch = "wasm32"))]
const FFMPEG_TIMEOUT: Duration = Duration::from_secs(20);
/// 预览临时文件前缀（用后删除；测试按前缀统计残留；仅桌面本地截帧）。
#[cfg(not(target_arch = "wasm32"))]
const TEMP_PREFIX: &str = "ffmpegfreeui-rs-crop-preview-";
/// 预览时间戳选项（3FUI `MCB_预览时间戳.Items`，首项为空 = 默认第 10 秒）。
const TIMESTAMP_OPTIONS: [&str; 7] = [
    "",
    "第一帧",
    "1 分钟",
    "2 分钟",
    "3 分钟",
    "5 分钟",
    "10 分钟",
];
/// 裁剪比例选项（3FUI `MCB_裁剪比例.Items`，可编辑）。
const RATIO_OPTIONS: [&str; 7] = ["自由", "21:9", "16:9", "3:2", "2:1", "4:3", "1:1"];
/// 可交给 ffmpeg 解码的图片扩展名（这些文件不带时间戳参数；桌面本地截帧/服务端裁剪共用）。
const IMAGE_EXTENSIONS: &[&str] = &[
    "apng", "avif", "bmp", "dib", "exr", "gif", "hdr", "heic", "heif", "ico", "jfif", "jpe",
    "jpeg", "jpg", "jxl", "pam", "pbm", "pcx", "pfm", "pgm", "png", "pnm", "ppm", "psd", "qoi",
    "sgi", "tga", "tif", "tiff", "webp", "xbm", "xpm",
];

static NEXT_GENERATION: AtomicU64 = AtomicU64::new(1);
#[cfg(not(target_arch = "wasm32"))]
static NEXT_TEMP: AtomicU64 = AtomicU64::new(1);

fn state_id() -> egui::Id {
    egui::Id::unique("ffmpegfreeui-rs-crop-dialog-state")
}

fn jobs_id() -> egui::Id {
    egui::Id::unique("ffmpegfreeui-rs-crop-dialog-jobs")
}

// ---------------------------------------------------------------------------
// 裁剪参数（Rectangle：宽、高、左上 X、左上 Y）
// ---------------------------------------------------------------------------

/// 3FUI 裁剪参数（`Rectangle`：宽、高、左上 X、左上 Y）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CropRect {
    pub width: i32,
    pub height: i32,
    pub x: i32,
    pub y: i32,
}

/// 逐字复刻 3FUI `尝试解析裁剪参数`(`.vb:342-357`)：冒号分隔 4 段整数，
/// 宽/高必须 > 0，X/Y 必须 >= 0。
pub(crate) fn parse_crop_params(text: &str) -> Option<CropRect> {
    let parts: Vec<&str> = text.trim().split(':').collect();
    if parts.len() != 4 {
        return None;
    }
    let width = parts[0].trim().parse::<i32>().ok()?;
    let height = parts[1].trim().parse::<i32>().ok()?;
    let x = parts[2].trim().parse::<i32>().ok()?;
    let y = parts[3].trim().parse::<i32>().ok()?;
    if width <= 0 || height <= 0 || x < 0 || y < 0 {
        return None;
    }
    Some(CropRect {
        width,
        height,
        x,
        y,
    })
}

/// 3FUI `同步框选到裁剪参数`: `"{宽度}:{高度}:{X}:{Y}"`(`.vb:324`)。
pub(crate) fn format_crop_params(rect: CropRect) -> String {
    format!("{}:{}:{}:{}", rect.width, rect.height, rect.x, rect.y)
}

/// 3FUI `约束裁剪区域到图像`(`.vb:383-395`)：位置夹到图像内，宽高至少 1。
fn clamp_crop_rect(rect: CropRect, image_width: u32, image_height: u32) -> CropRect {
    let image_width = image_width.max(1) as i32;
    let image_height = image_height.max(1) as i32;
    let x = rect.x.clamp(0, image_width - 1);
    let y = rect.y.clamp(0, image_height - 1);
    let width = rect.width.clamp(1, image_width - x);
    let height = rect.height.clamp(1, image_height - y);
    CropRect {
        width,
        height,
        x,
        y,
    }
}

/// 约束到图像，并在给定比例时尽量保持宽高比。
fn clamp_crop_rect_with_ratio(
    rect: CropRect,
    image_width: u32,
    image_height: u32,
    ratio: Option<f32>,
) -> CropRect {
    let image_width = image_width.max(1) as i32;
    let image_height = image_height.max(1) as i32;
    let mut width = rect.width.clamp(1, image_width);
    let mut height = rect.height.clamp(1, image_height);
    if let Some(ratio) = ratio.filter(|ratio| ratio.is_finite() && *ratio > 0.0) {
        // 以宽度为基准保持比例；高度越界时再以高度为基准收窄宽度。
        let target_height = (width as f32 / ratio).round().max(1.0) as i32;
        if target_height <= image_height {
            height = target_height;
        } else {
            height = image_height;
            width = ((height as f32 * ratio).round() as i32).clamp(1, image_width);
        }
    }
    let x = rect.x.clamp(0, image_width - width);
    let y = rect.y.clamp(0, image_height - height);
    CropRect {
        width,
        height,
        x,
        y,
    }
}

/// 3FUI `裁剪区域 = 新 Rectangle（横坐标, 纵坐标, 宽度, 高度）`：按拖拽方向生成选区。
fn selection_from_drag(
    start: (f32, f32),
    current: (f32, f32),
    image_width: u32,
    image_height: u32,
    ratio: Option<f32>,
) -> CropRect {
    let delta_x = current.0 - start.0;
    let delta_y = current.1 - start.1;
    let mut width = delta_x.abs().max(1.0);
    let mut height = delta_y.abs().max(1.0);
    if let Some(ratio) = ratio.filter(|ratio| ratio.is_finite() && *ratio > 0.0) {
        if width / height > ratio {
            height = width / ratio;
        } else {
            width = height * ratio;
        }
    }
    let x = if delta_x >= 0.0 {
        start.0
    } else {
        start.0 - width
    };
    let y = if delta_y >= 0.0 {
        start.1
    } else {
        start.1 - height
    };
    let rect = CropRect {
        width: width.round().max(1.0) as i32,
        height: height.round().max(1.0) as i32,
        x: x.round() as i32,
        y: y.round() as i32,
    };
    clamp_crop_rect_with_ratio(rect, image_width, image_height, ratio)
}

/// 移动选区（保持尺寸，位置夹到图像内）。
fn move_crop_rect(
    rect: CropRect,
    delta_x: f32,
    delta_y: f32,
    image_width: u32,
    image_height: u32,
) -> CropRect {
    let image_width = image_width.max(1) as i32;
    let image_height = image_height.max(1) as i32;
    let width = rect.width.clamp(1, image_width);
    let height = rect.height.clamp(1, image_height);
    let x = (rect.x + delta_x.round() as i32).clamp(0, image_width - width);
    let y = (rect.y + delta_y.round() as i32).clamp(0, image_height - height);
    CropRect {
        width,
        height,
        x,
        y,
    }
}

/// 缩放选区（右下角拖动；有比例时保持比例并夹到图像内）。
fn resize_crop_rect(
    rect: CropRect,
    delta_x: f32,
    delta_y: f32,
    image_width: u32,
    image_height: u32,
    ratio: Option<f32>,
) -> CropRect {
    let adjusted = CropRect {
        width: (rect.width + delta_x.round() as i32).max(1),
        height: (rect.height + delta_y.round() as i32).max(1),
        x: rect.x,
        y: rect.y,
    };
    clamp_crop_rect_with_ratio(adjusted, image_width, image_height, ratio)
}

/// 比例变化时按宽度重算高度，并夹到图像内。
fn apply_ratio_to_selection(
    rect: CropRect,
    ratio: Option<f32>,
    image_width: u32,
    image_height: u32,
) -> CropRect {
    let adjusted = if let Some(ratio) = ratio.filter(|ratio| ratio.is_finite() && *ratio > 0.0) {
        CropRect {
            height: ((rect.width as f32 / ratio).round() as i32).max(1),
            ..rect
        }
    } else {
        rect
    };
    clamp_crop_rect_with_ratio(adjusted, image_width, image_height, ratio)
}

/// 3FUI `SelectionForceCenter`：选区在图像内居中（尺寸夹到图像）。
fn center_crop_rect(rect: CropRect, image_width: u32, image_height: u32) -> CropRect {
    let image_width = image_width.max(1) as i32;
    let image_height = image_height.max(1) as i32;
    let width = rect.width.clamp(1, image_width);
    let height = rect.height.clamp(1, image_height);
    CropRect {
        width,
        height,
        x: (image_width - width) / 2,
        y: (image_height - height) / 2,
    }
}

/// 没有选区时按图像 80% 生成一个居中选区（键盘方向键入口）。
fn default_crop_rect(image_width: u32, image_height: u32) -> CropRect {
    let width = (image_width.max(1) as f32 * 0.8).round().max(1.0) as i32;
    let height = (image_height.max(1) as f32 * 0.8).round().max(1.0) as i32;
    center_crop_rect(
        CropRect {
            width,
            height,
            x: 0,
            y: 0,
        },
        image_width,
        image_height,
    )
}

/// 屏幕坐标 → 图像像素坐标（越界夹到图像内）。
fn screen_to_image(
    image_rect: egui::Rect,
    image_width: u32,
    image_height: u32,
    pos: egui::Pos2,
) -> (f32, f32) {
    if image_rect.width() <= 0.0 || image_rect.height() <= 0.0 {
        return (0.0, 0.0);
    }
    let fx = ((pos.x - image_rect.min.x) / image_rect.width()).clamp(0.0, 1.0);
    let fy = ((pos.y - image_rect.min.y) / image_rect.height()).clamp(0.0, 1.0);
    (
        fx * image_width.max(1) as f32,
        fy * image_height.max(1) as f32,
    )
}

/// 图像像素坐标 → 屏幕矩形（用于绘制选区与命中测试）。
fn image_rect_to_screen(
    image_rect: egui::Rect,
    image_width: u32,
    image_height: u32,
    rect: CropRect,
) -> egui::Rect {
    let scale_x = image_rect.width() / image_width.max(1) as f32;
    let scale_y = image_rect.height() / image_height.max(1) as f32;
    let min = image_rect.min
        + egui::vec2(
            rect.x.max(0) as f32 * scale_x,
            rect.y.max(0) as f32 * scale_y,
        );
    let size = egui::vec2(
        rect.width.max(1) as f32 * scale_x,
        rect.height.max(1) as f32 * scale_y,
    );
    egui::Rect::from_min_size(min, size)
}

/// 屏幕矩形 → 图像像素矩形（测试用；结果至少 1×1）。
#[cfg(test)]
fn screen_rect_to_crop(
    image_rect: egui::Rect,
    image_width: u32,
    image_height: u32,
    rect: egui::Rect,
) -> CropRect {
    let (x, y) = screen_to_image(image_rect, image_width, image_height, rect.min);
    let (x2, y2) = screen_to_image(image_rect, image_width, image_height, rect.max);
    CropRect {
        width: ((x2 - x).round() as i32).max(1),
        height: ((y2 - y).round() as i32).max(1),
        x: x.round().max(0.0) as i32,
        y: y.round().max(0.0) as i32,
    }
}

// ---------------------------------------------------------------------------
// 时间戳 / 比例解析(3FUI `.vb:105-121,396-457`)
// ---------------------------------------------------------------------------

/// 3FUI `解析预览时间戳`：空/「（默认第 10 秒）」→ 10；固定选项映射到秒；其他原样传给 ffmpeg。
fn timestamp_seconds(text: &str) -> String {
    match text.trim() {
        "" | "（默认第 10 秒）" => "10".to_owned(),
        "第一帧" => "0".to_owned(),
        "1 分钟" => "60".to_owned(),
        "2 分钟" => "120".to_owned(),
        "3 分钟" => "180".to_owned(),
        "5 分钟" => "300".to_owned(),
        "10 分钟" => "600".to_owned(),
        other => other.to_owned(),
    }
}

/// 3FUI `尝试解析比例文本`：空/「自由」→ 无比例；`16:9`/`16/9`/`16x9`/`1.777` 均可。
fn parse_ratio(text: &str) -> Result<Option<f32>, ()> {
    let value = text.trim();
    if value.is_empty() || value == "自由" {
        return Ok(None);
    }
    let normalized = value.replace(['：', '/', 'x', 'X'], ":");
    let parts: Vec<&str> = normalized
        .split(':')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect();
    let ratio = match parts.len() {
        2 => parse_positive_number(parts[0])? / parse_positive_number(parts[1])?,
        1 => parse_positive_number(parts[0])?,
        _ => return Err(()),
    };
    if ratio.is_finite() && ratio > 0.0 && ratio <= f32::MAX as f64 {
        Ok(Some(ratio as f32))
    } else {
        Err(())
    }
}

/// 解析正数（兼容小数点逗号），拒绝 0/负数/NaN/∞。
fn parse_positive_number(text: &str) -> Result<f64, ()> {
    let value = text.trim();
    let parsed = value
        .parse::<f64>()
        .or_else(|_| value.replace(',', ".").parse::<f64>())
        .map_err(|_| ())?;
    if parsed.is_finite() && parsed > 0.0 {
        Ok(parsed)
    } else {
        Err(())
    }
}

// ---------------------------------------------------------------------------
// 预览资源加载（图片直接解码 / 视频 ffmpeg 截帧）
// ---------------------------------------------------------------------------

/// 已解码的预览图像：原图尺寸 + 缩放后的 RGBA 纹理像素。
#[derive(Debug)]
struct PreviewImage {
    generation: u64,
    width: u32,
    height: u32,
    pixels_width: u32,
    pixels_height: u32,
    rgba: Vec<u8>,
    via_ffmpeg: bool,
}

/// 预览加载结果（后台线程 → UI）。
struct PreviewResult {
    source: PathBuf,
    outcome: Result<PreviewImage, String>,
}

/// 临时预览文件守卫：离开作用域即删除（仅桌面本地截帧）。
#[cfg(not(target_arch = "wasm32"))]
struct PreviewTempFile {
    path: PathBuf,
}

#[cfg(not(target_arch = "wasm32"))]
impl PreviewTempFile {
    /// 在 `dir`（便携版为 `<data>/tmp/crop-preview`）中建临时 PNG 路径；目录不存在时先创建。
    fn new(dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        Ok(Self {
            path: dir.join(format!("{TEMP_PREFIX}{}-{id}.png", std::process::id())),
        })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(not(target_arch = "wasm32"))]
impl Drop for PreviewTempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// 图片文件走直接解码，视频/其他媒体走 ffmpeg 单帧截取（仅桌面；Web 端由服务端截帧）。
#[cfg(not(target_arch = "wasm32"))]
fn load_preview(
    source: &Path,
    timestamp: Option<&str>,
    ffmpeg: &Path,
    temp_dir: &Path,
) -> Result<PreviewImage, String> {
    if !source.is_file() {
        return Err(format!("文件不存在：{}", source.display()));
    }
    if let Ok(dynamic) = image::open(source) {
        return Ok(build_preview(dynamic, false));
    }
    let temp = PreviewTempFile::new(temp_dir)
        .map_err(|error| format!("无法创建预览临时目录 {}：{error}", temp_dir.display()))?;
    extract_frame(ffmpeg, source, timestamp, temp.path())?;
    let dynamic = image::open(temp.path()).map_err(|error| format!("无法加载预览图像：{error}"))?;
    Ok(build_preview(dynamic, true))
}

/// 构造缩放后的预览图（纹理最长边 `MAX_PREVIEW_SIDE`，选区仍用原图坐标）。
fn build_preview(dynamic: image::DynamicImage, via_ffmpeg: bool) -> PreviewImage {
    let width = dynamic.width().max(1);
    let height = dynamic.height().max(1);
    let rgba = dynamic.to_rgba8();
    let [pixels_width, pixels_height] = fit_within([width, height], MAX_PREVIEW_SIDE);
    let pixels = if pixels_width == width && pixels_height == height {
        rgba.into_raw()
    } else {
        downscale_cubic(&rgba, [pixels_width, pixels_height])
            .into_owned()
            .into_raw()
    };
    PreviewImage {
        generation: NEXT_GENERATION.fetch_add(1, Ordering::Relaxed),
        width,
        height,
        pixels_width,
        pixels_height,
        rgba: pixels,
        via_ffmpeg,
    }
}

/// 3FUI `提取媒体画面` 的参数顺序：`[-ss 时间戳] -i 文件 -frames:v 1 -q:v 1 输出 -y`。
#[cfg(not(target_arch = "wasm32"))]
fn frame_extract_command(
    ffmpeg: &Path,
    source: &Path,
    timestamp: Option<&str>,
    output: &Path,
) -> std::process::Command {
    let mut command = ffmpegfreeui_rs_platform::command::new(ffmpeg);
    command
        .arg("-nostdin")
        .arg("-hide_banner")
        .arg("-loglevel")
        .arg("error");
    if let Some(timestamp) = timestamp.map(str::trim).filter(|value| !value.is_empty()) {
        command.arg("-ss").arg(timestamp);
    }
    command
        .arg("-i")
        .arg(source)
        .arg("-frames:v")
        .arg("1")
        .arg("-q:v")
        .arg("1")
        .arg(output)
        .arg("-y");
    command
}

/// 运行 ffmpeg 截帧：独立线程内阻塞等待；超时强制终止；临时文件由守卫删除（仅桌面）。
#[cfg(not(target_arch = "wasm32"))]
fn extract_frame(
    ffmpeg: &Path,
    source: &Path,
    timestamp: Option<&str>,
    output: &Path,
) -> Result<(), String> {
    let mut command = frame_extract_command(ffmpeg, source, timestamp, output);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped());
    let mut child = command.spawn().map_err(|error| {
        format!(
            "无法启动 ffmpeg（{}）：{error}；请在「设置 → FFmpeg 版本管理」中确认「主要编码任务」的 ffmpeg 路径",
            ffmpeg.display()
        )
    })?;
    let deadline = Instant::now() + FFMPEG_TIMEOUT;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "无法读取媒体画面：ffmpeg 超时（{} 秒）",
                        FFMPEG_TIMEOUT.as_secs()
                    ));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(error) => return Err(format!("无法读取媒体画面：等待 ffmpeg 失败（{error}）")),
        }
    };
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        let _ = pipe.read_to_string(&mut stderr);
    }
    if !status.success() {
        let detail = stderr
            .lines()
            .next_back()
            .map(str::trim)
            .unwrap_or_default();
        let code = status
            .code()
            .map_or_else(|| "未知".to_owned(), |code| code.to_string());
        return Err(if detail.is_empty() {
            format!("无法读取媒体画面（ffmpeg 退出码 {code}）")
        } else {
            format!("无法读取媒体画面（ffmpeg 退出码 {code}）：{detail}")
        });
    }
    if !output.is_file() {
        return Err("无法读取媒体画面：ffmpeg 未生成预览图".to_owned());
    }
    Ok(())
}

/// 预览用 ffmpeg：调用方传入的 Primary 解析结果优先（来源为「FFmpeg 版本管理」），
/// 仅在无会话结果时兼容 `FFMPEGFREEUI_RS_FFMPEG`（测试钩子），最后回退 PATH 命令名 `ffmpeg`。
#[cfg(not(target_arch = "wasm32"))]
fn resolve_preview_ffmpeg(session: Option<&Path>, env_override: Option<&OsStr>) -> PathBuf {
    if let Some(path) = session.filter(|path| !path.as_os_str().is_empty()) {
        return path.to_path_buf();
    }
    if let Some(path) = env_override.filter(|value| !value.is_empty()) {
        return PathBuf::from(path);
    }
    PathBuf::from("ffmpeg")
}

/// 解析预览 ffmpeg（UI 线程调用；结果移入后台线程；仅桌面本地截帧）：
/// 调用方传入的 Primary 解析结果 → 本次运行已发布的 Primary 解析结果
/// (`state::runtime_ffmpeg_executable`) → 测试钩子环境变量 → PATH 命令名。
#[cfg(not(target_arch = "wasm32"))]
fn preview_ffmpeg(session: Option<&Path>) -> PathBuf {
    if let Some(path) = session.filter(|path| !path.as_os_str().is_empty()) {
        return path.to_path_buf();
    }
    if let Some(path) = crate::state::runtime_ffmpeg_executable() {
        return path;
    }
    let env_override = std::env::var_os("FFMPEGFREEUI_RS_FFMPEG");
    resolve_preview_ffmpeg(None, env_override.as_deref())
}

/// 图片扩展名判定（时间戳参数只对视频生效）。
fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .map(|extension| IMAGE_EXTENSIONS.contains(&extension.to_ascii_lowercase().as_str()))
        .unwrap_or(false)
}

/// 列出指定临时目录中的预览临时文件（测试断言“不残留”）。
#[cfg(test)]
fn temp_preview_files(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.starts_with(TEMP_PREFIX))
        })
        .collect()
}

// ---------------------------------------------------------------------------
// 弹窗本地状态（egui Context 临时数据；每次打开/关闭保持上次预览）
// ---------------------------------------------------------------------------

/// 一次拖拽操作。
#[derive(Debug, Clone, Copy)]
struct DragState {
    mode: DragMode,
    start: (f32, f32),
    original: Option<CropRect>,
}

/// 拖拽模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DragMode {
    Create,
    Move,
    Resize,
}

/// 可克隆的 UI 状态快照（每帧取出渲染、结束时写回）。
#[derive(Clone)]
struct CropState {
    image: Option<Arc<PreviewImage>>,
    /// 显示纹理缓存：按预览 generation + 量化后的显示物理目标尺寸失效。
    texture: Option<PreviewTextureCache>,
    selection: Option<CropRect>,
    drag: Option<DragState>,
    timestamp: String,
    ratio_text: String,
    ratio: Option<f32>,
    ratio_error: bool,
    center: bool,
    status: Option<String>,
    error: Option<String>,
    source: Option<String>,
    source_path: Option<PathBuf>,
    preview_rect: egui::Rect,
    preview_id: Option<egui::Id>,
    apply_text_pending: bool,
    /// 预览截帧临时目录（`<data>/tmp/crop-preview`，由 [`show`] 每帧写入）。
    ///
    /// 便携版：运行时临时文件只写数据目录，不写系统 `%TEMP%`；预览线程据此建临时 PNG。
    preview_tmp_dir: PathBuf,
    /// 浏览器/远端裁剪预览的在途请求（`ProbeBackend::clip_preview`）。
    remote_request: Option<RemoteClipRequest>,
    /// 最近一次远端预览缓存（按输入路径 + 归一化时间戳作为键；关闭弹窗时释放）。
    remote_cache: Option<RemoteClipCache>,
}

/// 一次远端裁剪预览请求（含后端句柄，回调只消费当前请求号，旧结果自然丢弃）。
#[derive(Clone)]
struct RemoteClipRequest {
    call_id: u64,
    key: String,
    input: String,
    backend: Arc<dyn ProbeBackend>,
}

/// 远端预览缓存项（避免同一输入+时间戳重复请求；弹窗关闭时释放）。
#[derive(Clone)]
struct RemoteClipCache {
    key: String,
    image: Arc<PreviewImage>,
    source: String,
}

/// 裁剪弹窗预览状态快照（e2e/诊断；不暴露内部状态）。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CropPreviewSnapshot {
    /// 是否正在加载（本地线程或远端请求）。
    pub loading: bool,
    /// 是否已有可显示预览图。
    pub has_image: bool,
    /// 预览原图宽度。
    pub width: u32,
    /// 预览原图高度。
    pub height: u32,
    /// 最近一次错误（中文）。
    pub error: Option<String>,
    /// 预览源说明文本。
    pub source: Option<String>,
    /// 当前预览时间戳文本。
    pub timestamp: String,
}

/// 预览显示纹理缓存项。
#[derive(Clone)]
struct PreviewTextureCache {
    generation: u64,
    target: [u32; 2],
    handle: egui::TextureHandle,
}

impl Default for CropState {
    fn default() -> Self {
        Self {
            image: None,
            texture: None,
            selection: None,
            drag: None,
            timestamp: String::new(),
            ratio_text: RATIO_OPTIONS[0].to_owned(),
            ratio: None,
            ratio_error: false,
            center: false,
            status: None,
            error: None,
            source: None,
            source_path: None,
            preview_rect: egui::Rect::NOTHING,
            preview_id: None,
            apply_text_pending: false,
            preview_tmp_dir: PathBuf::new(),
            remote_request: None,
            remote_cache: None,
        }
    }
}

/// 后台任务（系统选择器 / 预览加载线程）；`Arc<Mutex<_>>` 便于存入 egui 临时数据。
#[derive(Clone, Default)]
struct CropJobs {
    /// 本帧请求打开文件选择器（由统一选择器入口按策略处理）。
    pick_requested: bool,
    job: Option<Arc<Mutex<Receiver<PreviewResult>>>>,
}

fn load_state(ctx: &egui::Context) -> CropState {
    ctx.data(|data| data.get_temp::<CropState>(state_id()))
        .unwrap_or_default()
}

fn save_state(ctx: &egui::Context, state: CropState) {
    ctx.data_mut(|data| data.insert_temp(state_id(), state));
}

fn set_error(ctx: &egui::Context, error: String) {
    let mut state = load_state(ctx);
    state.status = None;
    state.error = Some(error);
    save_state(ctx, state);
}

/// 轮询后台预览线程（非阻塞）。
fn poll_preview_job(ctx: &egui::Context) {
    let result = ctx.data_mut(|data| {
        let jobs = data.get_temp_mut_or_default::<CropJobs>(jobs_id());
        let mut result = None;
        if let Some(job) = jobs.job.as_ref()
            && let Ok(receiver) = job.lock()
        {
            match receiver.try_recv() {
                Ok(outcome) => result = Some(outcome),
                Err(TryRecvError::Disconnected) => {
                    result = Some(PreviewResult {
                        source: PathBuf::new(),
                        outcome: Err("预览线程意外退出".to_owned()),
                    });
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if result.is_some() {
            jobs.job = None;
        }
        result
    });
    let Some(result) = result else {
        return;
    };
    let mut state = load_state(ctx);
    state.status = None;
    match result.outcome {
        Ok(image) => {
            let kind = if image.via_ffmpeg {
                "视频截帧"
            } else {
                "图片"
            };
            let source = if result.source.as_os_str().is_empty() {
                state.source.clone()
            } else {
                Some(format!("{}（{kind}）", result.source.display()))
            };
            state.image = Some(Arc::new(image));
            state.texture = None;
            state.selection = None;
            state.apply_text_pending = true;
            state.error = None;
            state.source = source;
            if !result.source.as_os_str().is_empty() {
                state.source_path = Some(result.source);
            }
        }
        Err(error) => state.error = Some(error),
    }
    save_state(ctx, state);
}

/// 请求打开文件选择器（本帧标记；由 [`poll_picker`] 的统一入口按策略处理）。
fn open_picker(ctx: &egui::Context) {
    ctx.data_mut(|data| {
        data.get_temp_mut_or_default::<CropJobs>(jobs_id())
            .pick_requested = true;
    });
}

/// 浏览器端截图源选择器的跨帧状态（egui 临时数据；远程 FilePicker 经 FileSource 读取媒体根）。
#[cfg(target_arch = "wasm32")]
#[derive(Clone, Default)]
struct PendingCropPicker(Option<FilePicker>);

#[cfg(target_arch = "wasm32")]
fn pending_crop_picker_id() -> egui::Id {
    egui::Id::unique("ffmpegfreeui-rs-crop-source-picker-remote")
}

/// 浏览器端选择截图源：`FilePicker` 在远程模式下列举媒体根；确认后交给预览入口
/// （服务端裁剪预览经 `ProbeBackend::clip_preview`）。
#[cfg(target_arch = "wasm32")]
fn poll_remote_crop_picker(ctx: &egui::Context, start_dir: Option<PathBuf>, triggered: bool) {
    let pending = ctx.data_mut(|data| {
        data.remove_temp::<PendingCropPicker>(pending_crop_picker_id())
            .and_then(|mut wrapper| wrapper.0.take())
    });
    if let Some(mut picker) = pending {
        let active_theme = theme::current(ctx);
        match picker.show(ctx, &active_theme) {
            FilePickerAction::Open => {
                ctx.data_mut(|data| {
                    data.insert_temp(pending_crop_picker_id(), PendingCropPicker(Some(picker)));
                });
            }
            FilePickerAction::Cancelled => {}
            FilePickerAction::Confirmed(outcome) => {
                if let Some(path) = outcome.paths.into_iter().next() {
                    let timestamp = load_state(ctx).timestamp;
                    start_preview(ctx, path, &timestamp, None);
                }
            }
        }
        return;
    }
    if !triggered {
        return;
    }
    let start = start_dir.unwrap_or_else(FilePicker::default_start_dir);
    let picker = FilePicker::new(FilePickerMode::OpenFiles, start);
    ctx.data_mut(|data| {
        data.insert_temp(pending_crop_picker_id(), PendingCropPicker(Some(picker)));
    });
}

/// 统一选择器入口：桌面默认系统对话框；无头/容器或系统对话框不可用时回退内置 picker。
fn poll_picker(ctx: &egui::Context, session_ffmpeg: Option<&Path>) {
    #[cfg(target_arch = "wasm32")]
    let _ = session_ffmpeg;
    let triggered = ctx.data_mut(|data| {
        let jobs = data.get_temp_mut_or_default::<CropJobs>(jobs_id());
        std::mem::take(&mut jobs.pick_requested)
    });
    let start_dir = load_state(ctx)
        .source_path
        .as_ref()
        .and_then(|path| path.parent().map(Path::to_path_buf));
    #[cfg(not(target_arch = "wasm32"))]
    let start_dir = start_dir.or_else(|| std::env::current_dir().ok());
    #[cfg(target_arch = "wasm32")]
    {
        // 浏览器没有系统文件对话框：经已安装的 FileSource 选择媒体根内文件。
        poll_remote_crop_picker(ctx, start_dir, triggered);
    }
    #[cfg(not(target_arch = "wasm32"))]
    if let Some(paths) = crate::native_picker::pick_paths(
        ctx,
        egui::Id::unique("crop-source-picker"),
        crate::native_picker::FallbackPickKind::File,
        "选择截图源",
        &[],
        start_dir,
        None,
        triggered,
    ) && let Some(path) = paths.into_iter().next()
    {
        let timestamp = load_state(ctx).timestamp;
        start_preview(ctx, path, &timestamp, session_ffmpeg);
    }
}

/// 拖入文件（3FUI 窗体绑定文件拖放：取第一个存在的文件）。
fn handle_dropped_files(ctx: &egui::Context, session_ffmpeg: Option<&Path>) {
    let dropped = ctx.input(|input| input.raw.dropped_files.clone());
    if let Some(file) = dropped.first() {
        let path = file.path().to_path_buf();
        let timestamp = load_state(ctx).timestamp;
        start_preview(ctx, path, &timestamp, session_ffmpeg);
    }
}

/// 裁剪弹窗预览状态快照（e2e/诊断用；不修改状态）。
#[must_use]
pub fn preview_snapshot(ctx: &egui::Context) -> CropPreviewSnapshot {
    let state = load_state(ctx);
    let image = state.image.as_ref();
    CropPreviewSnapshot {
        loading: state.remote_request.is_some() || state.status.is_some(),
        has_image: image.is_some(),
        width: image.map_or(0, |image| image.width),
        height: image.map_or(0, |image| image.height),
        error: state.error.clone(),
        source: state.source.clone(),
        timestamp: state.timestamp.clone(),
    }
}

/// 释放远端预览的临时资源（关闭弹窗/取消）：丢弃在途请求（结果到达也不会应用）
/// 与预览缓存（PNG 解码后的内存副本），并清除加载/错误状态；最后一张预览图保留。
pub fn release_remote_preview(ctx: &egui::Context) {
    let mut state = load_state(ctx);
    if let Some(request) = state.remote_request.take() {
        // 显式取消后端在途请求：迟到 PNG 不缓存、不再交付（释放资源）。
        request.backend.cancel_clip_preview(request.call_id);
    }
    state.remote_cache = None;
    state.status = None;
    state.error = None;
    save_state(ctx, state);
}

/// 由远端 PNG 字节解码预览图（选区仍使用原图坐标；视频截帧标记与桌面一致）。
fn build_remote_preview(bytes: &[u8], input: &str) -> Result<PreviewImage, String> {
    let dynamic = image::load_from_memory_with_format(bytes, image::ImageFormat::Png)
        .map_err(|error| format!("无法解码裁剪预览图：{error}"))?;
    Ok(build_preview(dynamic, !is_image_path(Path::new(input))))
}

/// 启动远端裁剪预览（`ProbeBackend::clip_preview`）：缓存命中直接显示；否则发起请求
/// 并进入加载态。时间戳按桌面语义归一化（空/默认 → 10 秒、固定选项、自定义 trim）。
fn start_remote_preview(
    ctx: &egui::Context,
    source: PathBuf,
    timestamp_text: &str,
    backend: Arc<dyn ProbeBackend>,
) {
    let input = source.to_string_lossy().into_owned();
    let timestamp = timestamp_seconds(timestamp_text);
    let key = format!("{input}\n{timestamp}");
    let display = source
        .file_name()
        .map_or_else(|| input.clone(), |name| name.to_string_lossy().into_owned());
    let mut state = load_state(ctx);
    if let Some(old) = state.remote_request.take() {
        // 切换预览源/时间戳：取消旧请求，避免旧结果继续占用资源或进入缓存。
        old.backend.cancel_clip_preview(old.call_id);
    }
    if let Some(cache) = state
        .remote_cache
        .as_ref()
        .filter(|cache| cache.key == key)
        .cloned()
    {
        state.image = Some(Arc::clone(&cache.image));
        state.texture = None;
        state.selection = None;
        state.apply_text_pending = true;
        state.error = None;
        state.status = None;
        state.source = Some(cache.source);
        state.source_path = Some(source);
        state.remote_request = None;
        save_state(ctx, state);
        return;
    }
    state.status = Some(format!("正在加载预览：{display}"));
    state.error = None;
    let call_id = backend.clip_preview(input.clone(), timestamp.clone());
    state.remote_request = Some(RemoteClipRequest {
        call_id,
        key,
        input,
        backend,
    });
    save_state(ctx, state);
    ctx.request_repaint();
}

/// 每帧轮询远端裁剪预览：Pending 保持加载态；结果只消费当前请求号（过期/取消的
/// 旧结果不会应用）；错误/解码失败显示中文错误并结束加载。
fn poll_remote_preview(ctx: &egui::Context) {
    let Some(request) = load_state(ctx).remote_request else {
        return;
    };
    let result = request.backend.poll_clip_preview(request.call_id);
    let mut state = load_state(ctx);
    let is_current = state
        .remote_request
        .as_ref()
        .is_some_and(|current| current.call_id == request.call_id);
    if !is_current {
        // 已被新请求/关闭取代：丢弃旧结果。
        return;
    }
    match result {
        None => {
            let display = Path::new(&request.input).file_name().map_or_else(
                || request.input.clone(),
                |name| name.to_string_lossy().into_owned(),
            );
            state.status = Some(format!("正在加载预览：{display}"));
            save_state(ctx, state);
            ctx.request_repaint_after(Duration::from_millis(100));
        }
        Some(Ok(bytes)) => {
            state.remote_request = None;
            state.status = None;
            match build_remote_preview(&bytes, &request.input) {
                Ok(image) => {
                    let kind = if image.via_ffmpeg {
                        "视频截帧"
                    } else {
                        "图片"
                    };
                    let source_label = format!("{}（{kind}）", request.input);
                    let image = Arc::new(image);
                    state.image = Some(Arc::clone(&image));
                    state.texture = None;
                    state.selection = None;
                    state.apply_text_pending = true;
                    state.error = None;
                    state.source = Some(source_label.clone());
                    state.source_path = Some(PathBuf::from(&request.input));
                    state.remote_cache = Some(RemoteClipCache {
                        key: request.key,
                        image,
                        source: source_label,
                    });
                }
                Err(error) => state.error = Some(error),
            }
            save_state(ctx, state);
        }
        Some(Err(message)) => {
            state.remote_request = None;
            state.status = None;
            state.error = Some(format!("无法读取媒体画面：{message}"));
            save_state(ctx, state);
        }
    }
}

/// 启动后台预览加载：已安装远端 `ProbeBackend`（wasm 必装；原生仅测试安装）时
/// 经服务端截帧；否则桌面走本机图片解码/ffmpeg 截帧（原生行为不变）。
fn start_preview(
    ctx: &egui::Context,
    source: PathBuf,
    timestamp_text: &str,
    session_ffmpeg: Option<&Path>,
) {
    if let Some(backend) = crate::remote::probe::probe_backend() {
        start_remote_preview(ctx, source, timestamp_text, backend);
        return;
    }
    #[cfg(target_arch = "wasm32")]
    {
        let _ = (source, timestamp_text, session_ffmpeg);
        set_error(ctx, "无法加载裁剪预览：探针后端未安装".to_owned());
        return;
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        if !source.is_file() {
            set_error(ctx, format!("文件不存在：{}", source.display()));
            return;
        }
        let timestamp = (!is_image_path(&source)).then(|| timestamp_seconds(timestamp_text));
        let display = source.file_name().map_or_else(
            || source.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        );
        let preview_tmp_dir = {
            let mut state = load_state(ctx);
            state.status = Some(format!("正在提取预览：{display}"));
            state.error = None;
            let dir = state.preview_tmp_dir.clone();
            save_state(ctx, state);
            dir
        };
        // 便携版：预览截帧写 `<data>/tmp/crop-preview`；目录未初始化说明弹窗未经 `show` 正常入口。
        if preview_tmp_dir.as_os_str().is_empty() {
            set_error(ctx, "预览临时目录不可用（数据目录未初始化）".to_owned());
            return;
        }
        let thread_source = source.clone();
        let thread_ctx = ctx.clone();
        let ffmpeg = preview_ffmpeg(session_ffmpeg);
        let (sender, receiver) = mpsc::channel();
        let spawn = std::thread::Builder::new()
            .name("ffmpegfreeui-rs-crop-preview".to_owned())
            .spawn(move || {
                let outcome = load_preview(
                    &thread_source,
                    timestamp.as_deref(),
                    &ffmpeg,
                    &preview_tmp_dir,
                );
                let _ = sender.send(PreviewResult {
                    source: thread_source,
                    outcome,
                });
                thread_ctx.request_repaint();
            });
        match spawn {
            Ok(_) => {
                ctx.data_mut(|data| {
                    data.get_temp_mut_or_default::<CropJobs>(jobs_id()).job =
                        Some(Arc::new(Mutex::new(receiver)));
                });
            }
            Err(error) => {
                set_error(ctx, format!("无法启动预览线程：{error}"));
            }
        }
    }
}

// ---------------------------------------------------------------------------
// 选区 ↔ 文本同步
// ---------------------------------------------------------------------------

/// 把裁剪参数文本应用到选区（图片加载后 / 回车 / 失焦）。
///
/// 返回规范化后的文本；解析失败或没有预览图时返回 `None`（不改动选区）。
fn apply_text_to_selection(state: &mut CropState, text: &str) -> Option<String> {
    let image = state.image.as_ref()?;
    let rect = parse_crop_params(text)?;
    let clamped = clamp_crop_rect(rect, image.width, image.height);
    state.selection = Some(clamped);
    state.drag = None;
    Some(format_crop_params(clamped))
}

/// 更新选区并同步写回裁剪参数文本。
fn set_selection(state: &mut CropState, preset: &mut PresetV6, selection: CropRect) {
    state.selection = Some(selection);
    state.error = None;
    preset.video_resolution_crop_params = format_crop_params(selection);
}

/// 处理裁剪参数文本框的提交（Enter/失焦）。
fn submit_crop_text(state: &mut CropState, preset: &mut PresetV6) {
    if state.image.is_none() {
        return;
    }
    let text = preset.video_resolution_crop_params.clone();
    match apply_text_to_selection(state, &text) {
        Some(normalized) => {
            preset.video_resolution_crop_params = normalized;
            state.error = None;
        }
        None if !text.trim().is_empty() => {
            state.error = Some("格式应为 宽:高:左上X:左上Y".to_owned());
        }
        None => {}
    }
}

/// 比例文本变化：更新比例，并按比例调整当前选区。
fn apply_ratio_text(state: &mut CropState, preset: &mut PresetV6) {
    match parse_ratio(&state.ratio_text) {
        Ok(ratio) => {
            state.ratio_error = false;
            state.ratio = ratio;
            if let Some(image) = state.image.clone()
                && let Some(selection) = state.selection
            {
                let mut adjusted =
                    apply_ratio_to_selection(selection, ratio, image.width, image.height);
                if state.center {
                    adjusted = center_crop_rect(adjusted, image.width, image.height);
                }
                set_selection(state, preset, adjusted);
            }
        }
        Err(()) => state.ratio_error = true,
    }
}

/// 居中开关：勾选后把当前选区移到图像中心。
fn apply_center(state: &mut CropState, preset: &mut PresetV6) {
    if !state.center {
        return;
    }
    if let (Some(image), Some(selection)) = (state.image.clone(), state.selection) {
        let centered = center_crop_rect(selection, image.width, image.height);
        set_selection(state, preset, centered);
    }
}

// ---------------------------------------------------------------------------
// 渲染
// ---------------------------------------------------------------------------

/// 渲染画面裁剪弹窗内容（直接编辑当前预设；`close` 由调用方关闭弹窗）。
///
/// `session_ffmpeg`：`AppState` 按「主要编码任务」功能解析的 ffmpeg 路径（版本管理设置解析；
/// 无会话结果时由 [`preview_ffmpeg`] 回退环境变量/PATH）。
/// `preview_tmp_dir`：预览截帧临时目录（便携版为 `<data>/tmp/crop-preview`，不写系统 TEMP）。
pub fn show(
    ui: &mut egui::Ui,
    preset: &mut PresetV6,
    close: &mut bool,
    session_ffmpeg: Option<&Path>,
    preview_tmp_dir: &Path,
) {
    let ctx = ui.ctx().clone();
    // 先落临时目录：拖放/选择器可能在下方立即启动预览线程，线程从页面状态取目录。
    {
        let mut state = load_state(&ctx);
        if state.preview_tmp_dir.as_path() != preview_tmp_dir {
            state.preview_tmp_dir = preview_tmp_dir.to_path_buf();
            save_state(&ctx, state);
        }
    }
    poll_preview_job(&ctx);
    poll_remote_preview(&ctx);
    poll_picker(&ctx, session_ffmpeg);
    handle_dropped_files(&ctx, session_ffmpeg);

    let theme = theme::current(&ctx);
    let mut state = load_state(&ctx);
    if state.apply_text_pending {
        if let Some(normalized) =
            apply_text_to_selection(&mut state, &preset.video_resolution_crop_params)
        {
            preset.video_resolution_crop_params = normalized;
        }
        state.apply_text_pending = false;
    }

    hint(
        ui,
        "点击「打开」选择视频或图片，也可直接拖入文件；视频默认取第 10 秒画面，可在「预览时间戳」中选择或输入自定义时间戳。",
    );
    operation_bar(ui, &ctx, &mut state, preset, close);
    status_line(ui, &state, &theme);
    preview_area(ui, &mut state, preset, &theme);
    save_state(&ctx, state);
    if *close {
        // 关闭弹窗：取消在途远端请求并释放缓存/加载态（最后一张预览图保留）。
        release_remote_preview(&ctx);
    }
}

/// 3FUI `面板_操作栏`：打开 → 完成 → 裁剪参数 → 预览时间戳 → 裁剪比例 → 居中。
fn operation_bar(
    ui: &mut egui::Ui,
    ctx: &egui::Context,
    state: &mut CropState,
    preset: &mut PresetV6,
    close: &mut bool,
) {
    // 窄窗自适应间距：3FUI 操作栏 11px 间隔在最小窗口下会挤出右边界，
    // 这里保持控件宽度不变，仅压缩间隔(4..=11)。
    let available = ui.available_width();
    let fixed_widths = 618.0;
    let gap = ((available - fixed_widths - 2.0) / 5.0).clamp(4.0, OPERATION_GAP);
    // 最小窗口宽度下（22px 复选框 + 10px 文字间距）整行放不下时，
    // horizontal_wrapped 会把末尾控件整体折到下一行，不裁切、不压缩控件宽度。
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 0.0;
        let open_button = dialog_button(ui, "打开", 70.0);
        record_crop_anchor("param.crop.open", open_button.rect);
        if open_button.clicked() {
            open_picker(ctx);
        }
        ui.add_space(gap);
        let done_button = dialog_button(ui, "完成", 70.0);
        record_crop_anchor("param.crop.done", done_button.rect);
        if done_button.clicked() {
            *close = true;
        }
        ui.add_space(gap);

        let response = widgets::text_field(
            ui,
            "crop-dialog-params",
            &mut preset.video_resolution_crop_params,
            "宽:高:左上X:左上Y",
            168.0, // Designer `MTB_裁剪参数` 168×32。
        );
        record_layout("text", "裁剪参数", Some(168.0), &response);
        record_crop_anchor("param.crop.params", response.rect);
        let submitted = response.lost_focus()
            || (response.has_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)));
        if submitted {
            submit_crop_text(state, preset);
        }
        ui.add_space(gap);

        let timestamp_options: Vec<String> = TIMESTAMP_OPTIONS
            .iter()
            .map(|value| (*value).to_owned())
            .collect();
        let timestamp = widgets::editable_combo(
            ui,
            "crop-preview-timestamp",
            &mut state.timestamp,
            &timestamp_options,
            150.0, // Designer `MCB_预览时间戳` 150×32。
            "指定时间戳",
        );
        record_layout("combo", "预览时间戳", Some(150.0), &timestamp.response);
        record_crop_anchor("param.crop.timestamp", timestamp.response.rect);
        ui.add_space(gap);

        let ratio_options: Vec<String> = RATIO_OPTIONS
            .iter()
            .map(|value| (*value).to_owned())
            .collect();
        let ratio = widgets::editable_combo(
            ui,
            "crop-ratio",
            &mut state.ratio_text,
            &ratio_options,
            100.0, // Designer `MCB_裁剪比例` 100×32。
            "比例",
        );
        record_layout("combo", "裁剪比例", Some(100.0), &ratio.response);
        if ratio.changed() {
            apply_ratio_text(state, preset);
        }
        ui.add_space(gap);

        let center = widgets::param_checkbox(ui, "居中", &mut state.center);
        record_layout("check", "居中", None, &center);
        if center.changed() {
            apply_center(state, preset);
        }
    });
}

/// 状态/错误/比例格式提示（不占用操作栏宽度）。
fn status_line(ui: &mut egui::Ui, state: &CropState, theme: &theme::Theme) {
    if let Some(status) = &state.status {
        ui.horizontal(|ui| {
            widgets::spinner(ui);
            hint(ui, status.clone());
        });
        ui.ctx().request_repaint_after(Duration::from_millis(100));
    }
    if let Some(error) = &state.error {
        ui.colored_label(theme.error, error.clone());
    }
    if state.ratio_error {
        ui.colored_label(theme.warning, "比例格式可写 16:9、16/9 或 1.777");
    }
    if let Some(source) = &state.source {
        hint(ui, format!("预览源：{source}"));
    }
}

fn record_crop_anchor(name: &str, rect: egui::Rect) {
    #[cfg(feature = "e2e")]
    crate::e2e::record_control(name, rect);
    #[cfg(not(feature = "e2e"))]
    let _ = (name, rect);
}

/// 预览区：等比适配显示真实画面 + 选区绘制/鼠标/键盘交互。
fn preview_area(
    ui: &mut egui::Ui,
    state: &mut CropState,
    preset: &mut PresetV6,
    theme: &theme::Theme,
) {
    let Some(image) = state.image.clone() else {
        let height = 240.0_f32.min(ui.available_height().max(120.0));
        let (rect, _response) = ui.allocate_exact_size(
            egui::vec2(ui.available_width(), height),
            egui::Sense::hover(),
        );
        record_crop_anchor("param.crop.preview", rect);
        let painter = ui.painter();
        painter.rect_filled(rect, theme.corner_md(), theme.input_bg);
        painter.rect_stroke(
            rect,
            theme.corner_md(),
            egui::Stroke::new(1.0, theme.border),
            egui::StrokeKind::Inside,
        );
        painter.text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "点击「打开」选择视频或图片，或拖入文件",
            egui::FontId::proportional(theme.font_body),
            theme.text_weak,
        );
        record_marker("preview", "画面区域预览");
        state.preview_rect = egui::Rect::NOTHING;
        state.preview_id = None;
        return;
    };

    let available = ui.available_size();
    let max_width = available.x.clamp(160.0, PREVIEW_MAX_WIDTH);
    let max_height = available.y.clamp(120.0, PREVIEW_MAX_HEIGHT);
    let aspect = image.width as f32 / image.height.max(1) as f32;
    let mut width = max_width;
    let mut height = width / aspect;
    if height > max_height {
        height = max_height;
        width = height * aspect;
    }
    let (outer, response) = ui.allocate_exact_size(
        egui::vec2(available.x.max(width), height),
        egui::Sense::click_and_drag(),
    );
    record_crop_anchor("param.crop.preview", outer);
    let image_rect = egui::Rect::from_center_size(outer.center(), egui::vec2(width, height));
    state.preview_rect = image_rect;
    state.preview_id = Some(response.id);
    record_marker("preview", "画面区域预览");
    let desired = display_pixels(
        [image_rect.width(), image_rect.height()],
        ui.ctx().pixels_per_point(),
        [image.pixels_width, image.pixels_height],
        MAX_PREVIEW_SIDE,
    );
    let texture = ensure_texture(ui.ctx(), state, &image, desired);

    interact_preview(ui, state, preset, &response, image_rect, &image);
    paint_preview(ui, state, theme, &texture, image_rect, &image, &response);
}

/// 将期望显示物理尺寸量化到 32px 向上取整，并封顶到中间图尺寸（不 CPU 放大）。
fn quantized_texture_target(desired: [u32; 2], intermediate: [u32; 2]) -> [u32; 2] {
    let quantize = |value: u32, cap: u32| {
        let quantized = value.max(1).div_ceil(TEXTURE_TARGET_QUANTUM) * TEXTURE_TARGET_QUANTUM;
        quantized.min(cap.max(1))
    };
    [
        quantize(desired[0], intermediate[0]),
        quantize(desired[1], intermediate[1]),
    ]
}

/// 新目标是否仍在缓存尺寸的 ±25% 迟滞区间内（在区间内不重采样）。
fn within_resample_hysteresis(cached: [u32; 2], desired: [u32; 2]) -> bool {
    let within = |cached: u32, desired: u32| -> bool {
        let cached = cached.max(1) as f32;
        let desired = desired as f32;
        desired <= cached * RESAMPLE_GROW_RATIO && desired >= cached * RESAMPLE_SHRINK_RATIO
    };
    within(cached[0], desired[0]) && within(cached[1], desired[1])
}

/// 从中间图按 CatmullRom 缩小到目标尺寸；目标 >= 中间图时直接返回中间图（不放大）。
fn resample_preview_rgba(image: &PreviewImage, target: [u32; 2]) -> (u32, u32, Vec<u8>) {
    let width = target[0].clamp(1, image.pixels_width.max(1));
    let height = target[1].clamp(1, image.pixels_height.max(1));
    if width == image.pixels_width && height == image.pixels_height {
        return (width, height, image.rgba.clone());
    }
    let intermediate = image::RgbaImage::from_raw(
        image.pixels_width.max(1),
        image.pixels_height.max(1),
        image.rgba.clone(),
    )
    .expect("预览中间图 RGBA 尺寸应与像素数一致");
    let resized = downscale_cubic(&intermediate, [width, height]);
    (width, height, resized.into_owned().into_raw())
}

/// 创建/复用预览显示纹理（按 generation 与量化后的显示物理目标尺寸缓存）。
///
/// 目标在迟滞区间内沿用旧纹理（GPU LINEAR 过渡缩放），避免窗口/弹窗缩放时逐帧 CPU 重采样；
/// 目标超过中间图时封顶到中间图尺寸，不做 CPU 放大。
fn ensure_texture(
    ctx: &egui::Context,
    state: &mut CropState,
    image: &PreviewImage,
    desired: [u32; 2],
) -> egui::TextureHandle {
    let target = quantized_texture_target(desired, [image.pixels_width, image.pixels_height]);
    if let Some(cached) = &state.texture
        && cached.generation == image.generation
        && (cached.target == target || within_resample_hysteresis(cached.target, target))
    {
        return cached.handle.clone();
    }
    let (width, height, rgba) = resample_preview_rgba(image, target);
    let pixels = egui::ColorImage::from_rgba_unmultiplied([width as usize, height as usize], &rgba);
    let texture = ctx.load_texture(
        format!(
            "ffmpegfreeui-rs-crop-preview-{}-{width}x{height}",
            image.generation
        ),
        pixels,
        egui::TextureOptions::LINEAR,
    );
    state.texture = Some(PreviewTextureCache {
        generation: image.generation,
        target: [width, height],
        handle: texture.clone(),
    });
    texture
}

/// 鼠标/键盘交互：创建、移动、右下角缩放选区。
fn interact_preview(
    ui: &mut egui::Ui,
    state: &mut CropState,
    preset: &mut PresetV6,
    response: &egui::Response,
    image_rect: egui::Rect,
    image: &PreviewImage,
) {
    let image_size = (image.width, image.height);
    let pointer = response.interact_pointer_pos();
    if response.drag_started_by(egui::PointerButton::Primary) {
        let start = ui.input(|input| input.pointer.press_origin()).or(pointer);
        if let Some(start) = start.filter(|pos| image_rect.contains(*pos)) {
            let mode = drag_mode(state.selection, image_rect, image_size, start);
            let (start_x, start_y) = screen_to_image(image_rect, image.width, image.height, start);
            state.drag = Some(DragState {
                mode,
                start: (start_x, start_y),
                original: state.selection,
            });
        }
    }
    if response.dragged_by(egui::PointerButton::Primary)
        && let (Some(drag), Some(pos)) = (state.drag, pointer)
    {
        let (current_x, current_y) = screen_to_image(image_rect, image.width, image.height, pos);
        let selection = match (drag.mode, drag.original) {
            (DragMode::Create, _) => selection_from_drag(
                drag.start,
                (current_x, current_y),
                image.width,
                image.height,
                state.ratio,
            ),
            (DragMode::Move, Some(original)) => move_crop_rect(
                original,
                current_x - drag.start.0,
                current_y - drag.start.1,
                image.width,
                image.height,
            ),
            (DragMode::Resize, Some(original)) => resize_crop_rect(
                original,
                current_x - drag.start.0,
                current_y - drag.start.1,
                image.width,
                image.height,
                state.ratio,
            ),
            (DragMode::Move | DragMode::Resize, None) => selection_from_drag(
                drag.start,
                (current_x, current_y),
                image.width,
                image.height,
                state.ratio,
            ),
        };
        let selection = if state.center {
            center_crop_rect(selection, image.width, image.height)
        } else {
            selection
        };
        set_selection(state, preset, selection);
    }
    if response.drag_stopped_by(egui::PointerButton::Primary) {
        state.drag = None;
    }

    if response.hovered() {
        let cursor = if let Some(selection) = state.selection {
            let selection_rect =
                image_rect_to_screen(image_rect, image.width, image.height, selection);
            if pointer.is_some_and(|pos| pos.distance(selection_rect.right_bottom()) <= 12.0) {
                egui::CursorIcon::ResizeNwSe
            } else if pointer.is_some_and(|pos| selection_rect.contains(pos)) {
                egui::CursorIcon::Grabbing
            } else {
                egui::CursorIcon::Crosshair
            }
        } else {
            egui::CursorIcon::Crosshair
        };
        ui.ctx().set_cursor_icon(cursor);
    }

    if response.has_focus() {
        keyboard_nudge(ui, state, preset, image_size);
    }
}

/// 键盘方向键：移动选区；Ctrl+方向键缩放；Shift 步进 10px。
fn keyboard_nudge(
    ui: &mut egui::Ui,
    state: &mut CropState,
    preset: &mut PresetV6,
    image_size: (u32, u32),
) {
    let (mut delta_x, mut delta_y) = (0.0_f32, 0.0_f32);
    let modifiers = ui.input(|input| input.modifiers);
    let step = if modifiers.shift { 10.0 } else { 1.0 };
    let resize = modifiers.ctrl || modifiers.command;
    let (left, right, up, down) = ui.input(|input| {
        (
            input.key_pressed(egui::Key::ArrowLeft),
            input.key_pressed(egui::Key::ArrowRight),
            input.key_pressed(egui::Key::ArrowUp),
            input.key_pressed(egui::Key::ArrowDown),
        )
    });
    if !(left || right || up || down) {
        return;
    }
    if left {
        delta_x -= step;
    }
    if right {
        delta_x += step;
    }
    if up {
        delta_y -= step;
    }
    if down {
        delta_y += step;
    }
    let base = state
        .selection
        .unwrap_or_else(|| default_crop_rect(image_size.0, image_size.1));
    let selection = if resize {
        resize_crop_rect(
            base,
            delta_x,
            delta_y,
            image_size.0,
            image_size.1,
            state.ratio,
        )
    } else {
        move_crop_rect(base, delta_x, delta_y, image_size.0, image_size.1)
    };
    let selection = if state.center {
        center_crop_rect(selection, image_size.0, image_size.1)
    } else {
        selection
    };
    set_selection(state, preset, selection);
}

/// 根据指针位置判断拖拽模式（右下角缩放 / 选区内移动 / 新建选区）。
fn drag_mode(
    selection: Option<CropRect>,
    image_rect: egui::Rect,
    image_size: (u32, u32),
    pointer: egui::Pos2,
) -> DragMode {
    if let Some(selection) = selection {
        let selection_rect =
            image_rect_to_screen(image_rect, image_size.0, image_size.1, selection);
        if pointer.distance(selection_rect.right_bottom()) <= 12.0 {
            return DragMode::Resize;
        }
        if selection_rect.contains(pointer) {
            return DragMode::Move;
        }
    }
    DragMode::Create
}

/// 绘制预览图与选区（选区外压暗、边框 + 右下角把手）；不绘制键盘焦点环。
fn paint_preview(
    ui: &mut egui::Ui,
    state: &CropState,
    theme: &theme::Theme,
    texture: &egui::TextureHandle,
    image_rect: egui::Rect,
    image: &PreviewImage,
    _response: &egui::Response,
) {
    let painter = ui.painter();
    painter.rect_filled(image_rect.expand(1.0), 2.0, theme.input_bg);
    painter.image(
        texture.id(),
        image_rect,
        egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
        egui::Color32::WHITE,
    );

    if let Some(selection) = state.selection {
        let selection_rect = image_rect_to_screen(image_rect, image.width, image.height, selection)
            .intersect(image_rect);
        let dim = egui::Color32::from_black_alpha(110);
        let corners = [
            egui::Rect::from_min_max(
                image_rect.min,
                egui::pos2(image_rect.max.x, selection_rect.min.y),
            ),
            egui::Rect::from_min_max(
                egui::pos2(image_rect.min.x, selection_rect.max.y),
                image_rect.max,
            ),
            egui::Rect::from_min_max(
                egui::pos2(image_rect.min.x, selection_rect.min.y),
                egui::pos2(selection_rect.min.x, selection_rect.max.y),
            ),
            egui::Rect::from_min_max(
                egui::pos2(selection_rect.max.x, selection_rect.min.y),
                egui::pos2(image_rect.max.x, selection_rect.max.y),
            ),
        ];
        for corner in corners {
            if corner.width() > 0.0 && corner.height() > 0.0 {
                painter.rect_filled(corner, 0.0, dim);
            }
        }
        painter.rect_stroke(
            selection_rect,
            2.0,
            egui::Stroke::new(1.5, theme.accent),
            egui::StrokeKind::Inside,
        );
        painter.rect_filled(
            egui::Rect::from_center_size(selection_rect.right_bottom(), egui::vec2(10.0, 10.0)),
            2.0,
            theme.accent,
        );
    } else {
        painter.rect_filled(image_rect, 0.0, egui::Color32::from_black_alpha(60));
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::field_reassign_with_default)] // 逐字段构造测试状态，可读性更好。

    use super::*;
    use ffmpegfreeui_rs_core::preset::PresetV6;

    /// 临时文件相关测试串行执行，避免“临时文件计数”断言互相干扰（并行 cargo test）。
    static TEMP_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock_temp_tests() -> std::sync::MutexGuard<'static, ()> {
        TEMP_TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn test_context() -> egui::Context {
        let ctx = egui::Context::default();
        crate::theme::Theme::dark().apply(&ctx, 1.0);
        ctx
    }

    fn raw_input(width: f32) -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(width, 1200.0),
            )),
            ..egui::RawInput::default()
        }
    }

    /// 渲染一帧弹窗内容（与 `mod.rs` 的滚动容器一致）。
    fn render_frame(ctx: &egui::Context, preset: &mut PresetV6, input: egui::RawInput) {
        render_frame_with_ffmpeg(ctx, preset, input, None);
    }

    /// 测试用裁剪预览临时目录（测试代码允许用系统临时目录；生产路径走 `<data>/tmp`）。
    fn test_crop_tmp_dir() -> PathBuf {
        static DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
        DIR.get_or_init(|| {
            let dir = std::env::temp_dir().join(format!(
                "ffmpegfreeui-rs-crop-ui-tmp-{}",
                std::process::id()
            ));
            std::fs::create_dir_all(&dir).expect("创建测试预览临时目录失败");
            dir
        })
        .clone()
    }

    fn render_frame_with_ffmpeg(
        ctx: &egui::Context,
        preset: &mut PresetV6,
        input: egui::RawInput,
        session_ffmpeg: Option<&Path>,
    ) {
        let mut close = false;
        let preview_tmp = test_crop_tmp_dir();
        let mut output = ctx.run_ui(input, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                show(ui, preset, &mut close, session_ffmpeg, &preview_tmp);
            });
        });
        output.textures_delta.clear();
    }

    /// 注入一张测试预览图（绕过 ffmpeg，验证 UI 显示/框选/写回）。
    fn inject_preview(ctx: &egui::Context, width: u32, height: u32) {
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                rgba.extend_from_slice(&[(x % 256) as u8, (y % 256) as u8, 128, 255]);
            }
        }
        let mut state = load_state(ctx);
        state.image = Some(Arc::new(PreviewImage {
            generation: 1,
            width,
            height,
            pixels_width: width,
            pixels_height: height,
            rgba,
            via_ffmpeg: false,
        }));
        state.texture = None;
        state.selection = None;
        state.apply_text_pending = false;
        state.error = None;
        state.status = None;
        save_state(ctx, state);
    }

    fn pointer_button(pos: egui::Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn crop_params_parse_matches_3fui_rules() {
        // `.vb:342-357`：4 段整数，宽/高 > 0，X/Y >= 0。
        assert_eq!(
            parse_crop_params("1280:720:0:0"),
            Some(CropRect {
                width: 1280,
                height: 720,
                x: 0,
                y: 0
            })
        );
        assert_eq!(
            parse_crop_params(" 100 : 50 : 12 : 34 "),
            Some(CropRect {
                width: 100,
                height: 50,
                x: 12,
                y: 34
            })
        );
        assert_eq!(parse_crop_params(""), None);
        assert_eq!(parse_crop_params("1280:720:0"), None);
        assert_eq!(parse_crop_params("1280:720:0:0:1"), None);
        assert_eq!(parse_crop_params("a:720:0:0"), None);
        assert_eq!(parse_crop_params("0:720:0:0"), None);
        assert_eq!(parse_crop_params("1280:0:0:0"), None);
        assert_eq!(parse_crop_params("1280:720:-1:0"), None);
        assert_eq!(parse_crop_params("1280:720:0:-1"), None);
    }

    #[test]
    fn crop_params_format_roundtrips() {
        let rect = CropRect {
            width: 1280,
            height: 720,
            x: 10,
            y: 20,
        };
        assert_eq!(format_crop_params(rect), "1280:720:10:20");
        assert_eq!(parse_crop_params(&format_crop_params(rect)), Some(rect));
    }

    #[test]
    fn timestamp_mapping_matches_3fui_semantics() {
        assert_eq!(timestamp_seconds(""), "10");
        assert_eq!(timestamp_seconds("（默认第 10 秒）"), "10");
        assert_eq!(timestamp_seconds("第一帧"), "0");
        assert_eq!(timestamp_seconds("1 分钟"), "60");
        assert_eq!(timestamp_seconds("10 分钟"), "600");
        assert_eq!(timestamp_seconds(" 00:00:07.5 "), "00:00:07.5");
    }

    #[test]
    fn ratio_parse_accepts_3fui_forms() {
        assert_eq!(parse_ratio("自由"), Ok(None));
        assert_eq!(parse_ratio(""), Ok(None));
        assert_eq!(parse_ratio("16:9"), Ok(Some(16.0 / 9.0)));
        assert_eq!(parse_ratio("16/9"), Ok(Some(16.0 / 9.0)));
        assert_eq!(parse_ratio("16：9"), Ok(Some(16.0 / 9.0)));
        assert_eq!(parse_ratio("16x9"), Ok(Some(16.0 / 9.0)));
        let direct = parse_ratio("1.777").expect("比例").expect("有比例");
        assert!((direct - 1.777).abs() < 0.0001);
        assert!(parse_ratio("0").is_err());
        assert!(parse_ratio("-2").is_err());
        assert!(parse_ratio("abc").is_err());
        // 3FUI `Split(":", RemoveEmptyEntries)`：`16:` 视作单个数字比例 16。
        assert_eq!(parse_ratio("16:"), Ok(Some(16.0)));
        assert!(parse_ratio("16:9:3").is_err());
    }

    #[test]
    fn clamp_keeps_rect_inside_image() {
        // 3FUI `约束裁剪区域到图像`：x/y 夹到 w-1/h-1，宽高至少 1 且不超过剩余空间。
        assert_eq!(
            clamp_crop_rect(
                CropRect {
                    width: 1000,
                    height: 500,
                    x: 10,
                    y: 20
                },
                400,
                300
            ),
            CropRect {
                width: 390,
                height: 280,
                x: 10,
                y: 20
            }
        );
        // 3FUI 先夹 X/Y 到 W-1/H-1，再按剩余空间夹宽高 → 越界起点只剩 1×1。
        assert_eq!(
            clamp_crop_rect(
                CropRect {
                    width: 100,
                    height: 100,
                    x: 999,
                    y: 999
                },
                400,
                300
            ),
            CropRect {
                width: 1,
                height: 1,
                x: 399,
                y: 299
            }
        );
    }

    #[test]
    fn selection_from_drag_normalizes_direction_and_ratio() {
        let rect = selection_from_drag((300.0, 200.0), (100.0, 50.0), 400, 300, None);
        assert_eq!(
            rect,
            CropRect {
                width: 200,
                height: 150,
                x: 100,
                y: 50
            }
        );
        let ratio = selection_from_drag((10.0, 10.0), (210.0, 60.0), 400, 300, Some(16.0 / 9.0));
        assert!((ratio.width as f32 / ratio.height as f32 - 16.0 / 9.0).abs() < 0.02);
        assert_eq!(ratio.x, 10);
        assert_eq!(ratio.y, 10);
    }

    #[test]
    fn center_and_ratio_adjust_selection() {
        let rect = CropRect {
            width: 200,
            height: 100,
            x: 0,
            y: 0,
        };
        assert_eq!(
            center_crop_rect(rect, 400, 300),
            CropRect {
                width: 200,
                height: 100,
                x: 100,
                y: 100
            }
        );
        let ratio = apply_ratio_to_selection(rect, Some(16.0 / 9.0), 400, 300);
        assert_eq!(ratio.width, 200);
        assert!((ratio.height as f32 - 112.5).abs() <= 1.0);
    }

    #[test]
    fn screen_image_mapping_roundtrips() {
        let image_rect =
            egui::Rect::from_min_size(egui::pos2(20.0, 30.0), egui::vec2(400.0, 300.0));
        let (x, y) = screen_to_image(image_rect, 800, 600, egui::pos2(220.0, 180.0));
        assert!((x - 400.0).abs() < 0.01 && (y - 300.0).abs() < 0.01);
        let rect = screen_rect_to_crop(
            image_rect,
            800,
            600,
            egui::Rect::from_min_size(egui::pos2(120.0, 130.0), egui::vec2(200.0, 150.0)),
        );
        assert_eq!(
            rect,
            CropRect {
                width: 400,
                height: 300,
                x: 200,
                y: 200
            }
        );
        // 屏幕坐标越界夹到图像内。
        let (x, y) = screen_to_image(image_rect, 800, 600, egui::pos2(-100.0, 999.0));
        assert!((x - 0.0).abs() < 0.01 && (y - 600.0).abs() < 0.01);
    }

    #[test]
    fn apply_text_to_selection_clamps_and_normalizes() {
        let ctx = test_context();
        inject_preview(&ctx, 400, 300);
        let mut state = load_state(&ctx);
        assert_eq!(
            apply_text_to_selection(&mut state, "1000:500:10:20").as_deref(),
            Some("390:280:10:20")
        );
        assert_eq!(
            state.selection,
            Some(CropRect {
                width: 390,
                height: 280,
                x: 10,
                y: 20
            })
        );
        assert_eq!(apply_text_to_selection(&mut state, "bad"), None);
        assert_eq!(
            state.selection,
            Some(CropRect {
                width: 390,
                height: 280,
                x: 10,
                y: 20
            })
        );
    }

    #[test]
    fn submit_crop_text_normalizes_or_reports_format_error() {
        let ctx = test_context();
        let mut preset = PresetV6::default();
        inject_preview(&ctx, 400, 300);
        let mut state = load_state(&ctx);
        preset.video_resolution_crop_params = "1000:500:10:20".to_owned();
        submit_crop_text(&mut state, &mut preset);
        assert_eq!(preset.video_resolution_crop_params, "390:280:10:20");
        assert_eq!(
            state.selection,
            Some(CropRect {
                width: 390,
                height: 280,
                x: 10,
                y: 20
            })
        );
        assert!(state.error.is_none());

        preset.video_resolution_crop_params = "bad".to_owned();
        submit_crop_text(&mut state, &mut preset);
        assert_eq!(preset.video_resolution_crop_params, "bad");
        assert_eq!(state.error.as_deref(), Some("格式应为 宽:高:左上X:左上Y"));
    }

    #[test]
    fn ratio_and_center_controls_update_selection() {
        let ctx = test_context();
        let mut preset = PresetV6::default();
        inject_preview(&ctx, 400, 300);
        let mut state = load_state(&ctx);
        preset.video_resolution_crop_params = "200:100:0:0".to_owned();
        assert_eq!(
            apply_text_to_selection(&mut state, &preset.video_resolution_crop_params).as_deref(),
            Some("200:100:0:0")
        );

        state.ratio_text = "16:9".to_owned();
        apply_ratio_text(&mut state, &mut preset);
        let selected = parse_crop_params(&preset.video_resolution_crop_params).expect("应写回文本");
        assert_eq!(selected.width, 200);
        assert!((selected.width as f32 / selected.height as f32 - 16.0 / 9.0).abs() < 0.02);

        state.center = true;
        apply_center(&mut state, &mut preset);
        let centered = parse_crop_params(&preset.video_resolution_crop_params).expect("应写回文本");
        assert_eq!(centered.x, (400 - centered.width) / 2);
        assert_eq!(centered.y, (300 - centered.height) / 2);

        state.ratio_text = "abc".to_owned();
        apply_ratio_text(&mut state, &mut preset);
        assert!(state.ratio_error);
        assert_eq!(state.ratio, Some(16.0 / 9.0));
    }

    #[test]
    fn preview_ffmpeg_prefers_session_then_env_then_path() {
        let session = Path::new("/session/ffmpeg");
        let env = OsStr::new("/env/ffmpeg");
        // Primary 功能解析路径优先。
        assert_eq!(
            resolve_preview_ffmpeg(Some(session), Some(env)),
            PathBuf::from("/session/ffmpeg")
        );
        // 无会话结果时才使用兼容环境变量。
        assert_eq!(
            resolve_preview_ffmpeg(None, Some(env)),
            PathBuf::from("/env/ffmpeg")
        );
        // 两者都没有 → PATH 命令名。
        assert_eq!(resolve_preview_ffmpeg(None, None), PathBuf::from("ffmpeg"));
        // 空环境变量/空会话路径都按“无值”处理。
        assert_eq!(
            resolve_preview_ffmpeg(None, Some(OsStr::new(""))),
            PathBuf::from("ffmpeg")
        );
        assert_eq!(
            resolve_preview_ffmpeg(Some(Path::new("")), Some(env)),
            PathBuf::from("/env/ffmpeg")
        );
    }

    #[test]
    fn layout_matches_3fui_operation_bar_order_and_widths() {
        // Designer 面板_操作栏(Dock=Left)：MB_打开 70 → MB_完成 70 → MTB_裁剪参数 168 →
        // MCB_预览时间戳 150 → MCB_裁剪比例 100 → MCK_居中裁剪框；下方为预览区。
        use super::super::{FilterDialogKind, tests_support};
        let mut preset = PresetV6::default();
        preset.video_resolution_crop_params = "1280:720:0:0".to_owned();
        let trace = tests_support::trace(FilterDialogKind::Crop, &mut preset, 772.0);
        let summary = tests_support::summary(&trace);
        assert_eq!(
            summary,
            vec![
                ("button", "打开".to_owned(), Some(70)),
                ("button", "完成".to_owned(), Some(70)),
                ("text", "裁剪参数".to_owned(), Some(168)),
                ("combo", "预览时间戳".to_owned(), Some(150)),
                ("combo", "裁剪比例".to_owned(), Some(100)),
                ("check", "居中".to_owned(), None),
                ("preview", "画面区域预览".to_owned(), None),
            ]
        );
    }

    #[test]
    fn mouse_drag_creates_selection_and_writes_crop_text() {
        let ctx = test_context();
        let mut preset = PresetV6::default();
        inject_preview(&ctx, 400, 300);
        render_frame(&ctx, &mut preset, raw_input(772.0));
        let image_rect = load_state(&ctx).preview_rect;
        assert!(image_rect.width() > 100.0, "预览图应已布局：{image_rect:?}");

        let start =
            image_rect.min + egui::vec2(image_rect.width() * 0.25, image_rect.height() * 0.25);
        let end =
            image_rect.min + egui::vec2(image_rect.width() * 0.75, image_rect.height() * 0.75);
        let mut input = raw_input(772.0);
        input.time = Some(1.0);
        input.events = vec![
            egui::Event::PointerMoved(start),
            pointer_button(start, true),
        ];
        render_frame(&ctx, &mut preset, input);
        let mut input = raw_input(772.0);
        input.time = Some(1.1);
        input.events = vec![egui::Event::PointerMoved(end)];
        render_frame(&ctx, &mut preset, input);
        let mut input = raw_input(772.0);
        input.time = Some(1.2);
        input.events = vec![pointer_button(end, false)];
        render_frame(&ctx, &mut preset, input);

        let expected =
            screen_rect_to_crop(image_rect, 400, 300, egui::Rect::from_two_pos(start, end));
        assert_eq!(
            parse_crop_params(&preset.video_resolution_crop_params),
            Some(expected),
            "preset={}",
            preset.video_resolution_crop_params
        );
        assert_eq!(load_state(&ctx).selection, Some(expected));
    }

    #[test]
    fn keyboard_arrows_nudge_selection() {
        let ctx = test_context();
        let mut preset = PresetV6::default();
        preset.video_resolution_crop_params = "100:50:20:30".to_owned();
        inject_preview(&ctx, 400, 300);
        let mut state = load_state(&ctx);
        state.apply_text_pending = true;
        save_state(&ctx, state);
        render_frame(&ctx, &mut preset, raw_input(772.0));
        let preview_id = load_state(&ctx).preview_id.expect("预览控件 id");
        ctx.memory_mut(|memory| memory.request_focus(preview_id));

        let event = egui::Event::Key {
            key: egui::Key::ArrowRight,
            physical_key: Some(egui::Key::ArrowRight),
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let mut input = raw_input(772.0);
        input.time = Some(2.0);
        input.events = vec![event];
        render_frame(&ctx, &mut preset, input);
        assert_eq!(
            parse_crop_params(&preset.video_resolution_crop_params),
            Some(CropRect {
                width: 100,
                height: 50,
                x: 21,
                y: 30
            })
        );
    }

    #[test]
    fn dropped_png_loads_preview_in_background() {
        use std::sync::Arc as StdArc;

        #[derive(Debug)]
        struct DroppedPath(PathBuf);

        impl egui::DroppedFile for DroppedPath {
            fn path(&self) -> &Path {
                &self.0
            }

            fn bytes(&self) -> Result<Vec<u8>, String> {
                std::fs::read(&self.0).map_err(|error| error.to_string())
            }
        }

        let dir =
            std::env::temp_dir().join(format!("ffmpegfreeui-rs-crop-drop-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建临时目录失败");
        let image_path = dir.join("预览.png");
        image::RgbaImage::from_pixel(64, 48, image::Rgba([10, 20, 30, 255]))
            .save(&image_path)
            .expect("写入测试图片失败");

        let ctx = test_context();
        let mut preset = PresetV6::default();
        let mut input = raw_input(772.0);
        input
            .dropped_files
            .push(StdArc::new(DroppedPath(image_path.clone())));
        render_frame(&ctx, &mut preset, input);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let state = load_state(&ctx);
            if state.image.is_some() || state.error.is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "拖放图片预览超时");
            std::thread::sleep(Duration::from_millis(10));
            render_frame(&ctx, &mut preset, raw_input(772.0));
        }
        let state = load_state(&ctx);
        assert!(state.error.is_none(), "拖放加载失败：{:?}", state.error);
        let image = state.image.as_ref().expect("应加载预览图");
        assert_eq!((image.width, image.height), (64, 48));
        assert!(!image.via_ffmpeg);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// 浏览器端裁剪预览经 `ProbeBackend::clip_preview` 异步加载；时间戳与桌面
    /// 一致（空→10 秒、固定选项、自定义），加载中/失败/过期结果丢弃，缓存复用与释放。
    #[test]
    fn crop_dialog_uses_remote_clip_on_wasm() {
        use ffmpegfreeui_rs_core::probe::MediaInfo;
        use std::collections::VecDeque;
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::{Arc as StdArc, Mutex};

        use crate::remote::probe::ProbeBackend;

        type ReadyQueue = VecDeque<(u64, Result<Vec<u8>, String>)>;

        #[derive(Default)]
        struct FakeProbe {
            next: AtomicU64,
            requests: Mutex<Vec<(u64, String, String)>>,
            ready: Mutex<ReadyQueue>,
            cancelled: Mutex<Vec<u64>>,
        }

        impl FakeProbe {
            fn requests(&self) -> Vec<(u64, String, String)> {
                self.requests
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
            }

            fn complete(&self, request_id: u64, result: Result<Vec<u8>, String>) {
                self.ready
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push_back((request_id, result));
            }

            fn cancelled(&self) -> Vec<u64> {
                self.cancelled
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
            }
        }

        impl ProbeBackend for FakeProbe {
            fn probe(&self, _path: String) -> u64 {
                0
            }

            fn poll(&self, _request_id: u64) -> Option<Result<MediaInfo, String>> {
                None
            }

            fn clip_preview(&self, input: String, timestamp: String) -> u64 {
                let id = self.next.fetch_add(1, Ordering::SeqCst) + 1;
                self.requests
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push((id, input, timestamp));
                id
            }

            fn poll_clip_preview(&self, request_id: u64) -> Option<Result<Vec<u8>, String>> {
                let mut ready = self
                    .ready
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                let index = ready.iter().position(|(id, _)| *id == request_id)?;
                ready.remove(index).map(|(_, result)| result)
            }

            fn cancel_clip_preview(&self, request_id: u64) {
                self.cancelled
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push(request_id);
            }
        }

        fn png(width: u32, height: u32) -> Vec<u8> {
            let image = image::RgbaImage::from_pixel(width, height, image::Rgba([10, 20, 30, 255]));
            let mut bytes = Vec::new();
            image::DynamicImage::ImageRgba8(image)
                .write_to(
                    &mut std::io::Cursor::new(&mut bytes),
                    image::ImageFormat::Png,
                )
                .expect("PNG 编码");
            bytes
        }

        let ctx = test_context();
        let fake = StdArc::new(FakeProbe::default());
        let backend: StdArc<dyn ProbeBackend> = fake.clone();

        // 空时间戳 → 桌面语义 10 秒；媒体根路径原样交给远端。
        start_remote_preview(
            &ctx,
            PathBuf::from("/media/in/片段 01.mp4"),
            "",
            StdArc::clone(&backend),
        );
        let requests = fake.requests();
        assert_eq!(requests.len(), 1, "首次打开只发起一次 clip-preview 请求");
        assert_eq!(requests[0].1, "/media/in/片段 01.mp4");
        assert_eq!(requests[0].2, "10", "空/默认时间戳映射为 10 秒");
        let request_id = requests[0].0;
        let loading = preview_snapshot(&ctx);
        assert!(loading.loading, "等待服务端 PNG 时应显示加载态");
        assert!(!loading.has_image);

        // Pending → Ready：解码 PNG 并显示原图尺寸。
        fake.complete(request_id, Ok(png(4, 3)));
        poll_remote_preview(&ctx);
        let ready = preview_snapshot(&ctx);
        assert!(!ready.loading);
        assert!(ready.has_image, "应显示服务端返回的 PNG");
        assert_eq!((ready.width, ready.height), (4, 3));
        assert!(ready.error.is_none(), "{:?}", ready.error);
        assert!(
            ready
                .source
                .as_deref()
                .is_some_and(|source| source.contains("/media/in/片段 01.mp4")),
            "{:?}",
            ready.source
        );

        // 相同 (输入, 时间戳) 命中缓存：不再发请求，直接复用预览。
        start_remote_preview(
            &ctx,
            PathBuf::from("/media/in/片段 01.mp4"),
            "",
            StdArc::clone(&backend),
        );
        assert_eq!(fake.requests().len(), 1, "相同缓存键不得重复请求");
        assert!(preview_snapshot(&ctx).has_image);

        // 固定选项（第一帧 → 0）是新缓存键 → 新请求；失败显示中文错误。
        start_remote_preview(
            &ctx,
            PathBuf::from("/media/in/片段 01.mp4"),
            "第一帧",
            StdArc::clone(&backend),
        );
        let requests = fake.requests();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[1].2, "0");
        fake.complete(
            requests[1].0,
            Err("HTTP 503 service_unavailable: 无法启动 ffmpeg".to_owned()),
        );
        poll_remote_preview(&ctx);
        let failed = preview_snapshot(&ctx);
        assert!(!failed.loading);
        assert!(
            failed
                .error
                .as_deref()
                .is_some_and(|error| error.contains("无法启动 ffmpeg")),
            "{:?}",
            failed.error
        );

        // 过期结果丢弃：旧请求尚未完成时切换到新时间戳，旧结果到达也不会覆盖当前请求。
        start_remote_preview(
            &ctx,
            PathBuf::from("/media/in/片段 01.mp4"),
            "1 分钟",
            StdArc::clone(&backend),
        );
        let old_id = fake.requests()[2].0;
        start_remote_preview(
            &ctx,
            PathBuf::from("/media/in/片段 01.mp4"),
            "2 分钟",
            StdArc::clone(&backend),
        );
        let current_id = fake.requests()[3].0;
        assert_eq!(fake.requests()[3].2, "120", "2 分钟 → 120 秒");
        assert!(
            fake.cancelled().contains(&old_id),
            "切换预览源/时间戳必须取消旧的在途请求：{:?}",
            fake.cancelled()
        );
        fake.complete(old_id, Ok(png(9, 9)));
        poll_remote_preview(&ctx);
        assert!(
            preview_snapshot(&ctx).loading,
            "旧请求的结果不得结束当前加载态"
        );
        fake.complete(current_id, Ok(png(5, 4)));
        poll_remote_preview(&ctx);
        let current = preview_snapshot(&ctx);
        assert_eq!((current.width, current.height), (5, 4));
        assert!(current.error.is_none());

        // 自定义时间戳原样 trim 传递。
        start_remote_preview(
            &ctx,
            PathBuf::from("/media/in/片段 01.mp4"),
            " 00:00:07.5 ",
            StdArc::clone(&backend),
        );
        assert_eq!(fake.requests()[4].2, "00:00:07.5");
        let custom_id = fake.requests()[4].0;

        // 弹窗关闭释放临时资源：取消在途请求并清空缓存；再次打开相同键会重新请求。
        release_remote_preview(&ctx);
        assert!(
            fake.cancelled().contains(&custom_id),
            "释放/关闭时必须取消在途请求：{:?}",
            fake.cancelled()
        );
        let released = preview_snapshot(&ctx);
        assert!(!released.loading, "关闭后不得保留在途加载态");
        assert!(released.error.is_none());
        // 取消后的迟到结果不得应用（缓存/加载态已清除，图像保持上一张 5x4）。
        fake.complete(custom_id, Ok(png(7, 7)));
        poll_remote_preview(&ctx);
        let after_cancel = preview_snapshot(&ctx);
        assert_eq!((after_cancel.width, after_cancel.height), (5, 4));
        assert!(!after_cancel.loading);
        let before = fake.requests().len();
        start_remote_preview(
            &ctx,
            PathBuf::from("/media/in/片段 01.mp4"),
            "2 分钟",
            backend,
        );
        assert_eq!(
            fake.requests().len(),
            before + 1,
            "释放后相同缓存键应重新请求"
        );

        // 完成按钮关闭弹窗（`show` 收到 close）同样取消在途请求。
        let closed_id = fake.requests().last().expect("新请求").0;
        let mut preset = PresetV6::default();
        let mut close = true;
        let preview_tmp = test_crop_tmp_dir();
        let mut output = ctx.run_ui(raw_input(772.0), |ui| {
            show(ui, &mut preset, &mut close, None, &preview_tmp);
        });
        output.textures_delta.clear();
        assert!(
            fake.cancelled().contains(&closed_id),
            "关闭裁剪弹窗必须取消在途预览请求：{:?}",
            fake.cancelled()
        );
    }

    #[test]
    fn real_ffmpeg_frame_extract_when_enabled() {
        let Ok(ffmpeg) = std::env::var("FFMPEGFREEUI_RS_TEST_REAL_FFMPEG") else {
            return;
        };
        let _guard = lock_temp_tests();
        let ffmpeg = PathBuf::from(ffmpeg);
        let dir =
            std::env::temp_dir().join(format!("ffmpegfreeui-rs-crop-real-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建临时目录失败");
        let video = dir.join("source.mp4");
        let status = std::process::Command::new(&ffmpeg)
            .args([
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc=size=320x240:rate=10",
                "-t",
                "0.3",
                "-pix_fmt",
                "yuv420p",
                "-y",
            ])
            .arg(&video)
            .status()
            .expect("启动 ffmpeg 失败");
        assert!(status.success(), "应生成测试视频");

        let crop_tmp = test_crop_tmp_dir();
        let before = temp_preview_files(&crop_tmp);
        let preview = load_preview(&video, Some("0"), &ffmpeg, &crop_tmp).expect("应截取一帧");
        assert_eq!((preview.width, preview.height), (320, 240));
        assert!(preview.via_ffmpeg);
        assert_eq!(
            temp_preview_files(&crop_tmp),
            before,
            "预览临时文件应在使用后删除"
        );

        let still = dir.join("still.png");
        image::RgbaImage::from_pixel(16, 12, image::Rgba([1, 2, 3, 255]))
            .save(&still)
            .expect("写入图片失败");
        let direct = load_preview(&still, Some("10"), &ffmpeg, &crop_tmp).expect("应直接加载图片");
        assert_eq!((direct.width, direct.height), (16, 12));
        assert!(!direct.via_ffmpeg);
        assert_eq!(
            temp_preview_files(&crop_tmp),
            before,
            "图片预览不应产生临时文件"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn frame_extract_arguments_match_3fui_order() {
        let command = frame_extract_command(
            Path::new("/usr/bin/ffmpeg"),
            Path::new("/videos/in.mp4"),
            Some("60"),
            Path::new("/tmp/preview.png"),
        );
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            args,
            [
                "-nostdin",
                "-hide_banner",
                "-loglevel",
                "error",
                "-ss",
                "60",
                "-i",
                "/videos/in.mp4",
                "-frames:v",
                "1",
                "-q:v",
                "1",
                "/tmp/preview.png",
                "-y",
            ]
        );
        // 图片不带时间戳参数。
        let command = frame_extract_command(
            Path::new("ffmpeg"),
            Path::new("poster.png"),
            None,
            Path::new("out.png"),
        );
        let args: Vec<String> = command
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect();
        assert!(!args.iter().any(|arg| arg == "-ss"), "{args:?}");
    }

    #[test]
    fn preview_temp_file_is_removed_on_drop() {
        let _guard = lock_temp_tests();
        let temp = PreviewTempFile::new(&test_crop_tmp_dir()).expect("创建预览临时文件");
        let path = temp.path().to_path_buf();
        std::fs::write(&path, b"temp").expect("写入临时文件失败");
        assert!(path.is_file());
        drop(temp);
        assert!(!path.exists(), "临时预览文件应在守卫释放后删除");
    }

    /// 便携版：预览临时文件只写在调用方给的目录（生产为 `<data>/tmp/crop-preview`）。
    #[test]
    fn preview_temp_file_lives_in_given_directory() {
        let dir = test_crop_tmp_dir().join("crop-preview-given");
        let temp = PreviewTempFile::new(&dir).expect("创建预览临时文件");
        assert!(
            temp.path().starts_with(&dir),
            "预览临时文件应在给定目录下：{}",
            temp.path().display()
        );
        drop(temp);
    }

    #[test]
    fn image_extension_detection_and_timestamp_policy() {
        assert!(is_image_path(Path::new("A.PNG")));
        assert!(is_image_path(Path::new("photo.jpeg")));
        assert!(!is_image_path(Path::new("clip.mp4")));
        assert!(!is_image_path(Path::new("noext")));
    }

    #[cfg(unix)]
    #[test]
    fn preview_uses_session_ffmpeg_for_video_source() {
        use std::os::unix::fs::PermissionsExt;

        #[derive(Debug)]
        struct DroppedPath(PathBuf);

        impl egui::DroppedFile for DroppedPath {
            fn path(&self) -> &Path {
                &self.0
            }

            fn bytes(&self) -> Result<Vec<u8>, String> {
                std::fs::read(&self.0).map_err(|error| error.to_string())
            }
        }

        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-crop-session-ffmpeg-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建临时目录失败");
        let source_png = dir.join("fake-frame.png");
        image::RgbaImage::from_pixel(40, 30, image::Rgba([9, 8, 7, 255]))
            .save(&source_png)
            .expect("写入测试帧失败");
        let fake_ffmpeg = dir.join("fake-ffmpeg.sh");
        // 模拟 ffmpeg：把预生成的 PNG 复制到“倒数第二个参数”（输出路径，随后是 -y）。
        std::fs::write(
            &fake_ffmpeg,
            format!(
                "#!/bin/sh\nset -e\nprev=\"\"\nlast=\"\"\nfor arg in \"$@\"; do\n  prev=\"$last\"\n  last=\"$arg\"\ndone\ncp '{}' \"$prev\"\n",
                source_png.display()
            ),
        )
        .expect("写入 fake ffmpeg 失败");
        let mut permissions = std::fs::metadata(&fake_ffmpeg)
            .expect("脚本元数据")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&fake_ffmpeg, permissions).expect("设置可执行位失败");
        let video = dir.join("clip.mp4");
        std::fs::write(&video, b"not-a-real-video").expect("写入测试视频失败");

        let ctx = test_context();
        let mut preset = PresetV6::default();
        let mut input = raw_input(772.0);
        input
            .dropped_files
            .push(std::sync::Arc::new(DroppedPath(video.clone())));
        render_frame_with_ffmpeg(&ctx, &mut preset, input, Some(&fake_ffmpeg));

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let state = load_state(&ctx);
            if state.image.is_some() || state.error.is_some() {
                break;
            }
            assert!(Instant::now() < deadline, "会话 ffmpeg 预览超时");
            std::thread::sleep(Duration::from_millis(10));
            render_frame_with_ffmpeg(&ctx, &mut preset, raw_input(772.0), Some(&fake_ffmpeg));
        }
        let state = load_state(&ctx);
        assert!(state.error.is_none(), "预览失败：{:?}", state.error);
        let image = state.image.as_ref().expect("应加载预览图");
        assert_eq!((image.width, image.height), (40, 30));
        assert!(image.via_ffmpeg, "应走会话 ffmpeg 截帧路径");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn patterned_rgba(width: u32, height: u32) -> image::RgbaImage {
        image::RgbaImage::from_fn(width, height, |x, y| {
            image::Rgba([
                ((x * 7 + y * 3) % 256) as u8,
                ((y * 5 + x) % 256) as u8,
                ((x * 13 + y * 11) % 256) as u8,
                255,
            ])
        })
    }

    #[test]
    fn crop_preview_build_uses_cubic_intermediate_and_keeps_small_images() {
        // >2048 的合成图：2048 中间图使用 CatmullRom（与参考一致，区别于 Triangle）。
        let source = patterned_rgba(2200, 1100);
        let preview = build_preview(image::DynamicImage::ImageRgba8(source.clone()), false);
        assert_eq!((preview.width, preview.height), (2200, 1100));
        assert_eq!((preview.pixels_width, preview.pixels_height), (2048, 1024));
        let catmull =
            image::imageops::resize(&source, 2048, 1024, image::imageops::FilterType::CatmullRom);
        let triangle =
            image::imageops::resize(&source, 2048, 1024, image::imageops::FilterType::Triangle);
        assert_eq!(preview.rgba, catmull.into_raw());
        assert_ne!(preview.rgba, triangle.into_raw());

        // 原图 <=2048：中间图保持原图，不重采样。
        let small = patterned_rgba(40, 30);
        let preview = build_preview(image::DynamicImage::ImageRgba8(small.clone()), false);
        assert_eq!((preview.width, preview.height), (40, 30));
        assert_eq!((preview.pixels_width, preview.pixels_height), (40, 30));
        assert_eq!(preview.rgba, small.into_raw());
    }

    #[test]
    fn crop_preview_resample_uses_cubic_from_intermediate() {
        let source = patterned_rgba(1024, 768);
        let preview = build_preview(image::DynamicImage::ImageRgba8(source), false);
        let (width, height, rgba) = resample_preview_rgba(&preview, [512, 384]);
        assert_eq!((width, height), (512, 384));
        let intermediate = image::RgbaImage::from_raw(
            preview.pixels_width,
            preview.pixels_height,
            preview.rgba.clone(),
        )
        .expect("中间图 RGBA");
        let catmull = image::imageops::resize(
            &intermediate,
            512,
            384,
            image::imageops::FilterType::CatmullRom,
        );
        let triangle = image::imageops::resize(
            &intermediate,
            512,
            384,
            image::imageops::FilterType::Triangle,
        );
        assert_eq!(rgba, catmull.into_raw());
        assert_ne!(rgba, triangle.into_raw());

        // 目标等于/大于中间图时不放大，直接返回中间图像素。
        let (width, height, rgba) = resample_preview_rgba(&preview, [2048, 1536]);
        assert_eq!((width, height), (1024, 768));
        assert_eq!(rgba, preview.rgba);
    }

    #[test]
    fn crop_preview_resamples_on_target_size_change_and_debounces() {
        let ctx = test_context();
        let mut state = CropState::default();
        let preview = build_preview(
            image::DynamicImage::ImageRgba8(patterned_rgba(1024, 768)),
            false,
        );

        // 目标尺寸按 32px 向上取整后缓存。
        let first = ensure_texture(&ctx, &mut state, &preview, [500, 375]);
        let cached = state.texture.as_ref().expect("应缓存预览纹理");
        assert_eq!(cached.generation, preview.generation);
        assert_eq!(cached.target, [512, 384]);
        assert_eq!(first.size_vec2(), egui::vec2(512.0, 384.0));

        // 小幅变化（±25% 迟滞内）不重采样：沿用旧纹理，GPU LINEAR 过渡缩放。
        let second = ensure_texture(&ctx, &mut state, &preview, [560, 420]);
        let cached = state.texture.as_ref().expect("应复用缓存");
        assert_eq!(cached.target, [512, 384]);
        assert_eq!(second.id(), first.id());

        // 超过 +25%：重采样到新目标。
        let third = ensure_texture(&ctx, &mut state, &preview, [704, 528]);
        let cached = state.texture.as_ref().expect("应重采样");
        assert_eq!(cached.target, [704, 544]);
        assert_ne!(third.id(), first.id());
        assert_eq!(third.size_vec2(), egui::vec2(704.0, 544.0));

        // 小于 -25%：同样重采样。
        let fourth = ensure_texture(&ctx, &mut state, &preview, [400, 300]);
        let cached = state.texture.as_ref().expect("应重采样");
        assert_eq!(cached.target, [416, 320]);
        assert_ne!(fourth.id(), third.id());

        // 目标超过中间图时不 CPU 放大：封顶到中间图尺寸。
        let fifth = ensure_texture(&ctx, &mut state, &preview, [2048, 1536]);
        let cached = state.texture.as_ref().expect("应封顶");
        assert_eq!(cached.target, [1024, 768]);
        assert_ne!(fifth.id(), fourth.id());

        // 新预览（generation 变化）即使目标相同也重新上传纹理。
        let next_preview = build_preview(
            image::DynamicImage::ImageRgba8(patterned_rgba(1024, 768)),
            false,
        );
        let sixth = ensure_texture(&ctx, &mut state, &next_preview, [512, 384]);
        let cached = state.texture.as_ref().expect("新图应重采样");
        assert_eq!(cached.generation, next_preview.generation);
        assert_eq!(cached.target, [512, 384]);
        assert_ne!(sixth.id(), fifth.id());
    }
}
