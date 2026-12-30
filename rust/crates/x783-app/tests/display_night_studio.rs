//! The Display & Night workspace: what it shows comes from the charger, the settings and the plan; a schedule is
//! edited beside the saved one; and nothing here changes the brightness at night without being asked to.
#![cfg(simulator)]

use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{self, Key, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, Model, ModelRc, PhysicalSize, Rgb8Pixel, SharedString};
use tempfile::TempDir;
use x783_app::buildinfo::{BuildKind, RuntimePaths};
use x783_app::sim::{FIXTURE_TIME, Scenario, WriteFault};
use x783_app::state::{AppController, sampling_estimate, wire_display_night};
use x783_app::{DisplayNight, FullDashboardWindow};
use x783_core::timezone::AppZone;
use x783_core::transport::ConnState;
use x783_core::{config, night};

const DISPLAY: i32 = 0;
const SCHEDULE: i32 = 1;
const NIGHT: i32 = 2;
const WALLPAPERS: i32 = 3;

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
    _tmp: TempDir,
}

impl Bench {
    /// The page as the application shows it, with the charger of `scenario`.
    fn new(scenario: Scenario) -> Self {
        let sw = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        platform::set_platform(Box::new(Headless(sw.clone()))).unwrap();
        let size = (1060, 700);
        sw.set_size(PhysicalSize::new(size.0, size.1));
        let tmp = TempDir::new().unwrap();
        let mut c = controller(tmp.path());
        // Always the same afternoon, whenever the tests run: the schedule of the simulation has a step at 12:00 and at 18:00
        let zone = AppZone::resolve("");
        let afternoon = zone.instant(zone.local(FIXTURE_TIME).date(), 15 * 60 + 30);
        c.start_simulation_at(scenario, 1.0, scenario.start_time(afternoon), None).unwrap();
        let ctrl = Rc::new(RefCell::new(c));
        let win = FullDashboardWindow::new().unwrap();
        win.set_active_tab(2);
        let refresh: Rc<dyn Fn()> = {
            let (c, w) = (ctrl.clone(), win.as_weak());
            Rc::new(move || c.borrow_mut().sync_dashboard(&w.unwrap()))
        };
        wire_display_night(&win, &ctrl, &refresh);
        // The callbacks shared with the Overview, as in main.rs
        macro_rules! wire {
            ($($on:ident($($arg:ident),*) => |$c:ident| $do:expr;)*) => { $({
                let (ctrl, refresh) = (ctrl.clone(), refresh.clone());
                win.$on(move |$($arg),*| {
                    { let $c = &mut *ctrl.borrow_mut(); $do; }
                    refresh();
                });
            })* };
        }
        wire! {
            on_set_brightness(v) => |c| c.set_brightness(v);
            on_set_sleep_timer(v) => |c| c.set_sleep_timer(v);
            on_set_clock_style(v) => |c| c.set_clock_style(v);
            on_toggle_pref(k) => |c| c.toggle_pref(k.as_str());
            on_set_night_policy(p) => |c| c.set_night_policy(p.as_str());
            on_set_night_sample_min(m) => |c| c.set_night_sample_min(m);
        }
        win.show().unwrap();
        let mut b = Self { ctrl, win, sw, size, _tmp: tmp };
        b.wait(10.0);
        assert_eq!(b.ctrl.borrow().telemetry.conn_state, ConnState::Connected);
        b
    }

    fn page(&self) -> DisplayNight<'_> {
        self.win.global::<DisplayNight>()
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

    fn settle(&mut self) -> Vec<Rgb8Pixel> {
        for _ in 0..3 {
            self.ctrl.borrow_mut().sync_dashboard(&self.win);
            self.draw();
        }
        self.draw()
    }

    fn wait(&mut self, seconds: f64) {
        {
            let mut c = self.ctrl.borrow_mut();
            let to = c.now() + seconds;
            c.advance_simulation_to(to);
        }
        self.settle();
    }

    fn open(&mut self, section: i32) {
        self.page().set_section(section);
        self.settle();
    }

    fn pointer(&mut self, x: f32, y: f32) {
        self.sw.dispatch_event(WindowEvent::PointerMoved { position: LogicalPosition::new(x, y) });
    }

    fn press(&mut self, x: f32, y: f32) {
        self.pointer(x, y);
        let (position, button) = (LogicalPosition::new(x, y), PointerEventButton::Left);
        self.sw.dispatch_event(WindowEvent::PointerPressed { position, button });
    }

    fn release(&mut self, x: f32, y: f32) {
        let (position, button) = (LogicalPosition::new(x, y), PointerEventButton::Left);
        self.sw.dispatch_event(WindowEvent::PointerReleased { position, button });
        self.settle();
    }

    fn key(&mut self, key: Key) {
        let text: SharedString = key.into();
        self.sw.dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        self.sw.dispatch_event(WindowEvent::KeyReleased { text });
        self.settle();
    }

    /// The settings in use. A simulation never writes them to the disk; `settings_reach_the_disk` covers that.
    fn saved(&self) -> x783_core::config::Settings {
        self.ctrl.borrow().settings.clone()
    }

    fn saved_entries(&self) -> Vec<(String, u8)> {
        self.saved().active_data.brightness_schedule.iter().map(|e| (e.time.clone(), e.level)).collect()
    }

    /// Time and level of the rows on the page.
    fn rows(&self) -> Vec<(String, i32)> {
        self.page().get_entries().iter().map(|e| (e.time.to_string(), e.level)).collect()
    }

    fn reported_level(&self) -> u8 {
        self.ctrl.borrow().telemetry.last_state.as_ref().unwrap().brightness.unwrap()
    }
}

fn titles(m: ModelRc<x783_app::PlannedData>) -> Vec<String> {
    m.iter().map(|p| format!("{} {}", p.when, p.title)).collect()
}

#[test]
fn the_page_shows_what_the_charger_reported_and_what_is_planned() {
    let mut b = Bench::new(Scenario::MultiPort);
    let p = b.page();
    assert_eq!((p.get_brightness_fact().as_str(), p.get_timeout_fact().as_str(), p.get_clock_fact().as_str()), ("80%", "5 min", "24-hour"));
    assert!(p.get_current() && p.get_ready());
    assert!(p.get_report().text.starts_with("Settings reported by the charger at "), "{}", p.get_report().text);
    assert_eq!(p.get_coming().row_count(), 0);
    assert_eq!(p.get_brightness_state().as_str(), "Schedule off");
    assert_eq!(p.get_sync_text().as_str(), "Not synced yet");

    b.ctrl.borrow_mut().toggle_pref("schedule");
    b.ctrl.borrow_mut().set_night_mode(night::MODE_DARK);
    b.wait(5.0);
    let p = b.page();
    assert_eq!(p.get_brightness_state().as_str(), "Schedule active");
    assert_eq!(p.get_brightness_note().as_str(), "A manual change lasts until the next scheduled level at 18:00.");
    assert_eq!(
        titles(p.get_coming()),
        ["18:00 Brightness 40%", "22:30 Screen off", "06:30 tomorrow Brightness 20%", "09:00 tomorrow Brightness 60%"]
    );
    let details: Vec<String> = p.get_coming().iter().map(|r| r.detail.to_string()).collect();
    assert_eq!(details[2], "Restore the clock and 5-minute timeout.");
    assert_eq!(b.win.get_next_display_change().as_str(), "Brightness 40% at 18:00");
    assert_eq!(b.win.get_night_summary().as_str(), "Screen off, readings pause");

    // Two names for one thing would be two things: page, Overview and rail use the same
    b.ctrl.borrow_mut().set_night_mode(night::MODE_CLOCK);
    b.settle();
    assert_eq!(b.win.get_night_summary().as_str(), "Clock only");
}

#[test]
fn a_change_is_answered_in_the_card_of_its_control() {
    let mut b = Bench::new(Scenario::MultiPort);
    b.win.invoke_set_brightness(40);
    b.settle();
    assert_eq!(b.page().get_brightness_result().kind, 1, "on its way");
    assert_eq!(b.page().get_report().kind, 1, "nothing is called reported while a change is on its way");
    assert_eq!(b.page().get_brightness_fact().as_str(), "80%", "the facts are what the charger said");
    b.wait(5.0);
    assert_eq!(b.page().get_brightness_result().kind, 2);
    assert_eq!(b.page().get_brightness_fact().as_str(), "40%");

    for (fault, kind) in [(WriteFault::Refused, 3), (WriteFault::NotTaken, 3), (WriteFault::Lost, 4), (WriteFault::NoReadback, 4)] {
        b.wait(120.0);
        b.ctrl.borrow_mut().set_write_fault(Some(fault));
        b.win.invoke_set_sleep_timer(30);
        b.wait(4.0);
        let p = b.page();
        assert_eq!(p.get_timeout_result().kind, kind, "{fault:?}: {}", p.get_timeout_result().text);
        for other in [p.get_brightness_result(), p.get_clock_result(), p.get_sync_result(), p.get_wallpaper_result()] {
            assert_eq!(other.text.as_str(), "", "{fault:?} is shown at another control");
        }
        b.ctrl.borrow_mut().set_write_fault(None);
    }
}

#[test]
fn offline_the_controls_are_off_and_say_why() {
    let mut b = Bench::new(Scenario::MultiPort);
    b.ctrl.borrow_mut().toggle_pref("schedule");
    b.wait(5.0);
    let level = b.reported_level();
    let _ = b.ctrl.borrow_mut().toggle_connect();
    b.wait(5.0);
    let p = b.page();
    assert!(!p.get_ready() && !p.get_current());
    assert!(p.get_blocked().starts_with("Not available now: "), "{}", p.get_blocked());
    assert!(p.get_report().text.starts_with("Last known settings, reported at "), "{}", p.get_report().text);
    // A click on a level does nothing at all
    let before = b.ctrl.borrow().settings.clone();
    b.press(700.0, 122.0);
    b.release(700.0, 122.0);
    assert_eq!(b.ctrl.borrow().settings, before);
    // The schedule is a setting of this PC and can still be edited
    b.open(SCHEDULE);
    b.page().invoke_edit_level(0, 40);
    b.page().invoke_save_schedule();
    b.settle();
    assert_eq!(b.saved_entries()[0].1, 40);
    assert_eq!(b.reported_level(), level);
}

#[test]
fn a_schedule_is_edited_beside_the_saved_one() {
    let mut b = Bench::new(Scenario::MultiPort);
    b.open(SCHEDULE);
    b.page().set_schedule_on(false);
    b.win.invoke_toggle_pref("schedule".into());
    b.wait(5.0);
    let saved = b.saved_entries();
    let marks: Vec<i32> = b.page().get_entries().iter().map(|e| e.mark).collect();
    assert_eq!(marks, [0, 0, 1, 2, 0], "12:00 is in control at 15:30, 18:00 comes next");
    assert_eq!(b.reported_level(), 100);

    // Edited, not saved: page and charger go on with the saved schedule
    b.page().invoke_edit_level(2, 60);
    b.settle();
    assert!(b.page().get_unsaved());
    assert_eq!(b.rows()[2], ("12:00".into(), 60));
    b.wait(30.0);
    assert_eq!((b.reported_level(), b.saved_entries()), (100, saved.clone()));
    // Another workspace and another page keep it
    b.open(NIGHT);
    b.win.set_active_tab(0);
    b.settle();
    b.win.set_active_tab(2);
    b.open(SCHEDULE);
    assert_eq!(b.rows()[2], ("12:00".into(), 60));
    // Set back by hand, it is the saved schedule again
    b.page().invoke_edit_level(2, 100);
    b.settle();
    assert!(!b.page().get_unsaved());

    b.page().invoke_edit_time(2, "11:30".into());
    b.page().invoke_edit_level(2, 60);
    b.page().invoke_discard_schedule();
    b.settle();
    assert!(!b.page().get_unsaved());
    assert_eq!(b.saved_entries(), saved);

    b.page().invoke_edit_level(2, 60);
    b.page().invoke_save_schedule();
    b.wait(5.0);
    assert!(!b.page().get_unsaved());
    assert_eq!(b.saved_entries()[2], ("12:00".into(), 60));
    assert_eq!(b.reported_level(), 60, "saved is in control at once");
}

#[test]
fn settings_reach_the_disk_and_a_restart_reads_them() {
    let tmp = TempDir::new().unwrap();
    let mut c = controller(tmp.path());
    c.edit_schedule_time(1, "8:45");
    c.edit_schedule_level(1, 80);
    assert!(c.schedule_unsaved());
    c.choose_schedule_zone("Asia/Kolkata");
    assert!(c.save_schedule());
    c.set_night_window("21:15", "05:45");
    c.choose_night_display(2);
    c.choose_night_display(1);
    c.set_night_dim(true, Some(40));
    c.rename_wallpaper("D3M002", "Harbour");
    // A draft and a wrong window are not saved
    c.edit_schedule_level(0, 100);
    c.set_night_window("21:15", "25:00");
    let used = c.settings.active_data.clone();
    c.shutdown();
    drop(c);

    let d = config::load(&tmp.path().join("settings")).active_data;
    assert_eq!((d.brightness_schedule[1].time.as_str(), d.brightness_schedule[1].level), ("08:45", 80));
    assert_eq!(d.brightness_schedule[0].level, 20);
    assert_eq!((d.brightness_timezone.as_str(), d.night_start.as_str(), d.night_end.as_str()), ("Asia/Kolkata", "21:15", "05:45"));
    assert_eq!((d.night_mode.as_str(), d.night_dim_enabled, d.night_dim_level), (night::MODE_CLOCK, true, 40));
    assert_eq!(d.wallpaper_labels["D3M002"], "Harbour");
    assert_eq!(d, used);
    assert_eq!(controller(tmp.path()).settings.active_data, used);
}

#[test]
fn a_wrong_schedule_cannot_be_saved() {
    let mut b = Bench::new(Scenario::MultiPort);
    b.open(SCHEDULE);
    b.win.invoke_toggle_pref("schedule".into());
    let saved = b.saved_entries();
    let wrong = |b: &mut Bench, row: usize| {
        b.settle();
        assert_ne!(b.page().get_problem().as_str(), "");
        assert_eq!(b.page().get_entries().iter().position(|e| e.problem), Some(row));
        b.page().invoke_save_schedule();
        b.settle();
        assert_eq!(b.saved_entries(), saved);
        assert!(b.page().get_unsaved(), "what was typed is still there");
    };
    for text in ["25:00", "", "noon", "12:60"] {
        b.page().invoke_edit_time(1, text.into());
        wrong(&mut b, 1);
        assert_eq!(b.page().get_entries().row_data(1).unwrap().minute, -1);
    }
    // The same time twice
    b.page().invoke_edit_time(1, "18:00".into());
    b.settle();
    assert!(b.page().get_problem().contains("18:00"), "{}", b.page().get_problem());
    b.page().invoke_save_schedule();
    assert_eq!(b.saved_entries(), saved);
    // A schedule that is on needs an entry
    b.page().invoke_discard_schedule();
    for _ in 0..saved.len() {
        b.page().invoke_remove_entry(0);
    }
    b.settle();
    assert_ne!(b.page().get_problem().as_str(), "");
    b.page().invoke_discard_schedule();
    // Twelve at most
    for _ in 0..20 {
        b.page().invoke_add_entry();
    }
    b.settle();
    assert_eq!((b.rows().len(), b.page().get_problem().as_str()), (12, ""));
    b.page().invoke_save_schedule();
    assert_eq!(b.saved_entries().len(), 12);
}

#[test]
fn entries_are_dragged_in_the_graph() {
    let mut b = Bench::new(Scenario::MultiPort);
    b.open(SCHEDULE);
    b.win.invoke_toggle_pref("schedule".into());
    b.wait(5.0);
    // Find the ring of 12:00 at 100%: the only place where pressing and moving changes row 2
    let mut at = None;
    'search: for y in (90..240).step_by(6) {
        for x in (620..1000).step_by(8) {
            let (x, y) = (x as f32, y as f32);
            b.press(x, y);
            b.pointer(x + 1.0, y);
            let moved = b.ctrl.borrow().schedule_unsaved();
            b.release(x + 1.0, y);
            if moved || b.page().get_unsaved() {
                b.page().invoke_discard_schedule();
                b.settle();
                b.press(x, y);
                b.pointer(x + 40.0, y);
                b.settle();
                let changed = b.rows()[2].0 != "12:00";
                b.release(x + 40.0, y);
                b.page().invoke_discard_schedule();
                b.settle();
                if changed {
                    at = Some((x, y));
                    break 'search;
                }
            }
        }
    }
    let (x, y) = at.expect("the ring of 12:00");
    b.press(x, y);
    b.pointer(x + 60.0, y + 60.0);
    b.settle();
    let (time, level) = b.rows()[2].clone();
    assert!(time.as_str() > "12:00" && time.as_str() < "17:00", "{time}");
    assert!((20..100).contains(&level), "{level}");
    assert_eq!(x783_core::brightness::parse_time(&time).unwrap() % 15, 0, "steps of 15 minutes");
    assert_eq!(b.reported_level(), 100, "nothing is sent while it is dragged");
    // Past the next entry: the list is sorted once it is let go
    b.pointer(x + 190.0, y + 60.0);
    b.settle();
    let far = b.rows()[2].0.clone();
    assert!(far.as_str() > "18:00", "{far}");
    b.release(x + 190.0, y + 60.0);
    let times: Vec<String> = b.rows().into_iter().map(|r| r.0).collect();
    assert!(times.is_sorted() && times.contains(&far), "{times:?}");
    assert!(b.page().get_unsaved());
}

#[test]
fn the_time_zone_is_saved_with_the_schedule_and_moves_the_plan() {
    let mut b = Bench::new(Scenario::MultiPort);
    b.open(SCHEDULE);
    b.win.invoke_toggle_pref("schedule".into());
    b.page().set_zone_open(true);
    b.settle();
    assert!(b.page().get_zones().row_data(0).unwrap().starts_with("Windows time zone ("));
    b.page().invoke_search_zone("kolk".into());
    assert_eq!(b.page().get_zones().iter().map(|z| z.to_string()).collect::<Vec<_>>(), ["Asia/Kolkata"]);
    b.page().invoke_search_zone("nowhere at all".into());
    assert_eq!(b.page().get_zones().row_count(), 0);
    b.page().invoke_choose_zone("Asia/Kolkata".into());
    b.page().set_zone_open(false);
    b.settle();
    assert_eq!(b.page().get_zone().as_str(), "Asia/Kolkata");
    assert_eq!(b.saved().active_data.brightness_timezone, "");
    b.page().invoke_save_schedule();
    b.wait(60.0); // the hour in the other zone can ask for another brightness at once: let it be confirmed
    assert_eq!(b.saved().active_data.brightness_timezone, "Asia/Kolkata");
    assert_eq!(b.page().get_zones().row_count(), 0, "the list is not kept");
    let now = b.ctrl.borrow().now();
    let there = b.ctrl.borrow().display.brightness.zone.local(now);
    assert_eq!(b.page().get_now_text().as_str(), format!("{:02}:{:02}", there.hour(), there.minute()));
    // What was seen on this PC keeps its clock, whatever zone the plan has
    let seen = AppZone::resolve("");
    let read = b.ctrl.borrow().telemetry.last_state.as_ref().unwrap().timestamp;
    let clock = seen.local(read);
    assert!(b.page().get_report().text.ends_with(&format!("{:02}:{:02}", clock.hour(), clock.minute())), "{}", b.page().get_report().text);
    let other = b.ctrl.borrow().display.brightness.zone.utc_offset_minutes(now) != seen.utc_offset_minutes(now);
    assert_eq!(b.page().get_coming_note().contains("Planned times are in Asia/Kolkata."), other);
    b.page().invoke_choose_zone("Windows time zone (Europe/Berlin)".into());
    b.page().invoke_save_schedule();
    assert_eq!(b.saved().active_data.brightness_timezone, "");
}

#[test]
fn a_clock_only_night_from_before_leaves_the_brightness_alone_until_dimming_is_chosen() {
    let mut b = Bench::new(Scenario::MultiPort);
    // As r5.4.2 saved it: the clock at night, nothing about dimming
    b.ctrl.borrow_mut().set_night_mode(night::MODE_CLOCK);
    b.open(NIGHT);
    let p = b.page();
    assert_eq!((p.get_night_choice(), p.get_clock_choice().as_str(), p.get_dim_on()), (1, "Clock only", false));
    // Choosing what is chosen is no consent
    p.invoke_set_night_choice(1);
    b.settle();
    assert!(!b.saved().active_data.night_dim_enabled);
    b.wait(9.0 * 3600.0);
    assert_eq!(b.reported_level(), 80, "00:30, and the level is the owner's");

    b.page().invoke_toggle_dim();
    b.wait(20.0);
    assert_eq!(b.page().get_clock_choice().as_str(), "Dim clock");
    assert_eq!((b.reported_level(), b.saved().active_data.night_dim_level), (20, 20));
    b.page().invoke_set_dim_level(40);
    b.wait(20.0);
    assert_eq!(b.reported_level(), 40);
    b.wait(6.5 * 3600.0);
    assert_eq!(b.reported_level(), 80, "07:00, restored");

    // Coming from another mode, the button says "Dim clock" and means it
    b.page().invoke_toggle_dim();
    b.page().invoke_set_night_choice(2);
    b.settle();
    assert_eq!(b.page().get_clock_choice().as_str(), "Dim clock");
    b.page().invoke_set_night_choice(1);
    b.settle();
    assert!(b.saved().active_data.night_dim_enabled);
    // The tray menu has the old meaning: it never switches dimming on
    b.page().invoke_toggle_dim();
    b.ctrl.borrow_mut().set_night_mode(night::MODE_OFF);
    b.ctrl.borrow_mut().set_night_mode(night::MODE_CLOCK);
    assert!(!b.saved().active_data.night_dim_enabled);
}

#[test]
fn the_night_window_is_saved_when_it_makes_sense() {
    let mut b = Bench::new(Scenario::MultiPort);
    b.open(NIGHT);
    b.page().invoke_set_night_choice(2);
    b.settle();
    assert_eq!(b.page().get_window_length().as_str(), "8-hour window");
    assert_eq!(titles(b.page().get_tonight()), ["22:30 Pause readings", "Around 22:31 Expected dark", "06:30 Resume readings"]);
    assert!(b.page().get_sample_estimate().ends_with("48 minutes across 48 samples."), "{}", b.page().get_sample_estimate());

    b.page().invoke_set_window("22:30".into(), "2230".into());
    b.settle();
    let p = b.page();
    assert_ne!(p.get_window_problem_text().as_str(), "");
    assert_eq!(p.get_night_end().as_str(), "2230", "what was typed can be corrected");
    assert_eq!(b.saved().active_data.night_end, "06:30");
    p.invoke_set_window("23:15".into(), "7:00".into());
    b.settle();
    let p = b.page();
    assert_eq!((p.get_window_problem(), p.get_window_problem_text().as_str()), (-1, ""));
    assert_eq!((b.saved().active_data.night_start, b.saved().active_data.night_end), ("23:15".into(), "07:00".into()));
    assert_eq!(p.get_window_length().as_str(), "7 h 45 min window");

    b.win.invoke_set_night_policy("sample".into());
    b.win.invoke_set_night_sample_min(30);
    b.settle();
    let (samples, lit) = sampling_estimate(7.75 * 3600.0, 30);
    assert_eq!((samples, lit), (15, 900.0));
    assert!(b.page().get_sample_estimate().ends_with("15 minutes across 15 samples."));
    assert_eq!(titles(b.page().get_tonight())[1], "Around 23:16 Dark between samples");
    b.win.invoke_set_night_policy("continuous".into());
    b.settle();
    assert_eq!(titles(b.page().get_tonight()), ["23:15 Screen off", "Around 23:16 May stay lit", "07:00 Night ends"]);
}

#[test]
fn a_change_by_hand_holds_the_night_until_it_is_resumed_and_the_morning_has_a_summary() {
    let mut b = Bench::new(Scenario::Overnight);
    b.open(NIGHT);
    assert!(!b.page().get_summary_known());
    b.wait(420.0);
    assert!(!b.page().get_night_held());
    assert!(b.page().get_tonight().row_data(0).unwrap().done);
    b.win.invoke_toggle_pref("clock_enabled".into());
    b.wait(60.0);
    let p = b.page();
    assert!(p.get_night_held());
    assert!(p.get_night_held_text().contains("06:30"), "{}", p.get_night_held_text());
    b.ctrl.borrow_mut().resume_night_schedule();
    b.wait(60.0);
    assert!(!b.page().get_night_held());

    b.wait(8.2 * 3600.0);
    b.page().set_last_night(true);
    b.settle();
    let p = b.page();
    assert!(p.get_summary_known(), "{}", p.get_summary_text());
    assert_eq!(p.get_summary_title().as_str(), "Last night");
    assert!(p.get_summary_text().contains("Readings paused as planned"), "{}", p.get_summary_text());
    assert!(p.get_summary_facts().row_count() > 3 && p.get_summary_events().row_count() > 2);
}

#[test]
fn wallpapers_have_names_states_and_pictures_only_while_they_are_shown() {
    let mut b = Bench::new(Scenario::MultiPort);
    b.open(WALLPAPERS);
    let tiles: Vec<_> = b.page().get_built_in().iter().collect();
    assert_eq!(tiles.iter().map(|w| w.name.as_str()).collect::<Vec<_>>(), ["Depths", "Vastness", "Serenity", "Rhythm"]);
    assert_eq!(tiles.iter().filter(|w| w.state == 1).count(), 1);
    assert!(tiles.iter().all(|w| w.has_picture && w.picture.size().width > 0));
    assert_eq!(b.page().get_built_in_count().as_str(), "4 on charger");
    assert_eq!((b.page().get_slot_text().as_str(), b.page().get_custom().row_count()), ("None on the charger", 0));

    // Asked for is not active: that takes the charger's own word
    b.ctrl.borrow_mut().select_wallpaper("C41073");
    b.settle();
    let state = |b: &Bench, id: &str| b.page().get_built_in().iter().find(|w| w.id == id).unwrap().state;
    assert_eq!((state(&b, "C41073"), b.page().get_wallpaper_result().kind), (3, 1));
    b.wait(5.0);
    assert_eq!((state(&b, "C41073"), b.page().get_wallpaper_result().kind), (1, 2));
    assert_eq!(b.page().get_active().name.as_str(), "Rhythm");

    // A name for the picture in the custom slot stays on this PC
    b.ctrl.borrow_mut().stored_wallpapers.push("D3M002".into());
    b.settle();
    assert_eq!(b.page().get_upload_note().as_str(), "Uploading a new image replaces Custom wallpaper on the charger.");
    b.page().invoke_rename("D3M002".into(), "  Harbour  ".into());
    b.settle();
    assert_eq!(b.page().get_custom().row_data(0).unwrap().name.as_str(), "Harbour");
    assert_eq!(b.saved().active_data.wallpaper_labels["D3M002"], "Harbour");
    b.page().invoke_rename("D3M002".into(), "A name that goes on far beyond thirty characters".into());
    assert_eq!(b.saved().active_data.wallpaper_labels["D3M002"].chars().count(), 30);
    b.page().invoke_rename("D3M002".into(), " ".into());
    assert!(!b.saved().active_data.wallpaper_labels.contains_key("D3M002"));
    b.page().invoke_rename("C41073".into(), "Mine".into());
    b.settle();
    assert_eq!(b.page().get_active().name.as_str(), "Rhythm", "built-in names are fixed");

    b.open(DISPLAY);
    assert_eq!(b.page().get_built_in().row_count(), 0, "released with the section");
    b.open(WALLPAPERS);
    assert_eq!(b.page().get_built_in().row_count(), 4);
    b.win.set_active_tab(0);
    b.settle();
    assert_eq!(b.page().get_built_in().row_count(), 0, "released with the page");
}

/// The charger lists two pictures that look the same as *Depths* and *Vastness* under ids of their own.
#[test]
fn a_copy_of_a_built_in_wallpaper_is_shown_as_that_wallpaper() {
    let mut b = Bench::new(Scenario::MultiPort);
    b.open(WALLPAPERS);
    // Chosen before, by another app for instance. The charger reports it under its own id, and nothing rewrites that
    b.ctrl.borrow_mut().select_wallpaper("B16A55");
    b.wait(5.0);
    b.ctrl.borrow_mut().stored_wallpapers.extend(["D3M002", "B16A55", "49B661"].map(String::from));
    b.settle();
    let p = b.page();
    let built_in: Vec<_> = p.get_built_in().iter().map(|w| (w.name.to_string(), w.state)).collect();
    assert_eq!(built_in, [("Depths".into(), 1), ("Vastness".into(), 0), ("Serenity".into(), 0), ("Rhythm".into(), 0)]);
    let custom: Vec<_> = p.get_custom().iter().map(|w| w.name.to_string()).collect();
    assert_eq!((custom, p.get_slot_text().as_str()), (vec!["Custom wallpaper".into()], "1 on charger"));
    assert_eq!(p.get_upload_note().as_str(), "Uploading a new image replaces Custom wallpaper on the charger.");
    let active = p.get_active();
    assert_eq!((active.id.as_str(), active.name.as_str()), ("B16A55", "Depths"));
    assert!(active.has_picture && active.illustration && active.state == 1);
    assert_eq!(active.picture.to_rgba8().unwrap().as_bytes(), picture_of(&mut b, "FCA4BD"));

    // Another setting is sent with the id that the charger reported
    b.ctrl.borrow_mut().set_clock_format(false);
    b.wait(5.0);
    assert_eq!(b.ctrl.borrow().active_wallpaper_id, "B16A55");
    assert!(b.page().get_active_origin().starts_with("Built-in, reported"), "{}", b.page().get_active_origin());
}

/// The preview of the active wallpaper while `id` is in use.
fn picture_of(b: &mut Bench, id: &str) -> Vec<u8> {
    let before = b.ctrl.borrow().active_wallpaper_id.clone();
    b.ctrl.borrow_mut().select_wallpaper(id);
    b.wait(5.0);
    let bytes = b.page().get_active().picture.to_rgba8().unwrap().as_bytes().to_vec();
    b.ctrl.borrow_mut().select_wallpaper(&before);
    b.wait(5.0);
    bytes
}

#[test]
fn an_illustration_is_named_as_one_until_the_original_is_on_this_pc() {
    let mut b = Bench::new(Scenario::MultiPort);
    b.open(WALLPAPERS);
    let marked = |b: &Bench| b.page().get_built_in().iter().map(|w| w.illustration).collect::<Vec<_>>();
    assert_eq!(marked(&b), [true; 4]);
    assert!(b.page().get_all_illustrated(), "one label for the gallery");
    assert!(b.page().get_active().illustration && b.win.get_charger_display().illustration);
    assert!(b.page().get_illustration_note().contains("own drawing"));

    // Portrait, as UGREEN stores them, in the folder that this app and the Python version share
    let dir = b.ctrl.borrow().paths.shared_lock_dir.join("wallpapers").join("030002");
    std::fs::create_dir_all(&dir).unwrap();
    let picture = |id: &str, red: u8| {
        image::RgbImage::from_pixel(170, 560, image::Rgb([red, 20, 30])).save(dir.join(format!("{id}.jpg"))).unwrap();
    };
    picture("1D451E", 200);
    b.open(DISPLAY);
    b.open(WALLPAPERS);
    assert_eq!(marked(&b), [true, true, false, true], "only the one that is there");
    assert!(!b.page().get_all_illustrated(), "each illustration has its own label beside an original");
    assert!(!b.page().get_illustration_note().is_empty());
    let shown = b.page().get_built_in().row_data(2).unwrap().picture.to_rgba8().unwrap();
    assert!(shown.width() > shown.height() && shown.as_slice()[0].r > 180, "the original, turned to the screen");

    for (id, red) in [("FCA4BD", 90), ("31F207", 91), ("C41073", 92)] {
        picture(id, red);
    }
    b.open(DISPLAY);
    b.open(WALLPAPERS);
    assert_eq!(marked(&b), [false; 4]);
    assert!(!b.page().get_all_illustrated());
    assert!(b.page().get_illustration_note().is_empty() && !b.page().get_active().illustration);
    assert!(!b.win.get_charger_display().illustration);
}

#[test]
fn the_keyboard_reaches_every_section_and_its_controls() {
    let mut b = Bench::new(Scenario::MultiPort);
    // Tab until the arrow keys change the section
    let mut found = false;
    for _ in 0..30 {
        b.key(Key::Tab);
        let before = b.page().get_section();
        b.key(Key::DownArrow);
        b.key(Key::RightArrow);
        if b.page().get_section() != before {
            found = true;
            break;
        }
    }
    assert!(found);
    b.open(NIGHT);
    // From there Tab reaches the start of the window; the arrow keys move it by a quarter of an hour
    let mut moved = false;
    for _ in 0..12 {
        b.key(Key::Tab);
        b.key(Key::UpArrow);
        if b.saved().active_data.night_start == "22:45" {
            moved = true;
            break;
        }
    }
    assert!(moved, "{}", b.saved().active_data.night_start);
    b.key(Key::DownArrow);
    assert_eq!(b.saved().active_data.night_start, "22:30");
}

#[test]
fn an_open_page_stays_as_it_is_without_a_change() {
    let mut b = Bench::new(Scenario::MultiPort);
    b.ctrl.borrow_mut().toggle_pref("schedule");
    b.wait(5.0);
    for section in [DISPLAY, SCHEDULE, NIGHT, WALLPAPERS] {
        b.open(section);
        let (rows, coming, tiles) = (b.page().get_entries(), b.page().get_coming(), b.page().get_built_in());
        for _ in 0..3 {
            b.ctrl.borrow_mut().sync_dashboard(&b.win);
        }
        assert!(b.page().get_entries() == rows && b.page().get_coming() == coming && b.page().get_built_in() == tiles);
    }
}

/// A drawing is a picture for this screen only: no file, no upload, and the choice of a built-in wallpaper sends its id.
#[test]
fn illustrations_never_leave_the_app() {
    let mut b = Bench::new(Scenario::MultiPort);
    b.open(WALLPAPERS);
    b.ctrl.borrow_mut().select_wallpaper("1D451E");
    b.wait(5.0);
    let c = b.ctrl.borrow();
    assert_eq!(c.active_wallpaper_id, "1D451E");
    assert!(c.wp_prepared.is_none(), "nothing is prepared for an upload");
    assert_eq!(c.wp_upload_state, x783_app::state::WallpaperUploadState::Empty);
    for dir in [&c.paths.local_dir, &c.paths.shared_lock_dir] {
        assert!(!dir.join("wallpapers").exists(), "no file is written");
    }
}
