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
    fly.set_viz_style(1);
    fly.set_viz_name("Pixel Current".into());
    fly.set_theme_name("Default Green".into());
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
    {
        let e = events.clone();
        fly.on_cycle_theme(move || e.borrow_mut().push(("theme", 1)));
    }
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

    // Move away to reset tip-muted, then hover theme swatch (x = 272, y = 69)
    move_to(100.0, 26.0);
    move_to(272.0, 69.0);
    settle();
    assert_eq!(fly.get_active_tip().as_str(), "Theme: Default Green");
    click(272.0, 69.0);

    // Click Oscilloscope (index 2) button in 5-style flyout switcher (x = 136, y = 69)
    click(136.0, 69.0);

    // The first Escape answers an open question with no, only the second one hides the flyout
    fly.set_confirm_mode(1);
    fly.set_confirm_mode_name("Thermal-Safe".into());
    draw(440, 608);
    sw.dispatch_event(WindowEvent::KeyPressed { text: Key::Escape.into() });
    draw(440, 608);
    assert!(events.borrow().contains(&("cancel", 1)));
    assert!(!events.borrow().iter().any(|e| e.0 == "hide"));
    fly.set_confirm_mode(-1);
    draw(440, 608);

    // The connection status is no button: a click on it must not disconnect
    click(390.0, 69.0);
    assert!(!events.borrow().iter().any(|e| e.0 == "connect"));

    assert!(events.borrow().contains(&("pin", 1)));
    assert!(events.borrow().contains(&("dash", 0)));
    assert!(events.borrow().contains(&("theme", 1)));
    assert!(events.borrow().contains(&("viz", 2)));

    // Tab reaches the header first; Return presses the focused button, an arrow key steps the style
    events.borrow_mut().clear();
    let key = |k: slint::SharedString| {
        sw.dispatch_event(WindowEvent::KeyPressed { text: k });
        draw(440, 608);
    };
    key(Key::Tab.into());
    key(Key::Return.into());
    assert_eq!(&*events.borrow(), &[("pin", 0)], "Tab, then Return");
    for _ in 0..3 {
        key(Key::Tab.into());
    }
    key(Key::RightArrow.into());
    assert_eq!(events.borrow().last(), Some(&("viz", 2)), "arrow key on the style row");

    // Press Escape -> hides flyout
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
