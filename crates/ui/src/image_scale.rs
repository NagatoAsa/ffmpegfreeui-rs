//! 图片缩小采样共享入口。
//!
//! 唯一共享实现：CPU 高质量（CatmullRom / 三次卷积）缩小、适配尺寸与显示像素换算；
//! 背景与静态预览共用本模块，不在页面内各写一套滤波选择。
//! 不引入新渲染管线/依赖，不做 CPU 放大，不提供最近邻放大检视。

use std::borrow::Cow;

use image::{RgbaImage, imageops::FilterType};

/// 仅当目标尺寸确实更小时调用 CatmullRom（三次卷积）预缩放；目标 >= 源返回源（不 CPU 放大）。
///
/// 目标单轴大于源时该轴夹到源尺寸，保证任何轴都不被 CPU 放大。
/// 返回图像不改变宽高比（调用方先算目标尺寸）。
pub(crate) fn downscale_cubic(src: &RgbaImage, target: [u32; 2]) -> Cow<'_, RgbaImage> {
    let source_width = src.width().max(1);
    let source_height = src.height().max(1);
    let width = target[0].clamp(1, source_width);
    let height = target[1].clamp(1, source_height);
    if width == source_width && height == source_height {
        return Cow::Borrowed(src);
    }
    Cow::Owned(image::imageops::resize(
        src,
        width,
        height,
        FilterType::CatmullRom,
    ))
}

/// 等比适配到最长边上限；返回目标尺寸（与 `crop::fit_pixel_size` 同语义）。
///
/// 源尺寸按至少 1 像素处理；`max_side` 按至少 1 处理；不放大（已在上限内原样返回）。
pub(crate) fn fit_within(size: [u32; 2], max_side: u32) -> [u32; 2] {
    let width = size[0].max(1);
    let height = size[1].max(1);
    let max_side = max_side.max(1);
    if width <= max_side && height <= max_side {
        return [width, height];
    }
    let scale = max_side as f32 / width.max(height) as f32;
    [
        ((width as f32 * scale).round() as u32).max(1),
        ((height as f32 * scale).round() as u32).max(1),
    ]
}

/// 由显示区（egui 点）、ppp、源图尺寸与目标上限计算“不超过源的物理目标像素”。
///
/// 保持源图宽高比，不 CPU 放大；去抖/取整（如按 32px 量化）由调用方决定。
/// `ppp` 非正/非有限按 1 处理；显示区为空时至少返回 1×1。
pub(crate) fn display_pixels(
    points: [f32; 2],
    ppp: f32,
    source: [u32; 2],
    max_side: u32,
) -> [u32; 2] {
    let source_width = source[0].max(1);
    let source_height = source[1].max(1);
    let ppp = if ppp.is_finite() && ppp > 0.0 {
        ppp
    } else {
        1.0
    };
    let physical_width = points[0].max(0.0) * ppp;
    let physical_height = points[1].max(0.0) * ppp;
    let scale = (physical_width / source_width as f32)
        .min(physical_height / source_height as f32)
        .min(1.0);
    if scale <= 0.0 {
        return [1, 1];
    }
    let width = ((source_width as f32 * scale).round() as u32).clamp(1, source_width);
    let height = ((source_height as f32 * scale).round() as u32).clamp(1, source_height);
    fit_within([width, height], max_side)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patterned(width: u32, height: u32) -> image::RgbaImage {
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
    fn downscale_cubic_dimensions_and_never_upscale() {
        let source = patterned(64, 48);

        // 目标更小：按目标尺寸做 CatmullRom（三次卷积），与参考一致且区别于 Triangle。
        let result = downscale_cubic(&source, [32, 24]);
        assert_eq!(result.dimensions(), (32, 24));
        let catmull =
            image::imageops::resize(&source, 32, 24, image::imageops::FilterType::CatmullRom);
        let triangle =
            image::imageops::resize(&source, 32, 24, image::imageops::FilterType::Triangle);
        assert_eq!(result.as_raw(), catmull.as_raw());
        assert_ne!(result.as_raw(), triangle.as_raw());

        // 目标等于或大于源：返回源本身，不 CPU 放大。
        let same = downscale_cubic(&source, [64, 48]);
        assert!(matches!(same, std::borrow::Cow::Borrowed(_)));
        assert_eq!(same.dimensions(), (64, 48));
        assert_eq!(same.as_raw(), source.as_raw());
        let larger = downscale_cubic(&source, [128, 96]);
        assert!(matches!(larger, std::borrow::Cow::Borrowed(_)));
        assert_eq!(larger.dimensions(), (64, 48));

        // 单轴超出源时也不放大：该轴夹到源尺寸，另一轴正常缩小。
        let mixed = downscale_cubic(&source, [128, 24]);
        assert_eq!(mixed.dimensions(), (64, 24));
        let mixed_reference =
            image::imageops::resize(&source, 64, 24, image::imageops::FilterType::CatmullRom);
        assert_eq!(mixed.as_raw(), mixed_reference.as_raw());

        // 零/非法目标至少保留 1 像素。
        let zero = downscale_cubic(&source, [0, 0]);
        assert_eq!(zero.dimensions(), (1, 1));
    }

    #[test]
    fn fit_within_preserves_aspect() {
        assert_eq!(fit_within([4096, 2048], 2048), [2048, 1024]);
        assert_eq!(fit_within([2048, 4096], 2048), [1024, 2048]);
        assert_eq!(fit_within([100, 50], 2048), [100, 50]);
        assert_eq!(fit_within([2048, 2048], 2048), [2048, 2048]);
        assert_eq!(fit_within([3000, 2000], 2048), [2048, 1365]);
        assert_eq!(fit_within([5000, 1], 2048), [2048, 1]);
        assert_eq!(fit_within([0, 0], 2048), [1, 1]);
        assert_eq!(fit_within([100, 50], 0), [1, 1]);
    }

    #[test]
    fn display_pixels_caps_to_source_and_max_side() {
        // 显示区 732×366 点、ppp=2 → 物理 1464×732，源足够大。
        assert_eq!(
            display_pixels([732.0, 366.0], 2.0, [2048, 1024], 2048),
            [1464, 732]
        );
        // 显示区大于源：不放大，返回源尺寸。
        assert_eq!(
            display_pixels([2000.0, 1000.0], 2.0, [1024, 512], 2048),
            [1024, 512]
        );
        // 物理目标超出 max_side：按 max_side 等比封顶。
        assert_eq!(
            display_pixels([2048.0, 1024.0], 2.0, [4000, 2000], 2048),
            [2048, 1024]
        );
        // 小显示区：按物理像素缩小。
        assert_eq!(
            display_pixels([10.0, 5.0], 2.0, [1000, 500], 2048),
            [20, 10]
        );
        // ppp 非法/非正时按 1 处理；零显示区至少 1 像素。
        assert_eq!(display_pixels([10.0, 5.0], 0.0, [1000, 500], 2048), [10, 5]);
        assert_eq!(display_pixels([0.0, 0.0], 2.0, [1000, 500], 2048), [1, 1]);
    }
}
