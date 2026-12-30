//! What is captured. Every entry names one state on purpose; there is no product of all options.

use slint::ComponentHandle;
use x783_app::appearance::{TransportDisplay, ColourMapping, ColourTheme, GraphPalette, OverviewStyle, VizStyle};
use x783_app::graphics::UiHealth;
use x783_app::setup::{self, Connection, FailureKind, FirstReading, Journey, SetupStep};
use x783_app::sim::{SIM_ADDRESS, SIM_NAME, Scenario, WriteFault};
use x783_app::state::{AppController, InventoryState, Surface as Asked};
use x783_app::{
    AccountDeviceData, DisplayNight, FullDashboardWindow, QuickFlyoutWindow, Studio,
};
use x783_ble::probe::ProbeResult;
use x783_cloud::auth_broker::{AccountAuthSnapshot, AccountEndedReason};

type Point = fn(f32, f32) -> (f32, f32);

#[derive(Clone, Copy, PartialEq)]
pub enum Surface {
    /// Tab index of the Dashboard
    Dashboard(i32),
    Flyout,
    TrayMenu,
    Setup,
    /// Icon size in physical pixels
    TrayIcons(u32),
}

#[derive(Clone, Copy)]
pub enum Scene {
    /// Simulator scenario and the seconds played after its prepared history
    Sim(Scenario, f64),
    /// No charger set up, no simulator
    FirstRun,
    /// A charger of this scenario's provider is set up but not connected, no simulator
    Configured(Scenario),
}

impl Scene {
    pub fn slug(self) -> String {
        match self {
            Self::Sim(s, t) if t > 0.0 => format!("{}+{t:.0}s", s.slug()),
            Self::Sim(s, _) => s.slug().into(),
            Self::FirstRun => "first-run".into(),
            Self::Configured(_) => "configured-not-connected".into(),
        }
    }
}

pub enum Act {
    Click(Point),
    Hover(Point),
}

impl Act {
    pub fn position(&self, (w, h): (f32, f32)) -> (f32, f32) {
        let (Self::Click(p) | Self::Hover(p)) = self;
        p(w, h)
    }
}

pub struct Shot {
    pub id: String,
    pub workspace: &'static str,
    pub subpage: &'static str,
    pub title: String,
    pub quick: bool,
    pub surface: Surface,
    pub scene: Scene,
    pub health: Option<UiHealth>,
    pub size: (f32, f32),
    pub size_name: String,
    pub scale: f32,
    pub dark: bool,
    pub graph: OverviewStyle,
    pub palette: GraphPalette,
    pub viz: VizStyle,
    pub theme: ColourTheme,
    pub mapping: Option<ColourMapping>,
    pub history: i32,
    /// Position of the reading inspector on the Overview graph, 0 to 1
    pub scrub: Option<f32>,
    /// The same on the transport strip below it
    pub strip: Option<f32>,
    pub prepare: Option<fn(&mut AppController)>,
    /// Values set on the window after the application's own, for states the simulator cannot reach
    pub dash: Option<fn(&FullDashboardWindow)>,
    pub fly: Option<fn(&QuickFlyoutWindow)>,
    /// Section of the Display & Night page, and whether its technical details are open
    pub place: (i32, bool),
    pub synthetic: bool,
    pub acts: &'static [Act],
    /// A sheet covers the page, so its margins say nothing
    pub overlay: bool,
    pub resize_check: bool,
    probe_scroll: bool,
}

const STANDARD: (f32, f32) = (1060.0, 700.0);
const MINIMUM: (f32, f32) = (920.0, 620.0);
const FLYOUT: (f32, f32) = (440.0, 608.0);
const WIDE: (f32, f32) = (1600.0, 900.0);
const TALL: (f32, f32) = (1060.0, 1000.0);

pub fn parse_size(s: &str) -> Result<(f32, f32), String> {
    let bad = || format!("{s} is not a size such as 1280x800");
    let (w, h) = s.split_once('x').ok_or_else(bad)?;
    let size: (f32, f32) = (w.parse().map_err(|_| bad())?, h.parse().map_err(|_| bad())?);
    if !(300.0..=4000.0).contains(&size.0) || !(300.0..=2400.0).contains(&size.1) {
        return Err(format!("{s} is outside 300x300 to 4000x2400"));
    }
    Ok(size)
}

impl Shot {
    fn new(surface: Surface, slug: &str, title: &str, scale: f32) -> Self {
        let (workspace, subpage, size, size_name) = match surface {
            Surface::Dashboard(0) => ("overview", "Overview", STANDARD, "standard"),
            Surface::Dashboard(1) => ("appearance", "Appearance", STANDARD, "standard"),
            Surface::Dashboard(2) => ("display-night", "Display & Night", STANDARD, "standard"),
            Surface::Dashboard(3) => ("devices", "Devices", STANDARD, "standard"),
            Surface::Dashboard(_) => ("system", "System", STANDARD, "standard"),
            Surface::Flyout => ("flyout", "Quick Flyout", FLYOUT, "standard"),
            Surface::TrayMenu => ("tray", "Context menu", (248.0, 404.0), "fixed"),
            Surface::Setup => ("dialogs", "Setup window", (720.0, 536.0), "standard"),
            Surface::TrayIcons(_) => ("tray", "Tray icon", (1312.0, 880.0), "sheet"),
        };
        Self {
            id: slug.into(),
            workspace,
            subpage,
            title: title.into(),
            quick: false,
            surface,
            scene: Scene::Sim(Scenario::MultiPort, 0.0),
            health: None,
            size,
            size_name: size_name.into(),
            scale: if matches!(surface, Surface::TrayIcons(_)) { 1.0 } else { scale },
            dark: true,
            graph: OverviewStyle::Line,
            palette: GraphPalette::Aurora,
            viz: VizStyle::PixelCurrent,
            theme: ColourTheme::DefaultGreen,
            mapping: None,
            history: 1,
            scrub: None,
            strip: None,
            prepare: None,
            dash: None,
            fly: None,
            place: (0, false),
            synthetic: false,
            acts: &[],
            overlay: false,
            resize_check: false,
            probe_scroll: false,
        }
    }

    fn quick(mut self) -> Self {
        self.quick = true;
        self
    }
    fn scene(mut self, s: Scenario, advance: f64, health: UiHealth) -> Self {
        self.scene = Scene::Sim(s, advance);
        self.health = Some(health);
        self
    }
    fn without_simulator(mut self, scene: Scene) -> Self {
        self.scene = scene;
        self.health = Some(UiHealth::Disconnected);
        self
    }
    fn size(mut self, name: &str, size: (f32, f32)) -> Self {
        self.size = size;
        self.size_name = name.into();
        self
    }
    fn scale(mut self, scale: f32) -> Self {
        self.scale = scale;
        self
    }
    fn light(mut self) -> Self {
        self.dark = false;
        self
    }
    fn graph(mut self, g: OverviewStyle, p: GraphPalette) -> Self {
        (self.graph, self.palette) = (g, p);
        self
    }
    fn viz(mut self, v: VizStyle, t: ColourTheme) -> Self {
        (self.viz, self.theme) = (v, t);
        self
    }
    fn mapping(mut self, m: ColourMapping) -> Self {
        self.mapping = Some(m);
        self
    }
    fn history(mut self, h: i32) -> Self {
        self.history = h;
        self
    }
    fn scrub(mut self, at: f32) -> Self {
        self.scrub = Some(at);
        self
    }
    fn strip(mut self, at: f32) -> Self {
        self.strip = Some(at);
        self
    }
    fn prepare(mut self, f: fn(&mut AppController)) -> Self {
        self.prepare = Some(f);
        self
    }
    fn health(mut self, h: UiHealth) -> Self {
        self.health = Some(h);
        self
    }
    fn dash(mut self, f: fn(&FullDashboardWindow)) -> Self {
        self.dash = Some(f);
        self.synthetic = true;
        self
    }
    fn fly(mut self, f: fn(&QuickFlyoutWindow)) -> Self {
        self.fly = Some(f);
        self.synthetic = true;
        self
    }
    /// A section of the Display & Night page
    fn page(mut self, section: i32) -> Self {
        self.place.0 = section;
        self.subpage = ["Display", "Schedule", "Night", "Wallpapers"][section as usize];
        self
    }
    fn named(mut self, slug: &str) -> Self {
        self.id = format!("{}-{slug}", self.id);
        self
    }
    fn details(mut self) -> Self {
        self.place.1 = true;
        self
    }
    fn acts(mut self, a: &'static [Act]) -> Self {
        self.acts = a;
        self
    }
    fn overlay(mut self) -> Self {
        self.overlay = true;
        self
    }
    fn section(mut self, s: &'static str) -> Self {
        self.subpage = s;
        self
    }
    fn resizing(mut self) -> Self {
        self.resize_check = true;
        self
    }
    /// Measure and capture what is hidden below the visible part
    fn scrolls(mut self) -> Self {
        self.probe_scroll = true;
        self
    }

    /// The Appearance and Display & Night pages draw a thin mark beside everything that scrolls.
    pub fn has_scroll_marks(&self) -> bool {
        matches!(self.surface, Surface::Dashboard(1 | 2))
    }

    /// Areas whose hidden height is measured, and captured at its end.
    pub fn scroll_areas(&self) -> Vec<(&'static str, Point)> {
        if !self.probe_scroll {
            return Vec::new();
        }
        // Low on the page: a notice banner can cover the top of it
        match self.surface {
            Surface::Dashboard(1) => vec![
                ("settings", |w, h| (w - ((w - 1596.0) / 2.0).max(0.0) - 120.0, h - 60.0)),
                ("preview", |w, h| (((w - 1596.0) / 2.0).max(0.0) + 330.0, h - 60.0)),
            ],
            Surface::Dashboard(2) => vec![
                ("settings", |w, h| (w - ((w - 1360.0) / 2.0).max(0.0) - 120.0, h - 60.0)),
                ("preview", |w, h| (((w - 1360.0) / 2.0).max(0.0) + 330.0, h - 60.0)),
            ],
            Surface::Dashboard(4) => vec![("preferences", |w, h| (w * 0.25, h - 60.0))],
            Surface::Flyout => vec![("flyout", |w, _| (w / 2.0, 20.0))],
            _ => Vec::new(),
        }
    }

    pub fn visualization(&self) -> serde_json::Value {
        let history = ["1m", "5m", "15m", "1h"][self.history.clamp(0, 3) as usize];
        match self.surface {
            Surface::Dashboard(0) => serde_json::json!({
                "graph": format!("{:?}", self.graph), "palette": format!("{:?}", self.palette), "history": history,
            }),
            Surface::Dashboard(1) => serde_json::json!({
                "graph": format!("{:?}", self.graph), "palette": format!("{:?}", self.palette), "history": history,
                "flyout_style": self.viz.name(), "colour_theme": self.theme.name(),
            }),
            Surface::Flyout => serde_json::json!({
                "flyout_style": self.viz.name(), "colour_theme": self.theme.name(), "history": history,
            }),
            _ => serde_json::Value::Null,
        }
    }

    /// `workspace/slug__size_theme[_scale]`, so a capture keeps its name between runs.
    fn finish(mut self, default_scale: f32) -> Self {
        let theme = if self.dark { "dark" } else { "light" };
        let size = match self.size_name.as_str() {
            "sheet" => String::new(),
            n => format!("{n}-{}x{}_", self.size.0, self.size.1),
        };
        self.id = format!("{}/{}__{size}{theme}", self.workspace, self.id);
        if self.scale != default_scale && !matches!(self.surface, Surface::TrayIcons(_)) {
            self.id += &format!("_{:.0}pct", self.scale * 100.0);
        }
        self
    }
}

// ------------------------------------------------------------------------------ pointer targets

/// The right column's *Charging mode* row. Its card shares spare height with the others, so this
/// interpolates between the compact and the fully extended card; the row is 30 px high.
fn mode_row(w: f32, h: f32) -> (f32, f32) {
    let pad = ((h - 79.0) * 0.0265).clamp(13.0, 24.0);
    let spare = ((h - 620.0) / 270.0).clamp(0.0, 1.0);
    (w - 80.0, 61.0 + pad + 101.0 + 62.0 * spare)
}
fn palette_button(w: f32, _: f32) -> (f32, f32) {
    (w - 137.0, 36.0)
}
fn scale_button(w: f32, h: f32) -> (f32, f32) {
    let gap = if w < 980.0 { 12.0 } else { 16.0 };
    let pad = if w < 980.0 { 17.0 } else { 23.0 };
    let rail = ((w - 36.0) * 0.295).clamp(282.0, 680.0);
    let bank = ((h - 79.0) * 0.21).clamp(110.0, 137.0);
    (18.0 + w - 36.0 - gap - rail - pad - 50.0, h - 18.0 - bank - 29.0)
}
const OPEN_MODES: &[Act] = &[Act::Click(mode_row)];
const OPEN_PALETTES: &[Act] = &[Act::Click(palette_button)];
const OPEN_SCALES: &[Act] = &[Act::Click(scale_button)];
const FLYOUT_CLOSE: &[Act] = &[Act::Hover(|w, _| (w - 27.0, 26.0))];
// The transport strip: a change, a gap without a change, a transport, and the right end of the axis
const STRIP_CHANGE: &[Act] = &[Act::Hover(|_, _| (110.0, 296.0))];
const STRIP_GAP: &[Act] = &[Act::Hover(|_, _| (218.0, 296.0))];
const STRIP_SPAN: &[Act] = &[Act::Hover(|_, _| (160.0, 296.0))];
const STRIP_END: &[Act] = &[Act::Hover(|w, _| (w - 38.0, 296.0))];
const FLYOUT_PIN: &[Act] = &[Act::Hover(|w, _| (w - 154.0, 26.0))];
const FLYOUT_DASHBOARD: &[Act] = &[Act::Hover(|w, _| (w - 92.0, 26.0))];
const TRAY_EXIT: &[Act] = &[Act::Hover(|w, h| (w / 2.0, h - 24.0))];

// ------------------------------------------------------------------------------ prepared states

/// Let the simulated charger answer a write and its read-back.
fn play(c: &mut AppController, seconds: f64) {
    let to = c.now() + seconds;
    c.advance_simulation_to(to);
}

/// A drawn landscape: no photograph, no file from this computer.
fn synthetic_wallpaper() -> image::RgbImage {
    image::RgbImage::from_fn(1120, 520, |x, y| {
        let (u, v) = (x as f32 / 1120.0, y as f32 / 520.0);
        let ridge = |base: f32, amp: f32, f: f32, p: f32| {
            base - amp * ((u * f + p).sin() + 0.5 * (u * f * 2.3 + p * 1.7).sin())
        };
        let sun = ((u - 0.72) * 2.15).hypot(v - 0.40);
        let rgb = if v > ridge(0.80, 0.05, 9.0, 1.0) {
            [14.0, 24.0, 38.0]
        } else if v > ridge(0.66, 0.07, 6.0, 0.2) {
            [38.0, 48.0, 78.0]
        } else if sun < 0.13 {
            [255.0, 226.0, 170.0]
        } else {
            let glow = (1.0 - sun * 1.4).max(0.0) * 60.0;
            [70.0 + 150.0 * v + glow, 60.0 + 70.0 * v + glow, 120.0 + 10.0 * v]
        };
        image::Rgb(rgb.map(|c: f32| c.clamp(0.0, 255.0) as u8))
    })
}

fn choose_wallpaper(c: &mut AppController) {
    c.open_wallpaper_upload();
    c.load_wallpaper_image_from_rgb("synthetic-landscape.png".into(), synthetic_wallpaper());
}
fn upload_wallpaper(c: &mut AppController) {
    choose_wallpaper(c);
    c.start_wallpaper_upload();
    play(c, 2.0);
}
/// Another picture is on the charger already, and in use or not.
fn replace_wallpaper(c: &mut AppController, active: bool) {
    upload_wallpaper(c);
    if active {
        c.apply_uploaded_wallpaper();
        play(c, 10.0);
    }
    let picture = image::RgbImage::from_fn(560, 170, |x, y| image::Rgb([230 - (x / 4) as u8, 120, 40 + y as u8]));
    c.load_wallpaper_image_from_rgb("synthetic-sunrise.png".into(), picture);
    c.start_wallpaper_upload();
}
/// A timeout of 1 minute that ends in `fault`.
fn failed_change(c: &mut AppController, fault: WriteFault) {
    c.set_write_fault(Some(fault));
    c.set_sleep_timer(1);
    play(c, 4.0);
}
fn apply_wallpaper(c: &mut AppController) {
    upload_wallpaper(c);
    c.apply_uploaded_wallpaper();
    c.close_wallpaper_upload();
    play(c, 5.0);
}
fn night(c: &mut AppController, policy: &str) {
    c.set_night_policy(policy);
    play(c, 420.0);
}
fn disconnect(c: &mut AppController) {
    let _ = c.toggle_connect();
    play(c, 5.0);
}
fn change_offline(c: &mut AppController) {
    disconnect(c);
    c.set_sleep_timer(30);
    c.toggle_pref("clock_enabled");
    c.select_wallpaper("C41073");
}
fn brightness_offline(c: &mut AppController) {
    disconnect(c);
    c.set_brightness(20);
}
/// A daytime schedule and Screen off, both ahead.
fn planned(c: &mut AppController) {
    c.toggle_pref("schedule");
    c.set_night_mode("dark");
    play(c, 5.0);
}
/// The same with a custom picture on the screen.
fn custom_active(c: &mut AppController) {
    apply_wallpaper(c);
    let id = c.active_wallpaper_id.clone();
    c.rename_wallpaper(&id, "Harbour at night");
}
fn custom_colours(c: &mut AppController) {
    for (slot, hex) in
        ["#ff79bf", "#46bbff", "#ffb95c", "#b698ff", "#5ce6b1", "#ff8b51", "#e5ed7a", "#41f5f2", "#f4f7f8"]
            .into_iter()
            .enumerate()
    {
        c.apply_colour_hex(slot as i32, hex);
    }
    c.set_colour_mapping(1);
    c.select_colour_slot(2);
    c.apply_colour_hex(2, "#ffb95c");
}

/// Section, example and port of the Appearance workspace.
fn open(w: &FullDashboardWindow, section: i32, example: i32, port: i32) {
    let studio = w.global::<Studio>();
    studio.set_section(section);
    studio.set_example(example);
    studio.set_port(port);
}
/// The four sections of the Appearance workspace at every size, theme and scale.
fn appearance_matrix(scale: f32, max: (f32, f32)) -> Vec<Shot> {
    type Section = (&'static str, &'static str, fn(&FullDashboardWindow));
    const SECTIONS: [Section; 4] = [
        ("overview", "Overview", |w| open(w, 0, 0, -1)),
        ("flyout", "Flyout", |w| open(w, 1, 0, -1)),
        ("colours", "Colours", |w| open(w, 2, 0, -1)),
        ("application", "Application", |w| open(w, 3, 0, -1)),
    ];
    let mut shots = Vec::new();
    for (slug, name, show) in SECTIONS {
        let shot = |title: &str| Shot::new(Surface::Dashboard(1), slug, &format!("{name}{title}"), scale).dash(show);
        shots.push(shot("").quick().scrolls().resizing());
        shots.push(shot(", light").light().quick());
        for (label, size) in [("minimum", MINIMUM), ("wide", WIDE), ("tall", TALL), ("maximised", max)] {
            shots.push(shot(&format!(", {label}")).size(label, size).scrolls());
            shots.push(shot(&format!(", {label}, light")).size(label, size).light());
        }
        shots.push(shot(", ultrawide").size("ultrawide", (3440.0, 1368.0)));
        for dpi in [1.25, 1.5, 2.0, 2.5].into_iter().filter(|dpi| *dpi != scale) {
            shots.push(shot(&format!(", {:.0} %", dpi * 100.0)).scale(dpi));
            shots.push(shot(&format!(", minimum, {:.0} %", dpi * 100.0)).size("minimum", MINIMUM).scale(dpi));
        }
    }
    shots
}

/// The Display & Night page at every size, theme and scale, and the states the other captures leave out.
fn display_night_matrix(scale: f32, max: (f32, f32)) -> Vec<Shot> {
    use Scenario as S;
    use UiHealth::{Connecting, Disconnected, Live, Paused};
    const ULTRAWIDE: (f32, f32) = (3440.0, 1368.0);
    /// The approved mockups show this window at 180 %: 1920 x 1200 pixels
    const MOCKUP: (f32, f32) = (1066.667, 666.667);
    let dn = |slug: &str, title: &str| Shot::new(Surface::Dashboard(2), slug, title, scale);
    let night_at = |slug: &str, title: &str, t: f64, h: UiHealth| dn(slug, title).page(2).scene(S::Overnight, t, h);
    let sheet = |slug: &str, title: &str| dn(slug, title).page(3).overlay();

    let mut v = vec![
        dn("display-details", "Technical details open").details().scrolls(),
        dn("schedule-off", "Schedule off, entries kept").page(1),
        dn("schedule-empty", "No entries yet").page(1).prepare(|c| {
            while !c.settings.active_data.brightness_schedule.is_empty() {
                c.remove_schedule_entry(0);
                c.save_schedule();
            }
        }),
        dn("schedule-unsaved", "Edited, not saved yet").page(1).prepare(|c| {
            planned(c);
            c.add_schedule_entry();
        }),
        dn("schedule-invalid", "Two entries at the same time, one wrong").page(1).prepare(|c| {
            planned(c);
            c.edit_schedule_time(1, "9:00");
            c.edit_schedule_time(0, "25:00");
        }),
        dn("schedule-full", "Twelve entries, minimum size").page(1).size("minimum", MINIMUM).scrolls().prepare(|c| {
            planned(c);
            (0..12).for_each(|_| c.add_schedule_entry());
            c.save_schedule();
        }),
        dn("schedule-zones", "Choosing a time zone").page(1).prepare(|c| {
            planned(c);
            c.search_schedule_zone("america");
        }).dash(|w| {
            w.global::<DisplayNight>().set_zone_query("america".into());
            w.global::<DisplayNight>().set_zone_open(true);
        }),
        dn("night-window-wrong", "A window that cannot be used").page(2).prepare(|c| {
            planned(c);
            c.set_night_window("22:30", "22:30");
        }),
        dn("night-dim", "Dim clock planned").page(2).prepare(|c| {
            planned(c);
            c.choose_night_display(1);
        }),
        dn("night-off", "No night display").page(2),
        night_at("night-clock-dim", "Dim clock during the night", 0.0, Live).prepare(|c| {
            c.choose_night_display(1);
            play(c, 420.0);
        }),
        dn("display-night-level", "Brightness set by the night").scene(S::Overnight, 0.0, Live).prepare(|c| {
            planned(c);
            c.choose_night_display(1);
            play(c, 420.0);
        }),
        // ------------------------------------------------------------ Connection
        dn("not-connected", "No settings read yet, light").without_simulator(Scene::Configured(S::MultiPort)).light(),
        dn("offline", "Disconnected, last known settings").prepare(disconnect).health(Disconnected),
        dn("offline-changed", "Timeout, clock and wallpaper clicked while disconnected")
            .prepare(change_offline)
            .health(Disconnected),
        dn("offline-changed-reconnected", "The same after reconnecting").prepare(|c| {
            change_offline(c);
            disconnect(c);
            play(c, 10.0);
        }),
        dn("offline-brightness", "Brightness clicked while disconnected").prepare(brightness_offline).health(Disconnected),
        dn("offline-brightness-reconnected", "The same after reconnecting").prepare(|c| {
            brightness_offline(c);
            disconnect(c);
            play(c, 10.0);
        }),
        dn("reconnecting", "Link lost, reconnecting").scene(S::ConnectionLoss, 185.0, Connecting),
        dn("bluetooth", "Connected over Bluetooth: no upload").scene(S::PlugUnplug, 0.0, Live),
        dn("applying", "Timeout just changed, not confirmed yet").prepare(|c| c.set_sleep_timer(1)),
        dn("change-confirmed", "Timeout changed and confirmed").prepare(|c| {
            c.set_sleep_timer(1);
            play(c, 5.0);
        }),
        dn("change-refused", "Timeout refused by the charger").prepare(|c| failed_change(c, WriteFault::Refused)).quick(),
        dn("change-failed", "Timeout sent, the charger kept its value").prepare(|c| failed_change(c, WriteFault::NotTaken)),
        dn("change-timed-out", "Timeout sent, no answer").prepare(|c| failed_change(c, WriteFault::Lost)),
        dn("change-unverified", "Timeout acknowledged, not read back, light")
            .prepare(|c| failed_change(c, WriteFault::NoReadback))
            .light(),
        dn("change-link-lost", "Brightness on its way when the link was lost").health(Connecting).prepare(|c| {
            c.set_write_fault(Some(WriteFault::LinkLost));
            c.set_brightness(20);
            play(c, 4.0);
        }),
        dn("offline", "Disconnected, last known settings, minimum size, light")
            .prepare(disconnect)
            .health(Disconnected)
            .size("minimum", MINIMUM)
            .light()
            .scrolls(),
        dn("overview-refused", "Overview: brightness refused").prepare(|c| {
            c.set_write_fault(Some(WriteFault::Refused));
            c.set_brightness(20);
            play(c, 4.0);
        }),
        dn("clock-synced", "Clock sync confirmed").prepare(|c| {
            c.sync_clock_now();
            play(c, 5.0);
        }),
        // ------------------------------------------------------------ Brightness schedule
        dn("schedule-hold", "Brightness changed by hand, schedule on hold").page(1).prepare(|c| {
            c.toggle_pref("schedule");
            play(c, 5.0);
            c.set_brightness(100);
            play(c, 5.0);
        }),
        dn("schedule-other", "A schedule with other times and levels").page(1).prepare(|c| {
            let e = &mut c.settings.active_data;
            e.brightness_schedule = [("08:00", 40), ("20:00", 100)]
                .map(|(time, level)| x783_core::brightness::ScheduleEntrySetting { time: time.into(), level })
                .to_vec();
            c.toggle_pref("schedule");
            play(c, 5.0);
        }),
        // ------------------------------------------------------------ Night
        dn("night-planned", "Daytime, Screen off planned").page(2).prepare(|c| {
            c.set_night_mode("dark");
            play(c, 5.0);
        }),
        dn("night-planned-sampling", "Daytime, sampling planned").page(2).prepare(|c| {
            c.set_night_mode("dark");
            c.set_night_policy("sample");
            play(c, 5.0);
        }),
        dn("night-planned-continuous", "Daytime, continuous readings planned").page(2).prepare(|c| {
            c.set_night_mode("dark");
            c.set_night_policy("continuous");
            play(c, 5.0);
        }),
        night_at("night-applying", "22:30, Screen off being applied", 301.0, Live),
        night_at("night-dark", "Screen off, readings suspended, light", 420.0, Paused).light(),
        dn("night-sampling-burst", "Periodic sampling, reading now").page(2).scene(S::Overnight, 0.0, Live).prepare(|c| {
            c.set_night_policy("sample");
            c.set_night_sample_min(5);
            play(c, 645.0);
        }),
        night_at("night-hold", "Clock switched on by hand during the night", 420.0, Live).prepare(|c| {
            c.toggle_pref("clock_enabled");
            play(c, 90.0);
        }),
        night_at("night-offline", "Link lost during the night", 420.0, Disconnected).prepare(disconnect),
        night_at("night-reconnected", "Reconnected during the night", 420.0, Paused).prepare(|c| {
            disconnect(c);
            play(c, 600.0);
            disconnect(c);
            play(c, 60.0);
        }),
        dn("night-refused", "Screen off not accepted by the charger").page(2).scene(S::Overnight, 0.0, Live).prepare(|c| {
            c.set_write_fault(Some(WriteFault::Refused));
            play(c, 420.0);
        }),
        dn("night-summary", "Summary of the last night").page(2).scene(S::Overnight, 0.0, Live)
            .prepare(|c| play(c, 29_220.0))
            .dash(|w| w.global::<DisplayNight>().set_last_night(true)),
        dn("morning-after", "06:32, readings and clock back").page(2).scene(S::Overnight, 0.0, Live).prepare(|c| play(c, 29_220.0)),
        dn("overview-morning-after", "Overview at 06:32, an hour of history").scene(S::Overnight, 0.0, Live).history(3).prepare(|c| play(c, 29_220.0)),
        dn("overview-sampling", "Overview during a sampling night").scene(S::Overnight, 0.0, Paused).history(3).prepare(|c| {
            c.set_night_policy("sample");
            play(c, 2400.0);
        }),
        // ------------------------------------------------------------ Wallpapers
        dn("wallpapers-eight", "Eight stored wallpapers, one with a long name").page(3).prepare(|c| {
            c.stored_wallpapers.extend(["D3M003", "D3M004", "D3M001", "D3M002"].map(String::from));
            let labels = &mut c.settings.active_data.wallpaper_labels;
            labels.insert("D3M002".into(), "Mountains at sunset, second version".into());
        }),
        dn("wallpapers-copies", "An own picture, and a copy of a built-in one in use").page(3).prepare(|c| {
            c.select_wallpaper("B16A55");
            play(c, 5.0);
            // The simulated charger lists only the built-in ones
            c.stored_wallpapers.extend(["D3M002", "B16A55", "49B661"].map(String::from));
        }),
        dn("wallpapers-copies", "The same, minimum size, light").page(3).size("minimum", MINIMUM).light().prepare(|c| {
            c.stored_wallpapers.extend(["D3M002", "B16A55", "49B661"].map(String::from));
        }),
        dn("wallpapers-builtin", "Built-in wallpapers, nothing uploaded").page(3),
        dn("wallpapers-mixed", "One picture on the PC, three illustrations").page(3).prepare(|c| {
            let dir = c.paths.shared_lock_dir.join("wallpapers").join("030002");
            std::fs::create_dir_all(&dir).unwrap();
            image::imageops::rotate270(&synthetic_wallpaper()).save(dir.join("C41073.jpg")).unwrap();
        }),
        sheet("sheet-fit", "Fit instead of Fill, no clock").prepare(|c| {
            choose_wallpaper(c);
            c.set_wallpaper_fit_mode(1);
            c.toggle_wallpaper_clock_preview();
        }),
        sheet("sheet-zoomed", "Zoomed to 220 %").prepare(|c| {
            choose_wallpaper(c);
            c.set_wallpaper_zoom(220);
        }),
        sheet("sheet-second", "Ready to upload while a custom wallpaper is stored").prepare(|c| {
            c.stored_wallpapers.push("D3M002".into());
            choose_wallpaper(c);
        }),
        sheet("sheet-replace", "Asked before the picture in use is replaced").prepare(|c| replace_wallpaper(c, true)).quick(),
        sheet("sheet-replace", "The same, minimum size, light")
            .prepare(|c| replace_wallpaper(c, true))
            .size("minimum", MINIMUM)
            .light(),
        sheet("sheet-replace-unused", "Asked before a picture that is not in use is replaced")
            .prepare(|c| replace_wallpaper(c, false)),
        sheet("sheet-replace-unknown", "Asked when the stored wallpapers are not known").prepare(|c| {
            choose_wallpaper(c);
            c.telemetry.last_state.as_mut().unwrap().screensaver.as_mut().unwrap().stored.clear();
            c.start_wallpaper_upload();
        }),
        sheet("sheet-uploaded", "Uploaded, not listed by the charger yet").prepare(|c| {
            choose_wallpaper(c);
            c.start_wallpaper_upload();
        }),
        sheet("sheet-requested", "Asked for as the wallpaper, not confirmed yet").prepare(|c| {
            upload_wallpaper(c);
            c.apply_uploaded_wallpaper();
        }),
        sheet("sheet-refused", "The charger refused to use it").prepare(|c| {
            upload_wallpaper(c);
            c.set_write_fault(Some(WriteFault::Refused));
            c.apply_uploaded_wallpaper();
            play(c, 4.0);
        }),
        sheet("sheet-uploading", "Upload running").prepare(choose_wallpaper).dash(|w| {
            w.set_wp_busy(true);
            w.set_wp_upload_state(2);
            w.set_wp_stage_text("Uploading to UGREEN Cloud…".into());
        }),
        sheet("sheet-offline", "Upload refused, charger offline").prepare(choose_wallpaper).dash(|w| {
            w.set_wp_error_text("Not uploaded: the charger is offline in UGREEN Cloud.".into());
            w.set_controls_ready(false);
        }),
        sheet("sheet-unreadable", "File could not be read").prepare(|c| {
            c.open_wallpaper_upload();
            c.wp_source_name = "damaged.png".into();
            c.wp_error_text = "Could not load image: unexpected end of file".into();
        }),
        sheet("sheet-applied", "Confirmed as the wallpaper by the charger").prepare(|c| {
            upload_wallpaper(c);
            c.apply_uploaded_wallpaper();
            play(c, 10.0);
        }),
    ];
    // Each workspace with a schedule and a planned night, at every size, theme and scale
    for (page, slug) in ["display", "schedule", "night", "wallpapers"].into_iter().enumerate() {
        let shot = |title: &str| {
            let s = dn(slug, "").page(page as i32).prepare(if page == 3 { custom_active } else { planned });
            let title = format!("{}{title}", s.subpage);
            Shot { title, ..s }
        };
        v.push(shot("").quick().scrolls().resizing());
        v.push(shot(", light").light().quick());
        for (label, size) in [("minimum", MINIMUM), ("tall", TALL), ("wide", WIDE), ("maximised", max)] {
            v.push(shot(&format!(", {label}")).size(label, size).scrolls());
            v.push(shot(&format!(", {label}, light")).size(label, size).light());
        }
        v.push(shot(", ultrawide").size("ultrawide", ULTRAWIDE));
        let mockup = shot(", as in the mockup").named("mockup").size("mockup", MOCKUP).scale(1.8);
        v.push(match page {
            0 => mockup.prepare(|c| {
                planned(c);
                c.sync_clock_now();
                play(c, 150.0);
            }),
            2 => mockup.scene(S::Overnight, 0.0, Live).prepare(|c| {
                c.toggle_pref("schedule");
                play(c, 29_220.0);
            }),
            3 => mockup.prepare(|c| {
                c.toggle_pref("schedule");
                upload_wallpaper(c);
                c.close_wallpaper_upload();
                play(c, 5.0);
                if let Some(id) = c.stored_wallpapers.iter().find(|w| w.starts_with("D3M")).cloned() {
                    c.rename_wallpaper(&id, "Alpine dusk");
                }
            }),
            _ => mockup,
        });
        v.push(shot(", nothing read yet").named("unread").without_simulator(Scene::Configured(S::MultiPort)));
        v.push(shot(", offline, last known").named("last-known").prepare(|c| { planned(c); disconnect(c) }).health(Disconnected));
        for dpi in [1.0, 1.25, 1.5, 2.0, 2.5].into_iter().filter(|dpi| *dpi != scale) {
            v.push(shot(&format!(", {:.0} %", dpi * 100.0)).scale(dpi));
            v.push(shot(&format!(", minimum, {:.0} %", dpi * 100.0)).size("minimum", MINIMUM).scale(dpi));
        }
    }
    for s in &mut v {
        if s.id.starts_with("overview-") {
            s.surface = Surface::Dashboard(0);
        }
    }
    v
}

/// The values real readings would give the Dashboard: the simulator has no other source.
fn live_data(w: &FullDashboardWindow) {
    w.set_is_demo(false);
}
/// What a distributed build shows: no simulator at all.
fn distributed(w: &FullDashboardWindow) {
    w.set_is_demo(false);
    w.set_simulator_available(false);
}
fn without_transport(c: &mut AppController) {
    c.set_overview_history(TransportDisplay::Never);
    c.set_flyout_history(TransportDisplay::Never);
}
fn other_options(c: &mut AppController) {
    c.set_y_scale_mode(1);
    c.set_pixel_pitch(7);
    c.toggle_reduced_motion();
}

fn charger(name: &str, n: u8, online: bool, configured: bool) -> AccountDeviceData {
    AccountDeviceData {
        unfinished: false,
        name: name.into(),
        serial: format!("SIM-{n:04}").into(),
        address: if configured { SIM_ADDRESS.into() } else { format!("02:00:00:00:07:{n:02}").into() },
        online_text: if online { "Online" } else { "Offline" }.into(),
        is_online: online,
        is_configured: configured,
    }
}
fn inventory(c: &mut AppController) {
    c.account_devices = vec![charger(SIM_NAME, 1, true, true), charger("Office charger", 2, false, false)];
    c.inventory_state = InventoryState::Loaded;
    c.inventory_loaded_at = Some(std::time::Instant::now());
}
fn long_inventory(c: &mut AppController) {
    inventory(c);
    for (i, name) in ["Workshop", "Meeting room", "Kitchen", "Travel bag", "Guest room with a longer name"]
        .into_iter()
        .enumerate()
    {
        c.account_devices.push(charger(name, 10 + i as u8, i % 2 == 0, false));
    }
}

fn account(w: &FullDashboardWindow, signed_in: bool, ended: AccountEndedReason) {
    let s = AccountAuthSnapshot {
        signed_in,
        region: "america".into(),
        email: "demo@example.com".into(),
        account_tag: String::new(),
        ended,
        remaining_s: 7200.0,
        renewable: true,
    };
    w.set_account_signed_in(signed_in);
    w.set_account_has_email_hint(true);
    w.set_account_evicted(s.ended == AccountEndedReason::EvictedByOtherSignIn);
    w.set_account_headline_text(s.status_headline().into());
    w.set_account_detail_text(s.status_detail().into());
}
/// A healthy, renewing Cloud link next to the given account state.
fn linked(w: &FullDashboardWindow) {
    w.set_gateway_healthy(true);
    w.set_gateway_status_text("Automatic renewal active (Americas)".into());
}
fn signed_in(w: &FullDashboardWindow) {
    linked(w);
    account(w, true, AccountEndedReason::None);
}
fn signed_out(w: &FullDashboardWindow) {
    linked(w);
    account(w, false, AccountEndedReason::SignedOut);
}
fn evicted(w: &FullDashboardWindow) {
    linked(w);
    account(w, false, AccountEndedReason::EvictedByOtherSignIn);
}
fn banner(w: &FullDashboardWindow, kind: i32, title: &str, detail: &str) {
    w.set_recovery_banner_kind(kind);
    w.set_recovery_banner_title(title.into());
    w.set_recovery_banner_detail(detail.into());
}

const NEAR: [&str; 2] = ["02:00:00:00:07:83", "C0:FF:EE:00:00:84"];

fn nearby(n: u8, rssi: i16) -> x783_protocol::FoundDevice {
    let address = NEAR[n as usize].to_string();
    x783_protocol::FoundDevice {
        key: address.clone(),
        address: address.clone(),
        kind: x783_protocol::DeviceKind::X783,
        name: None,
        rssi: Some(rssi),
        best_rssi: Some(rssi),
        product_id: Some(0x030002),
        embedded_mac: Some(address.clone()),
        device_status: None,
        first_seen: 0.0,
        last_seen: 0.0,
        count: 3,
        addresses: vec![address],
    }
}

fn in_account(name: &str, n: usize, online: bool) -> x783_cloud::AccountChargerEntry {
    x783_cloud::AccountChargerEntry {
        address: NEAR[n].into(),
        iot_id: String::new(),
        name: name.into(),
        device_code: String::new(),
        online: Some(online),
    }
}

/// The controller as it is on that page, with invented values.
fn setup_at(c: &mut AppController, step: SetupStep, connection: Option<Connection>) {
    let s = &mut c.setup;
    s.open = true;
    s.step = step;
    s.journey = Some(Journey::NewCharger);
    s.connection = connection;
    s.found = vec![nearby(0, -52)];
    s.selected_found = Some(0);
    s.scan_done = true;
    s.checked = Some((setup::simulated_check(NEAR[0]), "UGREEN X783".into()));
    s.material = Some(x783_onboarding::FactorStatus { ready: false, unreadable: false, provenance: Default::default() });
    s.done_name = "UGREEN X783".into();
}

fn setup_wifi(c: &mut AppController) {
    setup_at(c, SetupStep::Wifi, Some(Connection::Cloud));
    let net = |ssid: &str, rssi: i8, locked: bool| x783_onboarding::WifiNetwork { ssid: ssid.into(), rssi, locked };
    c.setup.survey = Some(x783_onboarding::SurveyResult {
        address: NEAR[0].into(),
        mac: "020000000783".into(),
        serial: String::new(),
        networks: vec![
            net("Example Home", -46, true),
            net("Example Guest", -58, true),
            net("Example Workshop", -79, false),
            net("Example Garage", -84, true),
        ],
    });
    c.setup.selected_wifi = Some(0);
    c.setup.prefill_ssid = Some("Example Home".into());
}

fn setup_progress(c: &mut AppController, stages: [i32; 5], failure: Option<FailureKind>, error: &str) {
    setup_at(c, SetupStep::Progress, Some(Connection::Cloud));
    c.setup.provisioning_locked = failure.is_none();
    c.setup.stages = stages;
    c.setup.progress_text = "Installing the licence. The charger can take up to 90 seconds.".into();
    c.setup.elapsed_s = 21.0;
    c.setup.failure = failure;
    c.setup.error_text = error.into();
    if failure.is_some() {
        c.setup.failure_code = "pre_bind_wifi_unavailable".into();
        c.setup.report = "example".into();
    }
}

// ------------------------------------------------------------------------------ the catalogue

pub fn all(scale: f32, max: (f32, f32)) -> Vec<Shot> {
    use ColourTheme as Theme;
    use GraphPalette::{Aurora, Jade, Spectrum, Sunset};
    use OverviewStyle::{Bars, Pixel};
    use Scenario as S;
    use UiHealth::{Connecting, Disconnected, Live, Paused, Stale};

    let tab = |t: i32, slug: &str, title: &str| Shot::new(Surface::Dashboard(t), slug, title, scale);
    let ov = |slug: &str, title: &str| tab(0, slug, title);
    let ap = |slug: &str, title: &str| tab(1, slug, title).scene(S::Dynamic, 0.0, Live);
    let dn = |slug: &str, title: &str| tab(2, slug, title);
    let dv = |slug: &str, title: &str| tab(3, slug, title);
    let sy = |slug: &str, title: &str| tab(4, slug, title);
    let fl = |slug: &str, title: &str| Shot::new(Surface::Flyout, slug, title, scale);
    let tm = |slug: &str, title: &str| Shot::new(Surface::TrayMenu, slug, title, scale);
    let su = |slug: &str, title: &str| {
        Shot::new(Surface::Setup, slug, title, scale).without_simulator(Scene::FirstRun)
    };

    let mut v = vec![
        // ---------------------------------------------------------------- Overview
        ov("idle", "All ports idle").scene(S::Idle, 0.0, Live).quick(),
        ov("single", "One active device").scene(S::SinglePort, 0.0, Live).quick(),
        ov("multi-line", "Several active ports, Line").quick().resizing(),
        ov("multi-pixel", "Several active ports, Pixel").graph(Pixel, Aurora).quick(),
        ov("multi-bars", "Several active ports, Bars").graph(Bars, Aurora).quick(),
        ov("dynamic-line", "Dynamic load, Line").scene(S::Dynamic, 0.0, Live),
        ov("dynamic-pixel", "Dynamic load, Pixel").scene(S::Dynamic, 0.0, Live).graph(Pixel, Aurora),
        ov("dynamic-bars", "Dynamic load, Bars").scene(S::Dynamic, 0.0, Live).graph(Bars, Aurora),
        ov("near-capacity-line", "Near capacity, Line").scene(S::NearCapacity, 0.0, Live).quick(),
        ov("near-capacity-bars", "Near capacity, Bars").scene(S::NearCapacity, 0.0, Live).graph(Bars, Sunset),
        ov("suspended", "Readings suspended at night").scene(S::Overnight, 420.0, Paused).quick(),
        ov("stale", "Readings delayed").scene(S::ConnectionLoss, 155.0, Stale).quick(),
        ov("reconnecting", "Link lost, reconnecting").scene(S::ConnectionLoss, 185.0, Connecting),
        ov("disconnected", "Disconnected by the user").prepare(disconnect).health(Disconnected),
        ov("first-run", "No charger set up").without_simulator(Scene::FirstRun),
        ov("not-connected", "Charger set up, not connected").without_simulator(Scene::Configured(S::MultiPort)),
        ov("plug-unplug", "Devices plugged and unplugged").scene(S::PlugUnplug, 0.0, Live),
        ov("irregular", "Irregular Cloud polling, Bars").scene(S::IrregularPolling, 0.0, Live).graph(Bars, Aurora),
        ov("hour", "A full hour of history").scene(S::ExtendedHistory, 0.0, Live).history(3),
        ov("multi-1m", "One minute window").history(0),
        ov("multi-15m", "Fifteen minute window").history(2),
        ov("port-isolated", "One port selected").prepare(|c| c.toggle_port_isolation(1)),
        ov("inspector", "Reading inspected on the graph").scene(S::Dynamic, 0.0, Live).scrub(0.45),
        ov("palette-jade", "Jade palette, Pixel").graph(Pixel, Jade),
        ov("palette-sunset", "Sunset palette, Pixel").graph(Pixel, Sunset),
        ov("palette-spectrum", "Spectrum palette, Pixel").graph(Pixel, Spectrum),
        ov("menu-palette", "Graph palette menu").acts(OPEN_PALETTES).overlay(),
        ov("menu-palette-port", "Graph palette menu, C1 selected").prepare(|c| c.toggle_port_isolation(0)).acts(OPEN_PALETTES).overlay(),
        ov("menu-palette-port", "Graph palette menu, C1 selected, light").light().prepare(|c| c.toggle_port_isolation(0)).acts(OPEN_PALETTES).overlay(),
        ov("menu-palette-port-pixel", "Graph palette menu, C2 selected, Pixel").graph(Pixel, Sunset).prepare(|c| c.toggle_port_isolation(1)).acts(OPEN_PALETTES).overlay(),
        ov("menu-palette-port-bars", "Graph palette menu, DC selected, Bars, light").light().graph(Bars, Spectrum).prepare(|c| c.toggle_port_isolation(7)).acts(OPEN_PALETTES).overlay(),
        ov("menu-palette-port-custom", "Graph palette menu, C2 with a custom colour").graph(OverviewStyle::Line, Jade).prepare(|c| {
            custom_colours(c);
            c.toggle_port_isolation(1);
        }).acts(OPEN_PALETTES).overlay(),
        ov("menu-palette-port", "Graph palette menu, C1 selected, compact").size("minimum", MINIMUM).prepare(|c| c.toggle_port_isolation(0)).acts(OPEN_PALETTES).overlay(),
        ov("menu-palette-port-paused", "Graph palette menu, C1 selected, readings suspended, compact").scene(S::Overnight, 420.0, Paused).size("minimum", MINIMUM).prepare(|c| c.toggle_port_isolation(0)).acts(OPEN_PALETTES).overlay(),
        ov("menu-palette-port", "Graph palette menu, C1 selected, maximised").size("maximised", max).prepare(|c| c.toggle_port_isolation(0)).acts(OPEN_PALETTES).overlay(),
        ov("menu-scale", "Scale menu").acts(OPEN_SCALES).overlay(),
        ov("menu-mode", "Charging mode menu").acts(OPEN_MODES).overlay(),
        ov("menu-mode-confirm", "Charging mode confirmation")
            .prepare(|c| c.request_mode(2, Asked::Dashboard))
            .acts(OPEN_MODES)
            .overlay(),
        ov("multi-line", "Several active ports, light").light().quick(),
        ov("idle", "All ports idle, light").scene(S::Idle, 0.0, Live).light(),
        ov("suspended", "Readings suspended, light").scene(S::Overnight, 420.0, Paused).light(),
        ov("stale", "Readings delayed, light").scene(S::ConnectionLoss, 155.0, Stale).light(),
        ov("multi-line", "Minimum size").size("minimum", MINIMUM),
        ov("idle", "Minimum size, idle").scene(S::Idle, 0.0, Live).size("minimum", MINIMUM),
        ov("near-capacity-line", "Minimum size, near capacity")
            .scene(S::NearCapacity, 0.0, Live)
            .size("minimum", MINIMUM),
        ov("suspended", "Minimum size, suspended").scene(S::Overnight, 420.0, Paused).size("minimum", MINIMUM),
        ov("multi-line", "Just below the 980 px breakpoint").size("breakpoint", (978.0, 700.0)),
        ov("multi-line", "Just above the 980 px breakpoint").size("breakpoint", (982.0, 700.0)),
        ov("multi-line", "Tall window").size("tall", TALL),
        ov("multi-line", "Wide window").size("wide", WIDE),
        ov("suspended", "Wide window, suspended").scene(S::Overnight, 420.0, Paused).size("wide", WIDE),
        ov("multi-line", "Maximised").size("maximised", max),
        ov("idle", "Maximised, idle").scene(S::Idle, 0.0, Live).size("maximised", max),
        ov("menu-mode-confirm", "Charging mode confirmation, light")
            .prepare(|c| c.request_mode(3, Asked::Dashboard))
            .acts(OPEN_MODES)
            .light()
            .overlay(),
        ov("menu-mode-confirm", "Charging mode confirmation, minimum size")
            .prepare(|c| c.request_mode(3, Asked::Dashboard))
            .acts(OPEN_MODES)
            .size("minimum", MINIMUM)
            .overlay(),
        ov("menu-mode-confirm", "Charging mode confirmation, maximised")
            .prepare(|c| c.request_mode(3, Asked::Dashboard))
            .acts(OPEN_MODES)
            .size("maximised", max)
            .overlay(),
        ov("multi-bars", "Maximised, Bars").graph(Bars, Spectrum).size("maximised", max),
        ov("multi-pixel", "Maximised, Pixel").graph(Pixel, Spectrum).size("maximised", max),
        ov("dynamic-line", "Maximised, dynamic load").scene(S::Dynamic, 0.0, Live).size("maximised", max),
        ov("near-capacity-bars", "Maximised, near capacity")
            .scene(S::NearCapacity, 0.0, Live)
            .graph(Bars, Sunset)
            .size("maximised", max),
        ov("suspended", "Maximised, suspended").scene(S::Overnight, 420.0, Paused).size("maximised", max),
        ov("multi-line", "Maximised, light").light().size("maximised", max),
        ov("multi-1m-bars", "One minute window, Bars").graph(Bars, Aurora).history(0),
        ov("multi-15m-bars", "Fifteen minute window, Bars").graph(Bars, Aurora).history(2),
        ov("hour-bars", "A full hour of history, Bars").scene(S::ExtendedHistory, 0.0, Live).graph(Bars, Aurora).history(3),
        ov("irregular-line", "Irregular Cloud polling, Line").scene(S::IrregularPolling, 0.0, Live),
        ov("reconnected", "Readings after a gap").scene(S::ConnectionLoss, 330.0, Live),
        ov("fixed-scale", "Fixed 300 W scale").prepare(|c| c.set_y_scale_mode(1)),
        ov("night-scheduled", "Night schedule ahead").prepare(|c| {
            c.set_night_mode("dark");
            play(c, 5.0);
        }),
        ov("night-continuous", "Night with continuous readings")
            .scene(S::Overnight, 0.0, Live)
            .prepare(|c| night(c, "continuous")),
        ov("reconnecting", "Minimum size, reconnecting")
            .scene(S::ConnectionLoss, 185.0, Connecting)
            .size("minimum", MINIMUM),
        ov("inspector-edge", "Reading inspected at the right edge").scene(S::Dynamic, 0.0, Live).scrub(0.97),
        // ---------------------------------------------------------------- Appearance
        // The four sections at every size and scale are added below; these are their single states.
        // The previews show fixed example readings, so a scenario only changes the page around them.
        ap("overview-pixel", "Pixel, Spectrum").graph(Pixel, Spectrum).dash(|w| open(w, 0, 0, -1)),
        ap("overview-bars", "Bars, Sunset").graph(Bars, Sunset).dash(|w| open(w, 0, 0, -1)),
        ap("overview-jade", "Line, Jade").graph(OverviewStyle::Line, Jade).dash(|w| open(w, 0, 0, -1)),
        ap("overview-port", "One port in the preview: its own colour, not the palette").dash(|w| open(w, 0, 0, 1)).quick(),
        ap("overview-port", "One port in the preview, light").dash(|w| open(w, 0, 0, 1)).light(),
        ap("overview-port", "One port in the preview, compact").dash(|w| open(w, 0, 0, 1)).size("minimum", MINIMUM).scrolls(),
        ap("overview-all-ports", "Example with all ports active").dash(|w| open(w, 0, 1, -1)),
        ap("overview-one-port", "Example with one active port").dash(|w| open(w, 0, 2, -1)),
        ap("overview-change", "Example with a change of transport").dash(|w| open(w, 0, 3, -1)),
        ap("overview-night", "Example of a night pause").dash(|w| open(w, 0, 4, -1)),
        ap("overview-offline", "Example with the charger offline").dash(|w| open(w, 0, 5, -1)),
        ap("overview-options", "Fixed scale, no transport history")
            .prepare(|c| { other_options(c); without_transport(c); })
            .dash(|w| open(w, 0, 3, -1)),
        ap("flyout-precision", "Precision").viz(VizStyle::Precision, Theme::DefaultGreen).dash(|w| open(w, 1, 0, -1)),
        ap("flyout-scope", "Oscilloscope, Cyberpunk").viz(VizStyle::Oscilloscope, Theme::Cyberpunk).dash(|w| open(w, 1, 0, -1)),
        ap("flyout-radial", "Radial, Sunset").viz(VizStyle::Radial, Theme::Sunset).dash(|w| open(w, 1, 0, -1)),
        ap("flyout-minimal", "Minimal, Ice").viz(VizStyle::Minimal, Theme::Ice).dash(|w| open(w, 1, 0, -1)),
        ap("flyout-graphite", "Graphite, colour mode Port").viz(VizStyle::PixelCurrent, Theme::Graphite).dash(|w| open(w, 1, 0, -1)),
        ap("flyout-rainbow", "Rainbow").viz(VizStyle::PixelCurrent, Theme::Rainbow).dash(|w| open(w, 1, 0, -1)),
        ap("flyout-rainbow", "Rainbow, light").viz(VizStyle::PixelCurrent, Theme::Rainbow).dash(|w| open(w, 1, 0, -1)).light(),
        ap("flyout-port", "One port in the preview").dash(|w| open(w, 1, 0, 4)),
        ap("flyout-change", "Example with a change of transport").dash(|w| open(w, 1, 3, -1)),
        ap("flyout-night", "Example of a night pause").dash(|w| open(w, 1, 4, -1)),
        ap("flyout-offline", "Example with the charger offline").dash(|w| open(w, 1, 5, -1)),
        ap("flyout-options", "Widest pixel pitch, fixed scale, no transport history")
            .prepare(|c| { other_options(c); without_transport(c); })
            .dash(|w| open(w, 1, 0, -1)),
        ap("colours-custom", "Custom colours, one port edited").prepare(custom_colours).dash(|w| open(w, 2, 0, -1)).quick(),
        ap("colours-custom", "Custom colours, light").prepare(custom_colours).dash(|w| open(w, 2, 0, -1)).light(),
        ap("colours-custom", "Custom colours, compact")
            .prepare(custom_colours)
            .dash(|w| open(w, 2, 0, -1))
            .size("minimum", MINIMUM)
            .scrolls(),
        ap("colours-invalid", "Invalid value").prepare(|c| c.apply_colour_hex(1, "#12")).dash(|w| open(w, 2, 0, -1)),
        ap("colours-reset", "All port colours reset")
            .prepare(|c| {
                custom_colours(c);
                c.reset_appearance(2);
            })
            .dash(|w| open(w, 2, 0, -1)),
        ap("colours-radial", "The Flyout as a gauge").viz(VizStyle::Radial, Theme::DefaultGreen).dash(|w| open(w, 2, 0, -1)),
        ap("application-kinetic", "Kinetic icon").prepare(|c| { c.set_icon_choice(1); }).dash(|w| open(w, 3, 0, -1)),
        ap("application-pulse", "Pulse icon").prepare(|c| { c.set_icon_choice(2); }).dash(|w| open(w, 3, 0, -1)),
        ap("application-custom", "Theme samples with other choices, reduced motion")
            .graph(Bars, Spectrum)
            .prepare(|c| { custom_colours(c); other_options(c); })
            .dash(|w| open(w, 3, 0, -1)),
        ap("live-data", "Real readings: the preview is the same").dash(|w| { live_data(w); open(w, 0, 0, -1) }),
        ap("distributed", "Distributed build, without the simulator").dash(|w| { distributed(w); open(w, 0, 0, -1) }).quick(),
        ap("distributed", "Distributed build, compact").dash(|w| { distributed(w); open(w, 0, 0, -1) }).size("minimum", MINIMUM).scrolls(),
        ap("suspended", "Readings suspended").scene(S::Overnight, 420.0, Paused).dash(|w| open(w, 0, 0, -1)),
        ap("suspended", "Readings suspended, compact")
            .scene(S::Overnight, 420.0, Paused)
            .size("minimum", MINIMUM)
            .dash(|w| open(w, 1, 0, -1))
            .scrolls(),
        ap("disconnected", "Disconnected by the user").prepare(disconnect).health(Disconnected).dash(|w| open(w, 0, 0, -1)),
        ap("not-connected", "Without a connection").without_simulator(Scene::Configured(S::MultiPort)).dash(|w| open(w, 1, 0, -1)),
        // ---------------------------------------------------------------- Display & Night
        dn("clock-builtin", "Clock on a built-in wallpaper").quick().scrolls().resizing(),
        dn("wallpaper-custom", "Synthetic custom wallpaper active").prepare(apply_wallpaper).quick(),
        dn("clock-left", "Left-aligned clock").prepare(|c| {
            c.set_clock_style(1);
            play(c, 5.0);
        }),
        dn("clock-off", "Clock off").prepare(|c| {
            c.toggle_pref("clock_enabled");
            play(c, 5.0);
        }),
        dn("schedule-day", "Daytime brightness schedule on").page(1).quick().prepare(|c| {
            c.toggle_pref("schedule");
            play(c, 5.0);
        }),
        dn("night-dark", "Screen off, readings suspended").page(2).scene(S::Overnight, 420.0, Paused).quick().scrolls(),
        dn("night-sampling", "Screen off, periodic sampling").page(2)
            .scene(S::Overnight, 0.0, Paused)
            .prepare(|c| night(c, "sample")),
        dn("night-continuous", "Screen off, continuous readings").page(2)
            .scene(S::Overnight, 0.0, Live)
            .prepare(|c| night(c, "continuous")),
        dn("night-clock-only", "Clock only at night").page(2).scene(S::Overnight, 0.0, Live).prepare(|c| {
            c.set_night_mode("clock");
            play(c, 420.0);
        }),
        dn("not-connected", "No settings read yet").without_simulator(Scene::Configured(S::MultiPort)),
        dn("sheet-empty", "Wallpaper sheet without an image")
            .page(3)
            .prepare(|c| c.open_wallpaper_upload())
            .overlay(),
        dn("sheet-ready", "Wallpaper sheet, ready to upload")
            .page(3)
            .prepare(choose_wallpaper)
            .overlay()
            .quick(),
        dn("sheet-stored", "Wallpaper sheet, stored on the charger")
            .page(3)
            .prepare(upload_wallpaper)
            .overlay(),
        dn("sheet-ready", "Wallpaper sheet at minimum size")
            .page(3)
            .prepare(choose_wallpaper)
            .size("minimum", MINIMUM)
            .overlay(),
        dn("sheet-ready", "Wallpaper sheet, light")
            .page(3)
            .prepare(choose_wallpaper)
            .light()
            .overlay(),
        // ---------------------------------------------------------------- Devices
        dv("signed-in", "Connected and signed in").prepare(inventory).dash(signed_in).quick().resizing(),
        dv("signed-out", "Connected, account signed out").dash(signed_out),
        dv("evicted", "Account session ended by the phone").prepare(inventory).dash(evicted),
        dv("bluetooth", "Connected over Bluetooth").scene(S::PlugUnplug, 0.0, Live),
        dv("first-run", "No charger set up").without_simulator(Scene::FirstRun).quick(),
        dv("not-connected", "Cloud link needs reconnection").without_simulator(Scene::Configured(S::MultiPort)),
        dv("suspended", "Connected, readings suspended")
            .scene(S::Overnight, 420.0, Paused)
            .prepare(inventory)
            .dash(signed_in),
        dv("reconnecting", "Link lost, reconnecting")
            .scene(S::ConnectionLoss, 185.0, Connecting)
            .prepare(inventory)
            .dash(signed_in),
        dv("charger-offline", "Charger offline in the Cloud").prepare(|c| {
            inventory(c);
            c.account_devices[0] = charger(SIM_NAME, 1, false, true);
        }).dash(|w| {
            signed_in(w);
            w.set_health(UiHealth::Unavailable as i32);
            w.set_transport_pill_text("Cloud".into());
            w.set_transport_pill_state("Offline".into());
            w.set_monitoring_status_text("Charger offline in UGREEN Cloud (session retained)".into());
            banner(w, 3, "Charger appears offline in UGREEN Cloud", "Your Cloud session is retained. Run a listen-only Bluetooth check to see if the charger is advertising nearby, or switch to Local Bluetooth.");
        }),
        dv("setup-unfinished", "Earlier setup did not finish").prepare(inventory).dash(|w| {
            signed_in(w);
            banner(w, 1, "An earlier charger setup did not finish", "Check setup status read-only against UGREEN Cloud before retrying so no writes are duplicated.");
        }),
        dv("inventory-loading", "Account chargers loading").dash(|w| {
            signed_in(w);
            w.set_inventory_state(1);
            w.set_inventory_refreshing(true);
            w.set_inventory_meta_text("Loading…".into());
        }),
        dv("inventory-error", "Account chargers failed to load").dash(|w| {
            signed_in(w);
            w.set_inventory_state(4);
            w.set_inventory_error_text("UGREEN Cloud did not answer in time.".into());
        }),
        dv("inventory-long", "Seven account chargers").prepare(long_inventory).dash(signed_in),
        dv("confirm-forget", "Forget account confirmation").prepare(|c| {
            inventory(c);
            c.request_forget_account();
        }).dash(signed_in),
        dv("confirm-remove", "Remove local charger confirmation").prepare(|c| {
            inventory(c);
            c.request_remove_local_charger();
        }).dash(signed_in),
        dv("confirm-unbind", "Remove from account confirmation").prepare(|c| {
            inventory(c);
            c.request_unbind_device("SIM-0002".into(), "Office charger".into());
        }).dash(signed_in),
        dv("signed-in", "Light").prepare(inventory).dash(signed_in).light(),
        dv("signed-in", "Minimum size").prepare(inventory).dash(signed_in).size("minimum", MINIMUM),
        dv("confirm-unbind", "Minimum size with banner and confirmations").prepare(|c| {
            inventory(c);
            c.request_forget_account();
            c.request_unbind_device("SIM-0002".into(), "Office charger".into());
        }).dash(|w| {
            signed_in(w);
            banner(w, 1, "An earlier charger setup did not finish", "Check setup status read-only against UGREEN Cloud before retrying so no writes are duplicated.");
        }).size("minimum", MINIMUM),
        dv("signed-in", "Wide window").prepare(inventory).dash(signed_in).size("wide", WIDE),
        dv("signed-in", "Maximised").prepare(inventory).dash(signed_in).size("maximised", max),
        // ---------------------------------------------------------------- System
        sy("live", "Diagnostics, activity log and simulator").quick().scrolls().resizing(),
        sy("suspended", "Night diagnostics").scene(S::Overnight, 420.0, Paused).scrolls(),
        sy("not-connected", "Simulator stopped").without_simulator(Scene::Configured(S::MultiPort)).scrolls(),
        sy("recording", "Screen wake log recording").dash(|w| {
            w.set_trace_active(true);
            w.set_trace_status_text("Recording".into());
        }),
        sy("material-unreadable", "Setup component needs a reset").dash(|w| {
            w.set_setup_material_unreadable(true);
            w.set_setup_material_text("The cached setup file cannot be read by this Windows user.".into());
        }),
        sy("live", "Light").light(),
        sy("live", "Minimum size").size("minimum", MINIMUM).scrolls(),
        sy("live", "Wide window").size("wide", WIDE).scrolls(),
        sy("live", "Maximised").size("maximised", max),
        // ---------------------------------------------------------------- Flyout
        fl("precision", "Precision").viz(VizStyle::Precision, Theme::DefaultGreen).quick(),
        fl("pixel-current", "Pixel Current").quick().scrolls(),
        fl("oscilloscope", "Oscilloscope").viz(VizStyle::Oscilloscope, Theme::DefaultGreen).quick(),
        fl("radial", "Radial").viz(VizStyle::Radial, Theme::DefaultGreen).quick(),
        fl("minimal", "Minimal").viz(VizStyle::Minimal, Theme::DefaultGreen).quick(),
        fl("theme-ice", "Ice theme, Precision").viz(VizStyle::Precision, Theme::Ice),
        fl("theme-sunset", "Sunset theme, Radial").viz(VizStyle::Radial, Theme::Sunset),
        fl("theme-rainbow", "Rainbow theme, Pixel Current").viz(VizStyle::PixelCurrent, Theme::Rainbow),
        fl("theme-cyberpunk", "Cyberpunk theme, Oscilloscope").viz(VizStyle::Oscilloscope, Theme::Cyberpunk),
        fl("theme-graphite", "Graphite theme, Minimal").viz(VizStyle::Minimal, Theme::Graphite),
        fl("by-port", "Coloured by port, Precision")
            .viz(VizStyle::Precision, Theme::DefaultGreen)
            .mapping(ColourMapping::ByPort),
        fl("precision", "Precision, light").viz(VizStyle::Precision, Theme::DefaultGreen).light(),
        fl("pixel-current", "Pixel Current, light").light().quick(),
        fl("oscilloscope", "Oscilloscope, light").viz(VizStyle::Oscilloscope, Theme::DefaultGreen).light(),
        fl("radial", "Radial, light").viz(VizStyle::Radial, Theme::DefaultGreen).light(),
        fl("minimal", "Minimal, light").viz(VizStyle::Minimal, Theme::DefaultGreen).light(),
        fl("idle-precision", "Idle, Precision").scene(S::Idle, 0.0, Live).viz(VizStyle::Precision, Theme::DefaultGreen),
        fl("idle-pixel-current", "Idle, Pixel Current").scene(S::Idle, 0.0, Live).quick(),
        fl("idle-oscilloscope", "Idle, Oscilloscope")
            .scene(S::Idle, 0.0, Live)
            .viz(VizStyle::Oscilloscope, Theme::DefaultGreen),
        fl("idle-radial", "Idle, Radial").scene(S::Idle, 0.0, Live).viz(VizStyle::Radial, Theme::DefaultGreen),
        fl("idle-minimal", "Idle, Minimal").scene(S::Idle, 0.0, Live).viz(VizStyle::Minimal, Theme::DefaultGreen),
        fl("single", "One active device").scene(S::SinglePort, 0.0, Live),
        fl("near-capacity", "Near capacity").scene(S::NearCapacity, 0.0, Live),
        fl("suspended", "Readings suspended").scene(S::Overnight, 420.0, Paused).quick(),
        fl("stale", "Readings delayed").scene(S::ConnectionLoss, 155.0, Stale),
        fl("reconnecting", "Link lost, reconnecting").scene(S::ConnectionLoss, 185.0, Connecting),
        fl("disconnected", "Disconnected by the user").prepare(disconnect).health(Disconnected).quick(),
        fl("first-run", "No charger set up").without_simulator(Scene::FirstRun),
        fl("port-isolated", "One port selected").prepare(|c| c.toggle_port_isolation(0)),
        fl("mode-confirm", "Charging mode confirmation").prepare(|c| c.request_mode(1, Asked::Flyout)),
        fl("dynamic-precision", "Changing load, Precision").scene(S::Dynamic, 0.0, Live).viz(VizStyle::Precision, Theme::DefaultGreen),
        fl("dynamic-pixel-current", "Changing load, Pixel Current").scene(S::Dynamic, 0.0, Live).viz(VizStyle::PixelCurrent, Theme::DefaultGreen),
        fl("dynamic-oscilloscope", "Changing load, Oscilloscope").scene(S::Dynamic, 0.0, Live).viz(VizStyle::Oscilloscope, Theme::DefaultGreen),
        fl("dynamic-radial", "Changing load, Radial").scene(S::Dynamic, 0.0, Live).viz(VizStyle::Radial, Theme::DefaultGreen),
        fl("dynamic-minimal", "Changing load, Minimal").scene(S::Dynamic, 0.0, Live).viz(VizStyle::Minimal, Theme::DefaultGreen),
        fl("irregular-pixel-current", "Irregular readings, Pixel Current").scene(S::IrregularPolling, 0.0, Live).viz(VizStyle::PixelCurrent, Theme::DefaultGreen),
        fl("irregular-oscilloscope", "Irregular readings, Oscilloscope").scene(S::IrregularPolling, 0.0, Live).viz(VizStyle::Oscilloscope, Theme::DefaultGreen),
        fl("irregular-minimal", "Irregular readings, Minimal").scene(S::IrregularPolling, 0.0, Live).viz(VizStyle::Minimal, Theme::DefaultGreen),
        fl("near-capacity-precision", "Near capacity, Precision").scene(S::NearCapacity, 0.0, Live).viz(VizStyle::Precision, Theme::DefaultGreen),
        fl("near-capacity-oscilloscope", "Near capacity, Oscilloscope").scene(S::NearCapacity, 0.0, Live).viz(VizStyle::Oscilloscope, Theme::DefaultGreen),
        fl("near-capacity-radial", "Near capacity, Radial").scene(S::NearCapacity, 0.0, Live).viz(VizStyle::Radial, Theme::DefaultGreen),
        fl("near-capacity-minimal", "Near capacity, Minimal").scene(S::NearCapacity, 0.0, Live).viz(VizStyle::Minimal, Theme::DefaultGreen),
        fl("suspended-precision", "Readings suspended, Precision").scene(S::Overnight, 420.0, Paused).viz(VizStyle::Precision, Theme::DefaultGreen),
        fl("suspended-oscilloscope", "Readings suspended, Oscilloscope").scene(S::Overnight, 420.0, Paused).viz(VizStyle::Oscilloscope, Theme::DefaultGreen),
        fl("suspended-radial", "Readings suspended, Radial").scene(S::Overnight, 420.0, Paused).viz(VizStyle::Radial, Theme::DefaultGreen),
        fl("suspended-minimal", "Readings suspended, Minimal").scene(S::Overnight, 420.0, Paused).viz(VizStyle::Minimal, Theme::DefaultGreen),
        fl("stale-precision", "Readings delayed, Precision").scene(S::ConnectionLoss, 155.0, Stale).viz(VizStyle::Precision, Theme::DefaultGreen),
        fl("stale-oscilloscope", "Readings delayed, Oscilloscope").scene(S::ConnectionLoss, 155.0, Stale).viz(VizStyle::Oscilloscope, Theme::DefaultGreen),
        fl("stale-radial", "Readings delayed, Radial").scene(S::ConnectionLoss, 155.0, Stale).viz(VizStyle::Radial, Theme::DefaultGreen),
        fl("stale-minimal", "Readings delayed, Minimal").scene(S::ConnectionLoss, 155.0, Stale).viz(VizStyle::Minimal, Theme::DefaultGreen),
        fl("disconnected-precision", "Disconnected, Precision").prepare(disconnect).health(Disconnected).viz(VizStyle::Precision, Theme::DefaultGreen),
        fl("disconnected-oscilloscope", "Disconnected, Oscilloscope").prepare(disconnect).health(Disconnected).viz(VizStyle::Oscilloscope, Theme::DefaultGreen),
        fl("disconnected-radial", "Disconnected, Radial").prepare(disconnect).health(Disconnected).viz(VizStyle::Radial, Theme::DefaultGreen),
        fl("disconnected-minimal", "Disconnected, Minimal").prepare(disconnect).health(Disconnected).viz(VizStyle::Minimal, Theme::DefaultGreen),
        fl("by-port-pixel-current", "Coloured by port, Pixel Current").viz(VizStyle::PixelCurrent, Theme::DefaultGreen).mapping(ColourMapping::ByPort),
        fl("by-port-oscilloscope", "Coloured by port, Oscilloscope").viz(VizStyle::Oscilloscope, Theme::DefaultGreen).mapping(ColourMapping::ByPort),
        fl("by-port-radial", "Coloured by port, Radial").viz(VizStyle::Radial, Theme::DefaultGreen).mapping(ColourMapping::ByPort),
        fl("by-port-minimal", "Coloured by port, Minimal").viz(VizStyle::Minimal, Theme::DefaultGreen).mapping(ColourMapping::ByPort),
        fl("first-run-radial", "No charger set up, Radial")
            .without_simulator(Scene::FirstRun)
            .viz(VizStyle::Radial, Theme::DefaultGreen),
        fl("mode-confirm", "Charging mode confirmation, light").prepare(|c| c.request_mode(1, Asked::Flyout)).light(),
        fl("mode-confirm", "Charging mode confirmation on a small display")
            .prepare(|c| c.request_mode(1, Asked::Flyout))
            .size("narrow", (360.0, 560.0))
            .scrolls(),
        fl("suspended", "Readings suspended on a small display")
            .scene(S::Overnight, 420.0, Paused)
            .size("narrow", (360.0, 560.0))
            .scrolls(),
        fl("radial", "Radial on a small display")
            .viz(VizStyle::Radial, Theme::DefaultGreen)
            .size("narrow", (360.0, 560.0))
            .scrolls(),
        fl("precision", "Precision on a small display")
            .viz(VizStyle::Precision, Theme::DefaultGreen)
            .size("narrow", (360.0, 560.0))
            .scrolls(),
        fl("pinned", "Pinned, with tooltip").prepare(|c| c.pinned = true).acts(FLYOUT_PIN),
        fl("tooltip-pin", "Pin tooltip").acts(FLYOUT_PIN),
        fl("tooltip-close", "Close tooltip").acts(FLYOUT_CLOSE),
        fl("hover-dashboard", "Dashboard button hovered").acts(FLYOUT_DASHBOARD),
        fl("pixel-current", "Clamped to a small display").size("narrow", (360.0, 560.0)).scrolls(),
        // ---------------------------------------------------------------- Tray
        tm("menu-live", "Context menu, live").quick(),
        tm("menu-live", "Context menu, light").light(),
        tm("menu-suspended", "Context menu, readings suspended").scene(S::Overnight, 420.0, Paused),
        tm("menu-stale", "Context menu, readings delayed").scene(S::ConnectionLoss, 155.0, Stale),
        tm("menu-disconnected", "Context menu, disconnected").prepare(disconnect).health(Disconnected),
        tm("menu-exit", "Context menu, Exit hovered").acts(TRAY_EXIT),
        Shot::new(Surface::TrayIcons(32), "icons-32px", "Tray icon states at 32 px (200 % scaling)", scale).quick(),
        Shot::new(Surface::TrayIcons(24), "icons-24px", "Tray icon states at 24 px (150 % scaling)", scale),
        Shot::new(Surface::TrayIcons(20), "icons-20px", "Tray icon states at 20 px (125 % scaling)", scale),
        Shot::new(Surface::TrayIcons(16), "icons-16px", "Tray icon states at 16 px (100 % scaling)", scale),
        // ---------------------------------------------------------------- Dialogs
        dialog(dv("sign-in", "Sign-in sheet").dash(signed_out), |c| c.signin_sheet_open = true).quick(),
        dialog(dv("sign-in-error", "Sign-in sheet, refused").dash(signed_out), |c| {
            c.signin_sheet_open = true;
            c.signin_prefill_email = Some("demo@example.com".into());
            c.signin_sheet_error = "UGREEN did not accept this e-mail address and password.".into();
        }),
        dialog(dv("sign-in", "Sign-in sheet, light").dash(signed_out), |c| c.signin_sheet_open = true).light(),
        su("setup-1-start", "Setup: first page").quick(),
        su("setup-1-start", "Setup: Bluetooth chosen, light").light().prepare(|c| c.setup.journey = Some(Journey::Bluetooth)),
        su("setup-1-start", "Setup at its minimum size, earlier registration open").size("minimum", (600.0, 460.0)).prepare(|c| {
            c.setup.journey = Some(Journey::NewCharger);
            c.pending_journal_banner = true;
        }),
        su("setup-2-sign-in", "Setup: sign in").prepare(|c| {
            c.setup.journey = Some(Journey::Account);
            c.setup.step = SetupStep::SignIn;
        }),
        su("setup-2-sign-in", "Setup: sign in refused, light").light().prepare(|c| {
            c.setup.journey = Some(Journey::Account);
            c.setup.step = SetupStep::SignIn;
            c.setup.error_text = "The sign-in did not succeed: UGREEN did not accept this e-mail address and password.".into();
        }),
        su("setup-3-account", "Setup: chargers of the account").prepare(|c| {
            c.setup.journey = Some(Journey::Account);
            c.setup.step = SetupStep::AccountList;
            c.setup.account_chargers = vec![in_account("Desk charger", 0, true), in_account("Office charger", 1, false)];
            c.setup.selected_account = Some(1);
        }),
        su("setup-4-search", "Setup: listening").prepare(|c| {
            setup_at(c, SetupStep::Find, None);
            c.setup.checked = None;
            c.setup.found.clear();
            c.setup.scanning = true;
        }),
        su("setup-4-none", "Setup: nothing heard").prepare(|c| {
            setup_at(c, SetupStep::Find, None);
            c.setup.checked = None;
            c.setup.found.clear();
            c.setup.selected_found = None;
        }),
        su("setup-4-two", "Setup: two chargers nearby").prepare(|c| {
            setup_at(c, SetupStep::Find, None);
            c.setup.checked = None;
            c.setup.found = vec![nearby(0, -52), nearby(1, -79)];
            c.setup.selected_found = None;
        }),
        su("setup-4-checked", "Setup: charger checked").prepare(|c| setup_at(c, SetupStep::Find, None)).quick(),
        su("setup-5-connection", "Setup: nothing chosen yet").prepare(|c| setup_at(c, SetupStep::Connection, None)).quick(),
        su("setup-5-connection", "Setup: Bluetooth chosen, light")
            .light()
            .prepare(|c| setup_at(c, SetupStep::Connection, Some(Connection::Bluetooth))),
        su("setup-5-connection", "Setup: Cloud chosen at the minimum size")
            .size("minimum", (600.0, 460.0))
            .prepare(|c| setup_at(c, SetupStep::Connection, Some(Connection::Cloud))),
        su("setup-6-prepare", "Setup: what a registration needs")
            .prepare(|c| setup_at(c, SetupStep::Prepare, Some(Connection::Cloud)))
            .quick(),
        su("setup-6-prepare", "Setup: download under way, light").light().prepare(|c| {
            setup_at(c, SetupStep::Prepare, Some(Connection::Cloud));
            c.setup.material_busy = true;
            c.setup.material_progress = 0.42;
            c.setup.material_text = "Downloading: 34 of 80 MB".into();
        }),
        su("setup-6-listed", "Setup: already in the account, offline").prepare(|c| {
            setup_at(c, SetupStep::Prepare, Some(Connection::Cloud));
            c.setup.account_chargers = vec![in_account("Desk charger", 0, false)];
        }),
        su("setup-6-again", "Setup: registered by this PC before").prepare(|c| {
            setup_at(c, SetupStep::Prepare, Some(Connection::Cloud));
            c.setup.material.as_mut().unwrap().ready = true;
            c.setup.reset_needed = true;
        }),
        su("setup-7-wifi", "Setup: Wi-Fi for the charger").prepare(setup_wifi).quick(),
        su("setup-7-wifi", "Setup: Wi-Fi at the minimum size, light").light().size("minimum", (600.0, 460.0)).prepare(setup_wifi),
        su("setup-8-progress", "Setup: registration under way").prepare(|c| setup_progress(c, [2, 2, 2, 1, 0], None, "")).quick(),
        su("setup-8-before", "Setup: stopped before anything was sent").prepare(|c| {
            let why = "The charger cannot see that Wi-Fi network any more.";
            setup_progress(c, [3, 0, 0, 0, 0], Some(FailureKind::NotAttempted), why);
        }),
        su("setup-8-half", "Setup: stopped half way, light").light().prepare(|c| {
            let why = "The charger reported a wrong Wi-Fi password.";
            setup_progress(c, [2, 2, 3, 0, 0], Some(FailureKind::WifiFailed), why);
        }),
        su("setup-8-written", "Setup: not confirmed yet").prepare(|c| {
            let why = "The charger is registered, but UGREEN does not report it online yet.";
            setup_progress(c, [2, 2, 2, 2, 3], Some(FailureKind::ConfirmationPending), why);
        }),
        su("setup-8-licence", "Setup: licence not confirmed").prepare(|c| {
            let why = "The charger answered a setup step with an error (licence answer 05).";
            setup_progress(c, [2, 2, 2, 3, 0], Some(FailureKind::LicenceUnclear), why);
        }),
        su("setup-8-unknown", "Setup: result not known").prepare(|c| {
            setup_progress(c, [3, 0, 0, 0, 0], Some(FailureKind::Unknown), "Windows did not release the Bluetooth connection to the charger.");
        }),
        su("setup-4-bluetooth", "Setup: checked, Bluetooth chosen on the first page").prepare(|c| {
            setup_at(c, SetupStep::Find, Some(Connection::Bluetooth));
            c.setup.journey = Some(Journey::Bluetooth);
        }),
        su("setup-9-waiting", "Setup: waiting for the first reading").prepare(|c| setup_at(c, SetupStep::Done, Some(Connection::Bluetooth))),
        su("setup-9-connected", "Setup: first reading received").quick().prepare(|c| {
            setup_at(c, SetupStep::Done, Some(Connection::Bluetooth));
            c.setup.first_reading = FirstReading::Received;
        }),
        su("setup-9-overdue", "Setup: no reading yet, light").light().prepare(|c| {
            setup_at(c, SetupStep::Done, Some(Connection::Cloud));
            c.setup.first_reading = FirstReading::Overdue;
        }),

        // ---------------------------------------------------------------- Transport history
        ov("transport-switch", "Cloud to Bluetooth and back").scene(S::ProviderSwitch, 100.0, Live).quick(),
        ov("transport-switch-pixel", "Both directions, Pixel").scene(S::ProviderSwitch, 100.0, Live).graph(Pixel, Aurora),
        ov("transport-switch-bars", "Both directions, Bars").scene(S::ProviderSwitch, 100.0, Live).graph(Bars, Aurora),
        ov("transport-switch-jade", "Jade palette").scene(S::ProviderSwitch, 100.0, Live).graph(Pixel, Jade),
        ov("transport-switch-sunset", "Sunset palette").scene(S::ProviderSwitch, 100.0, Live).graph(OverviewStyle::Line, Sunset),
        ov("transport-switch-spectrum", "Spectrum palette").scene(S::ProviderSwitch, 100.0, Live).graph(Bars, Spectrum),
        ov("transport-switch-hidden", "Transport history hidden").scene(S::ProviderSwitch, 100.0, Live)
            .prepare(|c| c.appearance.set_overview_history(TransportDisplay::Never)),
        ov("transport-switch-hover", "Change explained").scene(S::ProviderSwitch, 100.0, Live).strip(0.6735),
        ov("transport-switch-inspector", "Reading that completed a change").scene(S::ProviderSwitch, 100.0, Live).scrub(0.6735),
        ov("transport-switch-1m", "One minute").scene(S::ProviderSwitch, 25.0, Live).history(0),
        ov("transport-left", "The change has left the range: no history").scene(S::ProviderSwitch, 100.0, Live).history(0),
        ov("transport-stable", "Nothing changed: no history").scene(S::MultiPort, 100.0, Live),
        ov("transport-always", "Nothing changed, history always shown").scene(S::MultiPort, 100.0, Live)
            .prepare(|c| c.appearance.set_overview_history(TransportDisplay::Always)),
        ov("transport-failed-always", "Failed switch, history always shown").scene(S::FailedSwitch, 20.0, Live)
            .prepare(|c| c.appearance.set_overview_history(TransportDisplay::Always)),
        ov("transport-loss-now", "Connection lost and not back").scene(S::LinkLoss, 100.0, Connecting),
        dv("transport-changed", "The last change of transport").scene(S::ProviderSwitch, 100.0, Live).quick(),
        ov("transport-gaps", "Switching with missing readings").scene(S::SwitchWithGaps, 100.0, Live).quick(),
        ov("transport-gaps-pixel", "Missing readings, Pixel").scene(S::SwitchWithGaps, 100.0, Live).graph(Pixel, Aurora),
        ov("transport-gaps-bars", "Missing readings, Bars").scene(S::SwitchWithGaps, 100.0, Live).graph(Bars, Aurora),
        ov("transport-gaps-hover", "Change with missing readings explained").scene(S::SwitchWithGaps, 100.0, Live).strip(0.95),
        ov("transport-gaps-hover-gap", "Gap without a change explained").scene(S::SwitchWithGaps, 100.0, Live).strip(0.49),
        ov("transport-repeated", "Repeated switching").scene(S::RepeatedSwitch, 20.0, Live),
        ov("transport-repeated-15m", "Repeated switching, 15 min").scene(S::RepeatedSwitch, 20.0, Live).history(2),
        ov("transport-repeated-1h", "Repeated switching, one hour").scene(S::RepeatedSwitch, 2720.0, Live).history(3),
        ov("transport-repeated-1h-bars", "Repeated switching, one hour, Bars").scene(S::RepeatedSwitch, 2720.0, Live).history(3).graph(Bars, Aurora),
        ov("transport-repeated-1h-hover", "Closely spaced changes explained").scene(S::RepeatedSwitch, 2720.0, Live).history(3).strip(0.5),
        ov("transport-failed", "Failed switch and recovery").scene(S::FailedSwitch, 20.0, Live),
        ov("transport-failed-hover", "Failed switch explained").scene(S::FailedSwitch, 20.0, Live).strip(0.79).prepare(|c| c.appearance.set_overview_history(TransportDisplay::Always)),
        ov("transport-switching", "A switch in progress").scene(S::FailedSwitch, 265.0, Connecting).strip(0.97).prepare(|c| c.appearance.set_overview_history(TransportDisplay::Always)),
        ov("transport-loss", "Connection loss without a change").scene(S::LinkLoss, 20.0, Live),
        ov("transport-loss-hover", "Connection loss explained").scene(S::LinkLoss, 20.0, Live).strip(0.28).prepare(|c| c.appearance.set_overview_history(TransportDisplay::Always)),
        ov("transport-loss-short-hover", "Short loss, no reading missed").scene(S::LinkLoss, 20.0, Live).strip(0.6345).prepare(|c| c.appearance.set_overview_history(TransportDisplay::Always)),
        ov("transport-polling", "Changed polling interval").scene(S::PollingChange, 20.0, Live).history(2),
        ov("transport-polling-hover", "Changed polling interval explained").scene(S::PollingChange, 20.0, Live).strip(0.334).prepare(|c| c.appearance.set_overview_history(TransportDisplay::Always)),
        ov("transport-night-15m", "Night pause in the strip").scene(S::Overnight, 700.0, Paused).history(2).prepare(|c| c.appearance.set_overview_history(TransportDisplay::Always)),
        ov("transport-switch", "Light").scene(S::ProviderSwitch, 100.0, Live).light(),
        ov("transport-gaps-bars", "Missing readings, Bars, light").scene(S::SwitchWithGaps, 100.0, Live).graph(Bars, Sunset).light(),
        ov("transport-gaps-hover", "Change explained, light").scene(S::SwitchWithGaps, 100.0, Live).strip(0.95).light(),
        ov("transport-night-15m", "Night pause, light").scene(S::Overnight, 700.0, Paused).history(2).light().prepare(|c| c.appearance.set_overview_history(TransportDisplay::Always)),
        ov("transport-gaps", "Minimum size").scene(S::SwitchWithGaps, 100.0, Live).size("minimum", MINIMUM),
        ov("transport-gaps-hover", "Minimum size, explained").scene(S::SwitchWithGaps, 100.0, Live).strip(0.95).size("minimum", MINIMUM),
        ov("transport-repeated", "Minimum size").scene(S::RepeatedSwitch, 20.0, Live).size("minimum", MINIMUM),
        ov("transport-gaps", "Maximised").scene(S::SwitchWithGaps, 100.0, Live).size("maximised", max),
        ov("transport-repeated-15m", "Ultrawide").scene(S::RepeatedSwitch, 20.0, Live).history(2).size("ultrawide", (3440.0, 1000.0)),
        fl("transport-pixel", "Transport history, Pixel Current").scene(S::SwitchWithGaps, 100.0, Live).quick(),
        fl("transport-scope", "Transport history, Oscilloscope").scene(S::SwitchWithGaps, 100.0, Live).viz(VizStyle::Oscilloscope, Theme::DefaultGreen),
        fl("transport-minimal", "Transport history, Minimal").scene(S::SwitchWithGaps, 100.0, Live).viz(VizStyle::Minimal, Theme::DefaultGreen),
        fl("transport-hover-change", "Change explained").scene(S::SwitchWithGaps, 100.0, Live).viz(VizStyle::Oscilloscope, Theme::DefaultGreen).acts(STRIP_CHANGE).quick(),
        fl("transport-hover-gap", "Missing readings explained").scene(S::SwitchWithGaps, 100.0, Live).acts(STRIP_GAP),
        fl("transport-hover-span", "Transport named").scene(S::SwitchWithGaps, 100.0, Live).viz(VizStyle::Minimal, Theme::DefaultGreen).acts(STRIP_SPAN),
        fl("transport-hover-end", "Change at the right edge, light").scene(S::SwitchWithGaps, 100.0, Live).viz(VizStyle::Oscilloscope, Theme::DefaultGreen).acts(STRIP_END).light(),
        fl("transport-precision", "A gauge has no time axis").scene(S::SwitchWithGaps, 100.0, Live).viz(VizStyle::Precision, Theme::DefaultGreen),
        fl("transport-repeated-scope", "Repeated switching").scene(S::RepeatedSwitch, 20.0, Live).viz(VizStyle::Oscilloscope, Theme::Ice),
        fl("transport-repeated-1h-pixel", "Repeated switching, one hour").scene(S::RepeatedSwitch, 2720.0, Live).history(3),
        fl("transport-by-port-minimal", "Colours by port").scene(S::ProviderSwitch, 100.0, Live).viz(VizStyle::Minimal, Theme::DefaultGreen).mapping(ColourMapping::ByPort),
        fl("transport-night-minimal", "Night pause").scene(S::Overnight, 700.0, Paused).viz(VizStyle::Minimal, Theme::DefaultGreen).history(2),
        fl("transport-hidden-scope", "Transport history hidden").scene(S::SwitchWithGaps, 100.0, Live).viz(VizStyle::Oscilloscope, Theme::DefaultGreen)
            .prepare(|c| c.appearance.set_flyout_history(TransportDisplay::Never)),
        fl("history-stable", "Nothing changed: no history").scene(S::MultiPort, 100.0, Live).viz(VizStyle::Oscilloscope, Theme::DefaultGreen).quick(),
        fl("history-stable-always", "Nothing changed, history always shown").scene(S::MultiPort, 100.0, Live).viz(VizStyle::Oscilloscope, Theme::DefaultGreen)
            .prepare(|c| c.appearance.set_flyout_history(TransportDisplay::Always)),
        fl("history-left", "The change has left the range: no history").scene(S::ProviderSwitch, 100.0, Live).viz(VizStyle::Minimal, Theme::DefaultGreen).history(0),
        fl("history-loss-pixel", "Missing readings without the history").scene(S::ConnectionLoss, 240.0, Live),
        fl("history-loss-scope", "Missing readings without the history").scene(S::ConnectionLoss, 240.0, Live).viz(VizStyle::Oscilloscope, Theme::DefaultGreen),
        fl("history-loss-minimal", "Missing readings without the history, light").scene(S::ConnectionLoss, 240.0, Live).viz(VizStyle::Minimal, Theme::DefaultGreen).light(),
        fl("history-night-pixel", "Night pause without the history").scene(S::Overnight, 700.0, Paused).history(2),
        fl("history-night-scope", "Night pause without the history").scene(S::Overnight, 700.0, Paused).viz(VizStyle::Oscilloscope, Theme::DefaultGreen).history(2),
        fl("history-lost-now", "Connection lost and not back").scene(S::LinkLoss, 100.0, Connecting).viz(VizStyle::Oscilloscope, Theme::DefaultGreen),
        fl("history-sunset", "A healthy connection keeps its green dot in every theme").scene(S::MultiPort, 100.0, Live).viz(VizStyle::Minimal, Theme::Sunset),
        fl("transport-pixel", "Light").scene(S::SwitchWithGaps, 100.0, Live).light(),
        fl("transport-scope", "Light").scene(S::SwitchWithGaps, 100.0, Live).viz(VizStyle::Oscilloscope, Theme::DefaultGreen).light(),
        fl("transport-minimal", "Light").scene(S::SwitchWithGaps, 100.0, Live).viz(VizStyle::Minimal, Theme::DefaultGreen).light(),
        fl("transport-pixel", "Narrow").scene(S::SwitchWithGaps, 100.0, Live).size("narrow", (360.0, 560.0)),

        // ---------------------------------------------------------------- r5.6.8 visual review shots
        ov("r568-outage-line-dark", "Neutral outage shading, Line, Spectrum (dark)")
            .scene(S::ConnectionLoss, 240.0, Live).graph(OverviewStyle::Line, Spectrum),
        ov("r568-outage-pixel-dark", "Neutral outage shading, Pixel, Aurora (dark)")
            .scene(S::ConnectionLoss, 240.0, Live).graph(Pixel, Aurora),
        ov("r568-outage-bars-dark", "Neutral outage shading, Bars, Jade (dark)")
            .scene(S::ConnectionLoss, 240.0, Live).graph(Bars, Jade),
        ov("r568-outage-line-light", "Neutral outage shading, Line, Spectrum (light)")
            .scene(S::ConnectionLoss, 240.0, Live).graph(OverviewStyle::Line, Spectrum).light(),
        ov("r568-stale-amber", "Active stale warning keeps amber while historical gap is neutral slate")
            .scene(S::ConnectionLoss, 155.0, Stale).graph(OverviewStyle::Line, Spectrum),
        ov("r568-offline-zero", "Cloud offline with historical 0 W: Readings unavailable + Check Bluetooth")
            .scene(S::Idle, 0.0, UiHealth::Unavailable)
            .graph(OverviewStyle::Line, Spectrum)
            .prepare(|c| c.set_simulated_cloud_offline(true)),
        ov("r568-ble-checking", "Overview: passive Bluetooth check in progress")
            .scene(S::Idle, 0.0, UiHealth::Unavailable)
            .graph(OverviewStyle::Line, Spectrum)
            .prepare(|c| {
                c.set_simulated_cloud_offline(true);
                let t = c.now();
                c.begin_ble_check_state(t);
            }),
        ov("r568-ble-detected", "Overview: Bluetooth check detected charger (no auto-connect)")
            .scene(S::Idle, 0.0, UiHealth::Unavailable)
            .graph(OverviewStyle::Line, Spectrum)
            .prepare(|c| {
                c.set_simulated_cloud_offline(true);
                let t = c.now();
                c.begin_ble_check_state(t);
                c.handle_ble_probe_result(sim_probe("found", Some(-61), "", t), t);
            }),
        ov("r568-ble-recovered", "Overview: Cloud recovered while checking (banner gone, feedback preserved)")
            .scene(S::ConnectionLoss, 240.0, Live)
            .graph(OverviewStyle::Line, Spectrum)
            .prepare(|c| {
                let t = c.now();
                c.begin_ble_check_state(t);
                c.ble_check.started_while_unavailable = true;
                c.ble_check.cloud_recovered_during = true;
                c.handle_ble_probe_result(sim_probe("not_found", None, "", t), t);
            }),
        dv("r568-devices-checking", "Devices: Check Bluetooth in progress (single shared status, no duplicate)")
            .prepare(|c| {
                inventory(c);
                c.account_devices[0] = charger(SIM_NAME, 1, false, true);
                let t = c.now();
                c.begin_ble_check_state(t);
            })
            .dash(|w| {
                signed_in(w);
                w.set_health(UiHealth::Unavailable as i32);
                w.set_transport_pill_text("Cloud".into());
                w.set_transport_pill_state("Offline".into());
                w.set_monitoring_status_text("Charger offline in UGREEN Cloud (session retained)".into());
                banner(w, 3, "Charger appears offline in UGREEN Cloud", "Your Cloud session is retained. Run a listen-only Bluetooth check to see if the charger is advertising nearby, or switch to Local Bluetooth.");
            }),
        fl("r568-outage-pixel-dark", "Flyout Pixel Current: neutral slate outage shading, Default Green")
            .scene(S::ConnectionLoss, 240.0, Live).viz(VizStyle::PixelCurrent, Theme::DefaultGreen),
        fl("r568-outage-scope-cyber", "Flyout Oscilloscope: neutral slate outage shading, Cyberpunk")
            .scene(S::ConnectionLoss, 240.0, Live).viz(VizStyle::Oscilloscope, Theme::Cyberpunk),
        fl("r568-outage-minimal-rainbow", "Flyout Minimal: neutral slate outage shading, Rainbow")
            .scene(S::ConnectionLoss, 240.0, Live).viz(VizStyle::Minimal, Theme::Rainbow),
        fl("r568-outage-minimal-light", "Flyout Minimal: neutral slate outage shading, light")
            .scene(S::ConnectionLoss, 240.0, Live).viz(VizStyle::Minimal, Theme::Rainbow).light(),
        fl("r568-flyout-offline", "Flyout: contextual Check Bluetooth when Cloud offline + Readings unavailable")
            .scene(S::Idle, 0.0, UiHealth::Unavailable)
            .viz(VizStyle::Minimal, Theme::Rainbow)
            .prepare(|c| c.set_simulated_cloud_offline(true)),
        fl("r568-flyout-checking", "Flyout: passive Bluetooth check in progress")
            .scene(S::Idle, 0.0, UiHealth::Unavailable)
            .viz(VizStyle::Minimal, Theme::Rainbow)
            .prepare(|c| {
                c.set_simulated_cloud_offline(true);
                let t = c.now();
                c.begin_ble_check_state(t);
            }),
        fl("r568-flyout-recovered", "Flyout: Cloud recovered while checking (completion preserved with Dismiss)")
            .scene(S::ConnectionLoss, 240.0, Live)
            .viz(VizStyle::Minimal, Theme::Rainbow)
            .prepare(|c| {
                let t = c.now();
                c.begin_ble_check_state(t);
                c.ble_check.started_while_unavailable = true;
                c.ble_check.cloud_recovered_during = true;
                c.handle_ble_probe_result(sim_probe("not_found", None, "", t), t);
            }),

        // ---------------------------------------------------------------- r5.6.9 visual review shots
        // 1. Telemetry presentation consistency across all health states (Overview & Flyout)
        ov("r569-overview-live", "Overview Live (factory defaults: Dark, UGREEN green accent, Line + Rainbow)")
            .scene(S::MultiPort, 0.0, Live).graph(OverviewStyle::Line, Spectrum),
        ov("r569-overview-delayed", "Overview Delayed/Stale: amber load/mode qualifiers, honest delayed footer")
            .scene(S::ConnectionLoss, 155.0, Stale).graph(OverviewStyle::Line, Spectrum),
        ov("r569-overview-offline", "Overview Offline (real Unavailable): no idle/0%/normal-poll/verified contradictions")
            .scene(S::Idle, 0.0, UiHealth::Unavailable).graph(OverviewStyle::Line, Spectrum)
            .prepare(|c| c.set_simulated_cloud_offline(true)),
        ov("r569-overview-disconnected", "Overview Disconnected: truthful disconnected readings, load and mode")
            .without_simulator(Scene::Configured(S::MultiPort)).graph(OverviewStyle::Line, Spectrum),
        ov("r569-overview-connecting", "Overview Connecting: waiting for readings, last-known mode")
            .scene(S::LinkLoss, 100.0, Connecting).graph(OverviewStyle::Line, Spectrum),
        ov("r569-overview-paused", "Overview Paused (Stay dark): paused readings, last-known paused mode")
            .scene(S::Overnight, 700.0, Paused).graph(OverviewStyle::Line, Spectrum).history(2),
        ov("r569-overview-recovered", "Overview Recovered: neutral slate outage band, live verified state")
            .scene(S::ConnectionLoss, 240.0, Live).graph(OverviewStyle::Line, Spectrum),
        fl("r569-flyout-live", "Flyout Live Option C (factory defaults: Dark, UGREEN green accent, Minimal + Rainbow)")
            .scene(S::MultiPort, 0.0, Live).viz(VizStyle::Minimal, Theme::Rainbow),
        fl("r569-flyout-delayed", "Flyout Delayed/Stale Option C: delayed warning, last-known delayed mode")
            .scene(S::ConnectionLoss, 155.0, Stale).viz(VizStyle::Minimal, Theme::Rainbow),
        fl("r569-flyout-offline", "Flyout Offline Option C (real Unavailable): Check Bluetooth, no contradictions")
            .scene(S::Idle, 0.0, UiHealth::Unavailable).viz(VizStyle::Minimal, Theme::Rainbow)
            .prepare(|c| c.set_simulated_cloud_offline(true)),
        fl("r569-flyout-disconnected", "Flyout Disconnected Option C: Connect button, truthful unavailable metrics")
            .without_simulator(Scene::Configured(S::MultiPort)).viz(VizStyle::Minimal, Theme::Rainbow),
        fl("r569-flyout-connecting", "Flyout Connecting Option C: waiting for readings, last-known mode")
            .scene(S::LinkLoss, 100.0, Connecting).viz(VizStyle::Minimal, Theme::Rainbow),
        fl("r569-flyout-paused", "Flyout Paused Option C (Stay dark): paused readings and paused mode status")
            .scene(S::Overnight, 700.0, Paused).viz(VizStyle::Minimal, Theme::Rainbow).history(2),
        fl("r569-flyout-recovered", "Flyout Recovered Option C: neutral slate outage band, live verified state")
            .scene(S::ConnectionLoss, 240.0, Live).viz(VizStyle::Minimal, Theme::Rainbow),
        // 2. Native Option C Flyout: closed vs open consolidated popover, all 5 styles, Dark & Light, BLE banner
        fl("r569-optionc-popover-dark", "Option C Flyout: Graph Appearance popover open (dark)")
            .scene(S::MultiPort, 0.0, Live).viz(VizStyle::Minimal, Theme::Rainbow)
            .fly(|w| w.set_appearance_open(true)),
        fl("r569-optionc-popover-light", "Option C Flyout: Graph Appearance popover open (light)")
            .scene(S::MultiPort, 0.0, Live).viz(VizStyle::Minimal, Theme::Rainbow).light()
            .fly(|w| w.set_appearance_open(true)),
        fl("r569-optionc-style-precision", "Option C Flyout: Precision gauge style")
            .scene(S::MultiPort, 0.0, Live).viz(VizStyle::Precision, Theme::Rainbow),
        fl("r569-optionc-style-pixel", "Option C Flyout: Pixel Current history style")
            .scene(S::MultiPort, 0.0, Live).viz(VizStyle::PixelCurrent, Theme::Rainbow),
        fl("r569-optionc-style-scope", "Option C Flyout: Oscilloscope history style")
            .scene(S::MultiPort, 0.0, Live).viz(VizStyle::Oscilloscope, Theme::Rainbow),
        fl("r569-optionc-style-radial", "Option C Flyout: Radial gauge style with aligned status")
            .scene(S::MultiPort, 0.0, Live).viz(VizStyle::Radial, Theme::Rainbow),
        fl("r569-optionc-offline-ble-open", "Option C Flyout: Cloud offline + Bluetooth check banner + popover open")
            .scene(S::Idle, 0.0, UiHealth::Unavailable).viz(VizStyle::Minimal, Theme::Rainbow)
            .prepare(|c| {
                c.set_simulated_cloud_offline(true);
                let t = c.now();
                c.begin_ble_check_state(t);
            })
            .fly(|w| w.set_appearance_open(true)),
        // 3. Rainbow rendering consistency (identical MultiPort 5m Auto Rainbow telemetry, dark & light)
        ov("r569-rainbow-overview-dark", "Rainbow parity (dark): Dashboard Line, MultiPort 5m Auto")
            .scene(S::MultiPort, 0.0, Live).graph(OverviewStyle::Line, Spectrum),
        fl("r569-rainbow-flyout-dark", "Rainbow parity (dark): Flyout Minimal Option C, MultiPort 5m Auto")
            .scene(S::MultiPort, 0.0, Live).viz(VizStyle::Minimal, Theme::Rainbow),
        ov("r569-rainbow-overview-light", "Rainbow parity (light): Dashboard Line, MultiPort 5m Auto")
            .scene(S::MultiPort, 0.0, Live).graph(OverviewStyle::Line, Spectrum).light(),
        fl("r569-rainbow-flyout-light", "Rainbow parity (light): Flyout Minimal Option C, MultiPort 5m Auto")
            .scene(S::MultiPort, 0.0, Live).viz(VizStyle::Minimal, Theme::Rainbow).light(),
        // 4. Fresh-install factory defaults in Appearance Studio (Dark, UGREEN green accent, Line/Minimal + Rainbow)
        ap("r569-defaults-appearance", "Fresh factory defaults in Appearance Studio (Overview Line + Rainbow, UGREEN green accent)")
            .graph(OverviewStyle::Line, Spectrum).viz(VizStyle::Minimal, Theme::Rainbow)
            .dash(|w| open(w, 0, 0, -1)),
        ap("r569-defaults-appearance-flyout", "Fresh factory defaults in Appearance Studio (Flyout Minimal + Rainbow, Option C preview)")
            .graph(OverviewStyle::Line, Spectrum).viz(VizStyle::Minimal, Theme::Rainbow)
            .dash(|w| open(w, 1, 0, -1)),
        ap("r569-defaults-appearance-colours", "Fresh factory defaults in Appearance Studio (Colours: UGREEN green accent independent)")
            .graph(OverviewStyle::Line, Spectrum).viz(VizStyle::Minimal, Theme::Rainbow)
            .dash(|w| open(w, 2, 0, -1)),
    ];

    // The same logical size at other Windows scalings: a defect in all of them is a layout defect, one
    // that appears in a single scaling is an artefact.
    for s in [1.0, 1.5, 2.0] {
        if s != scale {
            v.push(ov("multi-line", "Scaling comparison").scale(s));
            v.push(ov("transport-switch", "Scaling comparison").scene(S::ProviderSwitch, 100.0, Live).scale(s));
            v.push(fl("transport-scope", "Scaling comparison").scene(S::SwitchWithGaps, 100.0, Live).viz(VizStyle::Oscilloscope, Theme::DefaultGreen).scale(s));
            v.push(fl("transport-pixel", "Scaling comparison").scene(S::SwitchWithGaps, 100.0, Live).scale(s));
            v.push(
                ov("menu-mode-confirm", "Scaling comparison")
                    .prepare(|c| c.request_mode(2, Asked::Dashboard))
                    .acts(OPEN_MODES)
                    .scale(s)
                    .overlay(),
            );
            v.push(ap("dynamic", "Scaling comparison").scale(s));
            v.push(dn("clock-builtin", "Scaling comparison").scale(s));
            v.push(dv("signed-in", "Scaling comparison").prepare(inventory).dash(signed_in).scale(s));
            v.push(sy("live", "Scaling comparison").scale(s));
            v.push(fl("pixel-current", "Scaling comparison").scale(s));
            for (slug, style) in [
                ("precision", VizStyle::Precision),
                ("oscilloscope", VizStyle::Oscilloscope),
                ("radial", VizStyle::Radial),
                ("minimal", VizStyle::Minimal),
            ] {
                v.push(fl(slug, "Scaling comparison").viz(style, Theme::DefaultGreen).scale(s));
            }
        }
    }
    v.extend(appearance_matrix(scale, max));
    v.extend(display_night_matrix(scale, max));
    v.into_iter().map(|s| s.finish(scale)).collect()
}

fn dialog(mut s: Shot, prepare: fn(&mut AppController)) -> Shot {
    s.workspace = "dialogs";
    s.section("Sign-in sheet").prepare(prepare).overlay()
}

fn sim_probe(outcome: &str, rssi: Option<i16>, detail: &str, now: f64) -> ProbeResult {
    ProbeResult {
        outcome: outcome.into(),
        started: now - 12.0,
        finished: now,
        window_s: 12.0,
        seen_at: (outcome == "found").then_some(now - 2.0),
        rssi,
        matched_by: if outcome == "found" { vec!["address".into()] } else { Vec::new() },
        advertising_address: (outcome == "found").then(|| SIM_ADDRESS.into()),
        adverts: u64::from(outcome == "found") * 3,
        others_heard: 25,
        detail: detail.into(),
    }
}

// ------------------------------------------------------------------------------ Custom profile

pub struct Selection {
    pub workspaces: Vec<String>,
    pub scenarios: Vec<String>,
    pub sizes: Vec<String>,
    pub themes: Vec<String>,
    pub styles: Vec<String>,
    pub scale: f32,
    pub max: (f32, f32),
}

/// Every combination of the selection. Options that do not apply to a workspace are left out.
pub fn custom(sel: &Selection) -> Result<Vec<Shot>, String> {
    fn or<'a>(v: &'a [String], default: &'a str) -> Vec<&'a str> {
        if v.is_empty() { vec![default] } else { v.iter().map(String::as_str).collect() }
    }
    let mut out = Vec::new();
    for ws in or(&sel.workspaces, "overview") {
        let surface = match ws {
            "overview" => Surface::Dashboard(0),
            "appearance" => Surface::Dashboard(1),
            "display-night" => Surface::Dashboard(2),
            "devices" => Surface::Dashboard(3),
            "system" => Surface::Dashboard(4),
            "flyout" => Surface::Flyout,
            "tray" => Surface::TrayMenu,
            _ => return Err(format!("unknown workspace {ws}")),
        };
        let dashboard = matches!(surface, Surface::Dashboard(_));
        let styles = match surface {
            Surface::Dashboard(0) => or(&sel.styles, "line"),
            Surface::Dashboard(1) | Surface::Flyout => or(&sel.styles, "pixel"),
            _ => vec![""],
        };
        let sizes = if dashboard { or(&sel.sizes, "standard") } else { vec!["standard"] };
        for scenario in or(&sel.scenarios, "multi") {
            // A number after + plays the scenario on, e.g. connection-loss+185
            let (name, later) = scenario.split_once('+').unwrap_or((scenario, ""));
            let s = Scenario::parse(name).ok_or_else(|| format!("unknown scenario {name}"))?;
            let later: f64 = match later {
                "" if s == Scenario::Overnight => 420.0,
                "" if s == Scenario::ConnectionLoss => 155.0,
                "" => 0.0,
                n => n.trim_end_matches('s').parse().map_err(|_| format!("{scenario}: not a number of seconds"))?,
            };
            if !(0.0..=86_400.0).contains(&later) {
                return Err(format!("{scenario}: at most one day can be played"));
            }
            for style in &styles {
                for size in &sizes {
                    let size: (&str, (f32, f32)) = match *size {
                        "minimum" => ("minimum", MINIMUM),
                        "standard" => ("standard", STANDARD),
                        "wide" => ("wide", (1600.0, 900.0)),
                        "maximised" | "maximized" => ("maximised", sel.max),
                        other => ("custom", parse_size(other)?),
                    };
                    for theme in or(&sel.themes, "dark") {
                        let slug = [name, style].iter().filter(|s| !s.is_empty()).copied().collect::<Vec<_>>().join("-");
                        let mut shot = Shot::new(surface, &slug, s.label(), sel.scale);
                        shot.scene = Scene::Sim(s, later);
                        if dashboard {
                            shot = shot.size(size.0, size.1);
                        }
                        shot.dark = match theme {
                            "dark" => true,
                            "light" => false,
                            _ => return Err(format!("unknown theme {theme}")),
                        };
                        match *style {
                            "" => {}
                            "line" => shot.graph = OverviewStyle::Line,
                            "bars" => shot.graph = OverviewStyle::Bars,
                            "pixel" => (shot.graph, shot.viz) = (OverviewStyle::Pixel, VizStyle::PixelCurrent),
                            "precision" => shot.viz = VizStyle::Precision,
                            "oscilloscope" => shot.viz = VizStyle::Oscilloscope,
                            "radial" => shot.viz = VizStyle::Radial,
                            "minimal" => shot.viz = VizStyle::Minimal,
                            _ => return Err(format!("unknown style {style}")),
                        }
                        out.push(shot.scrolls().finish(sel.scale));
                    }
                }
            }
        }
    }
    Ok(out)
}
