//! Exercise the actual Slint hit regions without a charger, the tray or a settings profile.
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{self, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, PhysicalSize, Rgb8Pixel};
use std::cell::RefCell;
use std::rc::Rc;
use x783_app::{FullDashboardWindow, PortTileData};

struct Ui(Rc<MinimalSoftwareWindow>, Rc<RefCell<String>>);
impl platform::Platform for Ui {
    fn set_clipboard_text(&self, text: &str, clipboard: platform::Clipboard) {
        if clipboard == platform::Clipboard::DefaultClipboard {
            *self.1.borrow_mut() = text.to_owned();
        }
    }

    fn create_window_adapter(
        &self,
    ) -> Result<Rc<dyn platform::WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

#[test]
fn overview_controls_dispatch_at_desktop_size() {
    let sw = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    let copied = Rc::new(RefCell::new(String::new()));
    platform::set_platform(Box::new(Ui(sw.clone(), copied.clone()))).unwrap();
    sw.set_size(PhysicalSize::new(1060, 700));
    let w = FullDashboardWindow::new().unwrap();
    w.set_is_demo(true);
    w.set_has_device_state(true);
    w.set_health(0);
    w.set_transport_pill_text("Cloud".into());
    w.set_palette_swatches(slint::ModelRc::new(slint::VecModel::from(
        vec![slint::Image::default(); 4],
    )));
    w.set_mode_write_allowed(true);
    w.set_confirm_mode(-1);
    w.set_brightness_pct(80);
    w.set_ports(slint::ModelRc::new(slint::VecModel::from(
        (0..8)
            .map(|index| PortTileData {
                index,
                ..Default::default()
            })
            .collect::<Vec<_>>(),
    )));
    let events = Rc::new(RefCell::new(Vec::new()));
    let record = |key: &'static str| {
        let events = events.clone();
        move |value: i32| events.borrow_mut().push((key, value))
    };
    w.on_set_graph_style(record("style"));
    w.on_set_history_window(record("window"));
    w.on_select_port(record("port"));
    w.on_set_brightness(record("brightness"));
    w.on_set_y_scale_mode(record("scale"));
    w.on_set_graph_palette(record("palette"));
    w.on_request_mode(record("mode"));
    let clock = record("clock");
    w.on_toggle_pref(move |pref| clock(i32::from(pref == "clock_enabled")));
    w.show().unwrap();
    let mut pixels = vec![Rgb8Pixel::new(0, 0, 0); 1060 * 700];
    let mut draw = || {
        platform::update_timers_and_animations();
        sw.draw_if_needed(|r| {
            r.render(&mut pixels, 1060);
        });
    };
    draw();
    let mut click = |x, y| {
        let position = LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        sw.dispatch_event(WindowEvent::PointerMoved { position });
        sw.dispatch_event(WindowEvent::PointerPressed { position, button });
        sw.dispatch_event(WindowEvent::PointerReleased { position, button });
        draw();
    };
    click(618., 98.);
    click(199., 524.);
    click(495., 628.);
    click(881., 430.);
    click(1007., 274.);
    click(657., 524.);
    click(655., 480.);
    click(926., 36.);
    click(900., 145.);
    click(969., 197.);
    click(968., 268.);
    assert_eq!(
        &*events.borrow(),
        &[
            ("style", 1),
            ("window", 3),
            ("port", 5),
            ("brightness", 60),
            ("clock", 1),
            ("scale", 1),
            ("palette", 2),
            ("mode", 1),
        ]
    );
    // With a port selected the palettes stay available, the notice is no button, and its action leads back.
    // The mode menu is still open; a click beside it closes it.
    click(500., 690.);
    events.borrow_mut().clear();
    w.set_selected_port(0);
    w.set_selected_port_title("USB-C1".into());
    click(926., 36.);
    click(800., 145.);
    click(926., 36.);
    click(800., 250.);
    click(800., 290.);
    click(618., 98.);
    assert_eq!(&*events.borrow(), &[("palette", 2), ("port", -1), ("style", 1)]);
    // Without a port the menu ends after the last palette: the same place only closes it.
    events.borrow_mut().clear();
    w.set_selected_port(-1);
    click(926., 36.);
    click(850., 290.);
    click(618., 98.);
    assert_eq!(&*events.borrow(), &[("style", 1)]);
    // The arrow keys choose in an open menu and leave it open; Return closes it.
    events.borrow_mut().clear();
    click(926., 36.);
    for key in [platform::Key::DownArrow, platform::Key::UpArrow, platform::Key::Return, platform::Key::DownArrow] {
        sw.dispatch_event(WindowEvent::KeyPressed { text: key.into() });
        sw.dispatch_event(WindowEvent::KeyReleased { text: key.into() });
        platform::update_timers_and_animations();
    }
    click(618., 98.);
    assert_eq!(&*events.borrow(), &[("palette", 1), ("palette", 3), ("style", 1)]);
    // The System tab copies the sanitized report, not the text on display.
    w.on_public_diagnostics(|| "public report".into());
    w.set_diagnostics_text("private snapshot".into());
    w.set_active_tab(4);
    click(800., 600.);
    click(970., 85.);
    assert_eq!(copied.borrow().as_str(), "public report");

    // The navigation stays where it is whatever stands beside it.
    w.set_active_tab(0);
    for (width, height) in [(920u32, 620u32), (1060, 700), (1600, 900)] {
        sw.set_size(PhysicalSize::new(width, height));
        let mut seen: Option<Vec<Rgb8Pixel>> = None;
        for (demo, health, pill) in [
            (true, 0, ("Cloud", "")),
            (true, 1, ("Cloud", "delayed")),
            (false, 4, ("Bluetooth", "reconnecting")),
            (false, 5, ("Not Set Up", "")),
            (true, 2, ("Cloud", "paused")),
        ] {
            w.set_is_demo(demo);
            w.set_has_configured_charger(true);
            w.set_health(health);
            w.set_transport_pill_text(pill.0.into());
            w.set_transport_pill_state(pill.1.into());
            w.set_transport_pill_short(pill.0.replace("Bluetooth", "BLE").into());
            let mut px = vec![Rgb8Pixel::new(0, 0, 0); (width * height) as usize];
            platform::update_timers_and_animations();
            sw.request_redraw();
            sw.draw_if_needed(|r| {
                r.render(&mut px, width as usize);
            });
            // The widest navigation is 369 px; its surroundings must stay empty as well
            let (x0, x1) = (width / 2 - 178, width / 2 + 178);
            let nav: Vec<_> = (20..52u32)
                .flat_map(|y| (x0..x1).map(move |x| (y * width + x) as usize))
                .map(|i| px[i])
                .collect();
            match &seen {
                None => seen = Some(nav),
                Some(first) => assert!(*first == nav, "navigation moved at {width} px with {pill:?}"),
            }
        }
    }
    w.hide().unwrap();
}
