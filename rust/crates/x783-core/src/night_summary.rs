//! What is known about the last night, from readings, connection events and confirmed changes that the app has
//! anyway. Kept in memory only: nothing is queried, stored or guessed for it.
//!
//! The words stay within the evidence. The charger does not report whether its screen is lit, so the summary
//! never says that it was dark. Time without readings is never counted as 0 W, and time without the app is named.

use std::collections::VecDeque;

use crate::app_core::display::{DisplayEvent, DisplayEventKind};
use crate::history::{Acquisition, measured};
use crate::night;
use crate::timezone::AppZone;
use crate::transport::ConnState;

/// The app looks at the time once a second. A longer silence means that it did not run, or that the PC slept.
const SILENCE_S: f64 = 30.0;
/// Shorter differences are the ordinary delay of a first reading or a first check.
const TOLERANCE_S: f64 = 60.0;
const MAX_EVENTS: usize = 40;
const MAX_SPANS: usize = 200;

/// The night schedule as it is set now.
#[derive(Debug, Clone, PartialEq)]
pub struct NightPlan {
    pub mode: String,
    pub dim_level: Option<u8>,
    pub policy: String,
    pub sample_min: u16,
    /// The window `now` lies in: its start and end.
    pub inside: Option<(f64, f64)>,
}

impl NightPlan {
    fn mode_words(&self) -> String {
        match (self.mode.as_str(), self.dim_level) {
            (night::MODE_CLOCK, Some(level)) => format!("Dim clock at {level}%"),
            (mode, _) => night::mode_label(mode).unwrap_or("Night display").to_string(),
        }
    }

    fn policy_words(&self) -> String {
        if self.mode != night::MODE_DARK {
            return "Continuous readings".into();
        }
        match self.policy.as_str() {
            night::BLE_SAMPLE => format!("Periodic sampling every {} min", self.sample_min),
            night::BLE_CONTINUOUS => "Continuous monitoring".into(),
            _ => "Keep screen dark".into(),
        }
    }
}

type Span = (f64, f64);

/// One night, up to now or finished.
#[derive(Debug, Clone, PartialEq)]
pub struct NightRecord {
    pub plan: NightPlan,
    pub start: f64,
    pub end: f64,
    /// The app followed this night from here on.
    pub from: f64,
    /// Up to here the record is complete; the end of the night at most.
    pub seen: f64,
    pub finished: bool,
    pub samples: u32,
    pub energy_wh: f64,
    pub measured_s: f64,
    /// Readings suspended on purpose.
    pub paused: Vec<Span>,
    pub lost: Vec<Span>,
    /// The app did not run or the PC slept.
    pub silent: Vec<Span>,
    pub in_place: Option<f64>,
    pub restored: Option<f64>,
    /// The latest attempts; the oldest ones go first.
    pub events: VecDeque<DisplayEvent>,
}

fn total(spans: &[Span]) -> f64 {
    spans.iter().map(|(a, b)| b - a).sum()
}

impl NightRecord {
    pub fn length_s(&self) -> f64 {
        self.end - self.start
    }

    /// Time before the app was there, and while it did not run.
    pub fn unknown_s(&self) -> f64 {
        let before = self.from - self.start;
        (if before > TOLERANCE_S { before } else { 0.0 }) + total(&self.silent)
    }

    /// Part of the night so far for which the power was measured.
    pub fn coverage(&self) -> f64 {
        let so_far = self.seen - self.start;
        if so_far > 0.0 { (self.measured_s / so_far).clamp(0.0, 1.0) } else { 0.0 }
    }

    /// Whether the energy covers the whole night.
    pub fn complete(&self) -> bool {
        self.finished && self.measured_s > 0.0 && self.length_s() - self.measured_s <= TOLERANCE_S
    }
}

#[derive(Debug, Clone, Default)]
pub struct NightRecorder {
    current: Option<NightRecord>,
    last: Option<NightRecord>,
    last_tick: Option<f64>,
    link_up: bool,
    paused: bool,
}

/// Lengthen the last span while its state goes on, or begin another one.
fn extend(spans: &mut Vec<Span>, from: f64, to: f64) {
    if to <= from {
        return;
    }
    let full = spans.len() >= MAX_SPANS;
    match spans.last_mut() {
        Some(last) if from <= last.1 + 0.01 => last.1 = last.1.max(to),
        _ if !full => spans.push((from, to)),
        // Too many to list one by one; the total stays right
        Some(last) => last.1 += to - from,
        None => {}
    }
}

impl NightRecorder {
    pub fn current(&self) -> Option<&NightRecord> {
        self.current.as_ref()
    }

    /// The night that ended last.
    pub fn last(&self) -> Option<&NightRecord> {
        self.last.as_ref()
    }

    pub fn on_link(&mut self, state: ConnState) {
        self.link_up = state == ConnState::Connected;
    }

    pub fn on_pause(&mut self, paused: bool) {
        self.paused = paused;
    }

    /// Called about once a second, before and after everything else that happens at this time.
    pub fn tick(&mut self, now: f64, plan: &NightPlan) {
        let before = self.last_tick.replace(now).filter(|t| *t <= now);
        if let Some(night) = &mut self.current {
            let to = now.min(night.end);
            if let Some(before) = before
                && to > before
            {
                let from = before.max(night.from);
                if to - from > SILENCE_S {
                    extend(&mut night.silent, from, to);
                } else if !self.link_up {
                    extend(&mut night.lost, from, to);
                } else if self.paused {
                    extend(&mut night.paused, from, to);
                }
            }
            night.seen = to.max(night.seen);
            let over = match plan.inside {
                _ if plan.mode == night::MODE_OFF => true,
                // The same night, perhaps with another end
                Some((_, end)) if now < night.end || end == night.end => {
                    night.end = end;
                    false
                }
                _ => true,
            };
            if over {
                let mut night = self.current.take().expect("checked above");
                night.end = night.end.min(now);
                night.finished = true;
                self.last = Some(night);
            }
        }
        if self.current.is_none()
            && plan.mode != night::MODE_OFF
            && let Some((start, end)) = plan.inside
        {
            // Started or switched on during the night: nothing is known about the time before
            let from = match before {
                Some(b) if b <= start && now - b <= SILENCE_S => start,
                _ => now,
            };
            self.current = Some(NightRecord {
                plan: plan.clone(),
                start,
                end,
                from,
                seen: now,
                finished: false,
                samples: 0,
                energy_wh: 0.0,
                measured_s: 0.0,
                paused: Vec::new(),
                lost: Vec::new(),
                silent: Vec::new(),
                in_place: None,
                restored: None,
                events: VecDeque::new(),
            });
        }
        if let Some(night) = &mut self.current {
            night.plan = plan.clone();
        }
    }

    /// A reading, with the one before it. `paused_from` is the next suspension after that one.
    pub fn on_reading(&mut self, ts: f64, watts: f64, before: Option<(f64, f64, Acquisition)>, paused_from: f64) {
        let night = match (&mut self.current, &mut self.last) {
            (Some(n), _) => n,
            // The first reading after the end still completes the last interval of the night
            (None, Some(n)) => n,
            _ => return,
        };
        if ts >= night.start && ts < night.end {
            night.samples += 1;
        }
        let Some((t0, w0, _)) = before.filter(|(t0, _, how)| measured(*t0, *how, ts, paused_from)) else { return };
        let (a, b) = (t0.max(night.start), ts.min(night.end));
        if b <= a {
            return;
        }
        let at = |t: f64| w0 + (watts - w0) * (t - t0) / (ts - t0);
        night.energy_wh += (at(a) + at(b)) / 2.0 * (b - a) / 3600.0;
        night.measured_s += b - a;
    }

    pub fn on_event(&mut self, event: DisplayEvent) {
        let night = match (&mut self.current, &mut self.last) {
            (Some(n), _) => n,
            // The return of the owner's settings belongs to the night before it
            (None, Some(n)) if n.restored.is_none() => n,
            _ => return,
        };
        match event.kind {
            DisplayEventKind::NightInPlace => night.in_place = night.in_place.or(Some(event.at)),
            DisplayEventKind::Restored => night.restored = Some(event.at),
            _ => {}
        }
        if night.events.len() == MAX_EVENTS {
            night.events.pop_front();
        }
        night.events.push_back(event);
    }
}

/// The summary as the page shows it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SummaryText {
    /// There is a night to report about.
    pub available: bool,
    pub title: String,
    pub text: String,
    /// Name and value of each detail.
    pub facts: Vec<(String, String)>,
    /// Time and text of what happened.
    pub events: Vec<(String, String)>,
}

fn duration(s: f64) -> String {
    let min = (s / 60.0).round().max(0.0) as u64;
    match (min / 60, min % 60) {
        (0, 0) => "less than a minute".into(),
        (0, m) => format!("{m} min"),
        (h, 0) => format!("{h} h"),
        (h, m) => format!("{h} h {m:02} min"),
    }
}

/// Describe the night that ended last, or say why there is nothing to describe.
pub fn describe(rec: &NightRecorder, now: f64, zone: &AppZone, night_is_set: bool) -> SummaryText {
    let clock = |t: f64| {
        let l = zone.local(t);
        format!("{:02}:{:02}", l.hour(), l.minute())
    };
    let Some(n) = rec.last() else {
        let text = if !night_is_set {
            "There is no night to report about while the night display is set to no changes."
        } else if rec.current().is_some() {
            "The first report follows when this night is over. The app keeps it until it is closed."
        } else {
            "No information. The app was not running during the last night, or has been started again since."
        };
        return SummaryText { title: "Last night".into(), text: text.into(), ..Default::default() };
    };
    let span = |(a, b): &Span| format!("{}–{}", clock(*a), clock(*b));
    let spans = |list: &[Span]| {
        let mut s: Vec<String> = list.iter().take(3).map(span).collect();
        if list.len() > 3 {
            s.push(format!("and {} more", list.len() - 3));
        }
        s.join(", ")
    };
    let long_ago = now - n.end > 24.0 * 3600.0;
    let title = if long_ago { "Last recorded night" } else { "Last night" };

    // One or two short sentences: the plan, what came in between, the own settings
    let mut text = format!("{} – {} · ", clock(n.start), clock(n.end));
    let paused = total(&n.paused);
    let (lost, unknown) = (total(&n.lost), n.unknown_s());
    text += &if paused > 0.0 && n.plan.policy == night::BLE_STAY_DARK {
        format!("Readings paused as planned for {}.", duration(paused))
    } else if n.samples == 0 {
        "No readings.".to_string()
    } else if paused > 0.0 && n.plan.policy == night::BLE_SAMPLE {
        format!("{} readings in short samples.", n.samples)
    } else {
        format!("Power measured for {:.0}% of the night.", (n.coverage() * 100.0).floor())
    };
    if unknown > 0.0 {
        text += &format!(" No information for {}.", duration(unknown));
    }
    if !n.lost.is_empty() {
        text += &format!(" Connection lost for {}.", duration(lost));
    }
    text += &match (n.restored, n.in_place) {
        (Some(t), _) => format!(" Your own settings were back at {}.", clock(t)),
        (None, Some(_)) => " No confirmation that your own settings are back.".to_string(),
        (None, None) => " The charger did not report the night settings.".to_string(),
    };
    text += &if n.measured_s <= 0.0 {
        " No overnight energy data.".to_string()
    } else if n.measured_s < n.length_s() / 20.0 {
        format!(" Energy was measured for {} only.", duration(n.measured_s))
    } else if n.complete() {
        format!(" Energy {:.1} Wh.", n.energy_wh)
    } else {
        format!(" Energy at least {:.1} Wh.", n.energy_wh)
    };

    let mut facts: Vec<(String, String)> = Vec::new();
    let mut fact = |name: &str, value: String| facts.push((name.into(), value));
    fact("Night window", format!("{} – {} ({})", clock(n.start), clock(n.end), duration(n.length_s())));
    fact("Night display", n.plan.mode_words());
    fact("Readings", n.plan.policy_words());
    fact(
        "Night settings",
        n.in_place.map_or("not reported by the charger".into(), |t| format!("reported by the charger at {}", clock(t))),
    );
    fact(
        "Own settings",
        match (n.restored, n.in_place) {
            (Some(t), _) => format!("reported again at {}", clock(t)),
            (None, Some(_)) => "not confirmed yet".into(),
            (None, None) => "not changed, as far as known".into(),
        },
    );
    fact("Recorded samples", n.samples.to_string());
    fact("Measured time", format!("{} of {} ({:.0}%)", duration(n.measured_s), duration(n.length_s()), (n.coverage() * 100.0).floor()));
    fact("Planned pauses", if n.paused.is_empty() { "none".into() } else { duration(paused) });
    fact(
        "Connection",
        if !n.lost.is_empty() {
            format!("lost for {} ({})", duration(lost), spans(&n.lost))
        } else if unknown > 0.0 {
            "no loss seen while the app was running".into()
        } else {
            "no loss seen".into()
        },
    );
    if unknown > 0.0 {
        let mut gaps = Vec::new();
        if n.from - n.start > TOLERANCE_S {
            gaps.push((n.start, n.from));
        }
        gaps.extend_from_slice(&n.silent);
        fact("No information", format!("{} (app closed or PC asleep)", spans(&gaps)));
    }
    fact(
        "Energy",
        if n.measured_s <= 0.0 {
            "not measured".into()
        } else if n.complete() {
            format!("{:.2} Wh", n.energy_wh)
        } else {
            format!("at least {:.2} Wh, for the measured time only", n.energy_wh)
        },
    );
    fact("Screen", "not known: the charger does not report whether it is lit".into());

    let events = n.events.iter().map(|e| (clock(e.at), e.text.clone())).collect();
    SummaryText { available: true, title: title.into(), text, facts, events }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::TransportKind;

    const CLOUD: Acquisition = Acquisition { transport: TransportKind::Cloud, poll_s: 10.0 };
    const START: f64 = 22.5 * 3600.0;
    const END: f64 = 30.5 * 3600.0;

    fn plan(mode: &str, policy: &str, now: f64) -> NightPlan {
        NightPlan {
            mode: mode.into(),
            dim_level: None,
            policy: policy.into(),
            sample_min: 10,
            inside: (START..END).contains(&now).then_some((START, END)),
        }
    }

    struct Run {
        rec: NightRecorder,
        mode: &'static str,
        policy: &'static str,
        now: f64,
        before: Option<(f64, f64, Acquisition)>,
        watts: f64,
    }

    impl Run {
        fn new(mode: &'static str, policy: &'static str, from: f64) -> Self {
            let mut rec = NightRecorder::default();
            rec.on_link(ConnState::Connected);
            Self { rec, mode, policy, now: from, before: None, watts: 60.0 }
        }

        fn until(&mut self, to: f64, readings: bool) {
            while self.now < to {
                self.now += 10.0;
                self.rec.tick(self.now, &plan(self.mode, self.policy, self.now));
                if readings {
                    self.rec.on_reading(self.now, self.watts, self.before, f64::INFINITY);
                    self.before = Some((self.now, self.watts, CLOUD));
                }
            }
        }

        fn text(&self) -> SummaryText {
            describe(&self.rec, self.now, &AppZone::fixed(0, "UTC"), self.mode != night::MODE_OFF)
        }

        fn fact(&self, name: &str) -> String {
            self.text().facts.into_iter().find(|f| f.0 == name).map(|f| f.1).unwrap_or_default()
        }

        fn event(&mut self, kind: DisplayEventKind) {
            self.rec.on_event(DisplayEvent { at: self.now, kind, text: "x".into() });
        }
    }

    #[test]
    fn a_fully_measured_night_has_exact_energy() {
        let mut r = Run::new(night::MODE_DARK, night::BLE_CONTINUOUS, START - 600.0);
        r.until(START + 60.0, true);
        r.event(DisplayEventKind::NightInPlace);
        r.until(END + 100.0, true);
        r.event(DisplayEventKind::Restored);
        let n = r.rec.last().unwrap();
        assert!((n.energy_wh - 480.0).abs() < 0.01, "{}", n.energy_wh);
        assert!((n.measured_s - 8.0 * 3600.0).abs() < 0.01);
        assert!(n.complete());
        assert_eq!(n.samples, 2880);
        let t = r.text();
        assert_eq!(
            t.text,
            "22:30 – 06:30 · Power measured for 100% of the night. Your own settings were back at 06:31. Energy 480.0 Wh."
        );
        assert_eq!(r.fact("Connection"), "no loss seen");
        assert!(r.fact("Screen").starts_with("not known"));
    }

    #[test]
    fn a_dark_night_has_no_energy_and_never_zero() {
        let mut r = Run::new(night::MODE_DARK, night::BLE_STAY_DARK, START - 600.0);
        r.until(START, true);
        r.before = None;
        r.rec.on_pause(true);
        r.event(DisplayEventKind::NightInPlace);
        r.until(END, false);
        r.rec.on_pause(false);
        r.until(END + 60.0, true);
        r.event(DisplayEventKind::Restored);
        let t = r.text();
        assert_eq!(
            t.text,
            "22:30 – 06:30 · Readings paused as planned for 8 h. Your own settings were back at 06:31. No overnight energy data."
        );
        assert_eq!(r.fact("Energy"), "not measured");
        assert_eq!(r.fact("Planned pauses"), "8 h");
        let all = format!("{t:?}").to_lowercase();
        assert!(!all.contains("0.0 wh") && !all.contains("was dark") && !all.contains("uninterrupted"), "{all}");
    }

    #[test]
    fn losses_sleep_and_a_late_start_are_told_apart() {
        let mut r = Run::new(night::MODE_CLOCK, night::BLE_STAY_DARK, START + 3600.0);
        r.until(START + 2.0 * 3600.0, true);
        r.rec.on_link(ConnState::Reconnecting);
        r.until(START + 2.5 * 3600.0, false);
        r.rec.on_link(ConnState::Connected);
        r.until(START + 3.0 * 3600.0, true);
        r.now += 7200.0; // the PC sleeps
        r.until(END + 20.0, true);
        let n = r.rec.last().unwrap();
        assert_eq!(n.lost, [(START + 7200.0, START + 9000.0)]);
        assert_eq!(n.silent.len(), 1);
        assert!((n.unknown_s() - 10810.0).abs() < 30.0, "{}", n.unknown_s());
        assert!(!n.complete());
        assert_eq!(r.fact("Connection"), "lost for 30 min (00:30–01:00)");
        assert_eq!(r.fact("No information"), "22:30–23:30, 01:30–03:30 (app closed or PC asleep)");
        assert!(r.fact("Energy").starts_with("at least 269."), "{}", r.fact("Energy"));
        assert!(r.text().text.contains("No information for 3 h"), "{}", r.text().text);
        assert!(r.text().text.contains("did not report the night settings"));
    }

    #[test]
    fn a_long_gap_between_readings_is_not_measured() {
        let mut r = Run::new(night::MODE_CLOCK, night::BLE_STAY_DARK, START - 60.0);
        r.until(START + 3600.0, true);
        r.until(START + 3700.0, false); // connected, but nothing arrives
        r.until(START + 7200.0, true);
        assert!((r.rec.current().unwrap().measured_s - 7090.0).abs() < 1.0);
        // The same with a planned pause in between, however short
        let mut rec = r.rec.clone();
        let m = rec.current().unwrap().measured_s;
        rec.on_reading(r.now + 10.0, 60.0, r.before, r.now + 5.0);
        assert_eq!(rec.current().unwrap().measured_s, m);
    }

    #[test]
    fn without_a_record_the_reason_is_given() {
        let mut r = Run::new(night::MODE_OFF, night::BLE_STAY_DARK, START - 60.0);
        r.until(END + 60.0, true);
        assert!(r.rec.last().is_none() && !r.text().available);
        assert!(r.text().text.contains("no changes"));
        let mut r = Run::new(night::MODE_DARK, night::BLE_STAY_DARK, END + 3600.0);
        r.until(END + 7200.0, true);
        assert!(r.text().text.starts_with("No information. The app was not running"));
        let mut r = Run::new(night::MODE_DARK, night::BLE_STAY_DARK, START - 60.0);
        r.until(START + 60.0, true);
        assert!(r.text().text.starts_with("The first report follows"));
    }

    #[test]
    fn switching_the_night_off_ends_its_record() {
        let mut r = Run::new(night::MODE_DARK, night::BLE_STAY_DARK, START - 60.0);
        r.until(START + 3600.0, true);
        r.mode = night::MODE_OFF;
        r.until(START + 3700.0, true);
        let n = r.rec.last().unwrap();
        assert!(n.finished && (n.end - (START + 3610.0)).abs() < 11.0);
        for i in 0..100 {
            r.rec.on_event(DisplayEvent { at: f64::from(i), kind: DisplayEventKind::Problem, text: String::new() });
        }
        assert_eq!(r.rec.last().unwrap().events.len(), MAX_EVENTS);
    }
}
