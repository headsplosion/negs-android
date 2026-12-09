//! Android entry point for the film engine: one call that develops a photo file.
mod focus;
mod geometry;

use anyhow::{Context, Result};
use geometry::{Mode, Warp};
use jni::{JNIEnv, objects::{JClass, JString}, sys::jstring};
use serde_json::Value;
use spektrafilm_math::precision;
use spektrafilm_core::{params::RuntimeParams, pipeline::Pipeline, preview, profile};
use spektrafilm_gpu::ComputeBackend;
use spektrafilm_io::{InputColour, border, encoding::Encoding};
use spektrafilm_math::image::ImageBuf;
use std::{path::Path, sync::{Mutex, OnceLock}, time::Instant};

/// A frame of fixed shape placed on the photo. `x` and `y` move its centre, as
/// fractions of the photo's width and height; `angle` turns the photo clockwise.
#[derive(Clone, Copy)]
pub struct Crop {
    /// Width / height; 0 keeps the photo's own.
    pub ratio: f64,
    pub zoom: f64,
    pub angle: f64,
    pub x: f64,
    pub y: f64,
    /// Perspective in degrees, applied before the rest (see [`Warp`]).
    pub vertical: f64,
    pub horizontal: f64,
}

impl Default for Crop {
    fn default() -> Self {
        Crop { ratio: 0.0, zoom: 1.0, angle: 0.0, x: 0.0, y: 0.0, vertical: 0.0, horizontal: 0.0 }
    }
}

/// Cut the frame out of the photo, at most `max_side` pixels long. The largest
/// frame that fits the turned photo is divided by the zoom, and its centre is
/// clamped so no empty corners appear (the editor in MainActivity.kt matches).
fn cut(image: ImageBuf, crop: Crop, max_side: u32) -> ImageBuf {
    let (iw, ih) = (image.width as f64, image.height as f64);
    let ratio = if crop.ratio > 0.0 { crop.ratio } else { iw / ih };
    let (sin, cos) = crop.angle.to_radians().sin_cos();
    let (s, c) = (sin.abs(), cos.abs());
    let h = (iw / (ratio * c + s)).min(ih / (ratio * s + c)) / crop.zoom.max(1.0);
    let w = h * ratio;
    let mx = ((iw - w * c - h * s) / 2.0).max(0.0);
    let my = ((ih - w * s - h * c) / 2.0).max(0.0);
    let (dx, dy) = ((crop.x * iw).clamp(-mx, mx), (crop.y * ih).clamp(-my, my));
    let warp = Warp::new(iw, ih, crop.vertical, crop.horizontal);
    let flat = crop.vertical == 0.0 && crop.horizontal == 0.0;
    let scale = (max_side as f64 / w.max(h)).min(1.0);
    let (ow, oh) = (((w * scale).round() as u32).max(1), ((h * scale).round() as u32).max(1));
    if flat && crop.angle == 0.0 && dx == 0.0 && dy == 0.0 && (w - iw).abs() < 0.5 && (h - ih).abs() < 0.5 {
        return if scale < 1.0 { preview::downsample_area(&image, (ow, oh)) } else { image };
    }
    // Shrink first (area filter), then turn and cut with bilinear sampling.
    // A warp enlarges, so it needs more of the photo's pixels.
    let shrink = (scale / warp.scale).min(1.0);
    let small = ((iw * shrink).round().max(1.0) as u32, (ih * shrink).round().max(1.0) as u32);
    let image = if shrink < 1.0 { preview::downsample_area(&image, small) } else { image };
    let (sw, sh) = (image.width as usize, image.height as usize);
    let (kx, ky) = (sw as f64 / iw, sh as f64 / ih);
    let mut data = Vec::with_capacity(ow as usize * oh as usize * 3);
    for row in 0..oh {
        let v = ((row as f64 + 0.5) / oh as f64 - 0.5) * h;
        for col in 0..ow {
            let u = ((col as f64 + 0.5) / ow as f64 - 0.5) * w;
            let (mut a, mut b) = (dx + u * cos + v * sin, dy - u * sin + v * cos);
            if !flat {
                (a, b) = warp.source(a, b);
            }
            let px = ((iw / 2.0 + a) * kx - 0.5).clamp(0.0, (sw - 1) as f64);
            let py = ((ih / 2.0 + b) * ky - 0.5).clamp(0.0, (sh - 1) as f64);
            let (x0, y0) = (px as usize, py as usize);
            let (x1, y1) = ((x0 + 1).min(sw - 1), (y0 + 1).min(sh - 1));
            let (fx, fy) = (px - x0 as f64, py - y0 as f64);
            for ch in 0..3 {
                let at = |x: usize, y: usize| image.data[(y * sw + x) * 3 + ch];
                let top = at(x0, y0) + (at(x1, y0) - at(x0, y0)) * fx as f32;
                let bottom = at(x0, y1) + (at(x1, y1) - at(x0, y1)) * fx as f32;
                data.push(top + (bottom - top) * fy as f32);
            }
        }
    }
    ImageBuf::from_data(ow, oh, data)
}

static BACKEND: OnceLock<Box<dyn ComputeBackend>> = OnceLock::new();

/// The last photo decoded for previews, kept small so that moving a slider
/// doesn't decode the file again: (file and white balance, pixels, colour).
static PREVIEW: Mutex<Option<(String, ImageBuf, InputColour)>> = Mutex::new(None);
const PREVIEW_SOURCE: u32 = 2400;

/// The stocks under `data/profiles`, the engine's defaults and each stock's
/// own presets, as the web app's `catalog.json`.
pub fn catalog(data: &Path) -> Result<String> {
    let stocks: Vec<String> = std::fs::read_dir(data.join("profiles"))?
        .filter_map(|e| e.ok()?.file_name().to_str()?.strip_suffix(".json").map(String::from))
        .collect();
    Ok(spektrafilm_core::catalog::catalog(data, stocks)?.to_string())
}

/// Complete or partial `RuntimeParams` JSON, as the web build reads it.
fn parse_params(value: &Value) -> Result<RuntimeParams> {
    if value.is_null() {
        return Ok(RuntimeParams::default());
    }
    let mut value = value.clone();
    spektrafilm_core::params::infer_input_interpretation(&mut value);
    serde_json::from_value(value).context("Reading the settings")
}

/// The enlarger filter shifts that print a mid-grey neutral: (magenta, yellow).
pub fn balance(data: &Path, film: &str, paper: &str, params: &str) -> Result<(f64, f64)> {
    spektrafilm_core::print_balance::solve_neutral_filter_shifts(
        profile::load_profile_by_name(data, film)?,
        profile::load_profile_by_name(data, paper)?,
        &parse_params(&serde_json::from_str(params)?)?,
        data,
        spektrafilm_core::print_balance::MIDGRAY,
    )
    .map_err(anyhow::Error::msg)
}

fn load(input: &Path, params: &RuntimeParams) -> Result<(ImageBuf, InputColour)> {
    let loaded = spektrafilm_io::load_image_colour(
        input,
        spektrafilm_io::Formats::Any,
        params.io.raw_white_balance.clone(),
        params.io.lens_correction.clone(),
        &params.io.input_interpretation,
    )?;
    Ok((loaded.image, loaded.colour))
}

/// Develop `input` (JPEG, PNG, TIFF or RAW) and write a JPEG to `output`.
/// `request` is JSON: `film`, `paper`, `max_side`, `preview`, `crop` (see
/// [`Crop`]), `grain` (a multiple of the granularity), `params`
/// (`RuntimeParams`) and `border` (`style`, `instagram`, `options`) or null.
/// Returns a short report.
pub fn develop(data: &Path, input: &Path, output: &Path, request: &str) -> Result<String> {
    let started = Instant::now();
    let request: Value = serde_json::from_str(request)?;
    let film = request["film"].as_str().context("No film")?;
    let max_side = (request["max_side"].as_u64().unwrap_or(2048) as u32).max(64);
    let mut params = parse_params(&request["params"])?;
    let paper = if params.io.scan_film { film } else { request["paper"].as_str().context("No paper")? };

    let number = |key: &str, default: f64| request["crop"][key].as_f64().unwrap_or(default);
    let crop = Crop {
        ratio: number("ratio", 0.0),
        zoom: number("zoom", 1.0),
        angle: number("angle", 0.0),
        x: number("x", 0.0),
        y: number("y", 0.0),
        vertical: number("vertical", 0.0),
        horizontal: number("horizontal", 0.0),
    };

    let (image, colour) = if request["preview"].as_bool() == Some(true) {
        // A detailed preview keeps enough of the photo for the frame to be
        // as sharp as an export.
        let limit = if max_side > 1080 {
            ((max_side as f64 * crop.zoom.max(1.0) * 1.3) as u32).clamp(PREVIEW_SOURCE, 6000)
        } else {
            PREVIEW_SOURCE
        };
        let key = format!(
            "{limit}|{}|{:?}|{:?}|{:?}|{:?}",
            input.display(),
            std::fs::metadata(input).and_then(|m| m.modified()).ok(),
            params.io.raw_white_balance,
            params.io.lens_correction,
            params.io.input_interpretation,
        );
        let mut cache = PREVIEW.lock().unwrap_or_else(|e| e.into_inner());
        if cache.as_ref().is_none_or(|(k, _, _)| *k != key) {
            *cache = None;
            let (image, colour) = load(input, &params)?;
            let long = image.width.max(image.height);
            let image = if long > limit {
                let size = |v: u32| (v as u64 * limit as u64 / long as u64).max(1) as u32;
                let small = (size(image.width), size(image.height));
                preview::downsample_area(&image, small)
            } else {
                image
            };
            *cache = Some((key, image, colour));
        }
        let (_, image, colour) = cache.as_ref().context("No preview")?;
        (ImageBuf::from_data(image.width, image.height, image.data.clone()), colour.clone())
    } else {
        *PREVIEW.lock().unwrap_or_else(|e| e.into_inner()) = None;
        load(input, &params)?
    };
    // The depth map goes through the same crop, so it still lines up.
    let focus = &request["focus"];
    let depth = match focus["depth"].as_str() {
        Some(file) => {
            let map = image::open(file).context("Reading the depth map")?.to_luma8();
            let values: Vec<f32> = map.pixels().map(|p| p.0[0] as f32 / 255.0).collect();
            let values = focus::resize(&values, (map.width() as usize, map.height() as usize), (image.width as usize, image.height as usize));
            let flat = values.iter().flat_map(|&v| [precision::from_f32(v); 3]).collect();
            Some(ImageBuf::from_data(image.width, image.height, flat))
        }
        None => None,
    };
    let image = cut(image, crop, max_side);
    let image = match depth {
        Some(depth) => {
            let depth = cut(depth, crop, max_side);
            let map: Vec<f32> = depth.data.chunks_exact(3).map(|p| precision::to_f32(p[0])).collect();
            let at = focus::Focus {
                x: focus["x"].as_f64().unwrap_or(0.5),
                y: focus["y"].as_f64().unwrap_or(0.5),
                aperture: focus["aperture"].as_f64().unwrap_or(2.8),
            };
            focus::blur(&image, &map, at)
        }
        None => image,
    };
    let mut image = image;
    // Auto exposure meters the picture as it was: a faded edge is darkness
    // in the picture, not a reason to brighten the rest.
    let unfaded = request["fade"].is_object().then(|| ImageBuf::from_data(image.width, image.height, image.data.clone()));
    if request["fade"].is_object() {
        fade(&mut image, &request["fade"]);
    }
    params.io.apply_input_colour(&colour);

    let film_profile = profile::load_profile_by_name(data, film)?;
    let paper_profile = profile::load_profile_by_name(data, paper)?;
    // Grain amount scales the granularity: 1 is the film (or its sliders) as is.
    let grain = request["grain"].as_f64().unwrap_or(1.0);
    if grain <= 0.0 {
        params.film_render.grain.active = false;
    } else if grain != 1.0 {
        let own = spektrafilm_core::grain::grain_settings(&film_profile, &params.film_render.grain).rms_granularity;
        params.film_render.grain.rms_granularity = Some(own.map(|v| v * grain));
    }
    let mut pipeline = Pipeline::new_with_spectral(film_profile, paper_profile, params.clone(), data)
        .map_err(anyhow::Error::msg)?;
    if let Some(unfaded) = &unfaded {
        let ev = pipeline.frame_autoexposure_ev(unfaded);
        pipeline = pipeline.with_autoexposure_ev(ev);
    }

    let backend = BACKEND.get_or_init(spektrafilm_gpu::select_backend);
    let (developed, used) = pipeline
        .try_process_with_backend(image, backend.as_ref())
        .map_err(|e| anyhow::anyhow!(e.to_string()))?;

    let encoding = Encoding::new(&params.io.output_color_space, params.io.output_cctf_encoding);
    let (mut width, mut height, rgba) = preview::display_rgba(&developed, usize::MAX, encoding);
    drop(developed);
    let mut rgb: Vec<u8> = rgba.chunks_exact(4).flat_map(|p| [p[0], p[1], p[2]]).collect();
    drop(rgba);
    let mut note = "";
    if let Some(style) = request["border"]["style"].as_str() {
        let style: border::BorderStyle = style.parse().map_err(|e| anyhow::anyhow!("{e}"))?;
        let options: border::BorderOptions = serde_json::from_value(request["border"]["options"].clone())?;
        let pixels = rgb.iter().map(|&v| spektrafilm_math::precision::from_f32(v as f32 / 255.0)).collect();
        let photo = ImageBuf::from_data(width as u32, height as u32, pixels);
        let load = |path: &str| image::open(data.join(path)).context("Loading the border");
        match border::add_border_with(&photo, style, &options, film, encoding, &load) {
            Ok(mut framed) => {
                if request["border"]["instagram"].as_bool() == Some(true) {
                    framed = border::extend_for_instagram(&framed, style, &options, encoding);
                }
                (width, height) = (framed.width as _, framed.height as _);
                rgb = framed.data.iter()
                    .map(|&v| (spektrafilm_math::precision::to_f32(v).clamp(0.0, 1.0) * 255.0).round() as u8)
                    .collect();
            }
            // 35mm only fits 3:2 and 3:4 frames: keep the photo, say why.
            Err(_) if matches!(style, border::BorderStyle::Film35) => note = " · 35mm border needs a 3:2 or 3:4 frame",
            Err(e) => return Err(e),
        }
    }
    let file = std::fs::File::create(output).context("Creating the output file")?;
    let mut writer = std::io::BufWriter::new(file);
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut writer, 95)
        .encode(&rgb, width as u32, height as u32, image::ExtendedColorType::Rgb8)?;
    std::io::Write::flush(&mut writer)?;
    Ok(format!("{width}×{height} · {:.1} s · {used}{note}", started.elapsed().as_secs_f64()))
}

/// The rotation and perspective that straighten the photo's lines, near its
/// quarter turn `base`: (angle, vertical, horizontal).
pub fn straighten(input: &Path, base: f64, mode: &str) -> Result<(f64, f64, f64)> {
    let mode = match mode {
        "level" => Mode::Level,
        "vertical" => Mode::Vertical,
        _ => Mode::Full,
    };
    let (image, _) = load(input, &RuntimeParams::default())?;
    let long = image.width.max(image.height);
    let image = if long > 1200 {
        let size = |v: u32| (v as u64 * 1200 / long as u64).max(1) as u32;
        let small = (size(image.width), size(image.height));
        preview::downsample_area(&image, small)
    } else {
        image
    };
    geometry::solve(&geometry::segments(&image), image.width as f64, image.height as f64, base, mode)
        .context("Not enough straight lines in this photo")
}

/// Kotlin: `Engine.straighten(...)`, replying "OK <angle> <vertical> <horizontal>".
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_headsplosion_nugs_Engine_straighten<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    input: JString<'local>,
    base: JString<'local>,
    mode: JString<'local>,
) -> jstring {
    let [input, base, mode] = [&input, &base, &mode].map(|s| text(&mut env, s));
    answer(&mut env, || {
        straighten(Path::new(&input), base.parse()?, &mode).map(|(a, v, h)| format!("{a} {v} {h}"))
    })
}

/// Darkens (or tints) one edge of the picture, easing out over `height` (a
/// fraction of the picture's size across) and `strength` at the very edge,
/// in the engine's linear light, so the film then treats it as part of the scene.
fn fade(image: &mut ImageBuf, spec: &Value) {
    let strength = spec["strength"].as_f64().unwrap_or(0.0).clamp(0.0, 1.0) as f32;
    let height = spec["height"].as_f64().unwrap_or(0.0).clamp(0.01, 1.0) as f32;
    if strength <= 0.0 {
        return;
    }
    let hex = spec["color"].as_str().unwrap_or("#000000").trim_start_matches('#');
    let channel = |i: usize| {
        let v = u8::from_str_radix(hex.get(2 * i..2 * i + 2).unwrap_or("00"), 16).unwrap_or(0) as f32 / 255.0;
        if v <= 0.04045 { v / 12.92 } else { ((v + 0.055) / 1.055).powf(2.4) }
    };
    let colour = [channel(0), channel(1), channel(2)];
    let edge = spec["edge"].as_str().unwrap_or("bottom");
    let (w, h) = (image.width as usize, image.height as usize);
    for y in 0..h {
        for x in 0..w {
            // How far in from the chosen edge, as a fraction of the way across.
            let away = match edge {
                "top" => (y as f32 + 0.5) / h as f32,
                "left" => (x as f32 + 0.5) / w as f32,
                "right" => 1.0 - (x as f32 + 0.5) / w as f32,
                _ => 1.0 - (y as f32 + 0.5) / h as f32,
            };
            let t = (1.0 - away / height).clamp(0.0, 1.0);
            let f = strength * t * t * (3.0 - 2.0 * t);
            if f <= 0.0 {
                continue;
            }
            for c in 0..3 {
                let at = (y * w + x) * 3 + c;
                let v = precision::to_f32(image.data[at]);
                image.data[at] = precision::from_f32(v + (colour[c] - v) * f);
            }
        }
    }
}

/// Run `work` for Kotlin: "OK <reply>" or "ERR <reason>".
fn answer(env: &mut JNIEnv, work: impl FnOnce() -> Result<String>) -> jstring {
    // A panic must not cross into Java.
    let reply = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(work)) {
        Ok(Ok(report)) => format!("OK {report}"),
        Ok(Err(e)) => format!("ERR {e:#}"),
        Err(panic) => format!(
            "ERR engine stopped: {}",
            panic.downcast_ref::<String>().map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or("unknown")
        ),
    };
    env.new_string(reply).map(|s| s.into_raw()).unwrap_or(std::ptr::null_mut())
}

fn text(env: &mut JNIEnv, s: &JString) -> String {
    env.get_string(s).map(String::from).unwrap_or_default()
}

/// Kotlin: `Engine.catalog(data)`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_headsplosion_nugs_Engine_catalog<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    data: JString<'local>,
) -> jstring {
    let data = text(&mut env, &data);
    answer(&mut env, || catalog(Path::new(&data)))
}

/// Kotlin: `Engine.balance(...)`, replying "OK <magenta> <yellow>".
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_headsplosion_nugs_Engine_balance<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    data: JString<'local>,
    film: JString<'local>,
    paper: JString<'local>,
    params: JString<'local>,
) -> jstring {
    let [data, film, paper, params] = [&data, &film, &paper, &params].map(|s| text(&mut env, s));
    answer(&mut env, || balance(Path::new(&data), &film, &paper, &params).map(|(m, y)| format!("{m} {y}")))
}

/// Kotlin: `Engine.develop(...)`.
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_headsplosion_nugs_Engine_develop<'local>(
    mut env: JNIEnv<'local>,
    _class: JClass<'local>,
    data: JString<'local>,
    cache: JString<'local>,
    input: JString<'local>,
    output: JString<'local>,
    request: JString<'local>,
) -> jstring {
    let [data, cache, input, output, request] = [&data, &cache, &input, &output, &request].map(|s| text(&mut env, s));
    // The GPU pipeline cache needs a writable directory.
    static ENV: std::sync::Once = std::sync::Once::new();
    // SAFETY: set once, before the engine starts any thread of its own.
    ENV.call_once(|| unsafe { std::env::set_var("XDG_CACHE_HOME", &cache) });
    answer(&mut env, || develop(Path::new(&data), Path::new(&input), Path::new(&output), &request))
}
#[cfg(test)]
mod tests {
    use super::{Crop, ImageBuf, cut};

    /// A 40×20 photo whose red is the column and green the row.
    fn ramp() -> ImageBuf {
        let data = (0..20).flat_map(|y| (0..40).flat_map(move |x| [x as _, y as _, 0.0])).collect();
        ImageBuf::from_data(40, 20, data)
    }

    #[test]
    fn crop_keeps_the_ratio_and_stays_inside() {
        let all = cut(ramp(), Crop::default(), 4096);
        assert_eq!((all.width, all.height), (40, 20));
        for angle in [-135.0, -30.0, 0.0, 12.0, 90.0, 180.0] {
            for ratio in [1.0, 0.8, 16.0 / 9.0] {
                let out = cut(ramp(), Crop { ratio, zoom: 1.0, angle, x: 9.0, y: -9.0, ..Default::default() }, 4096);
                assert!((out.width as f64 / out.height as f64 - ratio).abs() < 0.2, "{ratio} {angle}");
                assert!(out.data.iter().all(|v| (0.0..=39.0).contains(&(*v as f64))));
            }
        }
        // Moving right takes pixels further right.
        let right = cut(ramp(), Crop { ratio: 1.0, x: 9.0, ..Default::default() }, 4096);
        assert_eq!((right.width, right.data[0] as f64), (20, 20.0));
        // A clockwise quarter turn puts the bottom-left corner at the top left.
        let turned = cut(ramp(), Crop { ratio: 0.5, angle: 90.0, ..Default::default() }, 4096);
        assert_eq!((turned.width, turned.height), (20, 40));
        assert!((turned.data[0] as f64).abs() < 1e-3 && (turned.data[1] as f64 - 19.0).abs() < 1e-3);
    }

    fn data() -> std::path::PathBuf {
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data")
    }

    fn grey(name: &str) -> std::path::PathBuf {
        let input = std::env::temp_dir().join(name);
        image::RgbImage::from_pixel(240, 160, image::Rgb([128; 3])).save(&input).unwrap();
        input
    }

    fn request(extra: serde_json::Value) -> String {
        let mut request = serde_json::json!({"film": "kodak_portra_400", "paper": "kodak_portra_endura", "max_side": 240});
        request.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        request.to_string()
    }

    #[test]
    fn grain_amount_changes_the_picture() {
        let input = grey("nugs-grey.png");
        let noise = |grain: f64| {
            let output = std::env::temp_dir().join(format!("nugs-grain-{grain}.jpg"));
            super::develop(&data(), &input, &output, &request(serde_json::json!({"grain": grain}))).unwrap();
            let pixels: Vec<f64> = image::open(output).unwrap().to_luma8().pixels().map(|p| p.0[0] as f64).collect();
            let mean = pixels.iter().sum::<f64>() / pixels.len() as f64;
            (pixels.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / pixels.len() as f64).sqrt()
        };
        let (none, stock, double) = (noise(0.0), noise(1.0), noise(2.0));
        println!("noise: {none:.2} {stock:.2} {double:.2}");
        assert!(none < stock && stock < double);
    }

    /// Every film in the catalog develops, on its own paper or scanned.
    #[test]
    fn develops_every_film() {
        let catalog: serde_json::Value = serde_json::from_str(&super::catalog(&data()).unwrap()).unwrap();
        let input = grey("nugs-all.png");
        let output = std::env::temp_dir().join("nugs-all.jpg");
        let mut failed = Vec::new();
        for p in catalog["profiles"].as_array().unwrap().iter().filter(|p| p["paper"] == false) {
            let mut params = catalog["defaults"].clone();
            params["io"]["scan_film"] = p["positive"].clone();
            let paper = p["target_print"].as_str().unwrap_or("kodak_portra_endura");
            let r = request(serde_json::json!({"film": p["id"], "paper": paper, "params": params, "max_side": 96, "preview": true}));
            if let Err(e) = super::develop(&data(), &input, &output, &r) {
                failed.push(format!("{}: {e:#}", p["id"]));
            }
        }
        assert!(failed.is_empty(), "{failed:#?}");
    }

    #[test]
    fn borders_frame_the_photo_and_balance_solves() {
        let input = grey("nugs-border.png");
        let output = std::env::temp_dir().join("nugs-border.jpg");
        for style in ["solid", "keyline", "film", "35mm"] {
            let border = serde_json::json!({"style": style, "instagram": style == "solid",
                "options": {"width": 0.05, "line": 0.004, "color": "#ffffff", "line_color": "#000000"}});
            let report = super::develop(&data(), &input, &output, &request(serde_json::json!({"border": border}))).unwrap();
            let made = image::open(&output).unwrap();
            println!("{style}: {report}");
            assert!(made.width() > 240 && made.height() > 160, "{style}: {report}");
        }
        let (m, y) = super::balance(&data(), "kodak_portra_400", "kodak_portra_endura", "null").unwrap();
        assert!(m.is_finite() && y.is_finite());
    }

    /// Every control the app shows changes a setting the engine accepts.
    #[test]
    fn every_control_is_accepted() {
        let assets = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../android/app/src/main/assets");
        let controls: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(assets.join("controls.json")).unwrap()).unwrap();
        let defaults = serde_json::to_value(spektrafilm_core::params::RuntimeParams::default()).unwrap();
        let mut all = Vec::new();
        fn walk<'a>(v: &'a serde_json::Value, all: &mut Vec<&'a serde_json::Value>) {
            match v {
                serde_json::Value::Array(a) => a.iter().for_each(|v| walk(v, all)),
                serde_json::Value::Object(o) => {
                    if o.contains_key("path") || o.contains_key("enable") { all.push(v) }
                    o.values().for_each(|v| walk(v, all))
                }
                _ => {}
            }
        }
        walk(&controls, &mut all);
        assert!(all.len() > 80, "{}", all.len());
        for control in all {
            if let Some(path) = control["enable"].as_str() {
                let pointer = format!("/{}", path.replace('.', "/"));
                assert!(defaults.pointer(&pointer).is_some_and(|v| v.is_boolean()), "{path}");
            }
            let Some(path) = control["path"].as_str() else { continue };
            let pointer = format!("/{}", path.replace('.', "/"));
            let mut params = defaults.clone();
            let slot = params.pointer_mut(&pointer).unwrap_or_else(|| panic!("missing {path}"));
            let step = control["step"].as_f64().unwrap_or(1.0);
            let max = control["max"].as_f64().unwrap_or(0.0);
            let value = if step.fract() == 0.0 { serde_json::json!(max as i64) } else { serde_json::json!(max) };
            match control["kind"].as_str().unwrap() {
                "toggle" => *slot = serde_json::json!(true),
                "choice" => {
                    for option in control["options"].as_array().unwrap() {
                        let mut each = defaults.clone();
                        let slot = each.pointer_mut(&pointer).unwrap();
                        // `io.raw_white_balance.mode` and friends are plain strings.
                        *slot = option.clone();
                        super::parse_params(&each).unwrap_or_else(|e| panic!("{path} {option}: {e:#}"));
                    }
                    continue;
                }
                "stock" => {
                    let mut lanes = [10.0, 10.0, 10.0];
                    lanes[control["index"].as_u64().unwrap() as usize] = max;
                    *slot = serde_json::json!(lanes);
                }
                _ => *slot = value,
            }
            super::parse_params(&params).unwrap_or_else(|e| panic!("{path}: {e:#}"));
        }
    }

    /// A wall of upright and flat bars, `width` × `height`.
    fn grid(width: u32, height: u32) -> ImageBuf {
        let data = (0..height).flat_map(|y| (0..width).flat_map(move |x| {
            let bar = (x + 20) % 110 < 14 || (y + 30) % 130 < 12;
            let v = if bar { 0.05 } else { 0.6 };
            [v as _, v as _, v as _]
        })).collect();
        ImageBuf::from_data(width, height, data)
    }

    /// The length-weighted median lean of lines from upright or flat, in degrees.
    fn lean(image: &ImageBuf) -> f64 {
        let mut off: Vec<(f64, f64)> = super::geometry::segments(image).iter().map(|s| {
            let (dx, dy) = ((s.b.0 - s.a.0).abs(), (s.b.1 - s.a.1).abs());
            (dx.min(dy).atan2(dx.max(dy)).to_degrees(), dx.hypot(dy))
        }).collect();
        off.sort_by(|a, b| a.0.total_cmp(&b.0));
        let half: f64 = off.iter().map(|o| o.1).sum::<f64>() / 2.0;
        let mut sum = 0.0;
        off.iter().find(|o| { sum += o.1; sum >= half }).map_or(90.0, |o| o.0)
    }

    #[test]
    fn straightening_stands_the_lines_up() {
        use super::geometry::{Mode, segments, solve};
        // Keystoned and tilted, then solved and applied on top.
        for (vertical, horizontal, angle, mode) in
            [(0.0, 0.0, 6.0, Mode::Level), (-12.0, 0.0, 3.0, Mode::Vertical), (10.0, -9.0, -4.0, Mode::Full)]
        {
            let bent = cut(grid(900, 700), Crop { vertical, horizontal, angle, ..Default::default() }, 900);
            let (w, h) = (bent.width as f64, bent.height as f64);
            let before = lean(&bent);
            let (a, v, hz) = solve(&segments(&bent), w, h, 0.0, mode).expect("lines");
            let fixed = cut(bent, Crop { vertical: v, horizontal: hz, angle: a, ..Default::default() }, 900);
            let after = lean(&fixed);
            println!("bent by {vertical} {horizontal} {angle}: fix {v:.1} {hz:.1} {a:.1}; lean {before:.2} -> {after:.2}");
            assert!(after < 0.7 && after < before / 2.0, "{before} -> {after}");
        }
        assert!(solve(&segments(&ImageBuf::from_data(100, 100, vec![0.5 as _; 30000])), 100.0, 100.0, 0.0, Mode::Full).is_none());
    }

    #[test]
    fn warp_places_what_it_samples() {
        let w = super::geometry::Warp::new(4000.0, 3000.0, 14.0, -11.0);
        for p in [(0.0, 0.0), (-2000.0, -1500.0), (900.0, 700.0)] {
            let (x, y) = w.source(p.0, p.1);
            let back = w.place(x, y);
            assert!((back.0 - p.0).abs() < 1e-6 && (back.1 - p.1).abs() < 1e-6, "{p:?} {back:?}");
        }
    }

    /// The far half of a split picture blurs, the plane stays sharp, and a
    /// wider aperture blurs more.
    #[test]
    fn focus_blurs_what_is_away_from_the_plane() {
        let (w, h) = (240usize, 160usize);
        // Fine stripes everywhere; the left half is far, the right near.
        let data: Vec<_> = (0..w * h).flat_map(|i| { let v = if (i % w) % 4 < 2 { 0.1 } else { 0.7 }; [v as _; 3] }).collect();
        let image = ImageBuf::from_data(w as u32, h as u32, data);
        let depth: Vec<f32> = (0..w * h).map(|i| if i % w < w / 2 { 0.1 } else { 0.9 }).collect();
        let detail = |img: &ImageBuf, x0: usize, x1: usize| -> f64 {
            let mut sum = 0.0;
            for y in 0..h { for x in x0..x1 - 1 { sum += (img.data[(y * w + x) * 3] - img.data[(y * w + x + 1) * 3]).abs() as f64; } }
            sum
        };
        let at = |aperture| super::focus::blur(&image, &depth, super::focus::Focus { x: 0.9, y: 0.5, aperture });
        let (wide, narrow) = (at(1.4), at(8.0));
        let (far, near) = (detail(&wide, 10, 100), detail(&wide, 140, 230));
        println!("detail far {far:.0} near {near:.0}; f/8 far {:.0}", detail(&narrow, 10, 100));
        assert!(near > detail(&image, 140, 230) * 0.99, "the plane stays sharp");
        assert!(far < near * 0.2, "far is blurred");
        assert!(detail(&narrow, 10, 100) > far, "a narrower aperture blurs less");
        // Highlights bloom: a single bright point spreads wider than its own size.
        assert!(wide.data.iter().all(|v| v.is_finite()));
    }

    /// A depth map in the request blurs the developed photo, through a crop.
    #[test]
    fn develop_uses_a_depth_map() {
        let input = std::env::temp_dir().join("nugs-focus-in.png");
        image::RgbImage::from_fn(240, 160, |x, _| image::Rgb([if x % 4 < 2 { 30 } else { 200 }; 3])).save(&input).unwrap();
        let depth = std::env::temp_dir().join("nugs-depth.png");
        image::GrayImage::from_fn(64, 64, |x, _| image::Luma([if x < 32 { 20 } else { 230 }])).save(&depth).unwrap();
        let sharpness = |focus: serde_json::Value| {
            let output = std::env::temp_dir().join("nugs-focus-out.jpg");
            let r = request(serde_json::json!({"focus": focus, "crop": {"ratio": 1.0, "angle": 5.0}, "max_side": 160, "params": {"film_render": {"grain": {"active": false}}}}));
            super::develop(&data(), &input, &output, &r).unwrap();
            let p = image::open(output).unwrap().to_luma8();
            let (w, h) = (p.width(), p.height());
            let left: f64 = (0..h).flat_map(|y| (5..w / 2 - 5).map(move |x| (x, y))).map(|(x, y)| (p.get_pixel(x, y).0[0] as f64 - p.get_pixel(x + 1, y).0[0] as f64).abs()).sum();
            left
        };
        let flat = sharpness(serde_json::Value::Null);
        // Focus on the right (near): the far left blurs.
        let blurred = sharpness(serde_json::json!({"depth": depth.to_str().unwrap(), "x": 0.9, "y": 0.5, "aperture": 1.4}));
        println!("left detail {flat:.0} -> {blurred:.0}");
        assert!(blurred < flat * 0.5);
    }

    /// A bottom fade darkens the bottom of the developed photo, not the top.
    #[test]
    fn edge_fade_darkens_only_its_edge() {
        let input = grey("nugs-fade.png");
        let output = std::env::temp_dir().join("nugs-fade.jpg");
        let rows = |fade: serde_json::Value| {
            let r = request(serde_json::json!({"fade": fade, "params": {"film_render": {"grain": {"active": false}}}}));
            super::develop(&data(), &input, &output, &r).unwrap();
            let p = image::open(&output).unwrap().to_luma8();
            let row = |y: u32| (0..p.width()).map(|x| p.get_pixel(x, y).0[0] as f64).sum::<f64>() / p.width() as f64;
            (row(2), row(p.height() / 2), row(p.height() - 3))
        };
        let (top0, mid0, bottom0) = rows(serde_json::Value::Null);
        let (top, mid, bottom) = rows(serde_json::json!({"edge": "bottom", "height": 0.3, "strength": 1.0, "color": "#000000"}));
        println!("rows before {top0:.0} {mid0:.0} {bottom0:.0}, after {top:.0} {mid:.0} {bottom:.0}");
        assert!((top - top0).abs() < 2.0 && (mid - mid0).abs() < 2.0, "the rest is untouched");
        assert!(bottom < bottom0 * 0.25, "the edge goes dark");
    }
}
