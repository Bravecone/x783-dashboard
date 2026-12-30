//! Built-in wallpaper catalogue (A17 redirect-checked HTTPS-only downloader),
//! 560x170 custom wallpaper image preparation (`wallpaper_image.py`), and
//! 8-step / 5-stage Cloud upload workflow (`cloud/upload.py`).

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, GenericImageView, ImageBuffer, ImageReader, Rgb, RgbImage};
use md5::{Digest as Md5Digest, Md5};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use url::Url;
use x783_core::netpolicy;
use x783_protocol::valid_wallpaper_id;

use crate::account::{AccountApi, CLOUD_SUFFIX, USER_AGENT, X783_PRODUCT_SERIAL, now_epoch_s};
use crate::devices::{MatchedCharger, match_charger};
use crate::error::CloudError;
use crate::gateway::GatewayClient;
use crate::http::{HttpRequest, HttpTransport};

// ----------------------------------------------------------------------------- Built-in catalogue & A17 policy
pub const BUILTIN_IDS: &[&str] = &["FCA4BD", "31F207", "1D451E", "C41073"];
pub const BUILTIN_NAMES: &[(&str, &str)] = &[
    ("FCA4BD", "Depths"),
    ("31F207", "Vastness"),
    ("1D451E", "Serenity"),
    ("C41073", "Rhythm"),
];
pub const CATALOG_HOSTS: &[&str] = &[
    "https://api1.ugreeniot.com",
    "https://api2.ugreeniot.com",
    "https://api3.ugreeniot.com",
];
pub const MAX_REDIRECTS: usize = 3;
pub const MAX_IMAGE_BYTES: usize = 512 * 1024;
pub const CATALOG_MAX_AGE_S: f64 = 7.0 * 24.0 * 3600.0;

pub fn builtin_name(id: &str) -> Option<&'static str> {
    BUILTIN_NAMES
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(id))
        .map(|(_, v)| *v)
}

/// Two more pictures on every list this charger has reported, before the first upload too, each with the built-in one
/// it looks the same as on the screen. They are in no catalogue and stayed through every upload and every reset, so
/// they are not places for an own picture. Where they come from is not known.
pub const EXTRA_COPIES: &[(&str, &str)] = &[("B16A55", "FCA4BD"), ("49B661", "31F207")];

/// The built-in wallpaper that an extra copy looks the same as.
pub fn copy_of(id: &str) -> Option<&'static str> {
    EXTRA_COPIES.iter().find(|(k, _)| k.eq_ignore_ascii_case(id)).map(|(_, v)| *v)
}

/// An own picture: the one an upload replaces.
pub fn is_own_picture(id: &str) -> bool {
    builtin_name(id).is_none() && copy_of(id).is_none()
}

/// Audit A17 URL policy (`wallpapers.py::_safe_url`):
/// strictly `https://`, no userinfo, port None or 443, hostname strictly longer than `.ugreeniot.com`
/// and ending with `.ugreeniot.com`.
pub fn is_safe_ugreen_url(raw: &str) -> bool {
    let Ok(parsed) = Url::parse(raw.trim()) else {
        return false;
    };
    if parsed.scheme() != "https" {
        return false;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return false;
    }
    if let Some(port) = parsed.port()
        && port != 443
    {
        return false;
    }
    let Some(host) = parsed.host_str() else {
        return false;
    };
    let lower = host.to_ascii_lowercase();
    lower.len() > CLOUD_SUFFIX.len() && lower.ends_with(CLOUD_SUFFIX)
}

/// Fetch a UGREEN wallpaper/catalogue resource following at most `MAX_REDIRECTS = 3` hops,
/// re-checking `netpolicy::cloud_allowed()` and [`is_safe_ugreen_url`] on **every** hop (Audit A17).
pub async fn download_checked_ugreen(
    transport: &Arc<dyn HttpTransport>,
    initial_url: &str,
    max_bytes: usize,
) -> Result<Vec<u8>, CloudError> {
    let mut current = Url::parse(initial_url)
        .map_err(|_| CloudError::Permission("invalid wallpaper URL".into()))?;
    if !is_safe_ugreen_url(current.as_str()) {
        return Err(CloudError::Permission(
            "wallpaper URL rejected by A17 HTTPS/host policy".into(),
        ));
    }

    for hop in 0..=MAX_REDIRECTS {
        if !netpolicy::cloud_allowed() {
            return Err(CloudError::Offline);
        }
        let mut req = HttpRequest::get(current.as_str());
        req.timeout_s = 15.0;
        req.headers.insert("Accept".into(), "*/*".into());
        req.headers.insert("User-Agent".into(), USER_AGENT.into());
        req.headers.insert("language".into(), "en".into());

        let resp = transport.request(req).await?;
        if matches!(resp.status, 301 | 302 | 303 | 307 | 308) {
            if hop >= MAX_REDIRECTS {
                return Err(CloudError::Permission("too many redirects".into()));
            }
            let loc = resp
                .header("location")
                .ok_or_else(|| CloudError::Permission("redirect missing Location header".into()))?;
            let resolved = current
                .join(loc)
                .map_err(|_| CloudError::Permission("invalid redirect URL".into()))?;
            if !is_safe_ugreen_url(resolved.as_str()) {
                return Err(CloudError::Permission(
                    "redirect target rejected by A17 HTTPS/host policy".into(),
                ));
            }
            current = resolved;
            continue;
        }

        if resp.status != 200 {
            return Err(CloudError::Service {
                status: resp.status,
                code: 0,
                detail: "wallpaper download failed".into(),
            });
        }
        if resp.body.len() > max_bytes {
            return Err(CloudError::Image("downloaded wallpaper exceeds 512 KiB limit".into()));
        }
        return Ok(resp.body);
    }

    Err(CloudError::Permission("redirect loop detected".into()))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub id: String,
    pub name: String,
    pub url: String,
    pub size: usize,
}

/// Fetch public built-in X783 wallpaper catalogue across [`CATALOG_HOSTS`], enforcing A17 URL validation.
pub async fn fetch_builtin_catalog(
    transport: &Arc<dyn HttpTransport>,
) -> Result<Vec<CatalogEntry>, CloudError> {
    let mut last_err = None;
    for host in CATALOG_HOSTS {
        let url = format!(
            "{host}/app/v1/charger/file/open/getWallPapers?productSerialNo={X783_PRODUCT_SERIAL}&deviceUniqueCode="
        );
        match download_checked_ugreen(transport, &url, 512 * 1024).await {
            Ok(bytes) => {
                let parsed: Value = serde_json::from_slice(&bytes).map_err(|_| {
                    CloudError::Protocol {
                        code: 0,
                        detail: "invalid wallpaper catalog JSON".into(),
                    }
                })?;
                let list = parsed
                    .get("data")
                    .and_then(|d| d.get("resourceWallpaperList"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut entries = Vec::new();
                for (idx, item) in list.iter().enumerate() {
                    let id = item
                        .get("fileNameMd5")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_ascii_uppercase();
                    let img_url = item
                        .get("fileUrl")
                        .or_else(|| item.get("url"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !valid_wallpaper_id(&id) || !is_safe_ugreen_url(img_url) {
                        continue;
                    }
                    let size = item.get("fileSize").and_then(Value::as_u64).unwrap_or(0) as usize;
                    let name = builtin_name(&id)
                        .map(str::to_string)
                        .unwrap_or_else(|| format!("Wallpaper {}", idx + 1));
                    entries.push(CatalogEntry {
                        id,
                        name,
                        url: img_url.to_string(),
                        size,
                    });
                }
                return Ok(entries);
            }
            Err(err) => {
                last_err = Some(err);
            }
        }
    }
    Err(last_err.unwrap_or_else(|| CloudError::Network {
        kind: "CatalogUnavailable".into(),
    }))
}

pub fn download_and_cache_preview_sync_write(
    cache_dir: &Path,
    id: &str,
    jpeg_bytes: &[u8],
    expected_size: usize,
) -> Result<PathBuf, CloudError> {
    if jpeg_bytes.len() < 2 || jpeg_bytes[0] != 0xFF || jpeg_bytes[1] != 0xD8 {
        return Err(CloudError::Image("preview is not a JPEG (missing FF D8)".into()));
    }
    if jpeg_bytes.len() > MAX_IMAGE_BYTES {
        return Err(CloudError::Image("preview exceeds 512 KiB".into()));
    }
    if expected_size > 0 && jpeg_bytes.len() != expected_size {
        return Err(CloudError::Image("preview fileSize mismatch".into()));
    }
    fs::create_dir_all(cache_dir).map_err(|_| CloudError::Image("failed creating cache dir".into()))?;
    let target = cache_dir.join(format!("{id}.jpg"));
    let tmp = cache_dir.join(format!("{id}.jpg.tmp"));
    let mut f = File::create(&tmp).map_err(|_| CloudError::Image("failed writing preview".into()))?;
    f.write_all(jpeg_bytes)
        .and_then(|()| f.flush())
        .and_then(|()| f.sync_all())
        .map_err(|_| CloudError::Image("failed syncing preview".into()))?;
    drop(f);
    fs::rename(&tmp, &target).map_err(|_| CloudError::Image("failed moving preview".into()))?;
    Ok(target)
}

// ----------------------------------------------------------------------------- Custom Wallpaper Image Prep (560x170 -> 170x560)
pub const SCREEN_W: u32 = 560;
pub const SCREEN_H: u32 = 170;
pub const MAX_SOURCE_BYTES: u64 = 40 * 1024 * 1024;
pub const MAX_SOURCE_PIXELS: u64 = 40_000_000;
pub const DECLARED_LIMIT_BYTES: usize = 64 * 1024;
pub const MAX_UPLOAD_BYTES: usize = 256 * 1024;
pub const START_QUALITY: u8 = 100;
pub const MIN_QUALITY: u8 = 35;

/// How a source image is initially scaled into the 560 × 170 charger screen frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WallpaperFitMode {
    /// Fill the entire 560 × 170 screen frame with zero letterbox bars (default).
    #[default]
    Fill,
    /// Fit the entire source image inside 560 × 170 with crisp black letterbox margins.
    Fit,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WallpaperAdjust {
    pub zoom: f64,
    pub angle: f64,
    pub cx: f64,
    pub cy: f64,
}

impl Default for WallpaperAdjust {
    fn default() -> Self {
        Self {
            zoom: 1.0,
            angle: 0.0,
            cx: 0.0,
            cy: 0.0,
        }
    }
}

impl WallpaperAdjust {
    /// Clamp `zoom ∈ [1.0, 8.0]`, wrap `angle ∈ [-180.0, 180.0)`, and clamp `(cx, cy)` so
    /// the rotated 560×170 screen frame is 100% covered with zero blank corners (`Fill` mode).
    pub fn clamped(self, img_w: u32, img_h: u32) -> Self {
        self.clamped_for_fit(img_w, img_h, WallpaperFitMode::Fill)
    }

    /// Clamp adjustment parameters for the requested [`WallpaperFitMode`].
    /// In `Fill` mode, keeps the 560×170 frame 100% covered (no blank corners).
    /// In `Fit` mode, allows positioning the fitted image within the letterboxed bounds
    /// (and panning freely once zoomed past the frame bounds).
    pub fn clamped_for_fit(self, img_w: u32, img_h: u32, fit_mode: WallpaperFitMode) -> Self {
        let zoom = if self.zoom.is_finite() {
            self.zoom.clamp(1.0, 8.0)
        } else {
            1.0
        };
        let mut angle = if self.angle.is_finite() {
            ((self.angle + 180.0).rem_euclid(360.0)) - 180.0
        } else {
            0.0
        };
        if (angle - 180.0).abs() < 1e-9 {
            angle = -180.0;
        }
        let rad = angle.to_radians();
        let c = rad.cos().abs();
        let s = rad.sin().abs();
        let bw = SCREEN_W as f64 * c + SCREEN_H as f64 * s;
        let bh = SCREEN_W as f64 * s + SCREEN_H as f64 * c;
        let iw = img_w.max(1) as f64;
        let ih = img_h.max(1) as f64;
        let base_scale = match fit_mode {
            WallpaperFitMode::Fill => (bw / iw).max(bh / ih),
            WallpaperFitMode::Fit => (bw / iw).min(bh / ih),
        };
        let eff_scale = base_scale * zoom;
        let (max_cx, max_cy) = match fit_mode {
            WallpaperFitMode::Fill => (
                ((iw - bw / eff_scale) * 0.5).max(0.0),
                ((ih - bh / eff_scale) * 0.5).max(0.0),
            ),
            WallpaperFitMode::Fit => (
                ((iw - bw / eff_scale).abs() * 0.5),
                ((ih - bh / eff_scale).abs() * 0.5),
            ),
        };
        let cx = if self.cx.is_finite() {
            self.cx.clamp(-max_cx, max_cx)
        } else {
            0.0
        };
        let cy = if self.cy.is_finite() {
            self.cy.clamp(-max_cy, max_cy)
        } else {
            0.0
        };
        Self {
            zoom,
            angle,
            cx,
            cy,
        }
    }
}

/// Convert a pointer drag delta `(dx_px, dy_px)` inside a crop frame of width `frame_w_px`
/// into an updated, clamped [`WallpaperAdjust`]. Dragging right shifts the visible image right.
pub fn pan_delta_to_source(
    img_w: u32,
    img_h: u32,
    adj: WallpaperAdjust,
    fit_mode: WallpaperFitMode,
    frame_w_px: f64,
    dx_px: f64,
    dy_px: f64,
) -> WallpaperAdjust {
    if !dx_px.is_finite() || !dy_px.is_finite() || frame_w_px <= 1.0 {
        return adj.clamped_for_fit(img_w, img_h, fit_mode);
    }
    let adj = adj.clamped_for_fit(img_w, img_h, fit_mode);
    let rad = adj.angle.to_radians();
    let cos_a = rad.cos();
    let sin_a = rad.sin();
    let bw = SCREEN_W as f64 * cos_a.abs() + SCREEN_H as f64 * sin_a.abs();
    let bh = SCREEN_W as f64 * sin_a.abs() + SCREEN_H as f64 * cos_a.abs();
    let iw = img_w.max(1) as f64;
    let ih = img_h.max(1) as f64;
    let base_scale = match fit_mode {
        WallpaperFitMode::Fill => (bw / iw).max(bh / ih),
        WallpaperFitMode::Fit => (bw / iw).min(bh / ih),
    };
    let eff_scale = base_scale * adj.zoom;
    let px_per_src = eff_scale * (frame_w_px / SCREEN_W as f64);
    if px_per_src <= 1e-6 {
        return adj;
    }
    let ox = -dx_px / px_per_src;
    let oy = -dy_px / px_per_src;
    let d_cx = ox * cos_a - oy * sin_a;
    let d_cy = ox * sin_a + oy * cos_a;
    WallpaperAdjust {
        zoom: adj.zoom,
        angle: adj.angle,
        cx: adj.cx + d_cx,
        cy: adj.cy + d_cy,
    }
    .clamped_for_fit(img_w, img_h, fit_mode)
}

#[derive(Debug, Clone)]
pub struct PreparedWallpaper {
    pub screen_rgb: RgbImage,
    pub stored_jpeg: Vec<u8>,
    pub quality: u8,
    pub md5_hex: String,
    pub over_declared: bool,
}

/// Load a source image from disk with pre-decode byte & pixel caps, flattening alpha over `#000000`.
pub fn load_source_image(path: &Path) -> Result<RgbImage, CloudError> {
    let meta = fs::metadata(path).map_err(|_| CloudError::Image("cannot read image file".into()))?;
    if meta.len() > MAX_SOURCE_BYTES {
        return Err(CloudError::Image("source image exceeds 40 MiB limit".into()));
    }
    let reader = ImageReader::open(path)
        .map_err(|_| CloudError::Image("cannot open image".into()))?
        .with_guessed_format()
        .map_err(|_| CloudError::Image("unsupported image format".into()))?;
    let (w, h) = reader
        .into_dimensions()
        .map_err(|_| CloudError::Image("cannot inspect image dimensions".into()))?;
    if (w as u64) * (h as u64) > MAX_SOURCE_PIXELS {
        return Err(CloudError::Image("source image exceeds 40 MP limit".into()));
    }
    let dyn_img = ImageReader::open(path)
        .map_err(|_| CloudError::Image("cannot reopen image".into()))?
        .with_guessed_format()
        .map_err(|_| CloudError::Image("unsupported image format".into()))?
        .decode()
        .map_err(|_| CloudError::Image("failed decoding image".into()))?;
    Ok(flatten_over_black(&dyn_img))
}

pub fn flatten_over_black(img: &DynamicImage) -> RgbImage {
    let rgba = img.to_rgba8();
    let (w, h) = rgba.dimensions();
    let mut out = ImageBuffer::new(w, h);
    for (x, y, px) in rgba.enumerate_pixels() {
        let a = px[3] as u16;
        let r = ((px[0] as u16 * a) / 255) as u8;
        let g = ((px[1] as u16 * a) / 255) as u8;
        let b = ((px[2] as u16 * a) / 255) as u8;
        out.put_pixel(x, y, Rgb([r, g, b]));
    }
    out
}

/// Render a 560×170 landscape screen preview using bilinear sampling with [`WallpaperAdjust`] (`Fill` mode).
pub fn render_screen_image(src: &RgbImage, adj: WallpaperAdjust) -> RgbImage {
    render_screen_image_fit(src, adj, WallpaperFitMode::Fill)
}

/// Render a 560×170 landscape screen preview using bilinear sampling with [`WallpaperAdjust`]
/// and [`WallpaperFitMode`]. In `Fit` mode, regions outside the source image render solid `#000000`.
pub fn render_screen_image_fit(
    src: &RgbImage,
    adj: WallpaperAdjust,
    fit_mode: WallpaperFitMode,
) -> RgbImage {
    let (iw, ih) = src.dimensions();
    let adj = adj.clamped_for_fit(iw, ih, fit_mode);
    let rad = adj.angle.to_radians();
    let cos_a = rad.cos();
    let sin_a = rad.sin();
    let bw = SCREEN_W as f64 * cos_a.abs() + SCREEN_H as f64 * sin_a.abs();
    let bh = SCREEN_W as f64 * sin_a.abs() + SCREEN_H as f64 * cos_a.abs();
    let base_scale = match fit_mode {
        WallpaperFitMode::Fill => (bw / iw.max(1) as f64).max(bh / ih.max(1) as f64),
        WallpaperFitMode::Fit => (bw / iw.max(1) as f64).min(bh / ih.max(1) as f64),
    };
    let eff_scale = base_scale * adj.zoom;

    let src_cx = (iw as f64) * 0.5 + adj.cx;
    let src_cy = (ih as f64) * 0.5 + adj.cy;
    let dst_cx = (SCREEN_W as f64) * 0.5;
    let dst_cy = (SCREEN_H as f64) * 0.5;
    let max_x = (iw as f64) - 0.5;
    let max_y = (ih as f64) - 0.5;

    let mut out = ImageBuffer::new(SCREEN_W, SCREEN_H);
    for dy in 0..SCREEN_H {
        let oy = (dy as f64 + 0.5 - dst_cy) / eff_scale;
        for dx in 0..SCREEN_W {
            let ox = (dx as f64 + 0.5 - dst_cx) / eff_scale;
            let sx = src_cx + ox * cos_a - oy * sin_a;
            let sy = src_cy + ox * sin_a + oy * cos_a;
            if fit_mode == WallpaperFitMode::Fit
                && (sx < -0.5 || sy < -0.5 || sx > max_x || sy > max_y)
            {
                out.put_pixel(dx, dy, Rgb([0, 0, 0]));
            } else {
                out.put_pixel(dx, dy, sample_bilinear(src, sx, sy));
            }
        }
    }
    out
}

fn sample_bilinear(src: &RgbImage, x: f64, y: f64) -> Rgb<u8> {
    let (w, h) = src.dimensions();
    let x = x.clamp(0.0, (w - 1) as f64);
    let y = y.clamp(0.0, (h - 1) as f64);
    let x0 = x.floor() as u32;
    let y0 = y.floor() as u32;
    let x1 = (x0 + 1).min(w - 1);
    let y1 = (y0 + 1).min(h - 1);
    let fx = x - x0 as f64;
    let fy = y - y0 as f64;
    let p00 = src.get_pixel(x0, y0).0;
    let p10 = src.get_pixel(x1, y0).0;
    let p01 = src.get_pixel(x0, y1).0;
    let p11 = src.get_pixel(x1, y1).0;
    let mut rgb = [0u8; 3];
    for c in 0..3 {
        let top = p00[c] as f64 * (1.0 - fx) + p10[c] as f64 * fx;
        let bot = p01[c] as f64 * (1.0 - fx) + p11[c] as f64 * fx;
        rgb[c] = (top * (1.0 - fy) + bot * fy).round().clamp(0.0, 255.0) as u8;
    }
    Rgb(rgb)
}

/// Rotate 560×170 screen image `-90°` (quarter-turn anticlockwise) to `170×560` stored orientation
/// (`wallpaper_image.py::as_stored`: screen top-right -> file top-left, top-left -> bottom-left).
pub fn as_stored(screen: &RgbImage) -> RgbImage {
    image::imageops::rotate270(screen)
}

/// Rotate 170×560 stored image `+90°` (quarter-turn clockwise) back to `560×170` screen orientation.
pub fn as_screen(stored: &RgbImage) -> RgbImage {
    image::imageops::rotate90(stored)
}

fn encode_jpeg(img: &RgbImage, quality: u8) -> Result<Vec<u8>, CloudError> {
    let mut buf = Vec::new();
    let mut enc = JpegEncoder::new_with_quality(&mut buf, quality);
    enc.encode(img.as_raw(), img.width(), img.height(), image::ExtendedColorType::Rgb8)
        .map_err(|_| CloudError::Image("JPEG encoding failed".into()))?;
    Ok(buf)
}

/// Prepare a 170×560 baseline JPEG within `max_bytes` using binary-search quality `[35..=100]` (`Fill` mode).
pub fn prepare_wallpaper(
    src: &RgbImage,
    adj: WallpaperAdjust,
    keep_under_64k: bool,
) -> Result<PreparedWallpaper, CloudError> {
    prepare_wallpaper_fit(src, adj, WallpaperFitMode::Fill, keep_under_64k)
}

/// Prepare a 170×560 baseline JPEG within `max_bytes` with explicit [`WallpaperFitMode`].
pub fn prepare_wallpaper_fit(
    src: &RgbImage,
    adj: WallpaperAdjust,
    fit_mode: WallpaperFitMode,
    keep_under_64k: bool,
) -> Result<PreparedWallpaper, CloudError> {
    let max_bytes = if keep_under_64k {
        DECLARED_LIMIT_BYTES
    } else {
        MAX_UPLOAD_BYTES
    };
    let screen_rgb = render_screen_image_fit(src, adj, fit_mode);
    let stored = as_stored(&screen_rgb);

    let full = encode_jpeg(&stored, START_QUALITY)?;
    let (best_bytes, best_q) = if full.len() <= max_bytes {
        (full, START_QUALITY)
    } else {
        let mut lo = MIN_QUALITY;
        let mut hi = START_QUALITY - 1;
        let mut best: Option<(Vec<u8>, u8)> = None;
        while lo <= hi {
            let mid = lo + (hi - lo) / 2;
            let cand = encode_jpeg(&stored, mid)?;
            if cand.len() <= max_bytes {
                best = Some((cand, mid));
                lo = mid + 1;
            } else {
                if mid == 0 {
                    break;
                }
                hi = mid - 1;
            }
        }
        best.ok_or_else(|| {
            CloudError::Image(format!(
                "image cannot fit within {} KiB even at quality {MIN_QUALITY}",
                max_bytes / 1024
            ))
        })?
    };

    validate_upload(&best_bytes, max_bytes)?;
    let md5_hex = hex::encode(Md5::digest(&best_bytes));
    let over_declared = best_bytes.len() > DECLARED_LIMIT_BYTES;
    Ok(PreparedWallpaper {
        screen_rgb,
        stored_jpeg: best_bytes,
        quality: best_q,
        md5_hex,
        over_declared,
    })
}

/// Validate upload bytes (`FF D8`, size cap, decodable, exact `170 × 560` dimensions).
pub fn validate_upload(jpeg: &[u8], max_bytes: usize) -> Result<(), CloudError> {
    if jpeg.len() < 2 || jpeg[0] != 0xFF || jpeg[1] != 0xD8 {
        return Err(CloudError::Image("not a valid JPEG (missing SOI FF D8)".into()));
    }
    if jpeg.len() > max_bytes {
        return Err(CloudError::Image("JPEG exceeds upload size limit".into()));
    }
    let decoded = ImageReader::new(Cursor::new(jpeg))
        .with_guessed_format()
        .map_err(|_| CloudError::Image("unrecognized JPEG stream".into()))?
        .decode()
        .map_err(|_| CloudError::Image("corrupt JPEG stream".into()))?;
    let (w, h) = decoded.dimensions();
    if w != SCREEN_H || h != SCREEN_W {
        return Err(CloudError::Image(format!(
            "stored wallpaper must be {SCREEN_H}x{SCREEN_W}, got {w}x{h}"
        )));
    }
    Ok(())
}

// ----------------------------------------------------------------------------- Cloud Upload Job (`cloud/upload.py`)
static ACTIVE_UPLOADS: LazyLock<Mutex<BTreeSet<String>>> =
    LazyLock::new(|| Mutex::new(BTreeSet::new()));

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadStage {
    Uploaded,
    Registered,
    Instructed,
    Acknowledged,
    Installed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StepOutcome {
    Pending,
    Running,
    Done,
    Failed,
    Uncertain,
}

#[derive(Debug, Clone)]
pub struct PreflightResult {
    pub charger: MatchedCharger,
    pub duplicate_id: Option<String>,
    pub stock_ids: Vec<String>,
    pub custom_count: usize,
    pub online: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct UploadOutcome {
    pub wid: String,
    pub stage: UploadStage,
    pub steps: BTreeMap<&'static str, StepOutcome>,
    pub installed: bool,
    pub acknowledged: bool,
    pub error: String,
}

struct ActiveGuard(String);
impl Drop for ActiveGuard {
    fn drop(&mut self) {
        ACTIVE_UPLOADS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&self.0);
    }
}

/// Read-only upload preflight matching `cloud/upload.py::preflight`.
pub async fn upload_preflight(
    api: &AccountApi,
    ble_address: &str,
    jpeg_bytes: &[u8],
    gw: Option<&GatewayClient>,
) -> Result<PreflightResult, CloudError> {
    let devices = api.devices().await?;
    let charger = match_charger(&devices, ble_address)?;
    let lists = api.wallpapers(X783_PRODUCT_SERIAL, &charger.device_code).await?;

    let md5_hex = hex::encode(Md5::digest(jpeg_bytes));
    let md5_b64_lower = STANDARD.encode(Md5::digest(jpeg_bytes)).to_ascii_lowercase();

    let duplicate_id = lists.custom.iter().find_map(|item| {
        let obj = item.as_object()?;
        for key in ["fileMd5", "contentMD5", "md5", "md5sum"] {
            if let Some(val) = obj.get(key).and_then(Value::as_str) {
                let low = val.trim().to_ascii_lowercase();
                if low == md5_hex || low == md5_b64_lower {
                    return obj
                        .get("fileNameMd5")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                }
            }
        }
        None
    });

    let stock_ids = lists
        .stock
        .iter()
        .filter_map(|v| v.get("fileNameMd5").and_then(Value::as_str).map(str::to_string))
        .collect();

    let mut online = charger.online;
    if let Some(gateway) = gw
        && let Ok(st) = gateway.status(&charger.iot_id).await
    {
        online = Some(st == 1);
    }

    Ok(PreflightResult {
        charger,
        duplicate_id,
        stock_ids,
        custom_count: lists.custom.len(),
        online,
    })
}

/// Execute the exact 8-step Cloud custom wallpaper upload & verification workflow.
/// Never applies the wallpaper (`SET 05` is always a separate user-confirmed action).
pub async fn run_wallpaper_upload(
    api: &AccountApi,
    gw: &GatewayClient,
    ble_address: &str,
    expected_charger: &MatchedCharger,
    jpeg_bytes: &[u8],
    list_delay_s: f64,
    verify_delay_s: f64,
) -> Result<UploadOutcome, CloudError> {
    {
        let mut active = ACTIVE_UPLOADS.lock().unwrap_or_else(|e| e.into_inner());
        if !active.insert(expected_charger.device_code.clone()) {
            return Err(CloudError::Busy("a wallpaper upload is already running for this charger".into()));
        }
    }
    let _guard = ActiveGuard(expected_charger.device_code.clone());

    let mut steps = BTreeMap::from([
        ("validate", StepOutcome::Pending),
        ("slot", StepOutcome::Pending),
        ("put", StepOutcome::Pending),
        ("register", StepOutcome::Pending),
        ("listed", StepOutcome::Pending),
        ("instruct", StepOutcome::Pending),
        ("download", StepOutcome::Pending),
        ("verify", StepOutcome::Pending),
    ]);

    // 1. Validate
    validate_upload(jpeg_bytes, MAX_UPLOAD_BYTES)?;
    steps.insert("validate", StepOutcome::Done);

    // 2. Slot
    let md5_hex = hex::encode(Md5::digest(jpeg_bytes));
    let file_name = format!("x783dash_{}_{}.jpg", now_epoch_s() as u64, &md5_hex[..8]);
    let slot = api.upload_slot(&file_name, jpeg_bytes).await?;
    steps.insert("slot", StepOutcome::Done);

    // 3. PUT to presigned object storage
    api.put_file(&slot.upload_url, jpeg_bytes).await?;
    steps.insert("put", StepOutcome::Done);

    // 4. Register (never retried blindly on NetworkError — fall through to `listed`)
    match api
        .register_wallpaper(
            &slot.file_key,
            &file_name,
            &expected_charger.device_code,
            jpeg_bytes,
        )
        .await
    {
        Ok(_) => {
            steps.insert("register", StepOutcome::Done);
        }
        Err(CloudError::Network { .. }) => {
            steps.insert("register", StepOutcome::Uncertain);
        }
        Err(err) => {
            steps.insert("register", StepOutcome::Failed);
            return Err(err);
        }
    }

    // 5. Listed (poll up to 4 times)
    let mut found_wid = String::new();
    let mut found_url = String::new();
    for attempt in 0..4 {
        if attempt > 0 && list_delay_s > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(list_delay_s)).await;
        }
        let lists = api
            .wallpapers(X783_PRODUCT_SERIAL, &expected_charger.device_code)
            .await?;
        let stock_set: BTreeSet<String> = lists
            .stock
            .iter()
            .filter_map(|v| v.get("fileNameMd5").and_then(Value::as_str).map(|s| s.to_ascii_uppercase()))
            .collect();
        if let Some(item) = lists
            .custom
            .iter()
            .find(|v| v.get("fileName").and_then(Value::as_str) == Some(file_name.as_str()))
        {
            let wid = item
                .get("fileNameMd5")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_uppercase();
            let url = item
                .get("fileUrl")
                .or_else(|| item.get("url"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            if valid_wallpaper_id(&wid) && wid != "FFFFFF" && !stock_set.contains(&wid) && !url.is_empty() {
                found_wid = wid;
                found_url = url;
                break;
            }
        }
    }
    if found_wid.is_empty() {
        steps.insert("listed", StepOutcome::Failed);
        return Ok(UploadOutcome {
            wid: String::new(),
            stage: UploadStage::Uploaded,
            steps,
            installed: false,
            acknowledged: false,
            error: "The picture did not appear in the list of your UGREEN account. Try again later.".into(),
        });
    }
    steps.insert("listed", StepOutcome::Done);

    // 6. Verify target right before PIC_data (safety invariant!)
    let fresh_devices = api.devices().await?;
    let fresh_match = match_charger(&fresh_devices, ble_address)?;
    if fresh_match.device_code != expected_charger.device_code
        || fresh_match.iot_id != expected_charger.iot_id
    {
        steps.insert("instruct", StepOutcome::Failed);
        return Err(CloudError::Identity(
            "charger identity changed between preflight and PIC_data send; aborted".into(),
        ));
    }

    match gw.send_picture(&fresh_match.iot_id, &found_url, jpeg_bytes.len(), &found_wid, 0).await {
        Ok(_) => {}
        // The instruction may have arrived: neither a success nor a failure, and it is not sent again
        Err(err) if err.leaves_open() => {
            steps.insert("instruct", StepOutcome::Uncertain);
            return Ok(UploadOutcome {
                wid: found_wid,
                stage: UploadStage::Instructed,
                steps,
                installed: false,
                acknowledged: false,
                error: format!(
                    "Not confirmed: {}. The charger may still fetch the picture; look at its wallpapers in a few minutes.",
                    err.reason()
                ),
            });
        }
        Err(err) => return Err(err),
    }
    steps.insert("instruct", StepOutcome::Done);

    // 7. Watch for EE 07 acknowledgement
    let mut acknowledged = false;
    for attempt in 0..3 {
        if attempt > 0 && verify_delay_s > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(verify_delay_s)).await;
        }
        if let Ok(Some(pt)) = gw.pt_data(&fresh_match.iot_id).await
            && let Some(frame) = pt.frame
            && frame.sof == 0xEE
            && frame.cmd == 0x07
            && !frame.data.is_empty()
        {
            if frame.data[0] == 0 {
                acknowledged = true;
                steps.insert("download", StepOutcome::Done);
                break;
            } else {
                steps.insert("download", StepOutcome::Failed);
                return Ok(UploadOutcome {
                    wid: found_wid,
                    stage: UploadStage::Instructed,
                    steps,
                    installed: false,
                    acknowledged: false,
                    error: format!("The charger refused the picture (number {}). Its wallpapers are unchanged.", frame.data[0]),
                });
            }
        }
    }

    // 8. Verify in charger AA 01 stored list (never claim `Installed` on EE 07 alone!)
    let mut installed = false;
    for attempt in 0..3 {
        if attempt > 0 && verify_delay_s > 0.0 {
            tokio::time::sleep(Duration::from_secs_f64(verify_delay_s)).await;
        }
        if let Ok(Some(reply)) = gw.query(&fresh_match.iot_id, 0x01, 2).await
            && let Ok(st) = x783_protocol::parse_state_frame(&reply.frame, reply.reply_time_s)
            && st
                .screensaver
                .as_ref()
                .is_some_and(|sc| sc.stored.iter().any(|w| w.eq_ignore_ascii_case(&found_wid)))
        {
            installed = true;
            steps.insert("verify", StepOutcome::Done);
            break;
        }
    }

    if installed {
        Ok(UploadOutcome {
            wid: found_wid,
            stage: UploadStage::Installed,
            steps,
            installed: true,
            acknowledged,
            error: String::new(),
        })
    } else if acknowledged {
        steps.insert("verify", StepOutcome::Uncertain);
        Ok(UploadOutcome {
            wid: found_wid,
            stage: UploadStage::Acknowledged,
            steps,
            installed: false,
            acknowledged: true,
            error: String::new(),
        })
    } else {
        steps.insert("download", StepOutcome::Uncertain);
        steps.insert("verify", StepOutcome::Uncertain);
        Ok(UploadOutcome {
            wid: found_wid,
            stage: UploadStage::Instructed,
            steps,
            installed: false,
            acknowledged: false,
            error: String::new(),
        })
    }
}
