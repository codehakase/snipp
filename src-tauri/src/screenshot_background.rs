use image::{codecs::png::PngDecoder, io::Limits, DynamicImage, ImageDecoder, Rgba, RgbaImage};
use moxcms::{ColorProfile, Layout, RenderingIntent, TransformOptions};
use serde::Deserialize;
use std::sync::OnceLock;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Catalog {
    default_id: String,
    padding: u32,
    radius: u32,
    presets: Vec<GradientPreset>,
}

#[derive(Deserialize)]
struct GradientPreset {
    id: String,
    angle: f64,
    start: String,
    end: String,
}

fn catalog() -> Result<&'static Catalog, &'static serde_json::Error> {
    static CATALOG: OnceLock<Result<Catalog, serde_json::Error>> = OnceLock::new();
    CATALOG
        .get_or_init(|| {
            serde_json::from_str(include_str!("../../src/shared/screenshot-backgrounds.json"))
        })
        .as_ref()
}

pub fn default_gradient_id() -> &'static str {
    match catalog() {
        Ok(catalog) => &catalog.default_id,
        Err(_) => "purple-blue",
    }
}

pub fn is_gradient_preset(id: &str) -> bool {
    catalog().is_ok_and(|catalog| catalog.presets.iter().any(|preset| preset.id == id))
}

pub fn apply_gradient(png: &[u8], id: &str) -> Result<Vec<u8>, String> {
    let catalog =
        catalog().map_err(|error| format!("Invalid screenshot gradient catalog: {error}"))?;
    let preset = catalog
        .presets
        .iter()
        .find(|preset| preset.id == id)
        .ok_or_else(|| format!("Unknown screenshot gradient: {id}"))?;
    let source = decode_srgb(png)?;
    let framed = frame_image(&source, preset, catalog.padding, catalog.radius)?;

    let mut output = Vec::new();
    let mut encoder = png::Encoder::new(&mut output, framed.width(), framed.height());
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    encoder.set_adaptive_filter(png::AdaptiveFilterType::Adaptive);
    encoder.set_source_srgb(png::SrgbRenderingIntent::RelativeColorimetric);
    let encode_error = |error| format!("Failed to encode styled screenshot: {error}");
    let mut writer = encoder.write_header().map_err(encode_error)?;
    writer
        .write_image_data(framed.as_raw())
        .map_err(encode_error)?;
    writer.finish().map_err(encode_error)?;
    Ok(output)
}

fn decode_srgb(png: &[u8]) -> Result<RgbaImage, String> {
    let decode_error = |error| format!("Failed to decode screenshot PNG: {error}");
    let mut limits = Limits::default();
    let mut decoder = PngDecoder::with_limits(png, limits.clone()).map_err(decode_error)?;
    limits
        .reserve(decoder.total_bytes())
        .map_err(decode_error)?;
    decoder.set_limits(limits).map_err(decode_error)?;
    let profile = decoder.icc_profile();
    let source = DynamicImage::from_decoder(decoder).map_err(decode_error)?;
    let Some(profile) = profile else {
        return Ok(source.into_rgba8());
    };

    let profile = ColorProfile::new_from_slice(&profile)
        .map_err(|error| format!("Invalid screenshot ICC profile: {error}"))?;
    let (width, height) = (source.width(), source.height());
    let (layout, pixels) = if source.color().has_color() {
        (Layout::Rgba, source.into_rgba8().into_raw())
    } else {
        (Layout::GrayAlpha, source.into_luma_alpha8().into_raw())
    };
    let options = TransformOptions {
        rendering_intent: RenderingIntent::RelativeColorimetric,
        ..TransformOptions::default()
    };
    let transform = profile
        .create_transform_8bit(layout, &ColorProfile::new_srgb(), Layout::Rgba, options)
        .map_err(|error| format!("Cannot create screenshot color transform: {error}"))?;
    let mut srgb = RgbaImage::new(width, height);
    transform
        .transform(&pixels, srgb.as_mut())
        .map_err(|error| format!("Cannot convert screenshot to sRGB: {error}"))?;
    Ok(srgb)
}

fn frame_image(
    source: &RgbaImage,
    preset: &GradientPreset,
    padding: u32,
    radius: u32,
) -> Result<RgbaImage, String> {
    let extra = padding
        .checked_mul(2)
        .ok_or("Screenshot padding is too large")?;
    let width = source
        .width()
        .checked_add(extra)
        .ok_or("Styled screenshot is too wide")?;
    let height = source
        .height()
        .checked_add(extra)
        .ok_or("Styled screenshot is too tall")?;
    let len = usize::try_from(u64::from(width) * u64::from(height))
        .ok()
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or("Styled screenshot is too large")?;
    let mut pixels = Vec::new();
    pixels
        .try_reserve_exact(len)
        .map_err(|_| "Could not allocate styled screenshot")?;

    let start = parse_color(&preset.start)?;
    let end = parse_color(&preset.end)?;
    // Match the existing Fabric gradient. Its direction is scaled by each frame axis.
    let (dy, dx) = (preset.angle - 90.0).to_radians().sin_cos();
    let vx = dx * f64::from(width);
    let vy = dy * f64::from(height);
    let length_squared = vx * vx + vy * vy;
    let source_right = padding + source.width();
    let source_bottom = padding + source.height();
    let source_radius = clamped_radius(radius, source.width(), source.height());
    let frame_radius = clamped_radius(radius, width, height);

    for y in 0..height {
        let gradient_y = (f64::from(y) + 0.5 - f64::from(height) / 2.0) * vy;
        for x in 0..width {
            let coverage = rounded_coverage(x, y, width, height, frame_radius);
            if coverage == 0 {
                pixels.extend_from_slice(&[0; 4]);
                continue;
            }

            let mut foreground = Rgba([0; 4]);
            if (padding..source_right).contains(&x) && (padding..source_bottom).contains(&y) {
                let (source_x, source_y) = (x - padding, y - padding);
                foreground = *source.get_pixel(source_x, source_y);
                let source_coverage = rounded_coverage(
                    source_x,
                    source_y,
                    source.width(),
                    source.height(),
                    source_radius,
                );
                foreground.0[3] =
                    ((u16::from(foreground.0[3]) * u16::from(source_coverage) + 127) / 255) as u8;
            }

            let [r, g, b, source_alpha] = foreground.0;
            let color = if source_alpha == 255 {
                [r, g, b]
            } else {
                let gradient_x = (f64::from(x) + 0.5 - f64::from(width) / 2.0) * vx;
                let offset = (0.5 + (gradient_x + gradient_y) / length_squared).clamp(0.0, 1.0);
                let alpha = f64::from(source_alpha) / 255.0;
                std::array::from_fn(|channel| {
                    let low = f64::from(start[channel]);
                    let background = low + (f64::from(end[channel]) - low) * offset;
                    (background * (1.0 - alpha) + f64::from(foreground.0[channel]) * alpha).round()
                        as u8
                })
            };
            pixels.extend_from_slice(&[color[0], color[1], color[2], coverage]);
        }
    }

    RgbaImage::from_raw(width, height, pixels)
        .ok_or_else(|| "Invalid styled screenshot dimensions".into())
}

fn parse_color(hex: &str) -> Result<[u8; 3], String> {
    let color = hex
        .strip_prefix('#')
        .filter(|digits| digits.len() == 6 && digits.bytes().all(|digit| digit.is_ascii_hexdigit()))
        .and_then(|digits| u32::from_str_radix(digits, 16).ok())
        .ok_or_else(|| format!("Invalid gradient color: {hex}"))?;
    Ok([(color >> 16) as u8, (color >> 8) as u8, color as u8])
}

fn clamped_radius(radius: u32, width: u32, height: u32) -> f64 {
    f64::from(radius).min(f64::from(width.min(height)) / 2.0)
}

fn rounded_coverage(x: u32, y: u32, width: u32, height: u32, radius: f64) -> u8 {
    let near_x = f64::from(x.min(width - 1 - x));
    let near_y = f64::from(y.min(height - 1 - y));
    if near_x >= radius || near_y >= radius {
        return 255;
    }

    // Only the corner squares need sampling. This is the quadratic curve used by
    // the editor, reflected into the top-left corner and solved for x and y.
    let mut covered = 0;
    for row in 0..4 {
        for column in 0..4 {
            let sample_x = near_x + (f64::from(column) + 0.5) / 4.0;
            let sample_y = near_y + (f64::from(row) + 0.5) / 4.0;
            if (sample_x / radius).sqrt() + (sample_y / radius).sqrt() >= 1.0 {
                covered += 1;
            }
        }
    }
    ((covered * 255 + 8) / 16) as u8
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::ImageFormat;
    use std::{collections::HashSet, io::Cursor};

    #[test]
    fn catalog_has_valid_unique_presets_and_default() {
        let catalog = catalog().unwrap();
        let mut ids = HashSet::new();
        assert!(is_gradient_preset(default_gradient_id()));
        for preset in &catalog.presets {
            assert!(ids.insert(&preset.id));
            assert!(preset.angle.is_finite());
            assert!(parse_color(&preset.start).is_ok());
            assert!(parse_color(&preset.end).is_ok());
        }
    }

    #[test]
    fn frames_png_at_native_resolution_with_rounded_corners() {
        let source = RgbaImage::from_pixel(48, 20, Rgba([230, 0, 15, 255]));
        let mut png = Cursor::new(Vec::new());
        DynamicImage::ImageRgba8(source)
            .write_to(&mut png, ImageFormat::Png)
            .unwrap();

        let styled = apply_gradient(png.get_ref(), default_gradient_id()).unwrap();
        let reader = png::Decoder::new(styled.as_slice()).read_info().unwrap();
        assert_eq!(
            reader.info().srgb,
            Some(png::SrgbRenderingIntent::RelativeColorimetric)
        );
        let output = image::load_from_memory(&styled).unwrap().into_rgba8();
        let pad = catalog().unwrap().padding;
        assert_eq!(output.dimensions(), (48 + 2 * pad, 20 + 2 * pad));
        assert_eq!(output.get_pixel(0, 0).0, [0; 4]);
        assert_eq!(output.get_pixel(pad + 12, pad).0, [230, 0, 15, 255]);
        assert_eq!(output.get_pixel(pad + 24, pad + 10).0, [230, 0, 15, 255]);
        let inner_corner = output.get_pixel(pad, pad).0;
        assert_eq!(inner_corner[3], 255);
        assert_ne!(inner_corner[..3], [230, 0, 15]);
        assert!((1..255).contains(&output.get_pixel(3, 2).0[3]));
    }

    #[test]
    fn converts_display_p3_to_srgb_before_framing() {
        let sample = [180, 100, 80, 255];
        let mut source = RgbaImage::from_pixel(48, 48, Rgba(sample));
        source.put_pixel(0, 0, Rgba([180, 100, 80, 128]));
        let mut info = png::Info::with_size(source.width(), source.height());
        info.color_type = png::ColorType::Rgba;
        info.icc_profile = Some(ColorProfile::new_display_p3().encode().unwrap().into());
        let mut png = Vec::new();
        let mut writer = png::Encoder::with_info(&mut png, info)
            .unwrap()
            .write_header()
            .unwrap();
        writer.write_image_data(source.as_raw()).unwrap();
        writer.finish().unwrap();

        assert_eq!(decode_srgb(&png).unwrap().get_pixel(0, 0).0[3], 128);
        let styled = apply_gradient(&png, default_gradient_id()).unwrap();
        let output = image::load_from_memory(&styled).unwrap().into_rgba8();
        let center = catalog().unwrap().padding + 24;
        let pixel = output.get_pixel(center, center).0;
        for (actual, expected) in pixel.into_iter().zip([193, 95, 74, 255]) {
            assert!(
                actual.abs_diff(expected) <= 1,
                "Unexpected sRGB pixel: {pixel:?}"
            );
        }
    }

    #[test]
    fn blends_source_alpha_and_respects_frame_aspect_ratio() {
        let preset = GradientPreset {
            id: "test".into(),
            angle: 135.0,
            start: "#000000".into(),
            end: "#ffffff".into(),
        };
        let half_red = RgbaImage::from_pixel(1, 1, Rgba([255, 0, 0, 128]));
        let frame = frame_image(&half_red, &preset, 4, 0).unwrap();
        assert_eq!(frame.get_pixel(4, 4).0, [192, 64, 64, 255]);

        for (width, height) in [(100, 20), (20, 100)] {
            let transparent = RgbaImage::new(width, height);
            let frame = frame_image(&transparent, &preset, 0, 0).unwrap();
            let horizontal =
                frame.get_pixel(width - 1, height / 2).0[0] - frame.get_pixel(0, height / 2).0[0];
            let vertical =
                frame.get_pixel(width / 2, height - 1).0[0] - frame.get_pixel(width / 2, 0).0[0];
            assert_eq!(horizontal > vertical, width > height);
            assert!(horizontal > 0 && vertical > 0);
        }
    }

    #[test]
    fn invalid_inputs_return_an_error() {
        assert!(apply_gradient(b"invalid PNG", default_gradient_id()).is_err());
        assert!(apply_gradient(b"", "missing").is_err());
    }
}
