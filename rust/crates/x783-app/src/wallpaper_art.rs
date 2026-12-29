//! This app's own drawings for the four built-in wallpapers, shown while UGREEN's pictures are not on the PC.
//!
//! Independent vector compositions on the same subjects, drawn at the size of the charger's screen. They contain nothing of
//! the originals. They exist in memory only: no file is written, so none can be chosen for an upload, and selecting a
//! built-in wallpaper sends its id, never a picture. The middle stays dark enough for the white clock.

use image::RgbImage;
use tiny_skia::{
    Color, FillRule, GradientStop, LinearGradient, Paint, Path, PathBuilder, Pixmap, Point, RadialGradient, Shader,
    SpreadMode, Stroke, Transform,
};

pub const WIDTH: u32 = 560;
pub const HEIGHT: u32 = 170;
const W: f32 = WIDTH as f32;
const H: f32 = HEIGHT as f32;

/// The drawing of a built-in wallpaper by its id, `None` for any other id.
pub fn illustration(id: &str) -> Option<RgbImage> {
    let mut pm = Pixmap::new(WIDTH, HEIGHT)?;
    match x783_cloud::builtin_name(id)? {
        "Depths" => depths(&mut pm),
        "Vastness" => vastness(&mut pm),
        "Serenity" => serenity(&mut pm),
        "Rhythm" => rhythm(&mut pm),
        _ => return None,
    }
    // Every drawing starts with an opaque background, so premultiplied and plain colours are the same
    RgbImage::from_raw(WIDTH, HEIGHT, pm.data().as_chunks::<4>().0.iter().flat_map(|p| [p[0], p[1], p[2]]).collect())
}

fn rgba(rgb: u32, alpha: f32) -> Color {
    let part = |shift: u32| ((rgb >> shift) & 255) as f32 / 255.0;
    Color::from_rgba(part(16), part(8), part(0), alpha.clamp(0.0, 1.0)).unwrap_or(Color::BLACK)
}

fn stops(list: &[(f32, u32, f32)]) -> Vec<GradientStop> {
    list.iter().map(|&(at, rgb, alpha)| GradientStop::new(at, rgba(rgb, alpha))).collect()
}

fn paint(shader: Shader) -> Paint {
    Paint { shader, anti_alias: true, ..Paint::default() }
}

fn down(list: &[(f32, u32, f32)]) -> Paint<'static> {
    let shader = LinearGradient::new(Point::zero(), Point::from_xy(0.0, H), stops(list), SpreadMode::Pad, Transform::identity());
    paint(shader.unwrap_or(Shader::SolidColor(Color::BLACK)))
}

fn around(x: f32, y: f32, r: f32, list: &[(f32, u32, f32)], shape: Transform) -> Paint<'static> {
    let c = Point::from_xy(x, y);
    paint(RadialGradient::new(c, 0.0, c, r, stops(list), SpreadMode::Pad, shape).unwrap_or(Shader::SolidColor(Color::TRANSPARENT)))
}

fn fill(pm: &mut Pixmap, path: Option<Path>, paint: &Paint) {
    if let Some(p) = path {
        pm.fill_path(&p, paint, FillRule::Winding, Transform::identity(), None);
    }
}

fn everywhere(pm: &mut Pixmap, paint: &Paint) {
    if let Some(all) = tiny_skia::Rect::from_xywh(0.0, 0.0, W, H) {
        pm.fill_rect(all, paint, Transform::identity(), None);
    }
}

/// A soft light, stretched by `sx` and `sy` around its middle.
fn glow(pm: &mut Pixmap, x: f32, y: f32, r: f32, (sx, sy): (f32, f32), rgb: u32, alpha: f32) {
    let shape = Transform::from_translate(-x, -y).post_scale(sx, sy).post_translate(x, y);
    everywhere(pm, &around(x, y, r, &[(0.0, rgb, alpha), (0.25, rgb, alpha * 0.66), (0.5, rgb, alpha * 0.26), (0.75, rgb, alpha * 0.06), (1.0, rgb, 0.0)], shape));
}

/// Always the same sequence, so that a drawing never changes.
struct Dice(u32);

impl Dice {
    fn roll(&mut self) -> f32 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 17;
        self.0 ^= self.0 << 5;
        (self.0 >> 8) as f32 / (1u32 << 24) as f32
    }
}

fn dot(pm: &mut Pixmap, x: f32, y: f32, r: f32, rgb: u32, alpha: f32) {
    fill(pm, PathBuilder::from_circle(x, y, r), &paint(Shader::SolidColor(rgba(rgb, alpha))));
}

/// How much of its strength a detail keeps at this place: little behind the clock in the middle.
fn beside_clock(x: f32) -> f32 {
    0.34 + 0.66 * ((x - W / 2.0).abs() / 150.0).min(1.0)
}

/// A field of particles that drift past in three waves.
fn depths(pm: &mut Pixmap) {
    everywhere(pm, &down(&[(0.0, 0x03100d, 1.0), (0.55, 0x062a21, 1.0), (1.0, 0x020b09, 1.0)]));
    glow(pm, 86.0, 118.0, 150.0, (1.5, 0.62), 0x0f9d74, 0.34);
    glow(pm, 486.0, 48.0, 150.0, (1.4, 0.6), 0x12b886, 0.30);
    let mut dice = Dice(0x7831);
    for i in 0..620 {
        let x = dice.roll() * W;
        let wave = i % 3;
        let middle = 44.0 + 40.0 * wave as f32 + 20.0 * (x / 88.0 + wave as f32 * 1.9).sin();
        // Two rolls make most of them stay close to their wave
        let y = middle + (dice.roll() + dice.roll() - 1.0) * 46.0;
        let near = dice.roll().powi(3);
        let strength = (0.22 + 0.7 * dice.roll()) * beside_clock(x);
        let rgb = if dice.roll() > 0.82 { 0xb8ffe4 } else { 0x2fd6a0 };
        if near > 0.62 {
            glow(pm, x, y, 7.0 * near, (1.0, 1.0), 0x34e0ab, 0.4 * strength);
        }
        dot(pm, x, y, 0.45 + 1.25 * near, rgb, strength);
    }
}

/// A planet on the right, lit along its left side, with a veil of light drifting towards it.
fn vastness(pm: &mut Pixmap) {
    everywhere(pm, &down(&[(0.0, 0x02090a, 1.0), (1.0, 0x031413, 1.0)]));
    glow(pm, 70.0, 22.0, 170.0, (1.25, 0.5), 0x0e8f7c, 0.40);
    glow(pm, 170.0, 158.0, 130.0, (1.9, 0.36), 0x0a6f58, 0.42);
    glow(pm, 18.0, 84.0, 80.0, (1.1, 0.8), 0x37d9b0, 0.16);
    let mut dice = Dice(0x5151);
    for _ in 0..90 {
        let (x, y) = (dice.roll() * W, dice.roll() * H);
        dot(pm, x, y, 0.35 + 0.6 * dice.roll(), 0xc9fff0, (0.2 + 0.5 * dice.roll()) * beside_clock(x));
    }
    let (x, y, r) = (512.0, 104.0, 116.0);
    // The air around it, strongest where the light comes from
    glow(pm, x - 30.0, y - 14.0, r * 1.3, (1.0, 1.0), 0x1fd49a, 0.62);
    let night = [(0.0, 0x021311, 1.0), (0.60, 0x04261f, 1.0), (0.83, 0x0b6a4e, 1.0), (0.95, 0x27c48f, 1.0), (1.0, 0xc4ffe6, 1.0)];
    fill(pm, PathBuilder::from_circle(x, y, r), &around(x + 38.0, y + 18.0, r * 1.36, &night, Transform::identity()));
    // Weather, following the curve
    for (i, turn) in [0.24f32, 0.42, 0.60, 0.76].into_iter().enumerate() {
        let mut b = PathBuilder::new();
        let half = r * (1.0 - (turn * 2.0 - 1.0).powi(2)).sqrt() * 0.95;
        let at = y - r + 2.0 * r * turn;
        b.move_to(x - half, at - 6.0);
        b.quad_to(x, at + 25.0, x + half, at + 9.0);
        if let Some(p) = b.finish() {
            let line = Stroke { width: 3.0 + 2.5 * (i % 2) as f32, ..Stroke::default() };
            pm.stroke_path(&p, &paint(Shader::SolidColor(rgba(0x4be3b0, 0.10))), &line, Transform::identity(), None);
        }
    }
}

/// A horizon that rises to the right, seen from above the air.
fn serenity(pm: &mut Pixmap) {
    everywhere(pm, &down(&[(0.0, 0x020714, 1.0), (0.5, 0x061b42, 1.0), (1.0, 0x0b3a74, 1.0)]));
    let mut dice = Dice(0x2027);
    for _ in 0..60 {
        let (x, y) = (dice.roll() * W, dice.roll() * 80.0);
        dot(pm, x, y, 0.35 + 0.5 * dice.roll(), 0xdcecff, (0.55 - y / 200.0) * beside_clock(x));
    }
    // Low enough that the horizon passes below the date in the middle
    let (x, y, r) = (470.0, 577.0, 446.0);
    // The air: bands that become thinner and brighter towards the ground
    for (out, rgb, alpha) in [(46.0, 0x1767c4, 0.20), (30.0, 0x2283de, 0.24), (17.0, 0x46a8f2, 0.30), (8.0, 0x8fd2ff, 0.42)] {
        let edge = r + out;
        let air = [(0.0, rgb, alpha), (r / edge, rgb, alpha), (1.0, rgb, 0.0)];
        fill(pm, PathBuilder::from_circle(x, y, edge), &around(x, y, edge, &air, Transform::identity()));
    }
    glow(pm, 500.0, 130.0, 150.0, (1.5, 0.42), 0xd8f1ff, 0.58);
    let ground = [(0.0, 0x020a1c, 1.0), (0.93, 0x051a3c, 1.0), (0.985, 0x0c3f7c, 1.0), (1.0, 0x2f8fdc, 1.0)];
    fill(pm, PathBuilder::from_circle(x, y, r), &around(x, y, r, &ground, Transform::identity()));
    if let Some(p) = PathBuilder::from_circle(x, y, r) {
        let light = around(500.0, 130.0, 330.0, &[(0.0, 0xf2faff, 0.95), (0.35, 0xbfe6ff, 0.7), (1.0, 0x58b4f5, 0.12)], Transform::identity());
        pm.stroke_path(&p, &light, &Stroke { width: 1.8, ..Stroke::default() }, Transform::identity(), None);
    }
}

/// Ribbons that open like a fan from the lower right.
fn rhythm(pm: &mut Pixmap) {
    everywhere(pm, &down(&[(0.0, 0x03170d, 1.0), (1.0, 0x052d17, 1.0)]));
    glow(pm, 520.0, 150.0, 220.0, (1.3, 0.8), 0x1c9a4b, 0.45);
    const RIBBONS: usize = 15;
    let hinge = |t: f32| (W + 26.0 - 30.0 * t, H + 34.0 - 26.0 * t);
    // Where the edges between ribbons end: outside the picture, on the left and on top
    let end = |t: f32| (-60.0 + 330.0 * t.powi(3), 190.0 - 330.0 * t);
    let edge = |b: &mut PathBuilder, t: f32, back: bool| {
        let ((hx, hy), (ex, ey)) = (hinge(t), end(t));
        let (ax, ay) = (430.0 - 10.0 * t, 178.0 - 150.0 * t);
        let (bx, by) = (210.0 + 120.0 * t, 118.0 - 92.0 * t);
        if back { b.cubic_to(bx, by, ax, ay, hx, hy) } else { b.cubic_to(ax, ay, bx, by, ex, ey) }
    };
    // Each ribbon is made of narrow strips, dark in the fold and bright on its back
    const STRIPS: usize = 9;
    let mix = |light: f32| {
        let part = |shift: u32| {
            let at = |rgb: u32| ((rgb >> shift) & 255) as f32;
            let (dark, tone, high) = (at(0x04200f), at(0x2aa457), at(0xb4ffc6));
            let c = if light < 0.7 { dark + (tone - dark) * light / 0.7 } else { tone + (high - tone) * (light - 0.7) / 0.3 };
            (c.clamp(0.0, 255.0) as u32) << shift
        };
        part(16) | part(8) | part(0)
    };
    for i in 0..RIBBONS * STRIPS {
        let count = (RIBBONS * STRIPS) as f32;
        // A little wider than its share: the next strip covers the rest, so no seam shows
        let (from, to) = (i as f32 / count, ((i as f32 + 1.6) / count).min(1.0));
        let across = (i % STRIPS) as f32 / (STRIPS - 1) as f32;
        let back = (across * 0.85 + 0.1).powf(1.7) * if across > 0.95 { 0.55 } else { 1.0 };
        let mut b = PathBuilder::new();
        b.move_to(hinge(from).0, hinge(from).1);
        edge(&mut b, from, false);
        b.line_to(end(to).0, end(to).1);
        edge(&mut b, to, true);
        b.close();
        let along = [(0.0, 0.62), (0.22, 0.50), (0.42, 0.34), (0.62, 0.42), (0.82, 0.86), (1.0, 1.05)];
        let colours: Vec<_> = along.iter().map(|&(at, light)| (at, mix(light * back), 1.0)).collect();
        let shader = LinearGradient::new(Point::zero(), Point::from_xy(W, 0.0), stops(&colours), SpreadMode::Pad, Transform::identity());
        fill(pm, b.finish(), &paint(shader.unwrap_or(Shader::SolidColor(Color::BLACK))));
    }
    glow(pm, 552.0, 164.0, 110.0, (1.1, 0.8), 0xb6ffc8, 0.40);
    // Calm behind the clock and towards the upper left
    glow(pm, W / 2.0, H / 2.0, 190.0, (1.0, 0.6), 0x03170d, 0.45);
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDS: [&str; 4] = ["FCA4BD", "31F207", "1D451E", "C41073"];

    fn luminance(p: &image::Rgb<u8>) -> f32 {
        let l = |c: u8| { let c = c as f32 / 255.0; if c <= 0.04045 { c / 12.92 } else { ((c + 0.055) / 1.055).powf(2.4) } };
        0.2126 * l(p[0]) + 0.7152 * l(p[1]) + 0.0722 * l(p[2])
    }

    #[test]
    fn only_the_built_in_wallpapers_have_a_drawing_and_it_never_changes() {
        for id in IDS {
            let a = illustration(id).unwrap();
            assert_eq!(a.dimensions(), (560, 170));
            assert_eq!(a, illustration(&id.to_lowercase()).unwrap());
        }
        assert!(["D3M001", "", "FFFFFF"].iter().all(|id| illustration(id).is_none()));
    }

    #[test]
    fn the_drawings_differ_from_each_other() {
        let all: Vec<_> = IDS.iter().map(|id| illustration(id).unwrap()).collect();
        for (i, a) in all.iter().enumerate() {
            for b in &all[i + 1..] {
                let sum: u64 = a.as_raw().iter().zip(b.as_raw()).map(|(x, y)| x.abs_diff(*y) as u64).sum();
                assert!(sum / a.as_raw().len() as u64 > 9, "{sum}");
            }
        }
    }

    /// Contrast of the white clock with what is behind it, in the middle and on the left.
    #[test]
    fn the_clock_can_be_read_on_every_drawing() {
        for id in IDS {
            let img = illustration(id).unwrap();
            for x in [34u32..214, 190..370] {
                let mut l: Vec<f32> = (28..144).flat_map(|y| x.clone().map(move |x| (x, y))).map(|(x, y)| luminance(img.get_pixel(x, y))).collect();
                l.sort_by(f32::total_cmp);
                let contrast = 1.05 / (l[l.len() * 97 / 100] + 0.05);
                assert!(contrast >= 6.0, "{id} {x:?}: {contrast:.2}");
            }
        }
    }
}
