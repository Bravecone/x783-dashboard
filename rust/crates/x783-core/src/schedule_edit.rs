//! Rules for editing the brightness schedule, the night window and the time zone, with the messages of
//! `desktop/x783_dashboard/ui/dialogs.py`. Nothing here evaluates a schedule: that is [`crate::brightness`].

use jiff::tz::TimeZone;
use x783_protocol::BRIGHTNESS_APP_LEVELS;

use crate::brightness::{Entry, MAX_ENTRIES, parse_time};

/// Why the settings cannot be saved, and the entry it is about.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditError {
    pub row: Option<usize>,
    pub text: String,
}

impl EditError {
    fn new(row: Option<usize>, text: impl Into<String>) -> Self {
        Self { row, text: text.into() }
    }
}

/// Check entries as they were typed. The result is sorted by time.
pub fn check_entries(rows: &[(String, u8)], enabled: bool) -> Result<Vec<Entry>, EditError> {
    if rows.is_empty() && enabled {
        return Err(EditError::new(None, "Add at least one time, or switch the schedule off."));
    }
    if rows.len() > MAX_ENTRIES {
        return Err(EditError::new(Some(MAX_ENTRIES), format!("At most {MAX_ENTRIES} times are possible.")));
    }
    let mut out: Vec<Entry> = Vec::with_capacity(rows.len());
    for (i, (time, level)) in rows.iter().enumerate() {
        let Some(minute) = parse_time(time) else {
            return Err(EditError::new(Some(i), format!("“{}” is not a time. Use hours and minutes, such as 06:30.", time.trim())));
        };
        if !BRIGHTNESS_APP_LEVELS.contains(level) {
            return Err(EditError::new(Some(i), format!("The charger has no brightness level of {level}%.")));
        }
        if out.iter().any(|e| e.minute == minute) {
            let time = Entry { minute, level: 0 }.time_text();
            return Err(EditError::new(Some(i), format!("Two entries have the same time ({time}).")));
        }
        out.push(Entry { minute, level: *level });
    }
    out.sort();
    Ok(out)
}

/// The entry that *Add time* suggests: an hour after the last one, or the next time that is still free.
pub fn suggested_entry(entries: &[Entry]) -> Option<Entry> {
    if entries.len() >= MAX_ENTRIES {
        return None;
    }
    let last = entries.iter().map(|e| e.minute).max();
    let first = last.map_or(8 * 60, |m| (m + 60) % 1440);
    (0..1440u16)
        .map(|i| (first + i * 15) % 1440)
        .find(|minute| entries.iter().all(|e| e.minute != *minute))
        .map(|minute| Entry { minute, level: 60 })
}

pub fn check_window(start: &str, end: &str) -> Result<(u16, u16), EditError> {
    let minute = |row, text: &str| {
        parse_time(text).ok_or_else(|| {
            EditError::new(Some(row), format!("“{}” is not a time. Use hours and minutes, such as 22:30.", text.trim()))
        })
    };
    let (start, end) = (minute(0, start)?, minute(1, end)?);
    if start == end {
        return Err(EditError::new(Some(1), "The night window needs different start and end times."));
    }
    Ok((start, end))
}

/// The saved name of a time zone. Empty means that of Windows.
pub fn check_zone(name: &str) -> Result<String, EditError> {
    let name = name.trim();
    if name.is_empty() || matches!(name.to_ascii_lowercase().as_str(), "system" | "windows") {
        return Ok(String::new());
    }
    match TimeZone::get(name) {
        Ok(tz) => Ok(tz.iana_name().unwrap_or(name).to_string()),
        Err(_) => Err(EditError::new(None, format!("Unknown time zone “{name}”. Use a name such as Europe/Berlin."))),
    }
}

/// Known time zones that contain every word of `search`, at most `limit`.
pub fn find_zones(search: &str, limit: usize) -> Vec<String> {
    let words: Vec<String> =
        search.to_lowercase().replace('_', " ").split_whitespace().map(str::to_string).collect();
    let mut names: Vec<String> = jiff::tz::db()
        .available()
        .map(|n| n.to_string())
        .filter(|n| n.contains('/') && !n.starts_with("Etc/"))
        .filter(|n| {
            let plain = n.to_lowercase().replace('_', " ");
            words.iter().all(|w| plain.contains(w.as_str()))
        })
        .collect();
    names.sort();
    names.truncate(limit);
    names
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(list: &[(&str, u8)]) -> Vec<(String, u8)> {
        list.iter().map(|(t, l)| (t.to_string(), *l)).collect()
    }

    #[test]
    fn entries_are_checked_and_sorted() {
        let ok = check_entries(&rows(&[("22:30", 20), (" 6:05 ", 60)]), true).unwrap();
        assert_eq!(ok, [Entry { minute: 365, level: 60 }, Entry { minute: 1350, level: 20 }]);
        assert_eq!(check_entries(&[], false), Ok(Vec::new()));
        assert_eq!(check_entries(&[], true).unwrap_err().row, None);
        let twice = check_entries(&rows(&[("06:30", 20), ("6:30", 40)]), true).unwrap_err();
        assert_eq!((twice.row, twice.text.as_str()), (Some(1), "Two entries have the same time (06:30)."));
        for bad in ["", "24:00", "12:60", "noon", "1:2:3", "-1:00"] {
            assert_eq!(check_entries(&rows(&[("06:00", 20), (bad, 20)]), true).unwrap_err().row, Some(1), "{bad}");
        }
        assert_eq!(check_entries(&rows(&[("06:00", 50)]), true).unwrap_err().row, Some(0));
        let many: Vec<_> = (0..13).map(|h| (format!("{h}:00"), 20)).collect();
        assert!(check_entries(&many[..12], true).is_ok());
        assert_eq!(check_entries(&many, true).unwrap_err().row, Some(12));
    }

    #[test]
    fn a_new_entry_never_collides() {
        let mut list = Vec::new();
        while let Some(e) = suggested_entry(&list) {
            assert!(!list.iter().any(|x: &Entry| x.minute == e.minute));
            list.push(e);
        }
        assert_eq!(list.len(), MAX_ENTRIES);
        let late = [Entry { minute: 0, level: 20 }, Entry { minute: 23 * 60, level: 20 }];
        assert_eq!(suggested_entry(&late).unwrap().minute, 15, "midnight is taken");
    }

    #[test]
    fn windows_and_zones_are_checked() {
        assert_eq!(check_window("22:30", "06:30"), Ok((1350, 390)));
        assert_eq!(check_window("22:30", "22:30").unwrap_err().text, "The night window needs different start and end times.");
        assert_eq!(check_window("x", "06:30").unwrap_err().row, Some(0));
        assert_eq!(check_window("22:30", "").unwrap_err().row, Some(1));
        for own in ["", " ", "system", "Windows"] {
            assert_eq!(check_zone(own), Ok(String::new()));
        }
        assert_eq!(check_zone(" Europe/Berlin "), Ok("Europe/Berlin".into()));
        assert!(check_zone("Mars/Base").unwrap_err().text.starts_with("Unknown time zone “Mars/Base”"));
        assert_eq!(find_zones("new york", 5), ["America/New_York"]);
        assert_eq!(find_zones("europe", 3).len(), 3);
        assert!(find_zones("nowhere at all", 5).is_empty());
    }
}
