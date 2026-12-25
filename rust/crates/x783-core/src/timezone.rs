//! Pure-Rust time-zone abstraction replacing Python's Qt `QTimeZone` dependency.
//!
//! Uses `jiff` with bundled IANA TZDB on Windows (`Disambiguation::Compatible`), which matches
//! Qt's DST rules:
//! - Spring-forward gaps resolve forward (`02:30` on spring-forward day becomes `03:30`).
//! - Fall-back ambiguous hours use the first occurrence.
//! - Empty timezone name selects the current OS system time zone.

use jiff::Timestamp;
use jiff::civil::{Date, DateTime};
use jiff::tz::{Offset, TimeZone};

/// Time zone used by brightness schedules, night windows, and `SET 06` clock formatting.
#[derive(Debug, Clone)]
pub struct AppZone {
    tz: TimeZone,
    pub name: String,
    pub valid: bool,
    pub system: bool,
}

impl AppZone {
    /// Resolve an IANA name, or the OS system time zone when `name` is empty/whitespace.
    /// Unknown names fall back to the system time zone with `valid = false`.
    pub fn resolve(name: &str) -> Self {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            let tz = TimeZone::system();
            let resolved_name = tz.iana_name().unwrap_or("UTC").to_string();
            return Self {
                tz,
                name: resolved_name,
                valid: true,
                system: true,
            };
        }
        match TimeZone::get(trimmed) {
            Ok(tz) => Self {
                tz,
                name: trimmed.to_string(),
                valid: true,
                system: false,
            },
            Err(_) => {
                let tz = TimeZone::system();
                let resolved_name = tz.iana_name().unwrap_or("UTC").to_string();
                Self {
                    tz,
                    name: resolved_name,
                    valid: false,
                    system: false,
                }
            }
        }
    }

    /// Fixed UTC offset without DST (deterministic tests & fallback).
    pub fn fixed(offset_minutes: i32, name: impl Into<String>) -> Self {
        let off = Offset::from_seconds(offset_minutes * 60).unwrap_or(Offset::UTC);
        Self {
            tz: TimeZone::fixed(off),
            name: name.into(),
            valid: true,
            system: false,
        }
    }

    /// Convert Unix epoch seconds to naive local `DateTime` (truncated to whole seconds).
    pub fn local(&self, epoch_s: f64) -> DateTime {
        let whole_s = epoch_s.floor() as i64;
        let ts = Timestamp::from_second(whole_s).unwrap_or(Timestamp::UNIX_EPOCH);
        let dt = self.tz.to_datetime(ts);
        DateTime::new(
            dt.year(),
            dt.month(),
            dt.day(),
            dt.hour(),
            dt.minute(),
            dt.second(),
            0,
        )
        .unwrap_or(dt)
    }

    /// Convert a local calendar `day` + `minute` (`0..1440`) into Unix epoch seconds.
    /// Uses `Disambiguation::Compatible` (spring gap shifts forward, fall overlap picks first).
    pub fn instant(&self, day: Date, minute: u16) -> f64 {
        let h = (minute / 60) as i8;
        let m = (minute % 60) as i8;
        let naive = day.at(h, m, 0, 0);
        match self.tz.to_timestamp(naive) {
            Ok(ts) => ts.as_second() as f64,
            Err(_) => 0.0,
        }
    }

    /// UTC offset in minutes east of UTC at `epoch_s`.
    pub fn utc_offset_minutes(&self, epoch_s: f64) -> i32 {
        let whole_s = epoch_s.floor() as i64;
        let ts = Timestamp::from_second(whole_s).unwrap_or(Timestamp::UNIX_EPOCH);
        self.tz.to_offset(ts).seconds() / 60
    }

    /// Format a timestamp relative to `now` (`HH:MM`, `HH:MM tomorrow`, or `Mon HH:MM`).
    pub fn format_relative_time(&self, t: f64, now: f64) -> String {
        let local = self.local(t);
        let today = self.local(now).date();
        let days = local.date().since(today).map(|s| s.get_days()).unwrap_or(0);
        let hm = format!("{:02}:{:02}", local.hour(), local.minute());
        if days == 0 {
            hm
        } else if days == 1 {
            format!("{hm} tomorrow")
        } else {
            let wd = match local.weekday() {
                jiff::civil::Weekday::Monday => "Mon",
                jiff::civil::Weekday::Tuesday => "Tue",
                jiff::civil::Weekday::Wednesday => "Wed",
                jiff::civil::Weekday::Thursday => "Thu",
                jiff::civil::Weekday::Friday => "Fri",
                jiff::civil::Weekday::Saturday => "Sat",
                jiff::civil::Weekday::Sunday => "Sun",
            };
            format!("{wd} {hm}")
        }
    }
}

/// Read the live Windows OS UTC offset in minutes east of UTC via `GetTimeZoneInformation`.
/// Returns `None` on non-Windows or if the OS call fails.
#[cfg(windows)]
pub fn windows_offset_minutes() -> Option<i32> {
    use windows_sys::Win32::System::Time::{
        GetTimeZoneInformation, TIME_ZONE_ID_INVALID, TIME_ZONE_INFORMATION,
    };
    const TIME_ZONE_ID_DAYLIGHT: u32 = 2;

    let mut info: TIME_ZONE_INFORMATION = unsafe { std::mem::zeroed() };
    let ident = unsafe { GetTimeZoneInformation(&mut info) };
    if ident == TIME_ZONE_ID_INVALID {
        return None;
    }
    let extra = if ident == TIME_ZONE_ID_DAYLIGHT {
        info.DaylightBias
    } else {
        info.StandardBias
    };
    Some(-(info.Bias + extra))
}

#[cfg(not(windows))]
pub fn windows_offset_minutes() -> Option<i32> {
    None
}

/// Current OS UTC offset in minutes east of UTC at `now` (prefers live Windows `GetTimeZoneInformation`).
pub fn system_utc_offset_minutes(now: f64) -> i32 {
    if let Some(off) = windows_offset_minutes() {
        return off;
    }
    AppZone::resolve("").utc_offset_minutes(now)
}
