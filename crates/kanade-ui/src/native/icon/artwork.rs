//! Filter the settings artwork in linear light, preserving transparent edges.
use image::{ImageBuffer, Rgba, Rgba32FImage, RgbaImage, imageops::FilterType};

pub(super) fn linear_premultiplied(source: &RgbaImage) -> Rgba32FImage {
    ImageBuffer::from_fn(source.width(), source.height(), |x, y| {
        let pixel = source.get_pixel(x, y);
        let alpha = f32::from(pixel[3]) / 255.0;
        Rgba([
            linear(pixel[0]) * alpha,
            linear(pixel[1]) * alpha,
            linear(pixel[2]) * alpha,
            alpha,
        ])
    })
}

fn linear(value: u8) -> f32 {
    let value = f32::from(value) / 255.0;
    if value <= 0.04045 {
        value / 12.92
    } else {
        ((value + 0.055) / 1.055).powf(2.4)
    }
}

fn srgb(value: f32) -> u8 {
    let encoded = if value <= 0.003_130_8 {
        value * 12.92
    } else {
        1.055 * value.powf(1.0 / 2.4) - 0.055
    };
    (encoded * 255.0).round().clamp(0.0, 255.0) as u8
}

pub(super) fn resample(source: &Rgba32FImage, pixels: u32) -> RgbaImage {
    let filtered = image::imageops::resize(source, pixels, pixels, FilterType::Lanczos3);
    ImageBuffer::from_fn(pixels, pixels, |x, y| {
        let sample = filtered.get_pixel(x, y);
        // Lanczos can overshoot at an edge. Keep valid premultiplied bounds
        // before unpremultiplying, including fully transparent corners.
        let alpha = sample[3].clamp(0.0, 1.0);
        let alpha_byte = (alpha * 255.0).round() as u8;
        if alpha_byte == 0 {
            return Rgba([0, 0, 0, 0]);
        }
        Rgba([
            srgb(sample[0].clamp(0.0, alpha) / alpha),
            srgb(sample[1].clamp(0.0, alpha) / alpha),
            srgb(sample[2].clamp(0.0, alpha) / alpha),
            alpha_byte,
        ])
    })
}
