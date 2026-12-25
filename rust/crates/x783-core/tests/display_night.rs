//! Dimming at night, its precedence and restoration, the list of coming changes and the settings behind them.
//! Driven with a small charger that can also refuse, lose or ignore a write, so nothing here depends on success.

use jiff::civil::Date;
use serde_json::json;
use tempfile::TempDir;
use x783_core::app_core::{Control, ChangeStage, DisplayCoordinator, DisplayEffect, DisplayEventKind, DisplayTickContext};
use x783_core::brightness::{Entry, SOURCE_MANUAL, SOURCE_NIGHT, SOURCE_RESTORE, SOURCE_SCHEDULE};
use x783_core::config::{self, Settings};
use x783_core::night;
use x783_core::timezone::AppZone;
use x783_core::transport::{ConnState, DisplayWriteRequest};
use x783_protocol::{SOF_QUERY, StateSnapshot, build_frame, parse_frame, parse_state_frame};

const ADDR: &str = "C0:FF:EE:12:34:56";

#[derive(Clone, Copy, PartialEq, Debug)]
enum Answer {
    Confirms,
    Refuses,
    /// Carries it out, but the answer is lost.
    Unknown,
    /// The write is lost and nothing ever comes back.
    Silent,
}

struct Rig {
    disp: DisplayCoordinator,
    settings: Settings,
    zone: AppZone,
    now: f64,
    brightness: u8,
    timer: u8,
    clock: bool,
    online: bool,
    answer: Answer,
    /// Every brightness that was sent, with the time.
    sent: Vec<(f64, u8)>,
    /// The settings on the disk, as of the last `SaveSettings`.
    disk: Settings,
    events: Vec<DisplayEventKind>,
}

fn day(s: &str) -> Date {
    s.parse().unwrap()
}

impl Rig {
    fn new(edit: impl FnOnce(&mut Settings)) -> Self {
        Self::at("Asia/Tokyo", "2026-12-20", 20 * 60, edit)
    }

    fn at(zone: &str, date: &str, minute: u16, edit: impl FnOnce(&mut Settings)) -> Self {
        let mut settings = Settings::default();
        let prof = settings.new_profile(ADDR, "Desk", None);
        settings.add_profile(prof, true);
        let d = &mut settings.active_data;
        d.brightness_timezone = zone.into();
        d.night_mode = night::MODE_CLOCK.into();
        d.night_dim_enabled = true;
        d.brightness_schedule_enabled = false;
        edit(&mut settings);
        let zone = AppZone::resolve(zone);
        let now = zone.instant(day(date), minute);
        Self {
            disp: DisplayCoordinator::new(&settings, now),
            disk: settings.clone(),
            settings,
            zone,
            now,
            brightness: 80,
            timer: 5,
            clock: true,
            online: false,
            answer: Answer::Confirms,
            sent: Vec::new(),
            events: Vec::new(),
        }
        .connected()
    }

    fn connected(mut self) -> Self {
        self.connect(true);
        self
    }

    fn ctx(&self) -> DisplayTickContext {
        DisplayTickContext {
            now: self.now,
            conn_state: if self.online { ConnState::Connected } else { ConnState::Reconnecting },
            is_cloud: true,
            ..Default::default()
        }
    }

    fn state(&self) -> StateSnapshot {
        let mut data = vec![0u8; 86];
        data[1] = 0x3A;
        data[2] = self.brightness;
        data[3] = self.timer;
        data[40] = u8::from(self.clock);
        data[43..49].copy_from_slice(b"FCA4BD");
        data[49] = 1;
        data[50..56].copy_from_slice(b"FCA4BD");
        parse_state_frame(&parse_frame(&build_frame(SOF_QUERY, 0x01, &data).unwrap()).unwrap(), self.now).unwrap()
    }

    fn connect(&mut self, on: bool) {
        self.online = on;
        let st = self.state();
        let eff = self.disp.on_connection(&self.ctx(), Some(&st));
        self.run(eff);
        if on {
            self.read();
        }
    }

    fn read(&mut self) {
        let st = self.state();
        let eff = self.disp.on_state(&st, &mut self.settings, self.now);
        self.run(eff);
    }

    fn run(&mut self, effects: Vec<DisplayEffect>) {
        let mut next = Vec::new();
        for e in effects {
            match e {
                DisplayEffect::SaveSettings => self.disk = self.settings.clone(),
                DisplayEffect::WriteBrightness(level) => {
                    self.sent.push((self.now, level));
                    if matches!(self.answer, Answer::Confirms | Answer::Unknown) {
                        self.brightness = level;
                    }
                    if self.answer == Answer::Confirms {
                        self.read(); // the engines confirm with a reading
                    }
                    let (status, detail) = match self.answer {
                        Answer::Confirms => ("confirmed", "ok"),
                        Answer::Refuses => ("failed", "charger rejected the command (status 0x01)"),
                        Answer::Unknown => ("unknown", "acknowledged; read-back unavailable"),
                        Answer::Silent => continue,
                    };
                    let (ctx, st) = (self.ctx(), self.state());
                    next.extend(self.disp.on_brightness_result(level, status, detail, &ctx, &mut self.settings, Some(&st)));
                }
                DisplayEffect::WriteDisplay(req) => {
                    let kind = match req {
                        DisplayWriteRequest::Timer(m) => {
                            self.timer = m;
                            "timer"
                        }
                        DisplayWriteRequest::Clock(on) => {
                            self.clock = on;
                            "clock"
                        }
                        _ => continue,
                    };
                    self.read();
                    let (ctx, st) = (self.ctx(), self.state());
                    next.extend(self.disp.on_display_result(kind, "confirmed", "ok", &ctx, &mut self.settings, Some(&st)));
                }
                _ => {}
            }
        }
        self.events.extend(self.disp.take_events().into_iter().map(|e| e.kind));
        if !next.is_empty() {
            self.run(next);
        }
    }

    fn tick(&mut self) {
        let (ctx, st) = (self.ctx(), self.state());
        let eff = self.disp.tick(&ctx, &mut self.settings, Some(&st));
        self.run(eff);
    }

    /// A reading every 30 s and a tick every 5 s.
    fn wait(&mut self, seconds: f64) {
        let to = self.now + seconds;
        while self.now < to {
            self.now += 5.0;
            if self.online && self.now % 30.0 == 0.0 {
                self.read();
            }
            self.tick();
        }
    }

    fn until(&mut self, date: &str, minute: u16) {
        let t = self.zone.instant(day(date), minute);
        assert!(t > self.now, "{date} {minute} is over");
        // Nothing happens between the edges except the same readings again
        if t - self.now > 1200.0 {
            self.now = ((t - 600.0) / 30.0).floor() * 30.0;
            if self.online {
                self.read();
            }
        }
        self.wait(t - self.now);
    }

    fn manual(&mut self, level: u8) {
        let (ctx, st) = (self.ctx(), self.state());
        let eff = self.disp.request_brightness(level, &ctx, &mut self.settings, Some(&st));
        self.run(eff);
    }

    /// The app is closed and started again from its file.
    fn restart(&mut self) {
        let tmp = TempDir::new().unwrap();
        config::save(&self.disk, tmp.path()).unwrap();
        self.settings = config::load(tmp.path());
        self.disk = self.settings.clone();
        self.disp = DisplayCoordinator::new(&self.settings, self.now);
        self.connect(true);
    }

    fn levels(&self) -> Vec<u8> {
        self.sent.iter().map(|s| s.1).collect()
    }

    fn source(&mut self) -> String {
        self.disp.brightness.target(self.now).map(|t| t.source).unwrap_or_default()
    }
}

const N20: u16 = 22 * 60 + 30;
const N06: u16 = 6 * 60 + 30;

#[test]
fn clock_only_from_before_never_dims() {
    let mut r = Rig::new(|s| s.active_data.night_dim_enabled = false);
    r.until("2026-12-21", N06 + 30);
    assert!(r.sent.is_empty(), "{:?}", r.sent);
    assert!(r.settings.active_data.night_brightness_backup.is_none());
    // Nor does Screen off, even with the switch on
    let mut r = Rig::new(|s| s.active_data.night_mode = night::MODE_DARK.into());
    r.until("2026-12-20", 23 * 60);
    assert!(r.sent.is_empty());
    assert_eq!((r.timer, r.clock), (1, false));
}

#[test]
fn the_night_dims_and_the_morning_restores_without_a_schedule() {
    let mut r = Rig::new(|_| {});
    r.until("2026-12-20", N20 - 1);
    assert!(r.sent.is_empty());
    r.wait(120.0);
    assert_eq!((r.levels(), r.brightness), (vec![20], 20));
    assert!(r.sent[0].0 >= r.zone.instant(day("2026-12-20"), N20));
    assert!(r.events.contains(&DisplayEventKind::NightInPlace));
    // Saved for the charger it belongs to, before anything could go wrong
    let saved = r.disk.active_data.night_brightness_backup.clone().unwrap();
    assert_eq!((saved["level"].as_u64(), saved["address"].as_str()), (Some(80), Some(ADDR)));
    r.until("2026-12-21", N06 - 1);
    assert_eq!(r.levels(), [20], "one write for the whole night");
    r.wait(120.0);
    assert_eq!((r.levels(), r.brightness), (vec![20, 80], 80));
    assert!(r.disk.active_data.night_brightness_backup.is_none(), "forgotten after the reading shows it");
    assert!(r.events.contains(&DisplayEventKind::Restored));
    // And again the next night
    r.until("2026-12-21", N20 + 2);
    r.until("2026-12-22", N06 + 2);
    assert_eq!(r.levels(), [20, 80, 20, 80]);
}

#[test]
fn the_backup_is_on_the_disk_before_the_first_write() {
    let mut r = Rig::new(|_| {});
    r.now = r.zone.instant(day("2026-12-20"), N20);
    r.read();
    let (ctx, st) = (r.ctx(), r.state());
    let eff = r.disp.tick(&ctx, &mut r.settings, Some(&st));
    let save = eff.iter().position(|e| *e == DisplayEffect::SaveSettings).unwrap();
    let write = eff.iter().position(|e| matches!(e, DisplayEffect::WriteBrightness(20))).unwrap();
    assert!(save < write);
}

#[test]
fn the_schedule_yields_to_the_night_and_takes_over_in_the_morning() {
    let mut r = Rig::new(|s| {
        s.active_data.brightness_schedule_enabled = true;
        s.active_data.night_dim_level = 40;
        s.active_data.brightness_schedule = x783_core::brightness::entries_to_settings(&[
            Entry { minute: 2 * 60, level: 100 }, // inside the night: not sent
            Entry { minute: N06, level: 60 },
            Entry { minute: 18 * 60, level: 80 },
        ]);
    });
    r.until("2026-12-20", N20 + 2);
    r.until("2026-12-21", 2 * 60 + 5);
    assert_eq!(r.levels(), [40]);
    r.until("2026-12-21", N06 + 2);
    assert_eq!(r.levels(), [40, 60], "the level of the schedule, not the 80% from before the night");
    assert!(r.settings.active_data.night_brightness_backup.is_none());
    assert_eq!(r.source(), SOURCE_SCHEDULE);
}

#[test]
fn a_change_by_hand_holds_the_dimming_until_the_night_ends() {
    // With a schedule: until the end of the night
    let mut r = Rig::new(|s| s.active_data.brightness_schedule_enabled = true);
    r.until("2026-12-20", N20 + 2);
    r.manual(60);
    r.wait(60.0);
    assert_eq!(r.brightness, 60);
    assert!(r.disp.night_can_resume(r.now));
    let end = r.zone.instant(day("2026-12-21"), N06);
    assert_eq!(r.disp.brightness.override_state.as_ref().unwrap().until, Some(end));
    r.until("2026-12-21", N06 - 1);
    assert_eq!(r.brightness, 60, "nothing dims it again");
    r.wait(120.0);
    assert_eq!(r.brightness, 20, "06:30 in the suggested schedule");

    // Without one it is the owner's level from then on
    let mut r = Rig::new(|_| {});
    r.until("2026-12-20", N20 + 2);
    r.manual(60);
    r.until("2026-12-21", N06 + 5);
    assert_eq!((r.levels(), r.brightness), (vec![20, 60], 60));
    assert!(r.settings.active_data.night_brightness_backup.is_none());
}

#[test]
fn resuming_dims_again_and_the_morning_returns_to_the_level_before_the_night() {
    let mut r = Rig::new(|_| {});
    r.until("2026-12-20", N20 + 2);
    r.manual(60);
    r.wait(60.0);
    r.disp.resume_night(r.now);
    assert!(!r.disp.night_can_resume(r.now));
    r.wait(30.0);
    assert_eq!(r.brightness, 20);
    assert!(r.events.contains(&DisplayEventKind::Resumed));
    r.until("2026-12-21", N06 + 2);
    assert_eq!(r.levels(), [20, 60, 20, 80]);
}

#[test]
fn a_change_from_before_the_night_is_only_interrupted() {
    let mut r = Rig::new(|s| {
        s.active_data.brightness_schedule_enabled = true;
        s.active_data.brightness_schedule =
            x783_core::brightness::entries_to_settings(&[Entry { minute: 9 * 60, level: 100 }]);
    });
    r.manual(60);
    r.wait(60.0);
    let until = r.zone.instant(day("2026-12-21"), 9 * 60);
    assert_eq!(r.disp.brightness.override_state.as_ref().unwrap().until, Some(until));
    r.until("2026-12-20", N20 + 2);
    assert_eq!((r.brightness, r.source().as_str()), (20, SOURCE_NIGHT));
    assert!(!r.disp.night_can_resume(r.now), "it does not hold the night");
    r.until("2026-12-21", N06 + 2);
    assert_eq!((r.brightness, r.source().as_str()), (60, SOURCE_MANUAL));
    r.until("2026-12-21", 9 * 60 + 2);
    assert_eq!(r.brightness, 100);
}

#[test]
fn a_change_made_elsewhere_during_the_night_is_respected() {
    let mut r = Rig::new(|_| {});
    r.until("2026-12-20", N20 + 5);
    r.brightness = 100;
    r.wait(120.0);
    assert_eq!((r.levels(), r.brightness), (vec![20], 100));
    assert!(r.events.contains(&DisplayEventKind::Override));
    r.until("2026-12-21", N06 + 5);
    assert_eq!(r.brightness, 100);
}

#[test]
fn a_refused_or_lost_change_is_never_restored() {
    for answer in [Answer::Refuses, Answer::Silent] {
        let mut r = Rig::new(|_| {});
        r.until("2026-12-20", N20 + 2);
        r.answer = answer;
        r.manual(60);
        r.wait(150.0);
        r.answer = Answer::Confirms;
        let stage = r.disp.change_of(Control::Brightness, r.now).unwrap().stage;
        assert!(matches!(stage, ChangeStage::Refused | ChangeStage::Failed | ChangeStage::TimedOut), "{answer:?} {stage:?}");
        assert!(r.disp.brightness.override_state.is_none());
        assert_eq!(r.source(), SOURCE_NIGHT);
        r.until("2026-12-21", N06 + 2);
        assert_eq!(r.levels(), [20, 60, 80], "{answer:?}");
    }
}

#[test]
fn dimming_that_the_charger_refuses_is_tried_three_times() {
    let mut r = Rig::new(|_| {});
    r.answer = Answer::Refuses;
    r.until("2026-12-20", N20 - 1);
    r.wait(3.0 * 3600.0);
    assert_eq!(r.levels(), [20, 20, 20]);
    assert!(r.sent[1].0 - r.sent[0].0 >= 60.0 && r.sent[2].0 - r.sent[1].0 >= 300.0);
    assert!(r.events.contains(&DisplayEventKind::Problem));
    assert!(!r.events.contains(&DisplayEventKind::NightInPlace));
    // Nothing was changed, so there is nothing to send in the morning
    r.answer = Answer::Confirms;
    r.until("2026-12-21", N06 + 2);
    assert_eq!(r.levels().len(), 3);
    assert!(r.settings.active_data.night_brightness_backup.is_none());
}

#[test]
fn restoration_that_fails_is_tried_again_and_stays_saved() {
    let mut r = Rig::new(|_| {});
    r.until("2026-12-20", N20 + 2);
    r.until("2026-12-21", N06 - 1);
    r.answer = Answer::Refuses;
    r.wait(1200.0);
    assert_eq!(r.levels(), [20, 80, 80, 80]);
    assert!(r.disk.active_data.night_brightness_backup.is_some());
    assert!(r.disp.night_values_note(r.now).contains("brightness 80%"), "{}", r.disp.night_values_note(r.now));
    // A new connection is a new chance
    r.answer = Answer::Confirms;
    r.connect(false);
    r.wait(30.0);
    r.connect(true);
    r.wait(60.0);
    assert_eq!(r.brightness, 80);
    assert!(r.disk.active_data.night_brightness_backup.is_none());
}

#[test]
fn an_unclear_result_is_settled_by_the_next_reading() {
    let mut r = Rig::new(|_| {});
    r.answer = Answer::Unknown;
    r.until("2026-12-20", N20 + 5);
    assert_eq!((r.levels(), r.brightness), (vec![20], 20), "not sent twice");
    r.until("2026-12-21", N06 + 5);
    assert_eq!((r.levels(), r.brightness), (vec![20, 80], 80));
    assert!(r.settings.active_data.night_brightness_backup.is_none());
}

#[test]
fn restart_during_the_night_and_after_it() {
    let mut r = Rig::new(|_| {});
    r.until("2026-12-20", N20 + 2);
    r.restart();
    r.wait(60.0);
    assert_eq!(r.levels(), [20], "already dimmed");
    // Closed over the end of the night, started at noon
    r.now = r.zone.instant(day("2026-12-21"), 12 * 60);
    r.restart();
    assert_eq!(r.source(), SOURCE_RESTORE);
    r.wait(60.0);
    assert_eq!((r.levels(), r.brightness), (vec![20, 80], 80));

    // Closed for the whole next night: nothing is made up for afterwards
    r.now = r.zone.instant(day("2026-12-22"), 12 * 60);
    r.restart();
    r.wait(60.0);
    assert_eq!(r.levels().len(), 2);

    // Closed over the end, and the level was changed elsewhere in the meantime: that is the newer wish
    r.until("2026-12-22", N20 + 2);
    r.now = r.zone.instant(day("2026-12-23"), 12 * 60);
    r.brightness = 60;
    r.restart();
    r.wait(60.0);
    assert_eq!((r.levels().len(), r.brightness), (3, 60));
    assert!(r.settings.active_data.night_brightness_backup.is_none());
}

#[test]
fn a_backup_that_was_never_restored_survives_the_next_night() {
    let mut r = Rig::new(|_| {});
    r.until("2026-12-20", N20 + 2);
    r.now = r.zone.instant(day("2026-12-21"), N20 + 30); // closed all day
    r.restart();
    r.wait(60.0);
    assert_eq!(r.brightness, 20);
    r.until("2026-12-22", N06 + 2);
    assert_eq!(r.brightness, 80, "not the 20% it had on the second evening");
}

#[test]
fn lost_connection_and_sleep_over_the_edges() {
    // Offline when the night begins: dimmed after reconnecting
    let mut r = Rig::new(|_| {});
    r.connect(false);
    r.until("2026-12-20", N20 + 20);
    assert!(r.sent.is_empty());
    r.connect(true);
    r.wait(30.0);
    assert_eq!(r.levels(), [20]);
    // Offline when it ends: restored after reconnecting
    r.connect(false);
    r.until("2026-12-21", 7 * 60);
    assert_eq!(r.levels(), [20]);
    r.connect(true);
    r.wait(30.0);
    assert_eq!(r.levels(), [20, 80]);
    // Offline for a whole night: nothing is sent for it later
    r.connect(false);
    r.until("2026-12-22", 7 * 60);
    r.connect(true);
    r.wait(60.0);
    assert_eq!(r.levels(), [20, 80]);
    // Windows sleeps over the end of the next night
    r.until("2026-12-22", N20 + 2);
    r.now = r.zone.instant(day("2026-12-23"), 9 * 60);
    r.disp.resync(r.now);
    r.tick();
    assert_eq!(r.levels().len(), 3, "not before a new reading");
    r.read();
    r.wait(30.0);
    assert_eq!((r.levels().len(), r.brightness), (4, 80));
}

#[test]
fn settings_changed_during_the_night_apply_at_once() {
    let mut r = Rig::new(|_| {});
    r.until("2026-12-20", N20 + 2);
    let eff = r.disp.set_night_dim(true, 40, &mut r.settings, r.now);
    r.run(eff);
    r.wait(30.0);
    assert_eq!(r.brightness, 40);
    let eff = r.disp.set_night_dim(false, 40, &mut r.settings, r.now);
    r.run(eff);
    r.wait(60.0);
    assert_eq!(r.brightness, 80);
    let eff = r.disp.set_night_dim(true, 20, &mut r.settings, r.now);
    r.run(eff);
    r.wait(30.0);
    assert_eq!(r.brightness, 20);
    // No night display any more
    let (_, eff) = r.disp.set_night_mode(night::MODE_OFF, &mut r.settings, r.now);
    r.run(eff);
    r.wait(60.0);
    assert_eq!((r.brightness, r.settings.active_data.night_dim_enabled), (80, true));
    let (_, eff) = r.disp.set_night_mode(night::MODE_CLOCK, &mut r.settings, r.now);
    r.run(eff);
    r.wait(30.0);
    assert_eq!(r.brightness, 20);
    // The window is moved so that the night is over
    let eff = r.disp.set_night_window(20 * 60, 21 * 60, &mut r.settings, r.now);
    r.run(eff);
    r.wait(60.0);
    assert_eq!(r.brightness, 80);
    assert_eq!(r.disk.active_data.night_start, "20:00");
}

#[test]
fn a_schedule_switched_on_during_the_night_takes_over_in_the_morning() {
    let mut r = Rig::new(|_| {});
    r.until("2026-12-20", N20 + 2);
    r.settings.active_data.brightness_schedule_enabled = true;
    let eff = r.disp.set_schedule(
        &[Entry { minute: 6 * 60, level: 40 }, Entry { minute: 9 * 60, level: 100 }],
        "Asia/Tokyo",
        &mut r.settings,
        r.now,
    );
    r.run(eff);
    r.wait(60.0);
    assert_eq!(r.brightness, 20);
    r.until("2026-12-21", N06 + 2);
    assert_eq!(r.brightness, 40);
}

#[test]
fn summer_time_moves_the_edges_with_the_local_clock() {
    // 28 March 2027: 02:00 becomes 03:00. The night 22:30 to 06:30 is one hour shorter
    let mut r = Rig::at("Europe/Berlin", "2027-03-27", 20 * 60, |_| {});
    r.until("2027-03-27", N20 + 2);
    r.until("2027-03-28", N06 + 2);
    assert_eq!(r.levels(), [20, 80]);
    assert_eq!(((r.sent[1].0 - r.sent[0].0) / 3600.0).round(), 7.0);
    // 31 October 2027: 03:00 becomes 02:00, one hour longer
    let mut r = Rig::at("Europe/Berlin", "2027-10-30", 20 * 60, |_| {});
    r.until("2027-10-30", N20 + 2);
    r.until("2027-10-31", N06 + 2);
    assert_eq!(((r.sent[1].0 - r.sent[0].0) / 3600.0).round(), 9.0);

    // An entry at 02:30 on the day without 02:30 applies an hour later; on the day with two, at the first
    let entries = |s: &mut Settings| {
        s.active_data.night_mode = night::MODE_OFF.into();
        s.active_data.brightness_schedule_enabled = true;
        s.active_data.brightness_schedule = x783_core::brightness::entries_to_settings(&[
            Entry { minute: 150, level: 40 },
            Entry { minute: 12 * 60, level: 80 },
        ]);
    };
    let r = Rig::at("Europe/Berlin", "2027-03-27", 20 * 60, entries);
    let at = r.disp.upcoming(r.now)[0].at;
    assert_eq!(r.zone.local(at).to_string(), "2027-03-28T03:30:00");
    let r = Rig::at("Europe/Berlin", "2027-10-30", 20 * 60, entries);
    let at = r.disp.upcoming(r.now)[0].at;
    assert_eq!((at - r.now) / 3600.0, 6.5, "summer time still, so the first 02:30");
}

#[test]
fn another_time_zone_moves_schedule_and_night_together() {
    let mut r = Rig::new(|_| {});
    r.until("2026-12-20", N20 + 2);
    assert_eq!(r.brightness, 20);
    // 22:32 in Tokyo is 14:32 in Berlin: no night there
    assert!(r.disp.set_zone(AppZone::resolve("Europe/Berlin")));
    assert!(!r.disp.set_zone(AppZone::resolve("Europe/Berlin")));
    r.wait(60.0);
    assert_eq!(r.brightness, 80);
    assert_eq!(r.disp.night.zone.name, r.disp.brightness.zone.name);
    assert!(!r.disp.follow_system_zone(), "a zone chosen by the owner does not follow Windows");
}

#[test]
fn coming_changes_list_schedule_and_night_together() {
    let mut r = Rig::new(|s| s.active_data.brightness_schedule_enabled = true);
    r.now = r.zone.instant(day("2026-12-20"), 15 * 60 + 30);
    r.brightness = 100;
    r.read();
    let list = |r: &Rig| -> Vec<(String, Option<u8>, Option<bool>)> {
        r.disp
            .upcoming(r.now)
            .into_iter()
            .map(|u| (r.zone.format_relative_time(u.at, r.now), u.brightness.and_then(|b| b.level), u.night))
            .collect()
    };
    let t = |s: &str| s.to_string();
    assert_eq!(
        list(&r),
        [
            (t("18:00"), Some(40), None),
            (t("22:30"), Some(20), Some(true)),
            (t("06:30 tomorrow"), Some(20), Some(false)), // the same level, now from the schedule
            (t("09:00 tomorrow"), Some(60), None),
            (t("12:00 tomorrow"), Some(100), None),
        ]
    );
    // A change by hand ends with the next entry
    r.manual(60);
    r.wait(30.0);
    assert_eq!(list(&r)[0], (t("18:00"), Some(40), None));
    // ... unless it is kept
    assert!(r.disp.brightness.keep_override());
    assert_eq!(list(&r), [(t("22:30"), Some(20), Some(true)), (t("06:30 tomorrow"), Some(60), Some(false))]);
    r.disp.resume_brightness(r.now);
    r.wait(30.0);
    assert_eq!(r.brightness, 100);

    // Schedule off: only the night, and the level that is there now comes back
    r.settings.active_data.brightness_schedule_enabled = false;
    r.disp.configure(&r.settings.clone(), r.now);
    r.brightness = 60;
    r.read();
    assert_eq!(list(&r), [(t("22:30"), Some(20), Some(true)), (t("06:30 tomorrow"), Some(60), Some(false))]);
    // Nothing at all
    let (_, _) = r.disp.set_night_mode(night::MODE_OFF, &mut r.settings, r.now);
    assert!(list(&r).is_empty());
    // An empty schedule that is switched on does nothing either
    r.settings.active_data.brightness_schedule_enabled = true;
    r.settings.active_data.brightness_schedule.clear();
    r.disp.configure(&r.settings.clone(), r.now);
    assert!(list(&r).is_empty() && r.disp.brightness.target(r.now).is_none());
}

#[test]
fn each_control_keeps_its_own_result() {
    let mut r = Rig::new(|_| {});
    r.answer = Answer::Refuses;
    r.manual(40);
    let (ctx, st) = (r.ctx(), r.state());
    let (_, eff) = r.disp.request_appearance(None, None, Some(30), "ui", &ctx, &mut r.settings, Some(&st));
    r.run(eff);
    r.read();
    let stage = |r: &Rig, c| r.disp.change_of(c, r.now).map(|c| c.stage);
    assert_eq!(stage(&r, Control::Brightness), Some(ChangeStage::Refused));
    assert_eq!(stage(&r, Control::Timeout), Some(ChangeStage::Confirmed));
    assert_eq!(stage(&r, Control::Clock), None);
    assert_eq!(r.disp.last_change(r.now).unwrap().control, Control::Timeout);
    // Offline: every control says so for itself, and nothing is kept
    r.connect(false);
    let ctx = r.ctx();
    let wallpaper = Some((false, 0, "1D451E".to_string()));
    let (_, eff) = r.disp.request_appearance(None, wallpaper, None, "ui", &ctx, &mut r.settings, Some(&st));
    assert!(eff.is_empty());
    assert_eq!(stage(&r, Control::Wallpaper), Some(ChangeStage::NotSent));
    let sent = r.sent.len();
    r.manual(60);
    assert_eq!((stage(&r, Control::Brightness), r.sent.len()), (Some(ChangeStage::NotSent), sent));
}

#[test]
fn settings_without_the_new_fields_do_not_dim_and_are_written_as_before() {
    let tmp = TempDir::new().unwrap();
    let mut s = Settings::default();
    let prof = s.new_profile(ADDR, "Desk", None);
    s.add_profile(prof, true);
    s.active_data.night_mode = night::MODE_CLOCK.into();
    config::save(&s, tmp.path()).unwrap();
    let path = config::settings_path(tmp.path());
    let before = std::fs::read_to_string(&path).unwrap();
    assert!(!before.contains("night_dim") && !before.contains("night_brightness_backup"));
    let loaded = config::load(tmp.path());
    assert!(!loaded.active_data.night_dim_enabled);
    assert_eq!(loaded.active_data.night_dim_level, 20);
    config::save(&loaded, tmp.path()).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), before);

    // Used once: kept, in the profile as well
    let mut s = loaded;
    s.active_data.night_dim_enabled = true;
    s.active_data.night_dim_level = 40;
    s.active_data.night_brightness_backup = Some(json!({ "level": 80, "dimmed": 40, "address": ADDR }));
    config::save(&s, tmp.path()).unwrap();
    let again = config::load(tmp.path());
    assert_eq!(again.active_data, s.active_data);
    assert_eq!(again.active().unwrap().data, s.active_data);

    // A version that does not know the fields drops them: dimming is off, everything else is as it was
    let mut raw: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    for map in [&mut raw] {
        for key in ["night_dim_enabled", "night_dim_level", "night_brightness_backup"] {
            map.as_object_mut().unwrap().remove(key);
            map["profiles"][0].as_object_mut().unwrap().remove(key);
        }
    }
    std::fs::write(&path, raw.to_string()).unwrap();
    let back = config::load(tmp.path());
    assert!(!back.active_data.night_dim_enabled && back.active_data.night_mode == night::MODE_CLOCK);
}

#[test]
fn damaged_values_never_switch_dimming_on() {
    let tmp = TempDir::new().unwrap();
    let path = config::settings_path(tmp.path());
    for (on, level, backup, want) in [
        (json!("true"), json!(40), json!(null), (false, 40, false)),
        (json!(1), json!(50), json!({ "level": 50, "dimmed": 20 }), (false, 20, false)),
        (json!(true), json!("40"), json!({ "level": 80 }), (true, 20, false)),
        (json!(true), json!(300), json!({ "level": 80, "dimmed": 20 }), (true, 20, true)),
        (json!(null), json!(-1), json!([80, 20]), (false, 20, false)),
    ] {
        let mut data = json!({ "address": ADDR, "night_mode": "clock", "night_dim_enabled": on,
            "night_dim_level": level, "night_brightness_backup": backup });
        let mut prof = data.clone();
        prof["id"] = json!("a1b2c3");
        data["config_version"] = json!(2);
        data["active_profile"] = json!("a1b2c3");
        data["profiles"] = json!([prof]);
        std::fs::write(&path, data.to_string()).unwrap();
        let d = config::load(tmp.path()).active_data;
        assert_eq!((d.night_dim_enabled, d.night_dim_level, d.night_brightness_backup.is_some()), want, "{data}");
    }
    // The backup of another charger is not sent to this one
    let mut r = Rig::new(|s| {
        s.active_data.night_brightness_backup = Some(json!({ "level": 100, "dimmed": 20, "address": "C0:FF:EE:65:43:21" }));
    });
    r.brightness = 20;
    r.restart();
    r.wait(60.0);
    assert!(r.sent.is_empty());
}
