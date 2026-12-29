//! What the Display & Night workspace shows, and the editing of its settings.
//!
//! Nothing here decides anything: levels, windows and pauses come from `DisplayCoordinator`, the last night
//! from `NightRecorder`. The page is filled only while it is open, and its pictures are released afterwards.

use std::cell::RefCell;
use std::rc::Rc;

use super::*;
use crate::{DisplayNight, EntryData, NamedData, OutcomeData, PlannedData, SpanData, StepData, WallpaperData};
use x783_core::app_core::Upcoming;
use x783_core::brightness::{
    Entry, MAX_ENTRIES, SOURCE_EXTERNAL, SOURCE_NIGHT, SOURCE_RESTORE, SOURCE_SCHEDULE, parse_entries_raw,
};
use x783_core::night_summary;
use x783_core::timezone::AppZone;
use x783_core::schedule_edit::{EditError, check_entries, check_window, check_zone, find_zones, suggested_entry};
use x783_protocol::BRIGHTNESS_APP_LEVELS;

const DISPLAY: i32 = 0;
const SCHEDULE: i32 = 1;
const NIGHT: i32 = 2;
const WALLPAPERS: i32 = 3;

const INTERVALS: [u16; 5] = [5, 10, 15, 30, 60];
/// A query lights a dark screen for about this long.
const LIT_PER_SAMPLE_S: f64 = 60.0;
const WINDOWS_ZONE: &str = "Windows time zone";
const DAY: f32 = 1440.0;

/// A schedule that is being edited. The saved one stays in control until it replaces it.
#[derive(Debug, Clone, PartialEq)]
struct Draft {
    /// As typed, so that a wrong time can be corrected.
    rows: Vec<(String, u8)>,
    zone: String,
}

/// Start and end that were typed but cannot be used.
struct WrongWindow {
    start: String,
    end: String,
    error: EditError,
}

#[derive(Default)]
pub(super) struct DisplayPage {
    open: bool,
    draft: Option<Draft>,
    wrong_window: Option<WrongWindow>,
    zone_search: String,
    /// Pictures of the gallery in the size they are shown.
    tiles: HashMap<(String, u32), (slint::Image, bool)>,
    /// Widths of a tile and of the active wallpaper in pixels.
    tile_px: (u32, u32),
}

fn hm(minute: u16) -> String {
    format!("{:02}:{:02}", minute / 60, minute % 60)
}

fn named(rows: Vec<(String, String)>) -> Vec<NamedData> {
    rows.into_iter().map(|(name, value)| NamedData { name: name.into(), value: value.into() }).collect()
}

fn planned(when: String, title: impl Into<SharedString>, detail: impl Into<SharedString>, night: bool) -> PlannedData {
    PlannedData { when: when.into(), title: title.into(), detail: detail.into(), night, done: false }
}

/// The levels of a day as steps. `entries` are sorted and have different times.
fn steps_of(entries: &[Entry]) -> Vec<StepData> {
    let Some(last) = entries.last() else { return Vec::new() };
    let mut out = Vec::with_capacity(entries.len() + 1);
    let mut step = |from: u16, to: u16, level: u8, before: i32| {
        if to > from {
            out.push(StepData { from: f32::from(from) / DAY, to: f32::from(to) / DAY, level: level.into(), before });
        }
    };
    step(0, entries[0].minute, last.level, -1);
    for (i, e) in entries.iter().enumerate() {
        // At midnight the step before is at the other edge of the picture
        let before = if e.minute == 0 { -1 } else { entries[(i + entries.len() - 1) % entries.len()].level.into() };
        step(e.minute, entries.get(i + 1).map_or(1440, |n| n.minute), e.level, before);
    }
    out
}

/// A window of the day, in two parts if it crosses midnight.
fn spans_of(start: u16, end: u16) -> Vec<SpanData> {
    let span = |a: u16, b: u16| SpanData { from: f32::from(a) / DAY, to: f32::from(b) / DAY };
    match start.cmp(&end) {
        std::cmp::Ordering::Less => vec![span(start, end)],
        std::cmp::Ordering::Equal => Vec::new(),
        std::cmp::Ordering::Greater => [span(0, end), span(start, 1440)].into_iter().filter(|s| s.to > s.from).collect(),
    }
}

const ILLUSTRATION_NOTE: &str = "An illustration is this app's own drawing. UGREEN's picture is not on this PC; the charger shows the original.";

/// `8-hour window`, `7 h 45 min window`
fn window_words(seconds: f64) -> String {
    let min = (seconds / 60.0).round() as u64;
    if min.is_multiple_of(60) { format!("{}-hour window", min / 60) } else { format!("{} window", short_duration(seconds)) }
}

/// How many samples fit into a night, and how long they can light the screen together.
pub fn sampling_estimate(window_s: f64, interval_min: u16) -> (u32, f64) {
    let samples = (window_s / (60.0 * f64::from(interval_min.max(1)))).floor().max(0.0);
    (samples as u32, (samples * LIT_PER_SAMPLE_S).min(window_s))
}

impl AppController {
    /// *Dim clock* only where the brightness is really lowered.
    pub fn clock_mode_name(&self) -> &'static str {
        if self.settings.active_data.night_dim_enabled { "Dim clock" } else { "Clock only" }
    }

    /// The night display in the words used everywhere.
    pub(super) fn night_display_name(&self) -> &'static str {
        match self.settings.active_data.night_mode.as_str() {
            night::MODE_DARK => "Screen off",
            night::MODE_CLOCK => self.clock_mode_name(),
            _ => "Night off",
        }
    }

    /// The same as part of a sentence. The mode is a plan for the night, not what the screen does now.
    pub(super) fn night_in_short(&self) -> String {
        match self.settings.active_data.night_mode.as_str() {
            night::MODE_DARK | night::MODE_CLOCK => format!("{} at night", lower_first(self.night_display_name())),
            _ => "no night mode".into(),
        }
    }

    pub(super) fn wallpaper_name(&self, id: &str) -> String {
        if let Some(name) = builtin_name(id) {
            return name.into();
        }
        let own = &self.settings.active_data.wallpaper_labels;
        match own.iter().find(|(k, _)| k.eq_ignore_ascii_case(id)) {
            Some((_, name)) => name.clone(),
            None if id.is_empty() => "Default".into(),
            None if id.eq_ignore_ascii_case(KEPT_IDS[0]) => "Depths, second version".into(),
            None if id.eq_ignore_ascii_case(KEPT_IDS[1]) => "Vastness, second version".into(),
            None => "Custom wallpaper".into(),
        }
    }

    // ------------------------------------------------------------------------------------------ What comes next

    /// The owner's own timeout and clock, which come back after a night.
    fn own_display(&self) -> Option<(u8, bool)> {
        let n = &self.display.night;
        n.backup.as_ref().or(n.device.as_ref()).map(|d| (d.timer, d.clock_on()))
    }

    fn restore_words(&self) -> String {
        match self.own_display() {
            Some((timer, clock)) => format!(
                "{} and {}.",
                if clock { "Restore the clock" } else { "Leave the clock off" },
                if timer == 0 { "no timeout".into() } else { format!("{timer}-minute timeout") },
            ),
            None => "Restore your own clock and timeout.".into(),
        }
    }

    /// When something was seen on this PC: its own clock, like the clock in the preview. Plans use the zone of the schedule.
    pub(super) fn seen_at(&self, t: f64, now: f64) -> String {
        AppZone::resolve("").format_relative_time(t, now)
    }

    /// Said below a plan whose times are not those of this PC.
    fn plan_zone_note(&self, now: f64) -> String {
        let zone = &self.display.brightness.zone;
        let name = &self.settings.active_data.brightness_timezone;
        if name.is_empty() || zone.utc_offset_minutes(now) == AppZone::resolve("").utc_offset_minutes(now) {
            String::new()
        } else {
            format!(" Planned times are in {name}.")
        }
    }

    fn planned_change(&self, u: &Upcoming, now: f64) -> PlannedData {
        let when = self.display.brightness.format_time(u.at, now);
        let d = &self.settings.active_data;
        let level = u.brightness.as_ref().and_then(|b| b.level);
        match u.night {
            Some(true) if d.night_mode == night::MODE_DARK => planned(
                when,
                "Screen off",
                format!(
                    "Clock off, timeout 1 minute. {}",
                    match d.night_ble_policy.as_str() {
                        night::BLE_SAMPLE => format!("A reading every {} minutes.", d.night_sample_min),
                        night::BLE_CONTINUOUS => "Readings continue.".into(),
                        _ => "Readings pause.".into(),
                    }
                ),
                true,
            ),
            Some(true) => match level {
                Some(l) => planned(when, format!("{} at {l}%", self.clock_mode_name()), "The clock stays on and the screen is dimmed.", true),
                None => planned(when, self.clock_mode_name(), "The clock stays on. The brightness is not changed.", true),
            },
            Some(false) => planned(
                when,
                // The schedule may keep the level of the night. The line says what applies either way
                match level.or_else(|| self.display.brightness.target_at(u.at).map(|t| t.level)) {
                    Some(l) => format!("Brightness {l}%"),
                    None => "Night ends".into(),
                },
                self.restore_words(),
                true,
            ),
            None => {
                let what = level.map_or("Brightness changes".into(), |l| format!("Brightness {l}%"));
                let detail = if self.pauses_at(u.at) {
                    "Sent when readings resume: nothing reaches the charger during a pause."
                } else {
                    match u.brightness.as_ref().and_then(|b| b.source.as_deref()) {
                        Some(SOURCE_SCHEDULE) => "The daytime schedule is in control.",
                        Some(_) => "Your change by hand stays in control.",
                        None => "Nothing controls the brightness from then on.",
                    }
                };
                planned(when, what, detail, false)
            }
        }
    }

    /// The readings are planned to pause at `t`, so no change of the brightness can be verified then.
    fn pauses_at(&self, t: f64) -> bool {
        let d = &self.settings.active_data;
        let n = &self.display.night;
        d.night_mode == night::MODE_DARK
            && d.night_ble_policy == night::BLE_STAY_DARK
            && n.window(t).0
            && n.hold_until.is_none_or(|h| t >= h)
    }

    /// The next change of the display in a few words, for the Overview.
    pub(super) fn next_display_change(&self) -> String {
        let now = self.now();
        let Some(u) = self.display.upcoming(now).into_iter().next() else { return "None scheduled".into() };
        let what = match (u.night, u.brightness.as_ref().and_then(|b| b.level)) {
            (Some(true), _) => self.night_display_name().to_string(),
            (Some(false), _) => "Day display".into(),
            (None, Some(l)) => format!("Brightness {l}%"),
            (None, None) => "Brightness".into(),
        };
        // Always within a day, so the time alone is unambiguous
        let at = self.display.brightness.format_time(u.at, now);
        format!("{what} at {}", at.trim_end_matches(" tomorrow"))
    }

    fn tonight(&self, now: f64) -> Vec<PlannedData> {
        let d = &self.settings.active_data;
        let ctl = &self.display.night;
        if d.night_mode == night::MODE_OFF || ctl.start == ctl.end {
            return Vec::new();
        }
        let (since, edge) = daily_window(ctl.start, ctl.end, &ctl.zone, now);
        let (start, end) = match since {
            Some(s) => (s, edge),
            None => (edge, daily_window(ctl.start, ctl.end, &ctl.zone, edge).1),
        };
        // Always about one night, so the time alone is enough
        let at = |t: f64| {
            let l = ctl.zone.local(t);
            hm(l.hour() as u16 * 60 + l.minute() as u16)
        };
        let begun = since.is_some();
        let mut rows = Vec::new();
        if d.night_mode == night::MODE_DARK {
            let dark_from = start + 60.0 * f64::from(night::DARK_TIMER_MIN);
            let (first, detail) = match d.night_ble_policy.as_str() {
                night::BLE_SAMPLE => ("Start sampling", format!("Clock off, 1-minute timeout. Then a reading every {} minutes.", d.night_sample_min)),
                night::BLE_CONTINUOUS => ("Screen off", "Turn off the clock and set a 1-minute timeout. Readings continue.".into()),
                _ => ("Pause readings", "Turn off the clock and set a 1-minute timeout.".into()),
            };
            rows.push(planned(at(start), first, detail, false));
            rows.push(match d.night_ble_policy.as_str() {
                night::BLE_SAMPLE => planned(format!("Around {}", at(dark_from)), "Dark between samples", "The charger cannot report whether the screen is lit.", true),
                night::BLE_CONTINUOUS => planned(format!("Around {}", at(dark_from)), "May stay lit", "Every reading can wake the screen again.", true),
                _ => planned(format!("Around {}", at(dark_from)), "Expected dark", "The charger cannot report whether the screen is lit.", true),
            });
            rows[1].done = begun && now >= dark_from;
            let last = if d.night_ble_policy == night::BLE_CONTINUOUS { "Night ends" } else { "Resume readings" };
            rows.push(planned(at(end), last, self.restore_words(), true));
        } else {
            let level = self.display.brightness.dim.map(|x| x.level);
            let after = self.display.brightness.target_at(end).map(|t| t.level).or(self.display.brightness.device_level);
            rows.push(planned(
                at(start),
                self.clock_mode_name(),
                level.map_or("The clock stays on. The brightness is not changed.".into(), |l| format!("Brightness {l}%. The clock stays on, readings continue.")),
                false,
            ));
            rows.push(planned(
                at(end),
                "Night ends",
                match (level, after) {
                    (Some(_), Some(l)) => format!("Back to {l}%. {}", self.restore_words()),
                    _ => self.restore_words(),
                },
                true,
            ));
        }
        rows[0].done = begun;
        rows
    }

    // ------------------------------------------------------------------------------------------ Filling the page

    fn outcome(&self, control: Control, now: f64) -> OutcomeData {
        self.display.change_of(control, now).map_or_else(OutcomeData::default, |c| OutcomeData {
            kind: match c.stage {
                ChangeStage::Sending => 1,
                ChangeStage::Confirmed => 2,
                ChangeStage::Refused | ChangeStage::Failed | ChangeStage::NotSent => 3,
                ChangeStage::TimedOut | ChangeStage::Unverified => 4,
            },
            text: c.text.clone().into(),
        })
    }

    /// Fill the open workspace. Called with every refresh of the Dashboard and when the page changes.
    pub fn sync_display_night(&mut self, win: &FullDashboardWindow) {
        let page = win.global::<DisplayNight>();
        if win.get_active_tab() != 2 {
            if std::mem::take(&mut self.display_page.open) {
                self.release_display_night(&page);
            }
            return;
        }
        self.display_page.open = true;
        let now = self.now();
        self.show_reported(&page, now);
        match page.get_section() {
            DISPLAY => self.show_display(&page, now),
            SCHEDULE => self.show_schedule(&page, now),
            NIGHT => self.show_night(&page, now),
            WALLPAPERS => self.show_wallpapers(&page, now, Self::effective_window_scale(win.window().scale_factor())),
            _ => {}
        }
        if page.get_section() != WALLPAPERS && !self.display_page.tiles.is_empty() {
            self.release_display_night(&page);
        }
    }

    fn release_display_night(&mut self, page: &DisplayNight) {
        self.display_page.tiles.clear();
        page.set_built_in(ModelRc::default());
        page.set_custom(ModelRc::default());
        page.set_active(WallpaperData::default());
        // What the preview needs stays, the rest of the gallery is read again when it is opened
        let active = self.active_wallpaper_id.to_ascii_uppercase();
        self.wallpaper_screen_rgb.retain(|id, _| *id == active);
        self.wallpaper_thumbs.clear();
    }

    /// The left column: settings the charger reported, whatever has been asked for since.
    fn show_reported(&mut self, page: &DisplayNight, now: f64) {
        let has_state = self.has_device_state();
        let connected = self.telemetry.conn_state == ConnState::Connected;
        let st = self.telemetry.last_state.clone();
        let ss = st.as_ref().and_then(|s| s.screensaver.clone());
        let read_at = st.as_ref().map(|s| self.seen_at(s.timestamp, now));
        let stages = [Control::Brightness, Control::Timeout, Control::Clock, Control::Wallpaper]
            .map(|c| self.display.change_of(c, now).map(|c| c.stage));
        let unclear = stages.iter().any(|s| matches!(s, Some(ChangeStage::TimedOut | ChangeStage::Unverified)));
        let writing = stages.contains(&Some(ChangeStage::Sending))
            || !unclear
                && (self.display.setting_ops.busy()
                    || self.display.brightness.in_flight.is_some()
                    || self.display.night.in_flight.is_some());

        page.set_current(connected && has_state);
        page.set_now_label(if !has_state { "Not read yet" } else if connected { "● Now" } else { "○ Last known" }.into());
        let (kind, text) = match read_at {
            _ if !has_state => (0, "No settings read from the charger yet.".to_string()),
            _ if writing => (1, "A change is on its way and not confirmed yet.".into()),
            Some(t) if unclear && connected => (4, format!("Reported at {t}. A change since then is not verified.")),
            Some(t) if connected && self.readings_suspended() => (0, format!("Reported at {t}, before the readings paused.")),
            Some(t) if connected => (2, format!("Settings reported by the charger at {t}")),
            Some(t) => (4, format!("Last known settings, reported at {t}")),
            None => (0, "The time of the last report is not known.".into()),
        };
        page.set_report(OutcomeData { kind, text: text.into() });
        let level = self.display.brightness.device_level.or(st.as_ref().and_then(|s| s.brightness));
        let dash = || SharedString::from("—");
        page.set_brightness_fact(level.filter(|_| has_state).map_or_else(dash, |l| format!("{l}%").into()));
        page.set_timeout_fact(st.as_ref().and_then(|s| s.sleep_time).filter(|_| has_state).map_or_else(dash, |m| {
            if m == 0 { "Never".into() } else { format!("{m} min").into() }
        }));
        page.set_clock_fact(ss.as_ref().filter(|_| has_state).map_or_else(dash, |s| {
            if !s.enabled { "Off" } else if s.time_24h { "24-hour" } else { "12-hour" }.into()
        }));
        page.set_night_values(self.display.night_values_note(now).into());

        let blocked = self.controls_blocked();
        page.set_ready(blocked.is_none());
        page.set_blocked(blocked.map(|why| format!("Not available now: {why}. Changes are not kept for later.")).unwrap_or_default().into());

        if page.get_details() {
            let words = |s: &x783_protocol::ScreensaverConfig| {
                format!(
                    "{}, {}, {}",
                    if s.enabled { "on" } else { "off" },
                    if s.time_24h { "24-hour" } else { "12-hour" },
                    if s.clock_style == 1 { "left" } else { "centred" }
                )
            };
            let unknown = || "not reported".to_string();
            let control = self.display.brightness.status(now);
            let rows = vec![
                ("Last report".into(), st.as_ref().map_or_else(unknown, |s| {
                    format!("{} over {}", self.seen_at(s.timestamp, now), if self.is_cloud_mode() { "Cloud" } else { "Bluetooth" })
                })),
                ("Brightness".into(), match (level, &control.target) {
                    (Some(l), Some(t)) => format!("{l}%, planned {}% ({})", t.level, control.control),
                    (Some(l), None) => format!("{l}%, no automatic control"),
                    _ => unknown(),
                }),
                ("Clock".into(), ss.as_ref().map_or_else(unknown, words)),
                ("Wallpaper".into(), ss.as_ref().filter(|s| !s.wallpaper.is_empty()).map_or_else(unknown, |s| {
                    format!("{} ({})", self.wallpaper_name(&s.wallpaper), s.wallpaper)
                })),
                ("Stored pictures".into(), ss.as_ref().filter(|s| !s.stored.is_empty()).map_or_else(unknown, |s| s.stored.join(", "))),
            ];
            update_rows(page.get_evidence(), named(rows), |m| page.set_evidence(m));
            let e = &self.evidence;
            let rows = vec![
                ("Planned now".into(), e.requested.clone()),
                ("Last confirmed".into(), e.acknowledged.clone()),
                ("Reported".into(), e.reported.clone()),
                ("Screen lit?".into(), e.physical.clone()),
            ];
            update_rows(page.get_planned_evidence(), named(rows), |m| page.set_planned_evidence(m));
        }
        if page.get_section() <= SCHEDULE {
            let rows: Vec<PlannedData> = self.display.upcoming(now).iter().take(4).map(|u| self.planned_change(u, now)).collect();
            page.set_coming_note(
                if rows.is_empty() {
                    "Nothing is planned. The daily schedule and the night display are off.".to_string()
                } else {
                    format!(
                        "Keep the Dashboard running and connected for scheduled changes. It can stay in the tray.{}",
                        self.plan_zone_note(now)
                    )
                }
                .into(),
            );
            update_rows(page.get_coming(), rows, |m| page.set_coming(m));
        }
    }

    fn show_display(&mut self, page: &DisplayNight, now: f64) {
        let known = self.has_device_state();
        let pick = |v: i32| if known { v } else { -1 };
        page.set_brightness(pick(self.brightness_pct.into()));
        page.set_timeout(pick(self.sleep_timer_min.into()));
        page.set_clock_on(known && self.clock_enabled);
        page.set_clock_format(pick(self.clock_24h.into()));
        page.set_clock_position(pick(self.clock_style));
        page.set_brightness_result(self.outcome(Control::Brightness, now));
        page.set_timeout_result(self.outcome(Control::Timeout, now));
        page.set_clock_result(self.outcome(Control::Clock, now));
        page.set_sync_result(self.outcome(Control::ClockSync, now));

        let schedule_on = self.settings.active_data.brightness_schedule_enabled;
        let status = self.display.brightness.status(now);
        let held = status.override_state.clone();
        let source = status.target.as_ref().map(|t| t.source.as_str());
        let (state, tone) = match source {
            Some(SOURCE_SCHEDULE) => ("Schedule active", 1),
            Some(SOURCE_NIGHT) => ("Night level", 1),
            Some(SOURCE_RESTORE) => ("Returning to your level", 1),
            Some(SOURCE_EXTERNAL) => ("Changed elsewhere", 2),
            Some(_) => ("Set by hand", 2),
            None => ("Schedule off", 0),
        };
        page.set_brightness_state(state.into());
        page.set_brightness_tone(tone);
        let at = |t: f64| self.display.brightness.format_time(t, now);
        let next_at = held.as_ref().and_then(|o| o.until);
        let after = |t: f64| self.display.brightness.target_at(t).map(|x| x.level);
        let note = match (&held, &status.target) {
            (_, Some(t)) if status.control.starts_with("write failed") => {
                format!("The charger did not take {}% after several attempts.", t.level)
            }
            (_, Some(t)) if !self.display.brightness.connected && Some(t.level) != status.device_level => {
                format!("{}% is applied after reconnecting.", t.level)
            }
            (Some(_), _) => match next_at {
                Some(t) => format!("This change lasts until {}{}.", at(t), after(t).map(|l| format!(", then {l}%")).unwrap_or_default()),
                None if schedule_on => "This change stays until you resume the schedule.".into(),
                None => "This change stays until you make another.".into(),
            },
            (None, Some(t)) if t.source == SOURCE_NIGHT => match self.display.brightness.dim_window(now) {
                Some((_, end)) if schedule_on => format!("A manual change lasts until the night ends at {}.", at(end)),
                _ => "A manual change replaces the night level and stays.".into(),
            },
            (None, _) => match status.next.filter(|_| schedule_on) {
                Some((t, _)) => format!("A manual change lasts until the next scheduled level at {}.", at(t)),
                None => String::new(),
            },
        };
        page.set_brightness_note(note.into());
        page.set_can_resume(held.is_some() && (schedule_on || self.display.night_can_resume(now)));
        page.set_can_keep(schedule_on && next_at.is_some());

        let after = if self.clock_enabled { "the clock appears" } else { "the screen turns off" };
        page.set_timeout_note(
            match self.sleep_timer_min {
                _ if !known => String::new(),
                0 => "The screen does not time out.".into(),
                1 => format!("After 1 minute of inactivity, {after}."),
                m => format!("After {m} minutes of inactivity, {after}."),
            }
            .into(),
        );
        page.set_sync_text(
            match self.settings.active_data.clock_last.as_ref() {
                Some(c) if c.status == "accepted" => format!("Last synced at {}", self.seen_at(c.at, now)),
                Some(c) if c.status == "failed" => format!("Not synced at {}: {}", self.seen_at(c.at, now), c.detail),
                Some(c) => format!("Sent at {}, not acknowledged", self.seen_at(c.at, now)),
                None => "Not synced yet".into(),
            }
            .into(),
        );
    }

    // ------------------------------------------------------------------------------------------ Schedule

    fn saved_schedule(&self) -> Draft {
        let d = &self.settings.active_data;
        let raw: Vec<serde_json::Value> =
            d.brightness_schedule.iter().filter_map(|e| serde_json::to_value(e).ok()).collect();
        Draft {
            rows: parse_entries_raw(&raw, &BRIGHTNESS_APP_LEVELS).into_iter().map(|e| (e.time_text(), e.level)).collect(),
            zone: d.brightness_timezone.clone(),
        }
    }

    fn edit_schedule(&mut self, change: impl FnOnce(&mut Draft)) {
        let saved = self.saved_schedule();
        let mut draft = self.display_page.draft.take().unwrap_or_else(|| saved.clone());
        change(&mut draft);
        let mut sorted = draft.clone();
        sorted.rows.sort_by_key(|r| parse_time(&r.0));
        self.display_page.draft = (sorted != saved).then_some(draft);
    }

    pub fn schedule_unsaved(&self) -> bool {
        self.display_page.draft.is_some()
    }

    pub fn edit_schedule_time(&mut self, row: usize, text: &str) {
        let time = parse_time(text).map_or_else(|| text.trim().chars().take(8).collect(), hm);
        self.edit_schedule(|d| {
            if let Some(r) = d.rows.get_mut(row) {
                r.0 = time;
            }
        });
    }

    pub fn edit_schedule_level(&mut self, row: usize, level: i32) {
        let Ok(level) = u8::try_from(level) else { return };
        self.edit_schedule(|d| {
            if let Some(r) = d.rows.get_mut(row).filter(|_| BRIGHTNESS_APP_LEVELS.contains(&level)) {
                r.1 = level;
            }
        });
    }

    /// An entry is dragged in the graph. It passes over a time that is taken.
    pub fn move_schedule_entry(&mut self, row: usize, minute: i32, level: i32) {
        let (Ok(minute), Ok(level)) = (u16::try_from(minute), u8::try_from(level)) else { return };
        if minute >= 1440 || !BRIGHTNESS_APP_LEVELS.contains(&level) {
            return;
        }
        self.edit_schedule(|d| {
            let taken = d.rows.iter().enumerate().any(|(i, r)| i != row && parse_time(&r.0) == Some(minute));
            if let Some(r) = d.rows.get_mut(row) {
                r.1 = level;
                if !taken {
                    r.0 = hm(minute);
                }
            }
        });
    }

    /// The entry was let go: the list is in the order of the day again.
    pub fn sort_schedule_entries(&mut self) {
        self.edit_schedule(|d| d.rows.sort_by_key(|r| parse_time(&r.0).unwrap_or(u16::MAX)));
    }

    pub fn add_schedule_entry(&mut self) {
        self.edit_schedule(|d| {
            let entries: Vec<Entry> =
                d.rows.iter().filter_map(|r| parse_time(&r.0).map(|minute| Entry { minute, level: r.1 })).collect();
            if d.rows.len() < MAX_ENTRIES
                && let Some(e) = suggested_entry(&entries)
            {
                d.rows.push((e.time_text(), e.level));
            }
        });
    }

    pub fn remove_schedule_entry(&mut self, row: usize) {
        self.edit_schedule(|d| {
            if row < d.rows.len() {
                d.rows.remove(row);
            }
        });
    }

    pub fn choose_schedule_zone(&mut self, name: &str) {
        let zone = if name.starts_with(WINDOWS_ZONE) { String::new() } else { name.to_string() };
        if check_zone(&zone).is_ok() {
            self.edit_schedule(|d| d.zone = zone);
        }
    }

    pub fn search_schedule_zone(&mut self, text: &str) {
        self.display_page.zone_search = text.to_string();
    }

    pub fn discard_schedule(&mut self) {
        self.display_page.draft = None;
    }

    /// Why the edited schedule cannot be saved.
    fn schedule_problem(&self) -> Option<EditError> {
        let d = self.display_page.draft.as_ref()?;
        check_entries(&d.rows, self.settings.active_data.brightness_schedule_enabled).err().or_else(|| check_zone(&d.zone).err())
    }

    /// Returns whether it is saved.
    pub fn save_schedule(&mut self) -> bool {
        let Some(d) = self.display_page.draft.clone() else { return false };
        let on = self.settings.active_data.brightness_schedule_enabled;
        let (Ok(entries), Ok(zone)) = (check_entries(&d.rows, on), check_zone(&d.zone)) else { return false };
        let now = self.now();
        let effects = self.display.set_schedule(&entries, &zone, &mut self.settings, now);
        self.apply_display_effects(effects);
        self.display_page.draft = None;
        self.display_page.zone_search.clear();
        self.push_log(format!("SCHEDULE saved: {} entries, {}", entries.len(), if zone.is_empty() { WINDOWS_ZONE } else { &zone }));
        self.tick_display();
        true
    }

    /// Carry out what a changed setting asks for now instead of a second later.
    fn tick_display(&mut self) {
        let now = self.now();
        let ctx = self.display_tick_ctx(now);
        let last = self.telemetry.last_state.clone();
        let effects = self.display.tick(&ctx, &mut self.settings, last.as_ref());
        self.apply_display_effects(effects);
        self.refresh_monitoring_status(now);
    }

    fn show_schedule(&mut self, page: &DisplayNight, now: f64) {
        let on = self.settings.active_data.brightness_schedule_enabled;
        let unsaved = self.schedule_unsaved();
        let problem = self.schedule_problem();
        let draft = self.display_page.draft.clone().unwrap_or_else(|| self.saved_schedule());
        let ctl = &self.display.brightness;
        let schedule = ctl.schedule();
        let active = schedule.active(now).map(|(_, e)| e).filter(|_| on);
        let next = schedule.next(now).filter(|_| on);
        let mut valid: Vec<Entry> = Vec::new();
        let rows: Vec<EntryData> = draft
            .rows
            .iter()
            .enumerate()
            .map(|(i, (time, level))| {
                let entry = parse_time(time).map(|minute| Entry { minute, level: *level });
                if let Some(e) = entry
                    && !valid.iter().any(|v| v.minute == e.minute)
                {
                    valid.push(e);
                }
                EntryData {
                    time: time.into(),
                    level: (*level).into(),
                    minute: entry.map_or(-1, |e| e.minute.into()),
                    // The saved schedule is in control, so the marks are about its entries
                    mark: match entry {
                        Some(e) if Some(e) == active => 1,
                        Some(e) if next.is_some_and(|n| n.1 == e) => 2,
                        _ => 0,
                    },
                    problem: problem.as_ref().is_some_and(|p| p.row == Some(i)),
                }
            })
            .collect();
        valid.sort();
        update_rows(page.get_entries(), rows, |m| page.set_entries(m));
        update_rows(page.get_steps(), steps_of(&valid), |m| page.set_steps(m));
        page.set_schedule_on(on);
        page.set_most_entries(MAX_ENTRIES as i32);
        page.set_unsaved(unsaved);
        page.set_problem(problem.map(|p| p.text).unwrap_or_default().into());
        page.set_saved_text("Saved on this PC. Also used for Night.".into());

        let n = &self.display.night;
        let night_on = n.mode != night::MODE_OFF;
        let spans = if night_on { spans_of(n.start, n.end) } else { Vec::new() };
        update_rows(page.get_nights(), spans, |m| page.set_nights(m));
        page.set_night_legend(if night_on { format!("Night window {} – {}", hm(n.start), hm(n.end)).into() } else { SharedString::new() });
        page.set_night_level(ctl.dim.filter(|_| night_on).map_or(-1, |d| d.level.into()));

        let of_day = |t: f64| {
            let l = ctl.zone.local(t);
            (f32::from(l.hour()) * 60.0 + f32::from(l.minute())) / DAY
        };
        let local = ctl.zone.local(now);
        page.set_now_at(of_day(now));
        page.set_now_text(format!("{:02}:{:02}", local.hour(), local.minute()).into());
        page.set_brightness(if self.has_device_state() { ctl.device_level.unwrap_or(self.brightness_pct).into() } else { -1 });
        let held = ctl.override_state.as_ref().filter(|o| on && o.until.is_none_or(|u| u > now));
        page.set_held_level(held.map_or(-1, |o| o.level.into()));
        if let Some(o) = held {
            let today = |t: f64| ctl.zone.local(t).date() == local.date();
            page.set_held(SpanData {
                from: if today(o.set_at) { of_day(o.set_at) } else { 0.0 },
                to: o.until.filter(|u| today(*u)).map_or(1.0, of_day),
            });
        }
        let at = |t: f64| ctl.format_time(t, now);
        page.set_schedule_text(
            match (held, next) {
                _ if !on => "Off".into(),
                _ if schedule.entries.is_empty() => "No times yet".into(),
                (Some(o), _) => o.until.map_or("On hold".into(), |t| format!("On hold until {}", at(t))),
                (None, Some((t, e))) => format!("Next {}% at {}", e.level, at(t)),
                (None, None) => String::new(),
            }
            .into(),
        );
        let own = format!("{WINDOWS_ZONE} ({})", AppZone::resolve("").name);
        page.set_zone(if draft.zone.is_empty() { WINDOWS_ZONE.into() } else { draft.zone.as_str().into() });
        if page.get_zone_open() {
            let search = &self.display_page.zone_search;
            let mut names: Vec<SharedString> = Vec::new();
            if search.trim().is_empty() || own.to_lowercase().contains(&search.trim().to_lowercase()) {
                names.push(own.into());
            }
            names.extend(find_zones(search, 60).into_iter().map(SharedString::from));
            update_rows(page.get_zones(), names, |m| page.set_zones(m));
        } else if page.get_zones().row_count() > 0 {
            page.set_zones(ModelRc::default());
        }
    }

    // ------------------------------------------------------------------------------------------ Night

    /// 0 no changes, 1 the clock, 2 screen off. Choosing *Dim clock* is the consent to change the brightness;
    /// a *Clock only* from before stays as it is until its own switch is used.
    pub fn choose_night_display(&mut self, choice: i32) {
        let mode = self.settings.active_data.night_mode.clone();
        match choice {
            1 if mode != night::MODE_CLOCK => {
                self.set_night_mode(night::MODE_CLOCK);
                self.set_night_dim(true, None);
            }
            0 => self.set_night_mode(night::MODE_OFF),
            2 => self.set_night_mode(night::MODE_DARK),
            _ => {}
        }
    }

    pub fn set_night_dim(&mut self, on: bool, level: Option<i32>) {
        let level = match level.map(u8::try_from) {
            None => self.settings.active_data.night_dim_level,
            Some(Ok(l)) if BRIGHTNESS_APP_LEVELS.contains(&l) => l,
            _ => return,
        };
        let now = self.now();
        let effects = self.display.set_night_dim(on, level, &mut self.settings, now);
        self.apply_display_effects(effects);
        self.tick_display();
    }

    pub fn toggle_night_dim(&mut self) {
        self.set_night_dim(!self.settings.active_data.night_dim_enabled, None);
    }

    /// Saved as soon as both times make sense. Until then the saved window stays in control.
    pub fn set_night_window(&mut self, start: &str, end: &str) {
        match check_window(start, end) {
            Ok((start, end)) => {
                self.display_page.wrong_window = None;
                if (start, end) == (self.display.night.start, self.display.night.end) {
                    return;
                }
                let now = self.now();
                let effects = self.display.set_night_window(start, end, &mut self.settings, now);
                self.apply_display_effects(effects);
                self.tick_display();
            }
            Err(error) => {
                let short = |t: &str| t.trim().chars().take(8).collect();
                self.display_page.wrong_window = Some(WrongWindow { start: short(start), end: short(end), error });
            }
        }
    }

    pub fn keep_brightness_override(&mut self) {
        if self.display.brightness.keep_override() {
            let now = self.now();
            self.display.sync_settings_from_controllers(&mut self.settings, now);
            self.save_settings();
        }
    }

    fn show_night(&mut self, page: &DisplayNight, now: f64) {
        let d = &self.settings.active_data;
        let ctl = &self.display.night;
        let mode = d.night_mode.as_str();
        page.set_night_choice(match mode {
            night::MODE_CLOCK => 1,
            night::MODE_DARK => 2,
            _ => 0,
        });
        let dims = d.night_dim_enabled;
        // From another mode this choice switches dimming on, so it says so
        page.set_clock_choice(if mode == night::MODE_CLOCK { self.clock_mode_name() } else { "Dim clock" }.into());
        page.set_dim_on(dims);
        page.set_dim_level(d.night_dim_level.into());
        let wrong = self.display_page.wrong_window.as_ref();
        page.set_night_start(wrong.map_or_else(|| hm(ctl.start), |w| w.start.clone()).into());
        page.set_night_end(wrong.map_or_else(|| hm(ctl.end), |w| w.end.clone()).into());
        page.set_window_problem(wrong.and_then(|w| w.error.row).map_or(-1, |r| r as i32));
        page.set_window_problem_text(wrong.map(|w| w.error.text.clone()).unwrap_or_default().into());
        let schedule_on = d.brightness_schedule_enabled;
        page.set_night_note(
            match mode {
                night::MODE_DARK => "Uses a 1-minute timeout and turns the clock off temporarily.".to_string(),
                night::MODE_CLOCK if dims => format!(
                    "The clock stays on at {}%. Afterwards {}.",
                    d.night_dim_level,
                    if schedule_on { "the schedule sets the brightness" } else { "your own level returns" }
                ),
                night::MODE_CLOCK => "Keeps the clock on the screen. The brightness is not changed.".into(),
                _ => "The app leaves clock and timeout alone at night.".into(),
            }
            .into(),
        );

        let (since, edge) = daily_window(ctl.start, ctl.end, &ctl.zone, now);
        let length = match since {
            Some(start) => edge - start,
            None => daily_window(ctl.start, ctl.end, &ctl.zone, edge).1 - edge,
        };
        page.set_window_length(if ctl.start == ctl.end { SharedString::new() } else { window_words(length).into() });
        page.set_policy(match d.night_ble_policy.as_str() {
            night::BLE_SAMPLE => 1,
            night::BLE_CONTINUOUS => 2,
            _ => 0,
        });
        page.set_interval(INTERVALS.iter().position(|m| *m == d.night_sample_min).map_or(-1, |i| i as i32));
        let (samples, lit) = sampling_estimate(length, d.night_sample_min);
        page.set_dark_estimate("No power samples or CSV readings. A gap appears in the graph. Energy totals exclude this time.".into());
        page.set_sample_estimate(
            format!(
                "Each sample can wake the screen for about a minute. Estimated light overnight: {} across {samples} samples.",
                if lit < 3600.0 { format!("{:.0} minutes", lit / 60.0) } else { short_duration(lit) }
            )
            .into(),
        );
        page.set_readings_note(
            "Readings continue as during the day, and each one can keep the screen lit. With Screen off they can pause, or be reduced to single samples."
                .into(),
        );

        let held = self.display.night_can_resume(now);
        page.set_night_held(held);
        let until = self.display.brightness.night_override(now).map_or(ctl.hold_until, |o| o.until);
        page.set_night_held_text(
            match until {
                Some(t) => format!("On hold after a change by hand, until {}.", ctl.format_time(t, now)),
                None => "On hold after a change by hand.".into(),
            }
            .into(),
        );
        let state = if since.is_some() && mode != night::MODE_OFF && !held { self.monitoring.reason.as_str() } else { "" };
        page.set_tonight_state(state.into());
        page.set_tonight_note(
            if mode == night::MODE_OFF {
                "Nothing is planned for tonight.".to_string()
            } else {
                format!(
                    "If the app is closed or offline at {}, night settings stay in effect until the app reconnects.{}",
                    hm(ctl.end),
                    self.plan_zone_note(now)
                )
            }
            .into(),
        );
        let rows = self.tonight(now);
        update_rows(page.get_tonight(), rows, |m| page.set_tonight(m));

        let last = night_summary::describe(&self.telemetry.night, now, &ctl.zone, mode != night::MODE_OFF);
        page.set_summary_known(last.available);
        page.set_summary_title(last.title.into());
        page.set_summary_text(last.text.into());
        if page.get_last_night() {
            update_rows(page.get_summary_facts(), named(last.facts), |m| page.set_summary_facts(m));
            update_rows(page.get_summary_events(), named(last.events), |m| page.set_summary_events(m));
        }
    }

    // ------------------------------------------------------------------------------------------ Wallpapers

    /// The name of a custom wallpaper on this PC. The charger knows only its id.
    pub fn rename_wallpaper(&mut self, id: &str, name: &str) {
        if !x783_protocol::valid_wallpaper_id(id) || builtin_name(id).is_some() {
            return;
        }
        let name: String = name.trim().chars().take(30).collect();
        let labels = &mut self.settings.active_data.wallpaper_labels;
        labels.retain(|k, _| !k.eq_ignore_ascii_case(id));
        if !name.is_empty() {
            labels.insert(id.to_string(), name);
        }
        self.save_settings();
    }

    /// The picture in the size of a tile, and whether it is the app's own drawing: UGREEN's pictures are not part of the
    /// app, so a built-in one that is not on this PC gets an illustration.
    fn tile_picture(&mut self, id: &str, px: u32, scale: f32) -> Option<(slint::Image, bool)> {
        let id = id.to_ascii_uppercase();
        let key = (id.clone(), px);
        if let Some(img) = self.display_page.tiles.get(&key) {
            return Some(img.clone());
        }
        let (rgb, illustration) = self.wallpaper_picture(&id)?;
        let full = rgb_image_to_slint_image(&rgb);
        let w = px as f32 / scale;
        let tile = (studio::shrink(&full, (w, w * 170.0 / 560.0), scale), illustration);
        self.display_page.tiles.insert(key, tile.clone());
        Some(tile)
    }

    fn show_wallpapers(&mut self, page: &DisplayNight, now: f64, scale: f32) {
        let px = |w: f32| (w.clamp(60.0, 560.0) * scale).round() as u32;
        let (tile_px, active_px) = (px(page.get_tile_w()), px(page.get_active_w()));
        if self.display_page.tile_px != (tile_px, active_px) {
            self.display_page.tiles.clear();
            self.display_page.tile_px = (tile_px, active_px);
        }
        let reported = self.reported_wallpaper().map(str::to_ascii_uppercase);
        let connected = self.telemetry.conn_state == ConnState::Connected;
        // Without a report nothing is known about the charger, whatever the app remembers
        let listed = self
            .telemetry
            .last_state
            .as_ref()
            .and_then(|s| s.screensaver.as_ref())
            .is_some_and(|s| !s.stored.is_empty());
        let asked = self.active_wallpaper_id.to_ascii_uppercase();
        let stored: Vec<String> = self.stored_wallpapers.iter().map(|w| w.to_ascii_uppercase()).collect();
        let state = |id: &str| {
            if reported.as_deref() == Some(id) {
                if connected { 1 } else { 2 }
            } else if asked == id && reported.is_some() {
                3
            } else if stored.iter().any(|s| s == id) {
                0
            } else {
                4
            }
        };
        let tile = |c: &mut Self, id: &str, px: u32, name: String| {
            let picture = c.tile_picture(id, px, scale);
            WallpaperData {
                id: id.into(),
                name: name.into(),
                has_picture: picture.is_some(),
                illustration: picture.as_ref().is_some_and(|p| p.1),
                picture: picture.map(|p| p.0).unwrap_or_default(),
                state: state(id),
            }
        };
        let built_in: Vec<WallpaperData> = BUILTIN_IDS.iter().map(|id| tile(self, id, tile_px, self.wallpaper_name(id))).collect();
        let count = built_in.iter().filter(|w| w.state != 4).count();
        page.set_built_in_count(if listed { format!("{count} on charger") } else { "Not listed by the charger yet".into() }.into());
        page.set_all_illustrated(built_in.iter().all(|w| w.illustration));
        page.set_illustration_note(if built_in.iter().any(|w| w.illustration) { ILLUSTRATION_NOTE } else { "" }.into());
        update_rows(page.get_built_in(), built_in, |m| page.set_built_in(m));

        let ids: Vec<String> = stored.iter().filter(|id| builtin_name(id).is_none()).cloned().collect();
        let many = ids.iter().filter(|id| is_own_picture(id)).count() > 1;
        let custom: Vec<WallpaperData> = ids
            .iter()
            .enumerate()
            .map(|(i, id)| {
                let mut name = self.wallpaper_name(id);
                if many && name == "Custom wallpaper" {
                    name = format!("Custom wallpaper {}", i + 1);
                }
                tile(self, id, tile_px, name)
            })
            .collect();
        let own: Vec<&WallpaperData> = custom.iter().filter(|w| is_own_picture(&w.id)).collect();
        page.set_slot_text(
            match own.len() {
                _ if !listed => "Not listed by the charger yet".to_string(),
                0 => "The slot is free".into(),
                1 => "1 of 1 slot used".into(),
                n => format!("{n} listed by the charger"),
            }
            .into(),
        );
        let cloud = self.is_cloud_mode();
        page.set_can_choose(cloud && !self.wp_busy);
        page.set_upload_note(
            match own.as_slice() {
                _ if !cloud => "Custom pictures are uploaded over UGREEN Cloud. Bluetooth cannot send them.".to_string(),
                _ if self.wp_busy => "An upload is running.".into(),
                _ if !listed => "The charger has not listed its pictures yet. An upload may replace a custom one.".into(),
                [] => "Your own picture for the screen, 560 × 170. The charger keeps one.".into(),
                [one] => format!("Uploading a new image replaces {} on the charger.", one.name),
                _ => "Uploading a new image can replace any of them.".into(),
            }
            .into(),
        );
        update_rows(page.get_custom(), custom, |m| page.set_custom(m));

        page.set_wallpaper_result(self.outcome(Control::Wallpaper, now));
        let active = match &reported {
            Some(id) => tile(self, id, active_px, self.wallpaper_name(id)),
            None => WallpaperData { name: "Not known yet".into(), state: 4, ..Default::default() },
        };
        page.set_active(active);
        page.set_active_origin(
            match (&reported, self.telemetry.last_state.as_ref()) {
                (Some(id), Some(st)) => format!(
                    "{}, {} {}",
                    if !is_own_picture(id) { "Built-in" } else { "Custom" },
                    if connected { "reported at" } else { "last reported at" },
                    self.seen_at(st.timestamp, now)
                ),
                _ => "The charger has not reported its wallpaper".into(),
            }
            .into(),
        );
    }
}

/// Connect what only this page can do. The actions it shares with the Overview are callbacks of the window.
pub fn wire_display_night(win: &FullDashboardWindow, ctrl: &Rc<RefCell<AppController>>, refresh: &Rc<dyn Fn()>) {
    let page = win.global::<DisplayNight>();
    /// Do something with the controller, then show everything again.
    macro_rules! act {
        ($set:ident, |$c:ident $(, $arg:ident)*| $body:expr) => {{
            let (ctrl, refresh) = (ctrl.clone(), refresh.clone());
            page.$set(move |$($arg),*| {
                {
                    let $c = &mut *ctrl.borrow_mut();
                    $body;
                }
                refresh();
            });
        }};
    }
    act!(on_set_clock_format, |c, i| c.set_clock_format(i == 1));
    act!(on_keep_override, |c| c.keep_brightness_override());
    act!(on_add_entry, |c| c.add_schedule_entry());
    act!(on_remove_entry, |c, row| c.remove_schedule_entry(row.max(0) as usize));
    act!(on_edit_time, |c, row, text| c.edit_schedule_time(row.max(0) as usize, &text));
    act!(on_edit_level, |c, row, level| c.edit_schedule_level(row.max(0) as usize, level));
    act!(on_drop_entry, |c| c.sort_schedule_entries());
    act!(on_save_schedule, |c| c.save_schedule());
    act!(on_discard_schedule, |c| c.discard_schedule());
    act!(on_choose_zone, |c, name| c.choose_schedule_zone(&name));
    act!(on_set_night_choice, |c, i| c.choose_night_display(i));
    act!(on_set_window, |c, start, end| c.set_night_window(&start, &end));
    act!(on_toggle_dim, |c| c.toggle_night_dim());
    act!(on_set_dim_level, |c, level| c.set_night_dim(true, Some(level)));
    {
        let (ctrl, refresh, w) = (ctrl.clone(), refresh.clone(), win.as_weak());
        page.on_rename(move |id, name| {
            ctrl.borrow_mut().rename_wallpaper(&id, &name);
            if let Some(w) = w.upgrade() {
                w.global::<DisplayNight>().set_renaming(SharedString::new());
            }
            refresh();
        });
    }
    // Only the page has to follow these, not the whole Dashboard
    let only_page = |change: fn(&mut AppController, (i32, i32, i32), &str)| {
        let (ctrl, w) = (ctrl.clone(), win.as_weak());
        move |numbers: (i32, i32, i32), text: &str| {
            if let Some(w) = w.upgrade()
                && let Ok(mut c) = ctrl.try_borrow_mut()
            {
                change(&mut c, numbers, text);
                c.sync_display_night(&w);
            }
        }
    };
    let f = only_page(|_, _, _| {});
    page.on_refresh(move || f((0, 0, 0), ""));
    let f = only_page(|c, (row, minute, level), _| c.move_schedule_entry(row.max(0) as usize, minute, level));
    page.on_move_entry(move |row, minute, level| f((row, minute, level), ""));
    let f = only_page(|c, _, text| c.search_schedule_zone(text));
    page.on_search_zone(move |text| f((0, 0, 0), &text));

    page.on_minutes(|text| parse_time(&text).map_or(0, i32::from));
    page.on_shift_time(|text, by| match parse_time(&text) {
        Some(m) => hm((i32::from(m) + by).rem_euclid(1440) as u16).into(),
        None => text,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn steps_cover_the_day_and_wrap_at_midnight() {
        let e = |minute, level| Entry { minute, level };
        assert!(steps_of(&[]).is_empty());
        let one = steps_of(&[e(360, 40)]);
        assert_eq!(one.iter().map(|s| (s.level, s.before)).collect::<Vec<_>>(), [(40, -1), (40, 40)]);
        let day = steps_of(&[e(0, 20), e(720, 100)]);
        assert_eq!(day.iter().map(|s| (s.from, s.to, s.level, s.before)).collect::<Vec<_>>(), [(0.0, 0.5, 20, -1), (0.5, 1.0, 100, 20)]);
        for list in [vec![e(390, 20), e(540, 60), e(1350, 20)], vec![e(1439, 80)]] {
            let s = steps_of(&list);
            assert_eq!((s[0].from, s.last().unwrap().to), (0.0, 1.0));
            assert!(s.windows(2).all(|w| w[0].to == w[1].from));
        }
    }

    #[test]
    fn the_night_is_split_at_midnight() {
        let parts = |a, b| spans_of(a, b).iter().map(|s| ((s.from * DAY) as i32, (s.to * DAY) as i32)).collect::<Vec<_>>();
        assert_eq!(parts(1350, 390), [(0, 390), (1350, 1440)]);
        assert_eq!(parts(60, 390), [(60, 390)]);
        assert_eq!(parts(1350, 0), [(1350, 1440)]);
        assert!(parts(60, 60).is_empty());
    }

    #[test]
    fn estimates_follow_the_window_and_the_interval() {
        let h = 3600.0;
        assert_eq!(sampling_estimate(8.0 * h, 10), (48, 48.0 * 60.0));
        assert_eq!(sampling_estimate(7.0 * h, 5), (84, 84.0 * 60.0), "a night with the change to summer time");
        assert_eq!(sampling_estimate(9.5 * h, 60), (9, 540.0));
        assert_eq!(sampling_estimate(600.0, 15), (0, 0.0));
        assert_eq!(window_words(8.0 * h), "8-hour window");
        assert_eq!(window_words(7.75 * h), "7 h 45 min window");
    }
}
