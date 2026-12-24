//! Local RAW development. The scene path preserves linear camera data and uses
//! camera/DCP and installed enhanced profiles; display controls remain on the GPU.
//! Masks and Adobe's proprietary process algorithms are not reproduced.
use crate::{crop::Crop, imaging::Pixels, native_raw, xmp};
use anyhow::{Context, Result, ensure};
use eframe::egui::Vec2;
use std::{
    fs,
    io::{BufWriter, Write},
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

pub struct Request {
    pub source: PathBuf,
    pub xmp: String,
    pub output: PathBuf,
    pub max_edge: u32,
}
pub struct SceneRequest {
    pub source: PathBuf,
    pub xmp: String,
    pub max_edge: u32,
}
pub struct SceneRendered {
    pub frame: crate::raw_color::Frame,
    pub timings: Timings,
}
static DECODE: crate::raw_decode_cache::Cache = crate::raw_decode_cache::Cache::new();
pub fn release_idle_cache() {
    cancel_pending();
    DECODE.clear();
    native_raw::release_idle();
    crate::dng::clear_decode_cache();
}
/// High-precision editor path. No exposure, Look, tone or sRGB encoding is baked
/// into the returned ProPhoto pixels; those operations share one display recipe.
/// Full GPU frames may carry a pending camera HueSatMap; CPU bitmap exporters
/// must call Frame::materialize_hue_sat before consuming those pixels directly.
pub fn render_scene(request: &SceneRequest) -> Result<SceneRendered> {
    let generation = GENERATION.load(Ordering::Acquire);
    let cancelled = || GENERATION.load(Ordering::Acquire) != generation;
    let values = if request.xmp.trim().is_empty() {
        xmp::Values::default()
    } else {
        xmp::parse_values(&request.xmp)?
    };
    render_values(request, &values, Some(&DECODE), &cancelled)
}

/// The culler owns geometry and EV at draw time. Keep its decode transient so
/// a large camera-RGB buffer isn't pinned after switching to JPEG or the grid.
pub fn render_culling_scene(
    request: &SceneRequest,
    balance: Option<xmp::WhiteBalance>,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<SceneRendered> {
    let mut values = xmp::parse_values(&request.xmp)?;
    values.orientation = Some(1);
    values.crop = None;
    values.exposure = None;
    if let Some(balance) = balance {
        values.white_balance = Some(balance.into());
    }
    let result = render_values(request, &values, None, cancelled);
    native_raw::release_idle();
    result
}

fn render_values(
    request: &SceneRequest,
    values: &xmp::Values,
    cache: Option<&crate::raw_decode_cache::Cache>,
    cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<SceneRendered> {
    let started = Instant::now();
    let wb = values
        .white_balance
        .as_ref()
        .filter(|w| w.mode.as_deref() != Some("As Shot"));
    let temperature = wb.and_then(|w| w.temperature).map(f64::from);
    let tint = wb.and_then(|w| w.tint).map(f64::from).unwrap_or(0.);
    let settings = native_raw::DevelopSettings {
        max_edge: request.max_edge,
        temperature,
        tint,
        exposure: 0.,
    };
    ensure!(!cancelled(), "已取消线性 RAW 显影");
    // Only transient culling requests may own GPU camera stripes. Never
    // insert their metadata-only CPU frame into the editor's decode cache.
    #[cfg(any(windows, target_os = "macos"))]
    let mut stripes = None;
    let decoded = if let Some(cache) = cache {
        cache.develop(&request.source, &settings, cancelled, || {
            native_raw::develop_linear(&request.source, &settings, cancelled)
        })?
    } else {
        #[cfg(any(windows, target_os = "macos"))]
        let frame = {
            let (frame, gpu) = native_raw::develop_culling(&request.source, &settings, cancelled)?;
            stripes = gpu;
            frame
        };
        #[cfg(not(any(windows, target_os = "macos")))]
        let frame = native_raw::develop_linear(&request.source, &settings, cancelled)?;
        crate::raw_decode_cache::Decoded {
            source: std::sync::Arc::new(frame),
            reused: false,
        }
    };
    ensure!(!cancelled(), "已取消线性 RAW 显影");
    // t_unpack is derived from the decode-completion clock minus the native
    // post-processing time; only meaningful for a fresh (non-reused) decode.
    let decode_done_us = crate::raw_trace::unix_us();
    let file_bytes = fs::metadata(&request.source).map(|m| m.len()).unwrap_or(0);
    if !decoded.reused {
        crate::raw_trace::add_io(file_bytes);
    }
    crate::raw_trace::event(
        "decode_done",
        vec![
            ("reused", decoded.reused.to_string()),
            ("open_ms", format!("{:.3}", decoded.source.open_ms)),
            ("unpack_ms", format!("{:.3}", decoded.source.unpack_ms)),
            ("process_ms", format!("{:.3}", decoded.source.process_ms)),
            (
                "unpack_done_unix_us",
                if decoded.reused {
                    decode_done_us
                } else {
                    decode_done_us
                        .saturating_sub((decoded.source.process_ms * 1000.).round() as u64)
                }
                .to_string(),
            ),
            ("width", decoded.source.width.to_string()),
            ("height", decoded.source.height.to_string()),
            ("rgb_pixels", decoded.source.rgb.len().to_string()),
            ("file_bytes", file_bytes.to_string()),
            ("max_edge", request.max_edge.to_string()),
        ],
    );
    let mut timings = Timings {
        raw_open_ms: if decoded.reused {
            0.
        } else {
            decoded.source.open_ms
        },
        metadata_ms: if decoded.reused {
            0.
        } else {
            decoded.source.open_ms
        },
        unpack_ms: if decoded.reused {
            0.
        } else {
            decoded.source.unpack_ms
        },
        process_ms: if decoded.reused {
            0.
        } else {
            decoded.source.process_ms
        },
        ..Default::default()
    };
    let color_started = Instant::now();
    #[cfg(any(windows, target_os = "macos"))]
    let prepared = if let Some(camera) = stripes {
        let result = crate::raw_color::prepare_camera(
            &request.source,
            decoded.source.clone(),
            values,
            &camera,
            cancelled,
        );
        drop(camera);
        match result {
            Ok(frame) => Some(frame),
            Err(error) => {
                ensure!(!cancelled(), "已取消 GPU 相机图像处理");
                log::warn!("RAW GPU camera fallback: {error:#}");
                return render_values(
                    request,
                    values,
                    Some(&crate::raw_decode_cache::Cache::new()),
                    cancelled,
                );
            }
        }
    } else {
        None
    };
    #[cfg(not(any(windows, target_os = "macos")))]
    let prepared = None;
    let frame = if let Some(frame) = prepared {
        frame
    } else {
        crate::raw_color::prepare_from_path(
            &request.source,
            decoded.source,
            values,
            request.max_edge,
            cancelled,
        )?
    };
    timings.profile_ms = color_started.elapsed().as_secs_f64() * 1000.;
    timings.wall_ms = started.elapsed().as_secs_f64() * 1000.;
    let mut fields = vec![
        ("reused", decoded.reused.to_string()),
        ("wall_ms", format!("{:.3}", timings.wall_ms)),
        ("open_ms", format!("{:.3}", timings.raw_open_ms)),
        ("unpack_ms", format!("{:.3}", timings.unpack_ms)),
        ("process_ms", format!("{:.3}", timings.process_ms)),
        ("profile_ms", format!("{:.3}", timings.profile_ms)),
        ("width", frame.size[0].to_string()),
        ("height", frame.size[1].to_string()),
        ("pixels", frame.pixels.len().to_string()),
        (
            "pending_hue_sat",
            frame.pending_hue_sat.is_some().to_string(),
        ),
        ("profile_fingerprint", frame.profile_fingerprint.to_string()),
    ];
    #[cfg(any(windows, target_os = "macos"))]
    fields.push(("resident", frame.resident.is_some().to_string()));
    fields.extend(crate::raw_trace::counters());
    crate::raw_trace::event("scene_build", fields);
    Ok(SceneRendered { frame, timings })
}
#[derive(Clone, Debug, Default)]
pub struct Timings {
    pub copy_ms: f64,
    pub metadata_ms: f64,
    pub raw_open_ms: f64,
    pub profile_ms: f64,
    pub resize_ms: f64,
    pub write_ms: f64,
    pub wall_ms: f64,
    pub unpack_ms: f64,
    pub process_ms: f64,
}
pub struct Rendered {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub profile: String,
    pub temperature: Option<f64>,
    pub tint: Option<f64>,
    pub timings: Timings,
}
static GENERATION: AtomicU64 = AtomicU64::new(0);
pub fn cancel_pending() {
    GENERATION.fetch_add(1, Ordering::AcqRel);
    native_raw::cancel_develop();
}

pub fn render(request: &Request) -> Result<Rendered> {
    let start = Instant::now();
    let generation = GENERATION.load(Ordering::Acquire);
    let cancelled = || GENERATION.load(Ordering::Acquire) != generation;
    ensure!(
        request
            .source
            .extension()
            .is_some_and(|e| ["arw", "nef", "cr2", "dng"]
                .iter()
                .any(|s| e.eq_ignore_ascii_case(s))),
        "本地 RAW 显影仅支持 ARW、NEF、CR2、DNG"
    );
    let extension = request
        .output
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    ensure!(
        matches!(extension.as_str(), "png" | "jpg" | "jpeg"),
        "RAW 输出必须是 PNG 或 JPEG"
    );
    let values = if request.xmp.trim().is_empty() {
        xmp::Values::default()
    } else {
        xmp::parse_values(&request.xmp)?
    };
    let wb = values.white_balance.as_ref();
    let temperature = wb
        .filter(|wb| wb.mode.as_deref() != Some("As Shot"))
        .and_then(|wb| wb.temperature)
        .map(f64::from);
    let tint = if temperature.is_some() {
        wb.and_then(|wb| wb.tint).map(f64::from).unwrap_or(0.0)
    } else {
        0.0
    };
    let exposure = f64::from(values.exposure.unwrap_or(0)) / 1_000_000.0;
    let decoded = native_raw::develop(
        &request.source,
        &native_raw::DevelopSettings {
            max_edge: request.max_edge,
            temperature,
            tint,
            exposure,
        },
        &cancelled,
    )?;
    ensure!(!cancelled(), "已取消本地 RAW 显影");
    let resize = Instant::now();
    let orientation = values.orientation.unwrap_or(decoded.orientation);
    let pixels = transform(
        decoded.pixels,
        values.crop.unwrap_or_default(),
        orientation,
        request.max_edge,
        &cancelled,
    )?;
    let resize_ms = resize.elapsed().as_secs_f64() * 1000.0;
    ensure!(!cancelled(), "已取消本地 RAW 显影");
    let parent = request.output.parent().context("RAW 输出缺少父目录")?;
    fs::create_dir_all(parent)?;
    let write = Instant::now();
    if extension == "png" {
        let mut output = BufWriter::new(fs::File::create(&request.output)?);
        let mut encoder = png::Encoder::new(&mut output, pixels.width as u32, pixels.height as u32);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder.set_compression(png::Compression::Fast);
        encoder.set_source_srgb(png::SrgbRenderingIntent::RelativeColorimetric);
        encoder.write_header()?.write_image_data(&pixels.rgba)?;
        output.flush()?;
    } else {
        native_raw::write_jpeg(&request.output, &pixels)?;
    }
    Ok(Rendered {
        path: request.output.clone(),
        width: pixels.width as u32,
        height: pixels.height as u32,
        profile: "LibRaw camera matrix → sRGB (local WB model)".into(),
        temperature: decoded.temperature,
        tint: decoded.tint,
        timings: Timings {
            raw_open_ms: decoded.open_ms,
            metadata_ms: decoded.open_ms,
            unpack_ms: decoded.unpack_ms,
            process_ms: decoded.process_ms,
            resize_ms,
            write_ms: write.elapsed().as_secs_f64() * 1000.0,
            wall_ms: start.elapsed().as_secs_f64() * 1000.0,
            ..Timings::default()
        },
    })
}

fn transform(
    source: Pixels,
    crop: Crop,
    orientation: u16,
    max_edge: u32,
    cancelled: &dyn Fn() -> bool,
) -> Result<Pixels> {
    let size = Vec2::new(source.width as f32, source.height as f32);
    let geometry = crop.geometry(size, orientation);
    let dimensions = geometry.rect.size();
    ensure!(
        dimensions.x > 0.0 && dimensions.y > 0.0,
        "无效 RAW 裁切区域"
    );
    let scale = if max_edge == 0 {
        1.0
    } else {
        (max_edge as f32 / dimensions.x.max(dimensions.y)).min(1.0)
    };
    let width = (dimensions.x * scale).round().max(1.0) as usize;
    let height = (dimensions.y * scale).round().max(1.0) as usize;
    ensure!(
        width.checked_mul(height).is_some_and(|n| n <= 160_000_000),
        "RAW 输出超出尺寸限制"
    );
    if !crop.enabled && orientation == 1 && width == source.width && height == source.height {
        return Ok(source);
    }
    let uv = geometry.uvs(size, orientation);
    let mut rgba = vec![0_u8; width * height * 4];
    for y in 0..height {
        if y % 64 == 0 {
            ensure!(!cancelled(), "已取消本地 RAW 几何处理");
        }
        let fy = (y as f32 + 0.5) / height as f32;
        let left = uv[0].lerp(uv[3], fy);
        let right = uv[1].lerp(uv[2], fy);
        for x in 0..width {
            let p = left.lerp(right, (x as f32 + 0.5) / width as f32);
            let sx = (p.x * source.width as f32 - 0.5).clamp(0.0, (source.width - 1) as f32);
            let sy = (p.y * source.height as f32 - 0.5).clamp(0.0, (source.height - 1) as f32);
            let x0 = sx as usize;
            let y0 = sy as usize;
            let x1 = (x0 + 1).min(source.width - 1);
            let y1 = (y0 + 1).min(source.height - 1);
            let dx = sx - x0 as f32;
            let dy = sy - y0 as f32;
            let out = (y * width + x) * 4;
            for c in 0..3 {
                let a = source.rgba[(y0 * source.width + x0) * 4 + c] as f32 * (1.0 - dx)
                    + source.rgba[(y0 * source.width + x1) * 4 + c] as f32 * dx;
                let b = source.rgba[(y1 * source.width + x0) * 4 + c] as f32 * (1.0 - dx)
                    + source.rgba[(y1 * source.width + x1) * 4 + c] as f32 * dx;
                rgba[out + c] = (a * (1.0 - dy) + b * dy).round() as u8;
            }
            rgba[out + 3] = 255;
        }
    }
    Ok(Pixels {
        width,
        height,
        rgba,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    fn sample() -> Pixels {
        Pixels {
            width: 4,
            height: 2,
            rgba: (0..8).flat_map(|v| [v * 20, 0, 0, 255]).collect(),
        }
    }
    #[test]
    fn geometry_applies_orientation_once() {
        let p = transform(sample(), Crop::default(), 6, 0, &|| false).unwrap();
        assert_eq!((p.width, p.height), (2, 4));
        assert_eq!(&p.rgba[..4], &[80, 0, 0, 255]);
    }
    #[test]
    fn crop_and_fit_share_one_sampling_pass() {
        let crop = Crop {
            enabled: true,
            right: 500_000,
            ..Crop::default()
        };
        let p = transform(sample(), crop, 1, 0, &|| false).unwrap();
        assert_eq!((p.width, p.height), (2, 2));
        assert_eq!(&p.rgba[..4], &[0, 0, 0, 255]);
    }
    #[test]
    fn geometry_cancellation_has_a_real_pixel_loop_seam() {
        assert!(transform(sample(), Crop::default(), 6, 0, &|| true).is_err());
    }
}
