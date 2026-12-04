use std::{fs::File, io::BufRead, io::BufReader, io::Seek, path::Path};

use image::{DynamicImage, GrayImage, ImageDecoder, ImageFormat, ImageReader, Limits, RgbImage};

use crate::{HEIGHT, Result, WIDTH, dither::Algorithm, mono::MonoImage};

pub const MAX_DIMENSION: u32 = 16_384;
pub const MAX_PIXELS: u64 = 32_000_000;
pub const MAX_DECODE_BYTES: u64 = 256 * 1024 * 1024;
pub const BRIGHTNESS_RANGE: std::ops::RangeInclusive<f32> = -1.0..=1.0;
pub const CONTRAST_RANGE: std::ops::RangeInclusive<f32> = 0.0..=4.0;
pub const GAMMA_RANGE: std::ops::RangeInclusive<f32> = 0.1..=4.0;
pub const CROP_ZOOM_RANGE: std::ops::RangeInclusive<f64> = 1.0..=16.0;

/// Center coordinates are fractions of the oriented original, not its thumbnail.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Crop {
    pub center_x: f64,
    pub center_y: f64,
    pub zoom: f64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CropBounds {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

impl Default for Crop {
    fn default() -> Self {
        Self {
            center_x: 0.5,
            center_y: 0.5,
            zoom: 1.0,
        }
    }
}

impl Crop {
    pub fn constrained(self, width: u32, height: u32) -> Result<Self> {
        if width == 0
            || height == 0
            || !self.center_x.is_finite()
            || !self.center_y.is_finite()
            || !CROP_ZOOM_RANGE.contains(&self.zoom)
        {
            return Err(
                "crop needs nonempty dimensions, finite coordinates, and zoom in 1..=16".into(),
            );
        }
        let (crop_width, crop_height) = self.size(width, height);
        let half_x = f64::from(crop_width) / f64::from(width) / 2.0;
        let half_y = f64::from(crop_height) / f64::from(height) / 2.0;
        Ok(Self {
            center_x: self.center_x.clamp(half_x, 1.0 - half_x),
            center_y: self.center_y.clamp(half_y, 1.0 - half_y),
            ..self
        })
    }

    fn size(self, width: u32, height: u32) -> (u32, u32) {
        let (base_width, base_height) =
            if u64::from(width) * u64::from(HEIGHT) > u64::from(height) * u64::from(WIDTH) {
                (
                    (u64::from(height) * u64::from(WIDTH) / u64::from(HEIGHT)) as u32,
                    height,
                )
            } else {
                (
                    width,
                    ((u64::from(width) * u64::from(HEIGHT) / u64::from(WIDTH)) as u32).max(1),
                )
            };
        // Whole source pixels keep even a 1-pixel input nonempty at maximum zoom.
        (
            ((f64::from(base_width) / self.zoom) as u32).max(1),
            ((f64::from(base_height) / self.zoom) as u32).max(1),
        )
    }

    pub fn bounds(self, width: u32, height: u32) -> Result<CropBounds> {
        let crop = self.constrained(width, height)?;
        let (crop_width, crop_height) = crop.size(width, height);
        let origin = |center: f64, length: u32, size: u32| {
            if center >= 1.0 - f64::from(size) / f64::from(length) / 2.0 {
                length - size
            } else {
                (center * f64::from(length) - f64::from(size) / 2.0).floor() as u32
            }
        };
        Ok(CropBounds {
            x: origin(crop.center_x, width, crop_width),
            y: origin(crop.center_y, height, crop_height),
            width: crop_width,
            height: crop_height,
        })
    }

    /// Drag the image behind the fixed frame; deltas are fractions of frame size.
    pub fn pan(self, dx: f64, dy: f64, width: u32, height: u32) -> Result<Self> {
        if !dx.is_finite() || !dy.is_finite() {
            return Err("crop drag must be finite".into());
        }
        let crop = self.constrained(width, height)?;
        let bounds = crop.bounds(width, height)?;
        Self {
            center_x: crop.center_x - dx * f64::from(bounds.width) / f64::from(width),
            center_y: crop.center_y - dy * f64::from(bounds.height) / f64::from(height),
            ..crop
        }
        .constrained(width, height)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Framing {
    #[default]
    Fit,
    Crop,
}

impl std::fmt::Display for Framing {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(match self {
            Self::Fit => "fit",
            Self::Crop => "crop",
        })
    }
}

impl std::str::FromStr for Framing {
    type Err = &'static str;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value {
            "fit" => Ok(Self::Fit),
            "crop" => Ok(Self::Crop),
            _ => Err("framing must be fit or crop"),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Settings {
    pub framing: Framing,
    pub algorithm: Algorithm,
    pub threshold: u8,
    pub brightness: f32,
    pub contrast: f32,
    pub gamma: f32,
    pub invert: bool,
    pub serpentine: bool,
    pub sharpen: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            framing: Framing::Fit,
            algorithm: Algorithm::default(),
            threshold: 128,
            brightness: 0.0,
            contrast: 1.0,
            gamma: 1.0,
            invert: false,
            serpentine: false,
            sharpen: false,
        }
    }
}

impl Settings {
    pub fn validate(&self) -> Result<()> {
        for (name, value, range) in [
            ("brightness", self.brightness, BRIGHTNESS_RANGE),
            ("contrast", self.contrast, CONTRAST_RANGE),
            ("gamma", self.gamma, GAMMA_RANGE),
        ] {
            if !range.contains(&value) {
                return Err(format!(
                    "{name} must be finite and in {}..={}",
                    range.start(),
                    range.end()
                )
                .into());
            }
        }
        Ok(())
    }

    /// Optionally sharpen, then apply a fresh tone LUT without mutating cached grayscale.
    pub fn adjust(&self, gray: &GrayImage) -> Result<GrayImage> {
        self.validate()?;
        let sharpened;
        let gray = if self.sharpen {
            sharpened = sharpen(gray);
            &sharpened
        } else {
            gray
        };
        let lut = tone_lut(self.brightness, self.contrast, self.gamma);
        Ok(GrayImage::from_fn(gray.width(), gray.height(), |x, y| {
            image::Luma([lut[usize::from(gray.get_pixel(x, y)[0])]])
        }))
    }

    pub fn render(&self, gray: &GrayImage) -> Result<MonoImage> {
        let mut mono =
            self.algorithm
                .apply_scanned(&self.adjust(gray)?, self.threshold, self.serpentine);
        if self.invert {
            mono.invert();
        }
        Ok(mono)
    }
}

fn tone_lut(brightness: f32, contrast: f32, gamma: f32) -> [u8; 256] {
    std::array::from_fn(|value| {
        let normalized = value as f32 / 255.0;
        let adjusted = ((normalized - 0.5) * contrast + 0.5 + brightness).clamp(0.0, 1.0);
        (255.0 * adjusted.powf(1.0 / gamma)).round() as u8
    })
}

/// Recommend brightness, contrast, and gamma for the selected content in a
/// prepared frame. `content` excludes synthetic Fit margins; sharpening and
/// tone mapping match the normal Settings pipeline.
pub fn auto_tone(
    gray: &GrayImage,
    content: CropBounds,
    sharpen_enabled: bool,
    current: [f32; 3],
) -> Result<[f32; 3]> {
    let [brightness, contrast, gamma] = current;
    for (name, value, range) in [
        ("brightness", brightness, BRIGHTNESS_RANGE),
        ("contrast", contrast, CONTRAST_RANGE),
        ("gamma", gamma, GAMMA_RANGE),
    ] {
        if !range.contains(&value) {
            return Err(format!("invalid {name} for auto tone").into());
        }
    }
    let Some(right) = content.x.checked_add(content.width) else {
        return Err("auto tone content rectangle is outside the prepared frame".into());
    };
    let Some(bottom) = content.y.checked_add(content.height) else {
        return Err("auto tone content rectangle is outside the prepared frame".into());
    };
    if content.width == 0 || content.height == 0 || right > gray.width() || bottom > gray.height() {
        return Err("auto tone content rectangle is outside the prepared frame".into());
    }

    let sharpened;
    let gray = if sharpen_enabled {
        sharpened = sharpen(gray);
        &sharpened
    } else {
        gray
    };
    let mut histogram = [0_u64; 256];
    for y in content.y..bottom {
        for x in content.x..right {
            histogram[usize::from(gray.get_pixel(x, y)[0])] += 1;
        }
    }
    let pixels = u64::from(content.width) * u64::from(content.height);
    if pixels == 0 {
        return Ok(current);
    }

    // Avoid stretching sensor noise or tiny quantization steps into a false
    // tonal range. Preserve the existing slider positions on nearly flat art.
    let low = percentile(&histogram, pixels, 0.02);
    let high = percentile(&histogram, pixels, 0.98);
    if high.saturating_sub(low) <= 8 {
        return Ok(current);
    }

    let mut best = current;
    let mut best_score = score_tone(&histogram, pixels, current);
    for brightness_step in -6..=6 {
        let candidate_brightness = brightness_step as f32 * 0.05;
        for contrast_step in 0..=9 {
            let candidate_contrast = 0.65 + contrast_step as f32 * 0.1;
            for gamma_step in 0..=9 {
                let candidate = [
                    candidate_brightness,
                    candidate_contrast,
                    0.65 + gamma_step as f32 * 0.1,
                ];
                let score = score_tone(&histogram, pixels, candidate);
                if score > best_score {
                    best = candidate;
                    best_score = score;
                }
            }
        }
    }
    Ok(best)
}

fn percentile(histogram: &[u64; 256], pixels: u64, fraction: f64) -> u8 {
    let target = ((pixels - 1) as f64 * fraction) as u64;
    let mut count = 0;
    for (value, frequency) in histogram.iter().enumerate() {
        count += frequency;
        if count > target {
            return value as u8;
        }
    }
    255
}

fn score_tone(histogram: &[u64; 256], pixels: u64, tone: [f32; 3]) -> f64 {
    let lut = tone_lut(tone[0], tone[1], tone[2]);
    let mut remapped = [0_u64; 256];
    let mut newly_clipped = 0_u64;
    for (value, frequency) in histogram.iter().enumerate() {
        let mapped = lut[value];
        remapped[usize::from(mapped)] += frequency;
        if (mapped == 0 && value != 0) || (mapped == 255 && value != 255) {
            newly_clipped += frequency;
        }
    }
    let spread =
        f64::from(percentile(&remapped, pixels, 0.98) - percentile(&remapped, pixels, 0.02));
    let [brightness, contrast, gamma] = tone;
    let regularization = 9.0 * f64::from(brightness.abs())
        + 28.0 * f64::from((contrast - 1.0).abs())
        + 10.0 * f64::from(gamma.ln().abs());
    spread - 180.0 * newly_clipped as f64 / pixels as f64 - regularization
}

// Fixed mild unsharp mask at output resolution; clamp borders, never resample.
fn sharpen(gray: &GrayImage) -> GrayImage {
    GrayImage::from_fn(gray.width(), gray.height(), |x, y| {
        let mut blurred = 0.0;
        for (dy, wy) in [(-1_i64, 1.0), (0, 2.0), (1, 1.0)] {
            for (dx, wx) in [(-1_i64, 1.0), (0, 2.0), (1, 1.0)] {
                let nx = (i64::from(x) + dx).clamp(0, i64::from(gray.width()) - 1) as u32;
                let ny = (i64::from(y) + dy).clamp(0, i64::from(gray.height()) - 1) as u32;
                blurred += f32::from(gray.get_pixel(nx, ny)[0]) * wx * wy / 16.0;
            }
        }
        let value = f32::from(gray.get_pixel(x, y)[0]);
        image::Luma([(value + 0.5 * (value - blurred)).round().clamp(0.0, 255.0) as u8])
    })
}

/// The oriented, white-composited original; adjustments never mutate it.
pub struct Source {
    image: RgbImage,
}

impl Source {
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        Self::decode(BufReader::new(File::open(path)?))
    }

    pub fn decode(reader: impl BufRead + Seek) -> Result<Self> {
        let mut reader = ImageReader::new(reader).with_guessed_format()?;
        if !matches!(
            reader.format(),
            Some(ImageFormat::Png | ImageFormat::Jpeg | ImageFormat::Bmp | ImageFormat::WebP)
        ) {
            return Err("unsupported image; use PNG, JPEG, BMP, or WebP".into());
        }
        let mut limits = Limits::default();
        limits.max_image_width = Some(MAX_DIMENSION);
        limits.max_image_height = Some(MAX_DIMENSION);
        limits.max_alloc = Some(MAX_DECODE_BYTES);
        reader.limits(limits);
        let mut decoder = reader.into_decoder().map_err(decode_error)?;
        let (width, height) = decoder.dimensions();
        if width == 0 || height == 0 || u64::from(width) * u64::from(height) > MAX_PIXELS {
            return Err(format!("input must have 1–{MAX_PIXELS} pixels; resize it first").into());
        }
        if decoder.total_bytes() > MAX_DECODE_BYTES {
            return Err("decoded input exceeds 256 MiB; resize it first".into());
        }
        let orientation = decoder.orientation().map_err(decode_error)?;
        let mut image = DynamicImage::from_decoder(decoder).map_err(decode_error)?;
        image.apply_orientation(orientation);
        let rgba = image.into_rgba8();
        let image = RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
            let pixel = rgba.get_pixel(x, y);
            let alpha = u32::from(pixel[3]);
            image::Rgb(std::array::from_fn(|c| {
                ((u32::from(pixel[c]) * alpha + 255 * (255 - alpha) + 127) / 255) as u8
            }))
        });
        Ok(Self { image })
    }

    pub fn image(&self) -> &RgbImage {
        &self.image
    }

    /// Cache this result in interactive callers until source or framing changes.
    pub fn prepare(&self, framing: Framing) -> GrayImage {
        use image::imageops::{FilterType::Lanczos3, overlay, resize};

        let (width, height) = self.image.dimensions();
        let framed = match framing {
            Framing::Fit => {
                let (fit_width, fit_height) = fit_dimensions(width, height);
                let resized = resize(&self.image, fit_width, fit_height, Lanczos3);
                let mut canvas = RgbImage::from_pixel(WIDTH, HEIGHT, image::Rgb([255; 3]));
                overlay(
                    &mut canvas,
                    &resized,
                    i64::from((WIDTH - resized.width()) / 2),
                    i64::from((HEIGHT - resized.height()) / 2),
                );
                canvas
            }
            Framing::Crop => {
                return self
                    .prepare_crop(Crop::default())
                    .expect("valid centered crop");
            }
        };
        DynamicImage::ImageRgb8(framed).into_luma8()
    }

    pub fn fit_content_bounds(&self) -> CropBounds {
        let (width, height) = fit_dimensions(self.image.width(), self.image.height());
        CropBounds {
            x: (WIDTH - width) / 2,
            y: (HEIGHT - height) / 2,
            width,
            height,
        }
    }

    pub fn prepare_crop(&self, crop: Crop) -> Result<GrayImage> {
        use image::imageops::{FilterType::Lanczos3, crop_imm, resize};
        let bounds = crop.bounds(self.image.width(), self.image.height())?;
        // Crop before resizing so extreme aspect ratios cannot create huge intermediates.
        let cropped = crop_imm(&self.image, bounds.x, bounds.y, bounds.width, bounds.height);
        Ok(
            DynamicImage::ImageRgb8(resize(&cropped.to_image(), WIDTH, HEIGHT, Lanczos3))
                .into_luma8(),
        )
    }

    pub fn convert(&self, settings: &Settings) -> Result<MonoImage> {
        settings.validate()?;
        let gray = self.prepare(settings.framing);
        settings.render(&gray)
    }
}

fn fit_dimensions(width: u32, height: u32) -> (u32, u32) {
    if u64::from(width) * u64::from(HEIGHT) > u64::from(height) * u64::from(WIDTH) {
        (
            WIDTH,
            ((u64::from(height) * u64::from(WIDTH) / u64::from(width)) as u32).max(1),
        )
    } else {
        (
            ((u64::from(width) * u64::from(HEIGHT) / u64::from(height)) as u32).max(1),
            HEIGHT,
        )
    }
}

fn decode_error(error: image::ImageError) -> Box<dyn std::error::Error> {
    if matches!(error, image::ImageError::Limits(_)) {
        format!(
            "input exceeds decoder limits ({MAX_DIMENSION} pixels per side, 256 MiB); resize it first: {error}"
        )
        .into()
    } else {
        format!("cannot decode input image: {error}").into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full_bounds(image: &GrayImage) -> CropBounds {
        CropBounds {
            x: 0,
            y: 0,
            width: image.width(),
            height: image.height(),
        }
    }

    fn tonal_spread(image: &GrayImage) -> u8 {
        let mut histogram = [0; 256];
        for pixel in image.pixels() {
            histogram[usize::from(pixel[0])] += 1;
        }
        let pixels = u64::from(image.width()) * u64::from(image.height());
        percentile(&histogram, pixels, 0.98) - percentile(&histogram, pixels, 0.02)
    }

    #[test]
    fn auto_tone_expands_a_low_contrast_image() {
        let gray = GrayImage::from_fn(WIDTH, HEIGHT, |x, _| {
            image::Luma([90 + (x * 70 / (WIDTH - 1)) as u8])
        });
        let tone = auto_tone(&gray, full_bounds(&gray), false, [0.0, 1.0, 1.0]).unwrap();
        let adjusted = Settings {
            brightness: tone[0],
            contrast: tone[1],
            gamma: tone[2],
            ..Settings::default()
        }
        .adjust(&gray)
        .unwrap();
        let before = tonal_spread(&gray);
        let after = tonal_spread(&adjusted);
        assert!(after > before, "selected tone {tone:?}: {before} → {after}");
    }

    #[test]
    fn auto_tone_leaves_nearly_uniform_images_unchanged() {
        let gray = GrayImage::from_fn(WIDTH, HEIGHT, |x, _| image::Luma([100 + (x % 5) as u8]));
        let current = [0.1, 1.2, 0.9];
        assert_eq!(
            auto_tone(&gray, full_bounds(&gray), false, current).unwrap(),
            current
        );
    }

    #[test]
    fn auto_tone_ignores_fit_letterbox_pixels() {
        let content = GrayImage::from_fn(WIDTH, HEIGHT / 2, |x, _| {
            image::Luma([80 + (x * 70 / (WIDTH - 1)) as u8])
        });
        let framed = GrayImage::from_fn(WIDTH, HEIGHT, |x, y| {
            if (HEIGHT / 4..HEIGHT * 3 / 4).contains(&y) {
                *content.get_pixel(x, y - HEIGHT / 4)
            } else {
                image::Luma([255])
            }
        });
        let frame_content = CropBounds {
            x: 0,
            y: HEIGHT / 4,
            width: WIDTH,
            height: HEIGHT / 2,
        };
        assert_eq!(
            auto_tone(&framed, frame_content, false, [0.0, 1.0, 1.0]).unwrap(),
            auto_tone(&content, full_bounds(&content), false, [0.0, 1.0, 1.0]).unwrap()
        );
    }
}
