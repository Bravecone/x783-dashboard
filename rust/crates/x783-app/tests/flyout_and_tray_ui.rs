//! Headless Slint interaction tests for QuickFlyoutWindow (Orpheus-inspired icons,
//! pinned state, tooltips, shared Overview controls, Escape dismissal) and TrayMenuWindow
//! (keyboard navigation, Escape dismissal, actions).

use std::cell::RefCell;
use std::rc::Rc;

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{self, Key, PointerEventButton, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, ModelRc, PhysicalSize, Rgb8Pixel, VecModel};
use x783_app::{PortTileData, QuickFlyoutWindow, TrayMenuWindow};

struct HeadlessUi(Rc<MinimalSoftwareWindow>);

impl platform::Platform for HeadlessUi {
    fn create_window_adapter(
        &self,
    ) -> Result<Rc<dyn platform::WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

#[test]
fn flyout_icons_tooltips_overview_controls_and_tray_menu_dispatch() {
    let sw = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    platform::set_platform(Box::new(HeadlessUi(sw.clone()))).unwrap();

    // ---- Part 1: QuickFlyoutWindow (440 x 608 @ 100% DPI) ----
    sw.set_size(PhysicalSize::new(440, 608));
    let fly = QuickFlyoutWindow::new().unwrap();
    fly.set_dark(true);
    fly.set_health(0);
    fly.set_has_device_state(true);
    fly.set_viz_style(4);
    fly.set_viz_name("Minimal".into());
    fly.set_theme_id(3);
    fly.set_theme_name("Rainbow".into());
    fly.set_ports(ModelRc::new(VecModel::from(
        (0..8)
            .map(|index| PortTileData {
                index,
                code: format!("P{index}").into(),
                label: format!("Port {index}").into(),
                ..Default::default()
            })
            .collect::<Vec<_>>(),
    )));

    let events: Rc<RefCell<Vec<(&'static str, i32)>>> = Rc::new(RefCell::new(Vec::new()));
    let rec = |k: &'static str| {
        let e = events.clone();
        move |v: i32| e.borrow_mut().push((k, v))
    };
    {
        let fw = fly.as_weak();
        let e = events.clone();
        fly.on_toggle_pin(move || {
            if let Some(f) = fw.upgrade() {
                let next = !f.get_pinned();
                f.set_pinned(next);
                e.borrow_mut().push(("pin", i32::from(next)));
            }
        });
    }
    fly.on_open_dashboard(rec("dash"));
    {
        let e = events.clone();
        fly.on_hide_flyout(move || e.borrow_mut().push(("hide", 1)));
    }
    {
        let e = events.clone();
        fly.on_cancel_mode_apply(move || e.borrow_mut().push(("cancel", 1)));
    }
    {
        let e = events.clone();
        fly.on_toggle_connect(move || e.borrow_mut().push(("connect", 1)));
    }
    fly.on_set_viz_style(rec("viz"));
    fly.on_set_colour_theme(rec("theme"));
    fly.on_set_history_window(rec("window"));
    fly.on_set_y_scale_mode(rec("scale"));
    fly.on_select_port(rec("port"));

    fly.show().unwrap();
    let pixels = RefCell::new(vec![Rgb8Pixel::new(0, 0, 0); 440 * 608]);
    let draw = |w: usize, h: usize| {
        let mut buf = pixels.borrow_mut();
        buf.resize(w * h, Rgb8Pixel::new(0, 0, 0));
        platform::update_timers_and_animations();
        sw.draw_if_needed(|r| {
            r.render(&mut buf, w);
        });
    };
    draw(440, 608);

    let move_to = |x: f32, y: f32| {
        sw.dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(x, y),
        });
        draw(440, 608);
    };
    let click = |x: f32, y: f32| {
        let position = LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        sw.dispatch_event(WindowEvent::PointerMoved { position });
        sw.dispatch_event(WindowEvent::PointerPressed { position, button });
        sw.dispatch_event(WindowEvent::PointerReleased { position, button });
        draw(440, 608);
    };

    // Tooltips appear after a short delay, so passing over the header does not flash them.
    let settle = || {
        std::thread::sleep(std::time::Duration::from_millis(400));
        draw(440, 608);
        draw(440, 608);
    };

    // Header left to right: Pin (x = 286), labelled Dashboard button (348), Close (413)
    move_to(286.0, 26.0);
    assert_eq!(fly.get_active_tip().as_str(), "", "no tooltip before the delay");
    settle();
    assert_eq!(fly.get_active_tip().as_str(), "Pin open");

    // Click Pin -> pinned becomes true and the tooltip follows
    click(286.0, 26.0);
    assert!(fly.get_pinned());
    settle();
    assert_eq!(fly.get_active_tip().as_str(), "Unpin");

    // The Dashboard button carries a visible label, so it needs no tooltip
    move_to(348.0, 26.0);
    settle();
    assert_eq!(fly.get_active_tip().as_str(), "");

    move_to(413.0, 26.0);
    settle();
    assert_eq!(fly.get_active_tip().as_str(), "Close (Esc)");

    // Move away -> tooltip dismisses cleanly
    move_to(100.0, 26.0);
    assert_eq!(fly.get_active_tip().as_str(), "");

    click(348.0, 26.0);
    assert_eq!(fly.get_active_tip().as_str(), "");

    // Move away to reset tip-muted, then hover the compact Graph Appearance trigger beside Auto.
    let trigger_x = 403.0f32;
    let trigger_y = 139.0 + fly.get_plot_h();
    move_to(100.0, 26.0);
    move_to(trigger_x, trigger_y);
    settle();
    assert_eq!(fly.get_active_tip().as_str(), "Graph appearance");

    // Click Graph Appearance trigger -> opens consolidated popover and hides tooltip.
    click(trigger_x, trigger_y);
    assert!(fly.get_appearance_open(), "Graph appearance trigger must open popover");
    assert_eq!(fly.get_active_tip().as_str(), "", "tooltip suppresses while popover is open");

    // Popover opens cleanly below the trigger (leaving the live graph unobstructed) and stays clamped inside window bounds.
    let pop_x = fly.get_appearance_pop_x();
    let pop_y = fly.get_appearance_pop_y();
    let pop_h = fly.get_appearance_pop_h();
    assert!(pop_x >= 10.0 && pop_x + 264.0 <= 430.0, "popover x out of bounds: {pop_x}");
    assert!(pop_y >= 8.0 && pop_y + pop_h <= 600.0, "popover y out of bounds: {pop_y}..{}", pop_y + pop_h);

    // Click "Oscilloscope" (3rd style row, index 2) and "Cyberpunk" (row 1 col 0, index 2) inside popover.
    click(pop_x + 80.0, pop_y + 8.0 + 13.0 + 5.0 + 2.0 * 25.0 + 11.0);
    assert!(events.borrow().contains(&("viz", 2)), "Oscilloscope row must dispatch set_viz_style(2)");

    // Click "Cyberpunk" palette chip (row 1, col 0 -> index 2).
    let pal_y = pop_y + 8.0 + 13.0 + 5.0 + 123.0 + 5.0 + 1.0 + 5.0 + 13.0 + 5.0 + 27.0 + 11.0;
    click(pop_x + 60.0, pal_y);
    assert!(events.borrow().contains(&("theme", 2)), "Cyberpunk palette chip must dispatch set_colour_theme(2)");

    // First Escape closes the Graph Appearance popover BEFORE confirm-mode or hiding the flyout.
    fly.set_confirm_mode(1);
    fly.set_confirm_mode_name("Thermal-Safe".into());
    draw(440, 608);
    sw.dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
    draw(440, 608);
    assert!(!fly.get_appearance_open(), "Escape must dismiss the popover first");
    assert!(!events.borrow().iter().any(|e| e.0 == "cancel"), "popover Escape must not cancel confirm-mode");
    assert!(!events.borrow().iter().any(|e| e.0 == "hide"), "popover Escape must not hide flyout");

    // Next Escape answers the open confirm-mode question with no, still without hiding flyout.
    sw.dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
    draw(440, 608);
    assert!(events.borrow().contains(&("cancel", 1)));
    assert!(!events.borrow().iter().any(|e| e.0 == "hide"));
    fly.set_confirm_mode(-1);
    draw(440, 608);

    // Outside backdrop click dismisses the popover without leaking to underlying buttons.
    click(trigger_x, trigger_y);
    assert!(fly.get_appearance_open());
    let before_outside = events.borrow().len();
    click(40.0, 50.0);
    assert!(!fly.get_appearance_open(), "clicking outside must dismiss popover");
    assert_eq!(events.borrow().len(), before_outside, "backdrop click must not trigger underlying controls");

    // Clicking "Appearance" footer link closes popover and opens Appearance workspace (tab 1).
    click(trigger_x, trigger_y);
    assert!(fly.get_appearance_open());
    click(pop_x + 230.0, pop_y + pop_h - 18.0);
    assert!(!fly.get_appearance_open(), "Appearance link must close popover");
    assert!(events.borrow().contains(&("dash", 1)), "Appearance link must open Dashboard tab 1");

    // The connection status aligned with the readout is not a button: clicking it must not disconnect.
    click(385.0, 72.0);
    assert!(!events.borrow().iter().any(|e| e.0 == "connect"));

    assert!(events.borrow().contains(&("pin", 1)));
    assert!(events.borrow().contains(&("dash", 0)));

    // Tab reaches header first (Pin -> Return), and Tab reaches the Graph Appearance trigger -> Return opens popover.
    events.borrow_mut().clear();
    let key = |k: slint::SharedString| {
        sw.dispatch_event(WindowEvent::KeyPressed { text: k });
        draw(440, 608);
    };
    key(Key::Tab.into());
    key(Key::Return.into());
    assert_eq!(&*events.borrow(), &[("pin", 0)], "Tab, then Return");
    // Step through remaining header/range/scale focus targets until Graph Appearance trigger opens the popover.
    for _ in 0..8 {
        key(Key::Tab.into());
        key(Key::Return.into());
        if fly.get_appearance_open() {
            break;
        }
    }
    assert!(fly.get_appearance_open(), "keyboard Tab + Return must open Graph Appearance popover");
    key(Key::Escape.into());
    assert!(!fly.get_appearance_open());

    // Narrow 360x560 + Cloud offline + Bluetooth check feedback + open popover renders cleanly.
    fly.set_health(3);
    fly.set_can_check_bluetooth(true);
    fly.set_ble_check_visible(true);
    fly.set_ble_check_tone(1);
    fly.set_ble_check_text("Checking nearby Bluetooth advertisements…".into());
    fly.set_appearance_open(true);
    sw.set_size(PhysicalSize::new(360, 560));
    draw(360, 560);
    assert!(fly.get_appearance_open());
    fly.set_appearance_open(false);
    fly.set_ble_check_visible(false);
    fly.set_can_check_bluetooth(false);
    fly.set_health(0);
    sw.set_size(PhysicalSize::new(440, 608));
    draw(440, 608);

    // Press Escape -> hides flyout
    events.borrow_mut().clear();
    sw.dispatch_event(WindowEvent::KeyPressed {
        text: Key::Escape.into(),
    });
    draw(440, 608);

    // Click Close button directly
    click(413.0, 26.0);
    assert_eq!(fly.get_active_tip().as_str(), "");

    assert_eq!(
        events.borrow().iter().filter(|&&(k, _)| k == "hide").count(),
        2,
        "both Escape and Close button must dismiss flyout"
    );
    // Below 400 px the Dashboard button falls back to its icon, which then has a tooltip.
    sw.set_size(PhysicalSize::new(360, 608));
    move_to(100.0, 26.0);
    move_to(360.0 - 58.0, 26.0);
    settle();
    assert_eq!(fly.get_active_tip().as_str(), "Open Dashboard");
    fly.hide().unwrap();

    // ---- Part 2: TrayMenuWindow (248 x 404 @ 100% DPI) ----
    sw.set_size(PhysicalSize::new(248, 404));
    let menu = TrayMenuWindow::new().unwrap();
    let menu_events: Rc<RefCell<Vec<&'static str>>> = Rc::new(RefCell::new(Vec::new()));
    {
        let me = menu_events.clone();
        menu.on_dismiss(move || me.borrow_mut().push("dismiss"));
    }
    {
        let me = menu_events.clone();
        menu.on_open_dashboard(move |tab| {
            if tab == 0 {
                me.borrow_mut().push("dash0");
            }
        });
    }
    {
        let me = menu_events.clone();
        menu.on_set_night_mode(move |mode| {
            me.borrow_mut().push(if mode == "clock" { "night-clock" } else { "night-other" });
        });
    }
    {
        let me = menu_events.clone();
        menu.on_exit_app(move || me.borrow_mut().push("exit"));
    }
    menu.show().unwrap();
    draw(248, 404);

    let key = |k: slint::SharedString| {
        sw.dispatch_event(WindowEvent::KeyPressed { text: k });
        draw(248, 404);
    };
    let point_at = |y: f32| {
        sw.dispatch_event(WindowEvent::PointerMoved { position: LogicalPosition::new(60.0, y) });
        draw(248, 404);
    };

    // Nothing is selected at first, so Return cannot start anything by accident
    assert_eq!(menu.get_focused_index(), -1);
    key(Key::Return.into());
    assert!(menu_events.borrow().is_empty());

    // The arrow keys and the mouse move the same selection
    key(Key::DownArrow.into());
    assert_eq!(menu.get_focused_index(), 0);
    point_at(70.0 + 2.0 * 33.0);
    assert_eq!(menu.get_focused_index(), 2, "the pointer selects its row");
    key(Key::UpArrow.into());
    assert_eq!(menu.get_focused_index(), 1, "the keyboard continues from there");
    key(Key::Return.into());

    // Night mode: arrow keys choose, Return applies
    key(Key::DownArrow.into());
    key(Key::DownArrow.into());
    assert_eq!(menu.get_focused_index(), 3);
    key(Key::RightArrow.into());
    assert_eq!(menu_events.borrow().last(), Some(&"dash0"), "choosing alone changes nothing");
    key(Key::Return.into());

    // End: the last row, Exit. One further step wraps to the first row
    key(Key::End.into());
    assert_eq!(menu.get_focused_index(), 9);
    key(Key::Return.into());
    key(Key::DownArrow.into());
    assert_eq!(menu.get_focused_index(), 0);

    key(Key::Escape.into());
    assert_eq!(&*menu_events.borrow(), &["dash0", "night-clock", "exit", "dismiss"]);
    menu.hide().unwrap();
}
