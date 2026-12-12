//! 截图支持：把 `egui::ColorImage` 保存为 PNG，并提供自动截图流程。
//!
//! eframe 的 `EFRAME_SCREENSHOT_TO` 只支持 glow 后端；本机是 wgpu + llvmpipe
//! 软件渲染，必须使用 `egui::Context::request_screenshot`（本地 GUI 截图验收流程）。
//!
//! 截图流程（`--screenshot` 自动化验收）：
//! 1. [`ScreenshotHarness`] 在前 `after_frames` 帧持续请求重绘（等待字体/纹理稳定）；
//! 2. 第 `after_frames` 帧调用 `ctx.request_screenshot`；
//! 3. 回调里保存 PNG 并发送 [`egui::ViewportCommand::Close`] 退出。

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use eframe::egui;

/// 自动截图流程状态机。
#[derive(Debug)]
pub struct ScreenshotHarness {
    path: Option<PathBuf>,
    /// 等待的帧数（保证字体/背景纹理/布局稳定）。
    after_frames: u32,
    /// 最短等待时间（让后台 ffmpeg 探测/系统采样完成，截图里显示真实数据）。
    min_delay: Duration,
    started: Instant,
    frames: u32,
    requested: bool,
}

impl ScreenshotHarness {
    /// 新建截图流程；`path` 为 `None` 时表示普通运行（不做任何事）。
    #[must_use]
    pub fn new(path: Option<PathBuf>) -> Self {
        Self {
            path,
            after_frames: 8,
            min_delay: Duration::from_millis(2500),
            started: Instant::now(),
            frames: 0,
            requested: false,
        }
    }

    /// 指定等待帧数（至少 1 帧）。
    #[must_use]
    pub fn with_after_frames(mut self, frames: u32) -> Self {
        self.after_frames = frames.max(1);
        self
    }

    /// 指定最短等待时间（默认 1.2s，保证后台探测/采样完成）。
    #[must_use]
    pub fn with_min_delay(mut self, delay: Duration) -> Self {
        self.min_delay = delay;
        self
    }

    /// 是否处于截图模式。
    #[must_use]
    pub fn is_active(&self) -> bool {
        self.path.is_some()
    }

    /// 是否已经请求过截图。
    #[must_use]
    pub fn requested(&self) -> bool {
        self.requested
    }

    /// 截图路径（仅显示/日志用）。
    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// 每帧调用一次：满足条件时请求截图（只请求一次）。
    ///
    /// 返回 `true` 表示本帧发起了截图请求（调用方可以继续 `request_repaint`，
    /// 截图回调本身会保存 PNG 并关闭窗口）。
    pub fn tick(&mut self, ctx: &egui::Context) -> bool {
        if self.requested {
            return false;
        }
        let Some(path) = self.path.as_ref() else {
            return false;
        };
        self.frames = self.frames.saturating_add(1);
        if self.frames < self.after_frames || self.started.elapsed() < self.min_delay {
            ctx.request_repaint();
            return false;
        }
        self.requested = true;
        request_screenshot(ctx, path.clone());
        true
    }
}

/// 立即请求一帧截图：保存为 PNG 后关闭窗口。
pub fn request_screenshot(ctx: &egui::Context, path: PathBuf) {
    let close_ctx = ctx.clone();
    ctx.request_screenshot(move |color_image: Arc<egui::ColorImage>| {
        match save_color_image(&path, &color_image) {
            Ok(()) => println!("[ffmpegfreeui-rs] 截图已保存：{}", path.display()),
            Err(err) => eprintln!("[ffmpegfreeui-rs][错误] 保存截图失败：{err}"),
        }
        close_ctx.send_viewport_cmd(egui::ViewportCommand::Close);
    });
}

/// 等 `frames` 帧后再截图（便捷函数，供外部工具调用；应用内建议用 [`ScreenshotHarness`]）。
///
/// 内部起一个轻量线程等待 `frames × 16ms` 后调用 [`request_screenshot`]。
/// 调用方仍应继续请求重绘，保证 UI 有帧可截。
pub fn screenshot_after_frames(ctx: &egui::Context, path: impl Into<PathBuf>, frames: u32) {
    let ctx = ctx.clone();
    let path = path.into();
    let delay = std::time::Duration::from_millis(u64::from(frames.max(1)) * 16);
    std::thread::spawn(move || {
        std::thread::sleep(delay);
        request_screenshot(&ctx, path);
    });
}

/// 把 egui 帧缓冲保存为 PNG（自动创建父目录）。
pub fn save_color_image(path: &Path, color_image: &egui::ColorImage) -> Result<(), String> {
    let width =
        u32::try_from(color_image.size[0]).map_err(|_| "截图宽度超出 u32 范围".to_string())?;
    let height =
        u32::try_from(color_image.size[1]).map_err(|_| "截图高度超出 u32 范围".to_string())?;

    let mut rgba = Vec::with_capacity(color_image.pixels.len() * 4);
    for pixel in &color_image.pixels {
        rgba.extend_from_slice(&[pixel.r(), pixel.g(), pixel.b(), pixel.a()]);
    }

    let buffer = image::RgbaImage::from_raw(width, height, rgba)
        .ok_or_else(|| "截图缓冲区尺寸与图像尺寸不匹配".to_string())?;

    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|err| format!("创建截图目录失败：{err}"))?;
        }
    }
    buffer
        .save(path)
        .map_err(|err| format!("写入 PNG 失败：{err}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn harness_without_path_is_inactive() {
        let mut harness = ScreenshotHarness::new(None);
        assert!(!harness.is_active());
        let ctx = egui::Context::default();
        assert!(!harness.tick(&ctx));
        assert!(!harness.requested());
    }

    #[test]
    fn harness_counts_down_frames() {
        let mut harness = ScreenshotHarness::new(Some(PathBuf::from("/tmp/test.png")));
        assert!(harness.is_active());
        assert_eq!(harness.path(), Some(Path::new("/tmp/test.png")));
        let ctx = egui::Context::default();
        // 只验证帧计数逻辑（不触发真正的截图回调，缺 GPU 环境也能跑）。
        harness.after_frames = 3;
        assert!(!harness.requested());
        harness.frames = 1;
        assert!(!harness.tick(&ctx));
        assert!(!harness.requested());
    }

    #[test]
    fn save_color_image_writes_png() {
        let dir =
            std::env::temp_dir().join(format!("ffmpegfreeui-rs-shot-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("shot.png");
        let image = egui::ColorImage::new([4, 3], vec![egui::Color32::from_rgb(1, 2, 3); 12]);
        save_color_image(&path, &image).expect("保存截图");
        let meta = std::fs::metadata(&path).expect("截图文件");
        assert!(meta.len() > 8, "PNG 至少应有签名+数据");
        std::fs::remove_dir_all(&dir).ok();
    }
}
