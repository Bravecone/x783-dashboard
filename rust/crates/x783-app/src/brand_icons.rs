//! Native application identity icons (Matrix Core, Kinetic Arc, Pulse Rail)
//! reused from R5.3.2, the tray icon states drawn from them on whole pixels, and
//! straight-RGBA8 output for live Win32 `WM_SETICON` title bar + taskbar updates.

use image::RgbaImage;
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};
use tiny_skia::{
    Color, FillRule, GradientStop, LineCap, LinearGradient, Paint, PathBuilder, Pixmap, Point,
    SpreadMode, Stroke, Transform,
};

use crate::appearance::AppIconChoice;
use crate::graphics::UiHealth;
use crate::power_viz::IDLE_WATTS;

#[inline]
fn solid(r: u8, g: u8, b: u8, a: u8) -> Paint<'static> {
    let mut p = Paint::default();
    p.set_color(Color::from_rgba8(r, g, b, a));
    p.anti_alias = true;
    p
}

fn fill_rrect(pm: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, r: f32, paint: &Paint) {
    if w <= 0.4 || h <= 0.4 {
        return;
    }
    let r = r.min(w * 0.5).min(h * 0.5);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    if let Some(path) = pb.finish() {
        pm.fill_path(&path, paint, FillRule::Winding, Transform::identity(), None);
    }
}

#[allow(clippy::too_many_arguments)]
fn stroke_rrect(
    pm: &mut Pixmap,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    r: f32,
    paint: &Paint,
    width: f32,
) {
    if w <= 1.0 || h <= 1.0 {
        return;
    }
    let r = r.min(w * 0.5).min(h * 0.5);
    let mut pb = PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.quad_to(x + w, y, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.quad_to(x + w, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.quad_to(x, y + h, x, y + h - r);
    pb.line_to(x, y + r);
    pb.quad_to(x, y, x + r, y);
    pb.close();
    if let Some(path) = pb.finish() {
        pm.stroke_path(
            &path,
            paint,
            &Stroke {
                width,
                ..Stroke::default()
            },
            Transform::identity(),
            None,
        );
    }
}

fn build_arc(
    cx: f32,
    cy: f32,
    r: f32,
    start_deg: f32,
    end_deg: f32,
    steps: usize,
) -> Option<tiny_skia::Path> {
    if steps == 0 || (end_deg - start_deg).abs() < 0.05 {
        return None;
    }
    let mut pb = PathBuilder::new();
    for i in 0..=steps {
        let deg = start_deg + (end_deg - start_deg) * (i as f32 / steps as f32);
        let rad = deg.to_radians();
        let x = cx + r * rad.cos();
        let y = cy + r * rad.sin();
        if i == 0 {
            pb.move_to(x, y);
        } else {
            pb.line_to(x, y);
        }
    }
    pb.finish()
}

fn draw_obsidian_tile(pm: &mut Pixmap, size: u32, rim_rgb: (u8, u8, u8)) {
    let s = size as f32;
    let inset = (s * 0.045).max(0.5);
    let box_s = s - inset * 2.0;
    let rad = s * 0.22;

    let bg_paint = Paint {
        anti_alias: true,
        shader: LinearGradient::new(
            Point::from_xy(inset, inset),
            Point::from_xy(s - inset, s - inset),
            vec![
                GradientStop::new(0.0, Color::from_rgba8(24, 33, 48, 255)),
                GradientStop::new(0.55, Color::from_rgba8(13, 18, 28, 255)),
                GradientStop::new(1.0, Color::from_rgba8(9, 13, 21, 255)),
            ],
            SpreadMode::Pad,
            Transform::identity(),
        )
        .unwrap(),
        ..Default::default()
    };
    fill_rrect(pm, inset, inset, box_s, box_s, rad, &bg_paint);

    let rim_w = (s * 0.042).max(1.0);
    stroke_rrect(
        pm,
        inset + rim_w * 0.45,
        inset + rim_w * 0.45,
        box_s - rim_w * 0.9,
        box_s - rim_w * 0.9,
        (rad - rim_w * 0.4).max(2.0),
        &solid(rim_rgb.0, rim_rgb.1, rim_rgb.2, 210),
        rim_w,
    );
}

/// Render the brand mark of an application icon.
pub fn render_icon_pixmap(choice: AppIconChoice, size: u32) -> Pixmap {
    let sz = size.max(16);
    let mut pm = Pixmap::new(sz, sz).unwrap();
    let s = sz as f32;
    let accent = (16, 217, 142);
    let rim = (54, 72, 96);

    match choice {
        AppIconChoice::MatrixCore => {
            draw_obsidian_tile(&mut pm, sz, rim);

            let grid_n: usize = if sz <= 18 { 3 } else { 5 };
            let margin = s * 0.17;
            let gap = (s * 0.045).max(1.0);
            let cell = ((s - margin * 2.0 - gap * (grid_n - 1) as f32) / grid_n as f32).max(2.0);
            let cr = (cell * 0.20).max(0.5);

            for r in 0..grid_n {
                for c in 0..grid_n {
                    let x = margin + c as f32 * (cell + gap);
                    let y = margin + r as f32 * (cell + gap);

                    let center = grid_n / 2;
                    let is_center = r == center && c == center;
                    let is_diag = r == c || (r + c == grid_n - 1);
                    let is_cross_mid = (r == center && (c == 1 || c + 2 == grid_n))
                        || (c == center && (r == 1 || r + 2 == grid_n));
                    let col = if is_center {
                        (236, 253, 245)
                    } else if is_diag {
                        if r < center {
                            (56, 189, 248)
                        } else {
                            (16, 217, 142)
                        }
                    } else if is_cross_mid {
                        (26, 98, 108)
                    } else {
                        (26, 35, 50)
                    };
                    fill_rrect(&mut pm, x, y, cell, cell, cr, &solid(col.0, col.1, col.2, 255));
                }
            }
        }

        AppIconChoice::KineticArc => {
            draw_obsidian_tile(&mut pm, sz, rim);
            let cx = s * 0.5;
            let cy = s * 0.5;
            let r = s * 0.325;
            let sw = (s * 0.105).max(2.0);
            let start = 135.0f32;
            let sweep = 270.0f32;

            if let Some(tr) = build_arc(cx, cy, r, start, start + sweep, 32) {
                pm.stroke_path(
                    &tr,
                    &solid(34, 45, 62, 255),
                    &Stroke {
                        width: sw,
                        line_cap: LineCap::Round,
                        ..Stroke::default()
                    },
                    Transform::identity(),
                    None,
                );
            }

            let segs: [(f32, f32, (u8, u8, u8)); 3] = [
                (0.0, 0.44, (16, 217, 142)),
                (0.47, 0.74, (56, 189, 248)),
                (0.77, 0.94, (167, 139, 250)),
            ];
            for (a0, a1, rgb) in segs {
                if let Some(sp) = build_arc(cx, cy, r, start + sweep * a0, start + sweep * a1, 16) {
                    pm.stroke_path(
                        &sp,
                        &solid(rgb.0, rgb.1, rgb.2, 255),
                        &Stroke {
                            width: sw,
                            line_cap: LineCap::Round,
                            ..Stroke::default()
                        },
                        Transform::identity(),
                        None,
                    );
                }
            }

            let pill_w = s * 0.34;
            let pill_h = (s * 0.16).max(3.0);
            let px = cx - pill_w * 0.5;
            let py = cy - pill_h * 0.5;
            stroke_rrect(
                &mut pm,
                px,
                py,
                pill_w,
                pill_h,
                pill_h * 0.5,
                &solid(accent.0, accent.1, accent.2, 255),
                (s * 0.055).max(1.2),
            );
            let tw = pill_w * 0.52;
            let th = (s * 0.048).max(1.0);
            fill_rrect(
                &mut pm,
                cx - tw * 0.5,
                cy - th * 0.5,
                tw,
                th,
                th * 0.5,
                &solid(240, 249, 255, 240),
            );
        }

        AppIconChoice::PulseRail => {
            draw_obsidian_tile(&mut pm, sz, rim);

            let pad_x = s * 0.18;
            let gap = s * 0.085;
            let bar_w = (s - pad_x * 2.0 - gap * 2.0) / 3.0;
            let base_y = s * 0.82;
            let max_h = s * 0.60;
            let rr = (bar_w * 0.26).max(1.0);

            for i in 0..3 {
                let bx = pad_x + i as f32 * (bar_w + gap);
                fill_rrect(&mut pm, bx, base_y - max_h, bar_w, max_h, rr, &solid(26, 34, 49, 255));
            }

            let rails: [(f32, (u8, u8, u8)); 3] = [
                (0.52, (16, 217, 142)),
                (0.78, (56, 189, 248)),
                (1.00, (167, 139, 250)),
            ];

            for (i, (frac, rgb)) in rails.iter().enumerate() {
                let bx = pad_x + i as f32 * (bar_w + gap);
                let bh = (max_h * frac).max(bar_w * 0.7);
                let by = base_y - bh;
                fill_rrect(&mut pm, bx, by, bar_w, bh, rr, &solid(rgb.0, rgb.1, rgb.2, 255));
                if sz >= 24 {
                    fill_rrect(
                        &mut pm,
                        bx + bar_w * 0.16,
                        by + (s * 0.025).max(1.0),
                        bar_w * 0.68,
                        (s * 0.04).max(1.0),
                        1.0,
                        &solid(255, 255, 255, 135),
                    );
                }
            }
        }
    }

    pm
}

/// How much of the charger's output a tray icon shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayLoad {
    Idle,
    Low,
    Medium,
    High,
}

impl TrayLoad {
    pub fn of(watts: f32) -> Self {
        match watts {
            w if w <= IDLE_WATTS => Self::Idle,
            w if w < 110.0 => Self::Low,
            w if w < 225.0 => Self::Medium,
            _ => Self::High,
        }
    }
}

type Rgb = (u8, u8, u8);

/// Fill a rectangle of whole pixels, so its edges stay sharp at every size.
fn block(pm: &mut Pixmap, x: i32, y: i32, w: i32, h: i32, rgb: Rgb) {
    let Some(rect) = tiny_skia::Rect::from_xywh(x as f32, y as f32, w as f32, h as f32) else { return };
    let mut paint = solid(rgb.0, rgb.1, rgb.2, 255);
    paint.anti_alias = false;
    pm.fill_rect(rect, &paint, Transform::identity(), None);
}

/// Render a tray icon at its native size. The load lights one, two or three steps of the family's
/// mark; every other state replaces the load by a sign of its own, so no state relies on colour.
pub fn render_tray_pixmap(choice: AppIconChoice, size: u32, watts: f32, health: UiHealth) -> Pixmap {
    const TILE: Rgb = (15, 21, 29);
    const OFF: Rgb = (66, 80, 93);
    const SIGN: Rgb = (240, 246, 250);
    let sz = size.max(16);
    let n = sz as i32;
    let s = sz as f32;
    let px = |f: f32| (s * f).round() as i32;
    let mut pm = Pixmap::new(sz, sz).unwrap();

    let (on, rim) = match health {
        UiHealth::Live => ((64, 226, 164), (62, 78, 92)),
        UiHealth::Stale => ((248, 180, 64), (150, 104, 34)),
        UiHealth::Paused => ((104, 98, 184), (112, 106, 196)),
        UiHealth::Unavailable => (OFF, (176, 52, 74)),
        UiHealth::Connecting | UiHealth::Disconnected => (OFF, (62, 78, 92)),
    };
    let steps = match health {
        UiHealth::Live | UiHealth::Stale => TrayLoad::of(watts) as i32,
        UiHealth::Paused => 3,
        _ => 0,
    };
    let line = px(1.0 / 24.0).max(1);
    let edge = line as f32;
    let radius = s * 0.2;
    fill_rrect(&mut pm, 0.0, 0.0, s, s, radius, &solid(rim.0, rim.1, rim.2, 255));
    fill_rrect(
        &mut pm,
        edge,
        edge,
        s - edge * 2.0,
        s - edge * 2.0,
        radius - edge,
        &solid(TILE.0, TILE.1, TILE.2, 255),
    );

    // Three columns of even width stay centred on an even icon
    let col = 2 * px(0.085).max(1);
    let gap = ((px(0.7) - col * 3) / 2).max(1);
    let left = (n - col * 3 - gap * 2) / 2;
    let full = n - left * 2;
    let lit = |i: i32| if i < steps { on } else { OFF };
    match choice {
        AppIconChoice::PulseRail => {
            for i in 0..3 {
                let h = [full * 3 / 8, full * 11 / 16, full][i as usize];
                block(&mut pm, left + i * (col + gap), left + full - h, col, h, lit(i));
            }
        }
        AppIconChoice::MatrixCore => {
            for (row, i) in (0..3).flat_map(|r| (0..3).map(move |i| (r, i))) {
                let (x, y) = (left + i * (col + gap), left + (2 - row) * (col + gap));
                block(&mut pm, x, y, col, col, lit(row));
            }
        }
        AppIconChoice::KineticArc => {
            let width = px(0.13).max(2) as f32;
            for i in 0..3 {
                let from = 135.0 + i as f32 * 94.0;
                if let Some(arc) = build_arc(s * 0.5, s * 0.53, s * 0.33, from, from + 82.0, 16) {
                    let rgb = lit(i);
                    let stroke = Stroke { width, ..Stroke::default() };
                    let paint = solid(rgb.0, rgb.1, rgb.2, 255);
                    pm.stroke_path(&arc, &paint, &stroke, Transform::identity(), None);
                }
            }
            if matches!(health, UiHealth::Live) {
                block(&mut pm, n / 2 - col / 2, n / 2, col, col, if steps > 0 { SIGN } else { OFF });
            }
        }
    }

    // The sign stands on a clear margin of the tile colour
    let unit = px(1.0 / 8.0).max(2);
    let half = unit / 2;
    let mid = n / 2;
    let mut line_sign = |lines: &[[f32; 4]], rgb: Rgb| {
        let mut pb = PathBuilder::new();
        for [x0, y0, x1, y1] in lines {
            pb.move_to(s * x0, s * y0);
            pb.line_to(s * x1, s * y1);
        }
        let Some(path) = pb.finish() else { return };
        for (width, c) in [(s * 0.29, TILE), (s * 0.115, rgb)] {
            let stroke = Stroke { width, ..Stroke::default() };
            pm.stroke_path(&path, &solid(c.0, c.1, c.2, 255), &stroke, Transform::identity(), None);
        }
    };
    match health {
        UiHealth::Live => {}
        UiHealth::Disconnected => line_sign(&[[0.2, 0.8, 0.8, 0.2]], (196, 206, 216)),
        UiHealth::Unavailable => {
            line_sign(&[[0.27, 0.27, 0.73, 0.73], [0.27, 0.73, 0.73, 0.27]], (255, 104, 124));
        }
        UiHealth::Paused => {
            let h = unit * 3;
            block(&mut pm, mid - unit - half - line, mid - half * 3 - line, unit * 3 + line * 2, h + line * 2, TILE);
            block(&mut pm, mid - unit - half, mid - half * 3, unit, h, SIGN);
            block(&mut pm, mid + half, mid - half * 3, unit, h, SIGN);
        }
        UiHealth::Connecting => {
            let step = unit + (unit / 2).max(1);
            let x0 = mid - step - half;
            block(&mut pm, x0 - line, mid - half - line, step * 2 + unit + line * 2, unit + line * 2, TILE);
            for i in 0..3 {
                block(&mut pm, x0 + i * step, mid - half, unit, unit, SIGN);
            }
        }
        // An exclamation mark: above the first bar of Pulse Rail, otherwise in the middle
        UiHealth::Stale => {
            let (x, y) = match choice {
                AppIconChoice::PulseRail => (left + col / 2 - half, left - line),
                _ => (mid - half, mid - unit - half),
            };
            let bar = unit + half;
            block(&mut pm, x - line, y - line, unit + line * 2, bar + line + unit + line * 2, TILE);
            block(&mut pm, x, y, unit, bar, SIGN);
            block(&mut pm, x, y + bar + line, unit, (unit * 2 / 3).max(1), SIGN);
        }
    }
    pm
}

pub fn pixmap_to_slint_image(pm: &Pixmap) -> Image {
    let mut buf = SharedPixelBuffer::<Rgba8Pixel>::new(pm.width(), pm.height());
    buf.make_mut_bytes().copy_from_slice(pm.data());
    Image::from_rgba8_premultiplied(buf)
}

/// Convert premultiplied `tiny-skia` `Pixmap` to straight RGBA8 `RgbaImage` (for Win32 HICON).
pub fn pixmap_to_straight_rgba(pm: &Pixmap) -> RgbaImage {
    let mut raw = pm.data().to_vec();
    for px in raw.as_chunks_mut::<4>().0 {
        let a = px[3];
        if a > 0 && a < 255 {
            let af = a as f32 / 255.0;
            px[0] = ((px[0] as f32 / af).round()).clamp(0.0, 255.0) as u8;
            px[1] = ((px[1] as f32 / af).round()).clamp(0.0, 255.0) as u8;
            px[2] = ((px[2] as f32 / af).round()).clamp(0.0, 255.0) as u8;
        }
    }
    RgbaImage::from_raw(pm.width(), pm.height(), raw).expect("valid pixmap size")
}

pub fn render_brand_icon_image(choice: AppIconChoice, size: u32) -> Image {
    let pm = render_icon_pixmap(choice, size);
    pixmap_to_slint_image(&pm)
}

pub fn render_dynamic_tray_image(
    choice: AppIconChoice,
    size: u32,
    watts: f32,
    health: UiHealth,
) -> Image {
    let pm = render_tray_pixmap(choice, size, watts, health);
    pixmap_to_slint_image(&pm)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every state must be told apart at every native size, without its colours.
    #[test]
    fn tray_states_differ_in_brightness_alone() {
        const STATES: [(f32, UiHealth); 9] = [
            (0.0, UiHealth::Live),
            (45.0, UiHealth::Live),
            (150.0, UiHealth::Live),
            (280.0, UiHealth::Live),
            (45.0, UiHealth::Stale),
            (0.0, UiHealth::Paused),
            (0.0, UiHealth::Unavailable),
            (0.0, UiHealth::Connecting),
            (0.0, UiHealth::Disconnected),
        ];
        for choice in AppIconChoice::ALL {
            for size in [16, 20, 24, 32, 40, 48, 64] {
                let grey: Vec<Vec<i32>> = STATES
                    .iter()
                    .map(|&(watts, health)| {
                        let pm = render_tray_pixmap(choice, size, watts, health);
                        assert_eq!((pm.width(), pm.height()), (size, size));
                        let luma = |p: &tiny_skia::PremultipliedColorU8| {
                            (i32::from(p.red()) * 299 + i32::from(p.green()) * 587 + i32::from(p.blue()) * 114) / 1000
                        };
                        pm.pixels().iter().map(luma).collect()
                    })
                    .collect();
                for (i, a) in grey.iter().enumerate() {
                    for (j, b) in grey.iter().enumerate().skip(i + 1) {
                        let changed = a.iter().zip(b).filter(|(x, y)| (*x - *y).abs() > 40).count();
                        assert!(changed * 85 >= a.len(), "{choice:?} {size}px: {:?} and {:?}", STATES[i], STATES[j]);
                    }
                }
            }
        }
    }

    #[test]
    fn the_load_changes_the_tray_icon_only_between_levels() {
        assert_eq!(TrayLoad::of(0.0), TrayLoad::Idle);
        assert_eq!(TrayLoad::of(0.4), TrayLoad::Low);
        assert_eq!(TrayLoad::of(110.0), TrayLoad::Medium);
        assert_eq!(TrayLoad::of(225.0), TrayLoad::High);
        let a = render_tray_pixmap(AppIconChoice::PulseRail, 16, 20.0, UiHealth::Live);
        let b = render_tray_pixmap(AppIconChoice::PulseRail, 16, 90.0, UiHealth::Live);
        assert_eq!(a.data(), b.data());
    }
}

#[cfg(test)]
mod program_icon {
    use super::*;

    const FILE: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/assets/x783.ico");

    /// The default icon of the app in all sizes Windows asks for, each as a PNG.
    fn icon_file() -> Vec<u8> {
        let sizes = [16u32, 20, 24, 32, 40, 48, 64, 256];
        let mut head = vec![0, 0, 1, 0, sizes.len() as u8, 0];
        let mut body: Vec<u8> = Vec::new();
        for size in sizes {
            let mut png = std::io::Cursor::new(Vec::new());
            pixmap_to_straight_rgba(&render_icon_pixmap(AppIconChoice::MatrixCore, size)).write_to(&mut png, image::ImageFormat::Png).unwrap();
            let png = png.into_inner();
            let at = 6 + 16 * sizes.len() + body.len();
            head.extend([size as u8, size as u8, 0, 0, 1, 0, 32, 0]);
            head.extend((png.len() as u32).to_le_bytes());
            head.extend((at as u32).to_le_bytes());
            body.extend(png);
        }
        [head, body].concat()
    }

    #[test]
    #[ignore = "writes assets/x783.ico after a change of the icon"]
    fn write_program_icon() {
        std::fs::create_dir_all(concat!(env!("CARGO_MANIFEST_DIR"), "/assets")).unwrap();
        std::fs::write(FILE, icon_file()).unwrap();
    }

    #[test]
    fn the_program_icon_is_the_default_icon_of_the_app() {
        assert!(std::fs::read(FILE).unwrap() == icon_file(), "run write_program_icon");
    }
}
