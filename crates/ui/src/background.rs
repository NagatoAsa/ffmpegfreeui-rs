//! 程序化背景：深色渐变 + 星空 + 远山剪影（生成一次、缓存为纹理）。
//!
//! 设计依据（`` §1）：
//! - 3FUI 使用付费背景图 + 毛玻璃；Rust v1 默认使用**程序化生成的背景**（免素材许可），
//!   并允许用户在设置中选择本机 PNG 图片作为背景（带不透明度）；
//! - 背景纹理只在启动/换图时生成一次，之后每帧只绘制一张缓存纹理（软件渲染下不卡顿）；
//! - 面板使用半透明底色（[`crate::theme::Theme::translucent_panel`] 等），让背景可见。

use std::path::{Path, PathBuf};

use eframe::egui;

use crate::image_scale::{downscale_cubic, fit_within};

/// 程序化背景纹理尺寸（16:9；显示时按 cover 裁切）。
const PROGRAMMATIC_SIZE: [usize; 2] = [768, 432];

/// 用户背景纹理长边上限（加载时用 CatmullRom 缩小到该上限；不放大）。
///
/// 当前 UI 尚未把用户背景设置接线（`load_user_image` 暂无调用点），
/// 后续接线时自动获得高质量缩小；不新增设置项。
const BACKGROUND_TEXTURE_MAX_SIDE: u32 = 2560;

/// 程序化背景纹理名。
const PROGRAMMATIC_TEXTURE_NAME: &str = "ffmpegfreeui-rs-background-programmatic";

/// 用户背景图纹理名。
const USER_TEXTURE_NAME: &str = "ffmpegfreeui-rs-background-user";

/// 背景状态：程序化背景 + 可选用户图片。
///
/// 由 `app::FfmpegFreeuiRsApp` 持有；`ensure_textures` 每帧幂等调用，
/// 只有第一次会真正生成纹理。
pub struct Background {
    programmatic: Option<egui::TextureHandle>,
    user: Option<egui::TextureHandle>,
    user_path: Option<PathBuf>,
    /// 用户背景图不透明度（0..=1；仅对用户图片生效）。
    pub opacity: f32,
    /// 背景压暗强度（0..=1；0 = 不压暗，1 = 很暗），保证前景文字可读。
    pub dim: f32,
    /// 最近一次加载用户图片的错误（UI 可提示）。
    last_error: Option<String>,
}

impl Default for Background {
    fn default() -> Self {
        Self::new()
    }
}

impl Background {
    /// 新建背景（纹理在首次 [`Self::ensure_textures`] 时生成）。
    #[must_use]
    pub fn new() -> Self {
        Self {
            programmatic: None,
            user: None,
            user_path: None,
            opacity: 0.55,
            dim: 0.35,
            last_error: None,
        }
    }

    /// 生成/补齐背景纹理（幂等；换图后调用 [`Self::reload`]）。
    pub fn ensure_textures(&mut self, ctx: &egui::Context) {
        if self.programmatic.is_none() {
            let image = generate_programmatic_image();
            self.programmatic = Some(ctx.load_texture(
                PROGRAMMATIC_TEXTURE_NAME,
                image,
                egui::TextureOptions::LINEAR,
            ));
        }
    }

    /// 是否已有程序化背景纹理。
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.programmatic.is_some()
    }

    /// 当前用户背景图路径（没有则为 `None`）。
    #[must_use]
    pub fn user_path(&self) -> Option<&Path> {
        self.user_path.as_deref()
    }

    /// 最近一次用户背景图加载错误。
    #[must_use]
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// 加载用户背景图（PNG；v1 依赖 `image` 的 png feature）。
    ///
    /// 失败时保留原背景并把错误写入 [`Self::last_error`]。
    pub fn load_user_image(
        &mut self,
        ctx: &egui::Context,
        path: impl Into<PathBuf>,
    ) -> Result<(), String> {
        let path = path.into();
        let image = load_image(&path)?;
        self.user = Some(ctx.load_texture(USER_TEXTURE_NAME, image, egui::TextureOptions::LINEAR));
        self.user_path = Some(path);
        self.last_error = None;
        Ok(())
    }

    /// 清除用户背景图，回到程序化背景。
    pub fn clear_user_image(&mut self) {
        self.user = None;
        self.user_path = None;
        self.last_error = None;
    }

    /// 设置用户背景图路径（`None` = 程序化背景）。
    pub fn set_opacity(&mut self, opacity: f32) {
        self.opacity = opacity.clamp(0.0, 1.0);
    }

    /// 设置背景压暗强度。
    pub fn set_dim(&mut self, dim: f32) {
        self.dim = dim.clamp(0.0, 1.0);
    }

    /// 把背景绘制到 `ui` 的整个可用区域（必须在面板之前调用）。
    ///
    /// 深色模式使用纯色背景（不绘制背景图）；浅色模式下绘制程序化/用户背景图，
    /// 压暗上限来自 token `image_dim`（浅色 40α），`dim` 为用户设置的比例。
    pub fn paint(&self, ui: &egui::Ui, theme: &crate::theme::Theme) {
        let rect = ui.max_rect();
        let painter = ui.painter();
        painter.rect_filled(rect, 0.0, theme.bg);

        if !self.draws_image_for(theme) {
            return;
        }

        if let Some(texture) = &self.programmatic {
            painter.image(
                texture.id(),
                rect,
                cover_uv(texture.size_vec2(), rect.size()),
                egui::Color32::WHITE,
            );
        }
        if let Some(texture) = &self.user {
            let alpha = (self.opacity.clamp(0.0, 1.0) * 255.0).round() as u8;
            painter.image(
                texture.id(),
                rect,
                cover_uv(texture.size_vec2(), rect.size()),
                egui::Color32::from_white_alpha(alpha),
            );
        }
        if self.dim > 0.0 {
            let max_alpha = f32::from(theme.image_dim.a());
            let alpha = (self.dim.clamp(0.0, 1.0) * max_alpha).round() as u8;
            painter.rect_filled(rect, 0.0, egui::Color32::from_black_alpha(alpha));
        }
    }

    /// 当前主题是否绘制背景图：深色模式为纯色，浅色模式保留背景图。
    #[must_use]
    pub fn draws_image_for(&self, theme: &crate::theme::Theme) -> bool {
        theme.is_light()
    }
}

/// 读取图片文件为 [`egui::ColorImage`]（失败信息为简体中文）。
fn load_image(path: &Path) -> Result<egui::ColorImage, String> {
    let dynamic =
        image::open(path).map_err(|err| format!("无法加载背景图 {}：{err}", path.display()))?;
    let rgba = dynamic.to_rgba8();
    let (width, height) = rgba.dimensions();
    if width == 0 || height == 0 {
        return Err(format!("背景图尺寸非法：{}", path.display()));
    }
    Ok(background_color_image(&rgba))
}

/// 背景图纯变换：长边超过 [`BACKGROUND_TEXTURE_MAX_SIDE`] 时用 CatmullRom 缩小，
/// 再按现有约定转成 `ColorImage`（不放大、不改变 alpha 处理）。
fn background_color_image(rgba: &image::RgbaImage) -> egui::ColorImage {
    let [width, height] = fit_within([rgba.width(), rgba.height()], BACKGROUND_TEXTURE_MAX_SIDE);
    let resized = downscale_cubic(rgba, [width, height]);
    let (width, height) = resized.dimensions();
    let pixels = resized
        .pixels()
        .map(|pixel| egui::Color32::from_rgba_unmultiplied(pixel[0], pixel[1], pixel[2], pixel[3]))
        .collect::<Vec<_>>();
    egui::ColorImage::new([width as usize, height as usize], pixels)
}

/// 计算 cover 裁切的 UV（保持图片宽高比，居中裁切）。
#[must_use]
pub fn cover_uv(texture_size: egui::Vec2, target_size: egui::Vec2) -> egui::Rect {
    let src_aspect = if texture_size.y > 0.0 {
        texture_size.x / texture_size.y
    } else {
        16.0 / 9.0
    };
    let dst_aspect = if target_size.y > 0.0 {
        target_size.x / target_size.y
    } else {
        16.0 / 9.0
    };
    if dst_aspect > src_aspect {
        // 目标更宽：裁切上下。
        let visible = (src_aspect / dst_aspect).clamp(0.0, 1.0);
        let y0 = (1.0 - visible) * 0.5;
        egui::Rect::from_min_max(egui::pos2(0.0, y0), egui::pos2(1.0, y0 + visible))
    } else {
        // 目标更高：裁切左右。
        let visible = (dst_aspect / src_aspect).clamp(0.0, 1.0);
        let x0 = (1.0 - visible) * 0.5;
        egui::Rect::from_min_max(egui::pos2(x0, 0.0), egui::pos2(x0 + visible, 1.0))
    }
}

// ---------------------------------------------------------------------------
// 程序化背景生成
// ---------------------------------------------------------------------------

/// 生成程序化背景图：深色渐变 + 星空 + 山影 + 谷底雾气 + 暗角。
///
/// 纯函数、确定性（无随机源依赖），结果可缓存为纹理。
#[must_use]
pub fn generate_programmatic_image() -> egui::ColorImage {
    let [width, height] = PROGRAMMATIC_SIZE;
    let mut pixels = vec![egui::Color32::BLACK; width * height];

    // 每列的远/中/近山脊高度（屏幕高度比例）。
    let mut far_ridge = vec![0.0f32; width];
    let mut mid_ridge = vec![0.0f32; width];
    let mut near_ridge = vec![0.0f32; width];
    let mut tree_ridge = vec![0.0f32; width];
    for (x, item) in far_ridge.iter_mut().enumerate() {
        let t = x as f32 / width as f32;
        *item = 0.560 - (fbm(t * 2.6, 11.0) - 0.5) * 0.085;
    }
    for (x, item) in mid_ridge.iter_mut().enumerate() {
        let t = x as f32 / width as f32;
        *item = 0.655 - (fbm(t * 3.4 + 3.0, 23.0) - 0.5) * 0.100;
    }
    for (x, item) in near_ridge.iter_mut().enumerate() {
        let t = x as f32 / width as f32;
        *item = 0.760 - (fbm(t * 2.2 + 7.0, 37.0) - 0.5) * 0.120;
    }
    for (x, item) in tree_ridge.iter_mut().enumerate() {
        let t = x as f32 / width as f32;
        // 高频噪声形成树冠锯齿。
        let jag = fbm(t * 48.0, 51.0);
        *item = 0.880 - jag * 0.115;
    }

    // 谷底辉光中心（地平线附近，偏左）。
    let glow_center = egui::vec2(width as f32 * 0.46, height as f32 * 0.615);
    let glow_radius = height as f32 * 0.42;

    for y in 0..height {
        let v = y as f32 / height as f32;
        for x in 0..width {
            let t = x as f32 / width as f32;
            let u = v;

            // 1. 天空渐变：深蓝黑 → 地平线微绿 → 地面深色。
            let mut color = if v < 0.58 {
                mix(
                    rgb(0x05, 0x08, 0x11),
                    rgb(0x0E, 0x18, 0x24),
                    (v / 0.58).powf(1.3),
                )
            } else if v < 0.78 {
                mix(
                    rgb(0x0E, 0x18, 0x24),
                    rgb(0x12, 0x1A, 0x12),
                    ((v - 0.58) / 0.20).powf(1.1),
                )
            } else {
                mix(
                    rgb(0x12, 0x1A, 0x12),
                    rgb(0x05, 0x08, 0x0A),
                    ((v - 0.78) / 0.22).powf(0.9),
                )
            };

            // 2. 谷底辉光（暖绿）。
            let dx = x as f32 - glow_center.x;
            let dy = y as f32 - glow_center.y;
            let distance = (dx * dx + dy * dy).sqrt();
            let glow = (1.0 - (distance / glow_radius).clamp(0.0, 1.0)).powf(2.0);
            color = add(
                color,
                scale(rgb(0x88, 0xA0, 0x50), glow * 0.95 * (1.0 - v * 0.30)),
            );

            // 3. 星空（仅上半部天空）。
            if v < 0.62 {
                let star = star_at(x, y, width, height);
                if star > 0.0 {
                    color = add(color, scale(rgb(0xD8, 0xE2, 0xF0), star));
                }
            }

            // 4. 山脊层次（越近越黑，覆盖下方）。
            let mut value = color;
            if v > far_ridge[x] {
                let depth = ((v - far_ridge[x]) / (1.0 - far_ridge[x])).clamp(0.0, 1.0);
                value = mix(value, rgb(0x13, 0x1C, 0x26), 0.55 + depth * 0.30);
            }
            if v > mid_ridge[x] {
                let depth = ((v - mid_ridge[x]) / (1.0 - mid_ridge[x])).clamp(0.0, 1.0);
                value = mix(value, rgb(0x0A, 0x11, 0x16), 0.72 + depth * 0.24);
            }
            if v > near_ridge[x] {
                let depth = ((v - near_ridge[x]) / (1.0 - near_ridge[x])).clamp(0.0, 1.0);
                value = mix(value, rgb(0x05, 0x09, 0x0B), 0.82 + depth * 0.18);
            }
            if v > tree_ridge[x] {
                // 树影：用列噪声做细微绿色明暗变化。
                let shade = 0.75 + fbm(t * 30.0, 63.0) * 0.25;
                value = mix(value, scale(rgb(0x03, 0x05, 0x06), shade), 0.94);
            }

            // 5. 暗角（中心亮、四周暗），保证面板区域不刺眼。
            let cx = t - 0.5;
            let cy = u - 0.52;
            let vignette = 1.0 - (cx * cx * 1.1 + cy * cy * 0.9).sqrt() * 0.75;
            value = scale(value, vignette.clamp(0.72, 1.0));
            // 整体提亮一点，让山影/雾气在半透明面板后仍可辨认。
            value = scale(value, 1.28);

            pixels[y * width + x] = value;
        }
    }

    // 6. 稀疏亮星 + 细十字星芒（画在渐变之后、山影之前的位置之上也无妨：
    //    这里直接叠加到最终像素，位置限定天空区域）。
    for index in 0..150u32 {
        let sx = (rand01(index, 1, 17) * width as f32) as usize;
        let sy = (rand01(index, 2, 29) * height as f32 * 0.55) as usize;
        let brightness = 0.25 + rand01(index, 3, 41).powi(3) * 0.75;
        let color = scale(rgb(0xE8, 0xEE, 0xF8), brightness);
        set_pixel_add(&mut pixels, width, height, sx, sy, color);
        if brightness > 0.85 {
            for (ox, oy) in [(-1i32, 0i32), (1, 0), (0, -1), (0, 1)] {
                let x = sx as i32 + ox;
                let y = sy as i32 + oy;
                if x >= 0 && y >= 0 && (x as usize) < width && (y as usize) < height {
                    set_pixel_add(
                        &mut pixels,
                        width,
                        height,
                        x as usize,
                        y as usize,
                        scale(color, 0.35),
                    );
                }
            }
        }
    }

    egui::ColorImage::new([width, height], pixels)
}

/// 星点函数：返回该像素的星光强度（0 = 无星）。
fn star_at(x: usize, y: usize, _width: usize, height: usize) -> f32 {
    // 用像素网格的稀疏哈希：约 0.04% 的像素是星星。
    let hash = hash_u32((x as u32).wrapping_mul(73_856_093) ^ (y as u32).wrapping_mul(19_349_663));
    if !hash.is_multiple_of(2400) {
        return 0.0;
    }
    let brightness = 0.25 + rand01(x as u32, y as u32, 7) * 0.75;
    // 地平线附近星星淡出。
    let fade = 1.0 - (y as f32 / (height as f32 * 0.62)).clamp(0.0, 1.0) * 0.7;
    brightness * fade
}

/// 确定性哈希。
fn hash_u32(mut value: u32) -> u32 {
    value ^= value >> 16;
    value = value.wrapping_mul(0x7FEB_352D);
    value ^= value >> 15;
    value = value.wrapping_mul(0x846C_A68B);
    value ^= value >> 16;
    value
}

/// 确定性 0..1 随机数。
fn rand01(a: u32, b: u32, seed: u32) -> f32 {
    let mixed = hash_u32(a ^ hash_u32(b ^ hash_u32(seed)));
    (mixed >> 8) as f32 / 16_777_215.0
}

/// 确定性分形噪声（0..1，正弦叠加近似 value noise）。
fn fbm(x: f32, seed: f32) -> f32 {
    let mut value = 0.0;
    let mut amplitude = 0.5;
    let mut frequency = 1.0;
    for octave in 0..4 {
        let phase = seed * (octave as f32 + 1.0) * 1.7;
        value += amplitude * ((x * frequency + phase).sin() * 0.5 + 0.5);
        amplitude *= 0.5;
        frequency *= 2.03;
    }
    value / 0.9375
}

#[inline]
fn rgb(r: u8, g: u8, b: u8) -> egui::Color32 {
    egui::Color32::from_rgb(r, g, b)
}

#[inline]
fn mix(a: egui::Color32, b: egui::Color32, t: f32) -> egui::Color32 {
    let t = t.clamp(0.0, 1.0);
    egui::Color32::from_rgb(
        lerp_u8(a.r(), b.r(), t),
        lerp_u8(a.g(), b.g(), t),
        lerp_u8(a.b(), b.b(), t),
    )
}

#[inline]
fn lerp_u8(a: u8, b: u8, t: f32) -> u8 {
    (f32::from(a) + (f32::from(b) - f32::from(a)) * t).round() as u8
}

#[inline]
fn scale(color: egui::Color32, factor: f32) -> egui::Color32 {
    let factor = factor.clamp(0.0, 1.0);
    egui::Color32::from_rgb(
        (f32::from(color.r()) * factor).round() as u8,
        (f32::from(color.g()) * factor).round() as u8,
        (f32::from(color.b()) * factor).round() as u8,
    )
}

#[inline]
fn add(a: egui::Color32, b: egui::Color32) -> egui::Color32 {
    egui::Color32::from_rgb(
        a.r().saturating_add(b.r()),
        a.g().saturating_add(b.g()),
        a.b().saturating_add(b.b()),
    )
}

fn set_pixel_add(
    pixels: &mut [egui::Color32],
    width: usize,
    height: usize,
    x: usize,
    y: usize,
    color: egui::Color32,
) {
    if x < width && y < height {
        let index = y * width + x;
        pixels[index] = add(pixels[index], color);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cover_uv_crops_the_short_axis() {
        // 纹理 16:9，目标更宽（21:9）→ 裁切上下。
        let uv = cover_uv(egui::vec2(768.0, 432.0), egui::vec2(2100.0, 900.0));
        assert!(uv.min.y > 0.0);
        assert!(uv.max.y < 1.0);
        assert_eq!(uv.min.x, 0.0);
        assert_eq!(uv.max.x, 1.0);

        // 目标更高（4:3）→ 裁切左右。
        let uv = cover_uv(egui::vec2(768.0, 432.0), egui::vec2(800.0, 600.0));
        assert!(uv.min.x > 0.0);
        assert!(uv.max.x < 1.0);
        assert_eq!(uv.min.y, 0.0);
        assert_eq!(uv.max.y, 1.0);
    }

    #[test]
    fn programmatic_image_has_expected_size_and_dark_sky() {
        let image = generate_programmatic_image();
        assert_eq!(image.size, PROGRAMMATIC_SIZE);
        assert_eq!(
            image.pixels.len(),
            PROGRAMMATIC_SIZE[0] * PROGRAMMATIC_SIZE[1]
        );
        // 顶部天空应该很暗，但不是纯黑（有渐变/星星）。
        let top = image.pixels[PROGRAMMATIC_SIZE[0] * 3 + 40];
        assert!(top.r() < 40 && top.g() < 40 && top.b() < 60);
        let sum = u32::from(top.r()) + u32::from(top.g()) + u32::from(top.b());
        assert!(sum > 0);
    }

    #[test]
    fn programmatic_image_is_deterministic() {
        let a = generate_programmatic_image();
        let b = generate_programmatic_image();
        assert_eq!(a.pixels, b.pixels);
    }

    #[test]
    fn dark_theme_uses_solid_background_without_image() {
        // 深色模式：背景为纯色，不绘制背景图；浅色模式保留背景图。
        let background = Background::new();
        let dark = crate::theme::Theme::dark();
        let light = crate::theme::Theme::light();
        assert!(!dark.is_light());
        assert!(light.is_light());
        assert!(!background.draws_image_for(&dark));
        assert!(background.draws_image_for(&light));
    }

    #[test]
    fn fbm_is_bounded_and_deterministic() {
        for index in 0..100 {
            let x = index as f32 * 0.37;
            let value = fbm(x, 11.0);
            assert!((0.0..=1.0).contains(&value), "fbm 越界：{value}");
            assert!((value - fbm(x, 11.0)).abs() < f32::EPSILON);
        }
    }

    #[test]
    fn background_default_is_programmatic() {
        let background = Background::new();
        assert!(!background.is_ready());
        assert!(background.user_path().is_none());
        assert!(!background.last_error().is_some());
        assert!((0.0..=1.0).contains(&background.opacity));
    }

    fn color_pixels(rgba: &image::RgbaImage) -> Vec<egui::Color32> {
        rgba.pixels()
            .map(|pixel| {
                egui::Color32::from_rgba_unmultiplied(pixel[0], pixel[1], pixel[2], pixel[3])
            })
            .collect()
    }

    #[test]
    fn background_preview_large_image_path_limited() {
        // 用户背景加载路径：长边 >2560 时在转 ColorImage 前用 CatmullRom 缩小到 2560。
        let source = image::RgbaImage::from_fn(3000, 1500, |x, y| {
            image::Rgba([
                ((x * 7 + y * 3) % 256) as u8,
                ((y * 5 + x) % 256) as u8,
                ((x * 13 + y * 11) % 256) as u8,
                255,
            ])
        });
        let image = background_color_image(&source);
        assert_eq!(image.size, [2560, 1280]);
        let reference =
            image::imageops::resize(&source, 2560, 1280, image::imageops::FilterType::CatmullRom);
        assert_eq!(image.pixels, color_pixels(&reference));
        let triangle =
            image::imageops::resize(&source, 2560, 1280, image::imageops::FilterType::Triangle);
        assert_ne!(image.pixels, color_pixels(&triangle));

        // 不超过上限的小图不重采样，颜色/alpha 转换保持现有行为。
        let small = image::RgbaImage::from_fn(64, 48, |x, y| {
            image::Rgba([x as u8, y as u8, 128, (x + y) as u8])
        });
        let image = background_color_image(&small);
        assert_eq!(image.size, [64, 48]);
        assert_eq!(image.pixels, color_pixels(&small));

        // 竖图同样按最长边 2560 等比缩小。
        let tall = image::RgbaImage::from_pixel(1000, 3000, image::Rgba([9, 8, 7, 255]));
        let image = background_color_image(&tall);
        assert_eq!(image.size, [853, 2560]);

        // load_image 走同一纯变换（小图临时文件验证接线）。
        let dir = std::env::temp_dir().join(format!(
            "ffmpegfreeui-rs-background-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("创建临时目录失败");
        let path = dir.join("background.png");
        small.save(&path).expect("写入背景测试图失败");
        let loaded = load_image(&path).expect("应加载背景图");
        assert_eq!(loaded.size, [64, 48]);
        assert_eq!(loaded.pixels, color_pixels(&small));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
