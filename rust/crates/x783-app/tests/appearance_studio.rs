//! The Appearance workspace: its previews stay apart from the Dashboard, the charger and the telemetry, every
//! choice is saved at once, and settings of earlier versions keep their meaning. Runs in every build; the
//! previews need no simulator.

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{self, Key, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, Model, PhysicalSize, Rgb8Pixel, SharedString};
use tempfile::TempDir;
use x783_app::appearance::{self, AppearanceSettings, TransportDisplay, ColourMapping, ColourTheme, DEFAULT_PORT_HEX, PORT_COUNT, VizStyle};
use x783_app::buildinfo::{BuildKind, RuntimePaths};
use x783_app::state::AppController;
use x783_app::brand_icons::render_brand_icon_image;
use x783_app::{FullDashboardWindow, QuickFlyoutWindow, Studio};

/// The window that leaves the page the place it has at the standard size of 1060 x 700.
const STANDARD: (u32, u32) = (1060, 700 + NOTICE as u32);

/// Height of the notice that no charger is set up yet, which stands above the page here.
const NOTICE: f32 = 41.0;

struct Headless(Rc<MinimalSoftwareWindow>);
impl platform::Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

fn controller(dir: &Path) -> AppController {
    AppController::new(
        RuntimePaths {
            build_kind: BuildKind::DevBuild,
            use_production: false,
            settings_dir: dir.join("settings"),
            local_dir: dir.join("local"),
            shared_lock_dir: dir.join("lock"),
            csv_default_dir: dir.join("csv"),
            provisioning_dir: dir.join("prov"),
            custom_settings_dir: true,
            instance_badge: String::new(),
            app_user_model_id: "X783Dashboard.App.Dev",
        },
        Some(true),
    )
}

struct Bench {
    ctrl: Rc<RefCell<AppController>>,
    win: FullDashboardWindow,
    sw: Rc<MinimalSoftwareWindow>,
    size: (u32, u32),
    /// Anything that would reach the charger, the connection or another page.
    outside: Rc<RefCell<Vec<String>>>,
    _tmp: TempDir,
}

impl Bench {
    fn new(size: (u32, u32)) -> Self {
        let sw = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        platform::set_platform(Box::new(Headless(sw.clone()))).unwrap();
        sw.set_size(PhysicalSize::new(size.0, size.1));
        let tmp = TempDir::new().unwrap();
        let ctrl = Rc::new(RefCell::new(controller(tmp.path())));
        let win = FullDashboardWindow::new().unwrap();
        win.set_active_tab(1);
        let outside = Rc::new(RefCell::new(Vec::new()));

        // Wired as in main.rs
        macro_rules! wire {
            ($($on:ident($($arg:ident),*) => $do:expr;)*) => { $({
                let (c, w) = (ctrl.clone(), win.as_weak());
                win.$on(move |$($arg),*| {
                    #[allow(clippy::redundant_closure_call)]
                    ($do)(&mut c.borrow_mut());
                    c.borrow_mut().sync_dashboard(&w.unwrap());
                });
            })* };
        }
        wire! {
            on_set_graph_style(i) => |c: &mut AppController| {
                c.appearance.overview_style = [
                    appearance::OverviewStyle::Line, appearance::OverviewStyle::Pixel, appearance::OverviewStyle::Bars,
                ][i as usize];
                c.save_appearance();
            };
            on_set_viz_style(i) => |c: &mut AppController| c.set_viz_style(i);
            on_set_colour_theme(i) => |c: &mut AppController| c.set_colour_theme(i);
            on_set_colour_mapping(i) => |c: &mut AppController| c.set_colour_mapping(i);
            on_set_y_scale_mode(i) => |c: &mut AppController| c.set_y_scale_mode(i);
            on_set_pixel_pitch(i) => |c: &mut AppController| c.set_pixel_pitch(i);
            on_select_colour_slot(i) => |c: &mut AppController| c.select_colour_slot(i);
            on_apply_colour_hex(i, hex) => |c: &mut AppController| c.apply_colour_hex(i, hex.as_str());
            on_toggle_reduced_motion() => |c: &mut AppController| c.toggle_reduced_motion();
            on_reset_appearance(i) => |c: &mut AppController| { c.reset_appearance(i); };
            on_set_overview_history(i) => |c: &mut AppController| c.set_overview_history(TransportDisplay::from_index(i));
            on_set_flyout_history(i) => |c: &mut AppController| c.set_flyout_history(TransportDisplay::from_index(i));
        }
        {
            let (c, w) = (ctrl.clone(), win.as_weak());
            win.global::<Studio>().on_refresh(move || c.borrow_mut().sync_studio(&w.unwrap()));
        }
        macro_rules! outside {
            ($($on:ident($($arg:ident),*);)*) => { $({
                let log = outside.clone();
                win.$on(move |$($arg),*| {
                    $(let _ = &$arg;)*
                    log.borrow_mut().push(stringify!($on).into());
                });
            })* };
        }
        outside! {
            on_request_mode(a); on_confirm_mode_apply(); on_cancel_mode_apply(); on_set_brightness(a);
            on_set_clock_style(a); on_set_sleep_timer(a); on_select_port(a);
            on_set_history_window(a); on_toggle_pref(a); on_tab_changed(a); on_toggle_connect();
            on_inspect_transport(a); on_hover_chart(a); on_step_chart(a);
        }
        win.show().unwrap();
        let mut b = Self { ctrl, win, sw, size, outside, _tmp: tmp };
        b.settle();
        b.outside.borrow_mut().clear();
        b
    }

    fn studio(&self) -> Studio<'_> {
        self.win.global::<Studio>()
    }

    fn draw(&mut self) -> Vec<Rgb8Pixel> {
        let (w, h) = self.size;
        let mut px = vec![Rgb8Pixel::new(0, 0, 0); (w * h) as usize];
        platform::update_timers_and_animations();
        self.sw.request_redraw();
        self.sw.draw_if_needed(|r| {
            r.render(&mut px, w as usize);
        });
        px
    }

    /// The previews take their size from the layout before.
    fn settle(&mut self) -> Vec<Rgb8Pixel> {
        for _ in 0..3 {
            self.ctrl.borrow_mut().sync_dashboard(&self.win);
            self.draw();
        }
        self.draw()
    }

    fn open(&mut self, section: i32) -> Vec<Rgb8Pixel> {
        self.studio().set_section(section);
        self.settle()
    }

    /// At a place of the page as it is without the notice above it.
    fn click(&mut self, x: f32, y: f32) {
        let position = LogicalPosition::new(x, y + NOTICE);
        let button = PointerEventButton::Left;
        self.sw.dispatch_event(WindowEvent::PointerMoved { position });
        self.sw.dispatch_event(WindowEvent::PointerPressed { position, button });
        self.sw.dispatch_event(WindowEvent::PointerReleased { position, button });
        self.settle();
    }

    /// Turns the wheel over a list until it stands at its end.
    fn scroll_to_end(&mut self, x: f32, y: f32) {
        for _ in 0..10 {
            let position = LogicalPosition::new(x, y + NOTICE);
            self.sw.dispatch_event(WindowEvent::PointerScrolled { position, delta_x: 0.0, delta_y: -200.0 });
            self.settle();
        }
    }

    fn key(&mut self, key: Key) {
        let text: SharedString = key.into();
        self.sw.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        self.sw.dispatch_event(WindowEvent::KeyReleased { text });
        self.settle();
    }

    fn write(&mut self, text: &str) {
        for c in text.chars() {
            let text: SharedString = c.into();
            self.sw.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
            self.sw.dispatch_event(WindowEvent::KeyReleased { text });
        }
        self.settle();
    }

    fn saved(&self) -> AppearanceSettings {
        appearance::load(&self.ctrl.borrow().paths.settings_dir)
    }
}

/// What the workspace must never touch.
fn world(c: &AppController) -> String {
    format!(
        "{:?} {:?} {} {} {} {} {:?} {} {:?}",
        c.inspected_port,
        c.telemetry.conn_state,
        c.telemetry.last_ports.is_some(),
        c.telemetry.history.window(1e9, c.now()).timestamps.len(),
        c.telemetry.connection.events().count(),
        c.history_window,
        c.settings,
        c.active_mode,
        c.ui_health(),
    )
}

#[test]
fn previews_show_examples_and_touch_nothing_else() {
    let mut b = Bench::new((1060, 700));
    let before = world(&b.ctrl.borrow());
    assert_eq!(b.win.get_hero_watts_num().as_str(), "—", "nothing is connected");
    assert_eq!(b.studio().get_overview().watts.as_str().parse::<f32>().map(|w| w > 100.0), Ok(true));
    assert_eq!(b.studio().get_examples().row_count(), 6);

    // A click on every spot of every preview: only the preview itself may answer
    for section in 0..3 {
        b.open(section);
        let settings = b.ctrl.borrow().appearance.clone();
        let right = [730.0, 650.0, 700.0][section as usize];
        let mut y = 104.0;
        while y < 690.0 {
            let mut x = 224.0;
            while x < right {
                b.sw.dispatch_event(WindowEvent::PointerMoved { position: LogicalPosition::new(x, y) });
                for pressed in [true, false] {
                    let (position, button) = (LogicalPosition::new(x, y), PointerEventButton::Left);
                    b.sw.dispatch_event(if pressed {
                        WindowEvent::PointerPressed { position, button }
                    } else {
                        WindowEvent::PointerReleased { position, button }
                    });
                }
                x += 22.0;
            }
            y += 13.0;
        }
        b.settle();
        assert_eq!(b.ctrl.borrow().appearance, settings, "section {section}: a preview changed a setting");
    }
    assert_eq!(*b.outside.borrow(), Vec::<String>::new());
    assert_eq!(world(&b.ctrl.borrow()), before);

    // Every example and port, in both sections that offer them
    for section in [0, 1] {
        for example in 0..6 {
            for port in [-1, 0, 7] {
                b.studio().set_example(example);
                b.studio().set_port(port);
                b.open(section);
            }
        }
    }
    assert_eq!(world(&b.ctrl.borrow()), before);
    assert_eq!(*b.outside.borrow(), Vec::<String>::new());
}

#[test]
fn the_preview_and_the_dashboard_select_ports_independently() {
    let mut b = Bench::new((1060, 700));
    let all = b.open(0);
    assert_eq!(b.studio().get_overview().title.as_str(), "All ports");
    // A port selected on the Dashboard changes nothing here
    b.ctrl.borrow_mut().toggle_port_isolation(3);
    assert!(b.settle() == all, "the preview followed the Dashboard");
    // A port selected here changes nothing there
    b.click(323.0, 532.0);
    assert_eq!(b.studio().get_port(), 1);
    assert_eq!(b.studio().get_overview().title.as_str(), "USB-C2");
    assert_eq!(b.ctrl.borrow().inspected_port, Some(3));
    // The palette does not recolour one port, and says so with the way back
    let one = b.studio().get_overview().trace.to_rgba8().unwrap().as_bytes().to_vec();
    b.ctrl.borrow_mut().appearance.graph_palette = appearance::GraphPalette::Sunset;
    b.settle();
    assert!(b.studio().get_overview().trace.to_rgba8().unwrap().as_bytes() == one);
    // Another page and back: the choice stays, the pictures were given back in between
    b.win.set_active_tab(0);
    b.settle();
    assert_eq!(b.studio().get_overview().trace.size().width, 0);
    assert_eq!(b.studio().get_graph_thumbs().row_count(), 0);
    b.win.set_active_tab(1);
    b.settle();
    assert_eq!((b.studio().get_section(), b.studio().get_port()), (0, 1));
    assert!(b.studio().get_overview().trace.size().width > 0);
}

#[test]
fn an_open_page_is_drawn_once_per_change() {
    let mut b = Bench::new((1060, 700));
    for section in 0..4 {
        b.open(section);
        // The model is replaced whenever the previews are drawn
        let rows = || match section {
            1 => b.studio().get_flyout().ports,
            _ => b.studio().get_overview().ports,
        };
        let first = rows();
        for _ in 0..5 {
            b.ctrl.borrow_mut().sync_dashboard(&b.win);
        }
        assert!(rows() == first, "section {section} is drawn again without a change");
        b.ctrl.borrow_mut().set_pixel_pitch(3 + section);
        b.ctrl.borrow_mut().sync_dashboard(&b.win);
        assert!(rows() != first, "section {section} missed a change");
    }
}

#[test]
fn choices_act_at_once_are_saved_and_answer_the_keyboard() {
    let mut b = Bench::new((1060, 700));
    let trace = |b: &Bench| b.studio().get_overview().trace.to_rgba8().unwrap().as_bytes().to_vec();
    let line = trace(&b);
    b.click(985.0, 131.0);
    assert_eq!(b.saved().overview_style, appearance::OverviewStyle::Bars);
    assert!(trace(&b) != line, "the preview shows the new style");
    b.click(963.0, 401.0);
    assert_eq!(b.saved().y_scale_mode, appearance::YAxisScaleMode::Fixed300W);
    b.click(840.0, 547.0);
    assert_eq!(b.saved().overview_history, appearance::TransportDisplay::Always);
    b.click(963.0, 547.0);
    assert_eq!(b.saved().overview_history, appearance::TransportDisplay::Never);
    assert!(!b.saved().overview_transport && b.saved().flyout_transport);
    b.click(990.0, 599.0);
    assert_eq!(b.saved(), AppearanceSettings::default(), "Reset Overview");

    // The sections: a click, then the arrow keys once the list has the focus
    b.click(110.0, 154.0);
    assert_eq!(b.studio().get_section(), 1);
    // Factory default is Minimal (no Pixel pitch row), so the cards below sit 33 px higher.
    b.click(944.0, 255.0);
    assert_eq!(b.saved().theme, ColourTheme::Graphite);
    assert_eq!(b.saved().mapping, ColourMapping::ByPort);
    // The same three choices for the history of the Flyout; the Overview keeps its own
    for (x, y, choice) in [
        (768.0, 587.0, TransportDisplay::Always), (943.0, 587.0, TransportDisplay::Never), (855.0, 551.0, TransportDisplay::OnChange),
    ] {
        b.click(x, y);
        assert_eq!(b.saved().flyout_history, choice);
        assert_eq!(b.saved().overview_history, TransportDisplay::OnChange);
    }
    for _ in 0..40 {
        b.key(Key::Tab);
        let before = b.studio().get_section();
        b.key(Key::RightArrow);
        if b.studio().get_section() != before {
            assert_eq!(b.studio().get_section(), (before + 1) % 4);
            b.key(Key::LeftArrow);
            assert_eq!(b.studio().get_section(), before);
            return;
        }
    }
    panic!("the sections cannot be reached with the keyboard");
}

#[test]
fn port_colours_are_shared_and_leave_the_flyout_mode_alone() {
    let mut b = Bench::new((1060, 700));
    b.open(2);
    b.click(800.0, 170.0);
    assert_eq!(b.ctrl.borrow().editing_colour_slot, 2);
    assert_eq!(b.studio().get_overview().title.as_str(), "USB-C2", "the edited port is the one shown");
    assert_eq!(b.ctrl.borrow().inspected_port, None);
    for mapping in ColourMapping::ALL {
        b.ctrl.borrow_mut().set_colour_mapping(mapping.index());
        b.ctrl.borrow_mut().apply_colour_hex(2, "#FF8B51");
        b.settle();
        let saved = b.saved();
        assert_eq!(saved.mapping, mapping, "a port colour is no reason to change the colour mode of the Flyout");
        assert_eq!(saved.port_colours[1], "#ff8b51");
        let orange = slint::Color::from_rgb_u8(255, 139, 81);
        assert_eq!(b.studio().get_overview().accent, orange, "Overview");
        assert_eq!(b.win.get_ports().row_data(1).unwrap().accent, orange, "Overview page");
        assert_eq!(b.studio().get_flyout().unit_accent == orange, mapping == ColourMapping::ByPort, "Flyout, {mapping:?}");
    }
    // One port back, then an invalid value that changes nothing
    b.ctrl.borrow_mut().reset_appearance(5 + 1);
    assert_eq!(b.saved().port_colours, DEFAULT_PORT_HEX.map(String::from));
    b.ctrl.borrow_mut().apply_colour_hex(1, "#12");
    b.settle();
    assert_eq!(b.saved().port_colours, DEFAULT_PORT_HEX.map(String::from));
    assert!(b.win.get_appearance_feedback().contains("hex"));
}

/// Both rows of port tiles, the quick colours and the colour mode can be reached without scrolling.
#[test]
fn the_colours_section_fits_the_standard_window() {
    let mut b = Bench::new(STANDARD);
    b.open(2);
    let slot = |b: &Bench| b.ctrl.borrow().editing_colour_slot;
    b.click(316.0, 335.0);
    assert_eq!(slot(&b), 2, "USB-C2 of the Overview preview");
    b.click(487.0, 635.0);
    assert_eq!(slot(&b), 5, "USB-C5 of the Flyout preview");
    b.click(779.0, 210.0);
    assert_eq!(slot(&b), 3, "USB-C3 of the list");
    // A quick colour goes to the port that is being edited, and to nothing else
    b.click(910.0, 453.0);
    let mut expected = AppearanceSettings::default();
    expected.port_colours[2] = "#ff8b51".into();
    assert_eq!(b.saved(), expected);
    b.click(801.0, 565.0);
    assert_eq!(slot(&b), 0, "the accent");
    b.click(910.0, 453.0);
    expected.custom_accent = "#ff8b51".into();
    assert_eq!(b.saved(), expected);
    // The colour mode of the Flyout is the same setting as in its own section
    b.click(980.0, 605.0);
    expected.mapping = ColourMapping::Gradient;
    assert_eq!(b.saved(), expected);
    assert_eq!(*b.outside.borrow(), Vec::<String>::new());
}

#[test]
fn a_hex_value_is_typed_and_a_wrong_one_is_refused() {
    let mut b = Bench::new(STANDARD);
    b.open(2);
    let retype = |b: &mut Bench, text: &str| {
        b.click(927.0, 180.0);
        b.key(Key::End);
        for _ in 0..9 {
            b.key(Key::Backspace);
        }
        b.write(text);
        b.key(Key::Return);
    };
    retype(&mut b, "#12AB9f");
    assert_eq!(b.ctrl.borrow().editing_colour_slot, 2, "typing selects the port");
    assert_eq!(b.saved().port_colours[1], "#12ab9f");
    for wrong in ["#12", "teal", "#12345g", ""] {
        retype(&mut b, wrong);
        assert_eq!(b.saved().port_colours[1], "#12ab9f", "{wrong:?}");
        assert!(b.win.get_appearance_feedback().contains("hex"), "{wrong:?} is explained");
    }
    // Leaving the field brings the colour in use back, so another valid value starts from there
    b.click(779.0, 210.0);
    retype(&mut b, "#ffb95c");
    assert_eq!(b.saved().port_colours[1], "#ffb95c");
}

/// The colour dialog of Windows runs outside of the controller. This is what it is opened with; the result comes
/// back as a hex value, like a typed one.
#[test]
fn the_colour_dialog_starts_from_the_colour_in_use() {
    let b = Bench::new(STANDARD);
    let mut c = b.ctrl.borrow_mut();
    c.apply_colour_hex(3, "#102030");
    for (slot, colour) in [(3, (0x10, 0x20, 0x30)), (2, (0x46, 0xbb, 0xff)), (0, (0x5c, 0xe6, 0xb1)), (99, (0xb4, 0xc2, 0xd8))] {
        let (initial, custom) = c.begin_colour_pick(slot);
        assert_eq!(initial, colour, "slot {slot}");
        assert_eq!(c.editing_colour_slot, (slot as usize).min(8));
        assert_eq!(custom.len(), 16, "the dialog has 16 places");
        assert!(custom.contains(&(0x10, 0x20, 0x30)), "the port colours are among them");
    }
    drop(c);
    assert_eq!(b.saved().port_colours[2], "#102030", "opening the dialog changes nothing");
}

/// The Overview reset includes the shared scale; the Flyout reset keeps it and the port colours.
#[test]
fn each_reset_does_what_its_note_says() {
    let mut b = Bench::new(STANDARD);
    {
        let mut c = b.ctrl.borrow_mut();
        c.set_y_scale_mode(1);
        c.apply_colour_hex(4, "#123456");
        c.set_colour_theme(ColourTheme::Ice.index());
        c.set_pixel_pitch(6);
        c.appearance.overview_style = appearance::OverviewStyle::Bars;
        c.save_appearance();
    }
    b.open(1);
    b.scroll_to_end(900.0, 500.0);
    b.click(997.0, 668.0);
    let mut expected = AppearanceSettings {
        y_scale_mode: appearance::YAxisScaleMode::Fixed300W,
        overview_style: appearance::OverviewStyle::Bars,
        ..Default::default()
    };
    expected.port_colours[3] = "#123456".into();
    assert_eq!(b.saved(), expected, "Reset Flyout");
    // From the Flyout to the place where the scale is set
    b.click(965.0, 615.0);
    assert_eq!(b.studio().get_section(), 0);
    b.click(990.0, 599.0);
    expected.y_scale_mode = appearance::YAxisScaleMode::Auto;
    expected.overview_style = appearance::OverviewStyle::Line;
    assert_eq!(b.saved(), expected, "Reset Overview");
    // Reduced motion and the whole reset are in view as well
    b.open(3);
    b.click(592.0, 624.0);
    expected.reduced_motion = true;
    assert_eq!(b.saved(), expected);
}

/// The graph of the Colours section can be too low for all labels of its axis. The ends always stay.
#[test]
fn a_low_graph_leaves_labels_out() {
    let mut b = Bench::new((920, 620));
    let labels = |b: &Bench| b.studio().get_overview().ticks.iter().map(String::from).collect::<Vec<_>>();
    b.open(0);
    let all = labels(&b);
    assert!(all.len() > 3 && all.iter().all(|l| !l.is_empty()), "{all:?}");
    b.open(2);
    let few = labels(&b);
    assert_eq!(few.len(), all.len(), "the lines stay");
    assert!(few.contains(&String::new()) && few[0] == all[0] && few.last() == all.last(), "{few:?}");
    let spacing = b.studio().get_plot_h() / (all.len() - 1) as f32;
    let shown: Vec<_> = (0..few.len()).filter(|i| !few[*i].is_empty()).collect();
    assert!(shown.windows(2).all(|p| (p[1] - p[0]) as f32 * spacing >= 15.0), "{few:?}");
}

#[test]
fn icons_are_called_by_their_names_alone() {
    let names: Vec<_> = (0..3).map(|i| appearance::AppIconChoice::from_index(i).name()).collect();
    assert_eq!(names, ["Matrix Core", "Kinetic Arc", "Pulse Rail"]);
}

/// Files as r5.3.9 and earlier versions wrote them.
#[test]
fn settings_of_earlier_versions_keep_their_meaning() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("settings");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("appearance.json");
    let r539 = serde_json::json!({
        "version": 2, "dark": false, "visualization": "radial", "overview_style": "bars", "graph_palette": "sunset",
        "theme": "cyberpunk", "mapping": "by_port", "y_scale_mode": "fixed300_w", "custom_accent": "#ff00aa",
        "port_colours": ["#43e6ab", "#111111", "#b698ff", "#ffb95c", "#ff79bf", "#5de7ed", "#e5ed7a", "#b4c2d8"],
        "pixel_pitch": 6, "reduced_motion": true, "overview_transport": false, "flyout_transport": true,
        "icon_choice": "pulse_rail"
    });
    // The names in this file are the ones the application itself writes
    let written = AppearanceSettings { y_scale_mode: appearance::YAxisScaleMode::Fixed300W, ..Default::default() };
    let written = serde_json::to_value(&written).unwrap();
    assert_eq!(written["y_scale_mode"], r539["y_scale_mode"]);
    let keys = |v: &serde_json::Value| v.as_object().unwrap().keys().cloned().collect::<std::collections::BTreeSet<_>>();
    let added: Vec<_> = keys(&written).difference(&keys(&r539)).cloned().collect();
    assert_eq!(added, ["accent_theme", "flyout_history", "overview_history"], "new fields, which earlier versions skip; they lose none of theirs");
    assert!(keys(&r539).is_subset(&keys(&written)));

    std::fs::write(&file, r539.to_string()).unwrap();
    let loaded = appearance::load(&dir);
    let mut now = r539.clone();
    now["version"] = 4.into();
    now["accent_theme"] = "default_green".into();
    now["overview_history"] = "never".into();
    now["flyout_history"] = "on_change".into();
    assert_eq!(serde_json::to_value(&loaded).unwrap(), now, "only the switches and legacy accent were translated by loading");
    appearance::save(&loaded, &dir).unwrap();
    let again: serde_json::Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    assert_eq!(again, now, "and nothing by saving");

    // Before the transport history, and version 1, whose multi-hue themes had no mapping of their own.
    // Existing partial v2 files retain legacy pre-r5.6.9 defaults (DefaultGreen / Aurora) instead of being overwritten!
    std::fs::write(&file, r#"{"version":2,"dark":true,"visualization":"minimal","mapping":"gradient"}"#).unwrap();
    let old = appearance::load(&dir);
    assert_eq!((old.visualization, old.mapping, old.theme, old.graph_palette, old.accent_theme), (VizStyle::Minimal, ColourMapping::Gradient, ColourTheme::DefaultGreen, appearance::GraphPalette::Aurora, ColourTheme::DefaultGreen));
    assert!(old.overview_transport && old.flyout_transport);
    assert_eq!((old.overview_history, old.flyout_history), (TransportDisplay::OnChange, TransportDisplay::OnChange));
    assert_eq!(old.port_colours, DEFAULT_PORT_HEX.map(String::from));
    std::fs::write(&file, r#"{"version":1,"theme":"rainbow","mapping":"single_colour"}"#).unwrap();
    assert_eq!(appearance::load(&dir).mapping, ColourMapping::Gradient);
}

/// What an earlier version knows of the setting, and what it leaves behind when it saves the file.
#[test]
fn the_transport_choice_survives_the_way_back_to_an_earlier_version() {
    let tmp = TempDir::new().unwrap();
    let dir = tmp.path().join("settings");
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("appearance.json");
    let read = || -> serde_json::Value { serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap() };
    let switched = |shown: bool| if shown { TransportDisplay::OnChange } else { TransportDisplay::Never };
    for overview in TransportDisplay::ALL {
        for flyout in TransportDisplay::ALL {
            let mut chosen = AppearanceSettings::default();
            chosen.set_overview_history(overview);
            chosen.set_flyout_history(flyout);
            appearance::save(&chosen, &dir).unwrap();
            assert_eq!(appearance::load(&dir), chosen, "each keeps its own choice after a restart");
            let ours = read();
            assert_eq!(ours["overview_transport"], overview != TransportDisplay::Never, "the switch of old shows the same");
            assert_eq!(ours["flyout_transport"], flyout != TransportDisplay::Never);

            for shown in [true, false] {
                // r5.6.3 knows the choice of the Overview and the switch of the Flyout
                let mut r563 = ours.clone();
                let map = r563.as_object_mut().unwrap();
                map.remove("flyout_history");
                map.insert("version".into(), 3.into());
                map.insert("flyout_transport".into(), shown.into());
                std::fs::write(&file, r563.to_string()).unwrap();
                let back = appearance::load(&dir);
                assert_eq!((back.overview_history, back.flyout_history, back.version), (overview, switched(shown), 4));

                // r5.6.2 and earlier versions know two switches
                let map = r563.as_object_mut().unwrap();
                map.remove("overview_history");
                map.insert("version".into(), 2.into());
                map.insert("overview_transport".into(), (!shown).into());
                std::fs::write(&file, r563.to_string()).unwrap();
                let back = appearance::load(&dir);
                assert_eq!((back.overview_history, back.flyout_history, back.version), (switched(!shown), switched(shown), 4));
            }
        }
    }
}

#[test]
fn both_window_headers_show_the_chosen_icon() {
    platform::set_platform(Box::new(Headless(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer)))).unwrap();
    let tmp = TempDir::new().unwrap();
    let mut c = controller(tmp.path());
    let bytes = |i: slint::Image| i.to_rgba8().expect("an icon is shown").as_bytes().to_vec();
    let mut seen = Vec::new();
    for choice in 0..3 {
        c.set_icon_choice(choice);
        let dash = FullDashboardWindow::new().unwrap();
        let fly = QuickFlyoutWindow::new().unwrap();
        // Twice, because the second time comes from the cache
        for _ in 0..2 {
            c.sync_dashboard(&dash);
            c.sync_flyout(&fly);
            assert_eq!(bytes(dash.get_brand_icon_image()), bytes(render_brand_icon_image(c.appearance.icon_choice, 29)));
            assert_eq!(bytes(fly.get_brand_icon()), bytes(render_brand_icon_image(c.appearance.icon_choice, 24)));
        }
        seen.push(bytes(fly.get_brand_icon()));
    }
    assert!(seen[0] != seen[1] && seen[1] != seen[2] && seen[0] != seen[2]);
}

#[test]
fn the_whole_reset_keeps_the_theme_the_dashboard_and_the_charger_settings() {
    let tmp = TempDir::new().unwrap();
    let mut c = controller(tmp.path());
    c.toggle_dark();
    c.set_viz_style(3);
    c.set_icon_choice(2);
    c.apply_colour_hex(4, "#123456");
    c.toggle_port_isolation(2);
    let before = world(&c);
    assert!(c.reset_appearance(4), "the icon has to be set again");
    assert_eq!(c.appearance, AppearanceSettings { dark: false, ..Default::default() });
    assert_eq!(world(&c), before);
    assert!(!c.reset_appearance(99));
    assert_eq!(c.appearance.port_colours.len(), PORT_COUNT);
}

/// No section grows wider than its place or loses a control, whatever the size of the window.
#[test]
fn every_section_fits_every_window() {
    let mut b = Bench::new((920, 620));
    for size in [(920, 620), (1000, 620), (1060, 700), (1199, 760), (1060, 1000), (1280, 720), (1600, 900), (2560, 1400), (3440, 1368)] {
        b.size = size;
        b.sw.set_size(PhysicalSize::new(size.0, size.1));
        for section in 0..4 {
            let px = b.open(section);
            let bg = px[(size.1 as usize - 8) * size.0 as usize + 8];
            let at = |x: u32, y: u32| px[(y * size.0 + x) as usize];
            // The outer margins stay empty: 18 px minus the scroll mark, which is 4 px wide and 4 px away
            for y in 70..size.1 {
                assert!(at(4, y) == bg && at(size.0 - 5, y) == bg, "{size:?} section {section}: something at the edge, y {y}");
            }
            for x in 0..size.0 {
                assert!(at(x, size.1 - 6) == bg, "{size:?} section {section}: something below the page, x {x}");
            }
            if section % 2 == 0 {
                let (w, h) = (b.studio().get_plot_w(), b.studio().get_plot_h());
                assert!(w >= 260.0 && h >= 64.0, "{size:?} section {section}: graph {w} x {h}");
                assert!(h <= w * 0.56, "{size:?} section {section}: a graph too high for its width, {w} x {h}");
            }
        }
    }
}
