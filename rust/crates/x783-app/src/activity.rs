//! Chronological activity log: a bounded in-memory list for the UI and a compact file for review
//! after the fact (e.g. what was sent during a night). Every line is scrubbed on entry.

use std::collections::VecDeque;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use x783_core::logsafe;

use crate::power_viz::overview::time_label;

const MAX_ENTRIES: usize = 500;
/// Routine telemetry may not push state changes and errors out of the list.
const MAX_TELEMETRY: usize = 120;
const MAX_ERRORS: usize = 8;
const MAX_FILE_BYTES: u64 = 1_000_000;
pub const FILE_NAME: &str = "dashboard-native.log";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Telemetry,
    Rx,
    Tx,
    Error,
    Event,
}

fn classify(line: &str) -> Kind {
    let l = line.trim_start_matches("BLE ");
    if (l.starts_with("RX") || l.starts_with("TX")) && l.contains("AA 06") {
        return Kind::Telemetry;
    }
    let low = l.to_ascii_lowercase();
    if ["[failed]", "crc mismatch", "[unknown]", "error", "watchdog", "refused", "uncertain", "could not", "did not"]
        .iter()
        .any(|w| low.contains(w))
    {
        Kind::Error
    } else if l.starts_with("RX") {
        Kind::Rx
    } else if l.starts_with("TX") {
        Kind::Tx
    } else {
        Kind::Event
    }
}

#[derive(Debug, Clone)]
pub struct Entry {
    pub at: f64,
    pub kind: Kind,
    pub text: String,
}

impl Entry {
    fn line(&self) -> String {
        format!("{}  {}", time_label(self.at, true), self.text)
    }
}

#[derive(Default)]
pub struct ActivityLog {
    entries: VecDeque<Entry>,
    errors: VecDeque<Entry>,
    pub rx: u64,
    pub tx: u64,
    /// While paused the view keeps this text; collection continues underneath.
    frozen: Option<String>,
    file: Option<PathBuf>,
    unwritten_telemetry: u32,
}

impl ActivityLog {
    /// `dir` enables the file; `None` keeps the log in memory (simulation, self-test).
    pub fn new(dir: Option<PathBuf>) -> Self {
        Self {
            file: dir.map(|d| d.join(FILE_NAME)),
            ..Self::default()
        }
    }

    pub fn push(&mut self, line: &str, at: f64) {
        let entry = Entry {
            at,
            kind: classify(line),
            text: logsafe::scrub(line),
        };
        match entry.kind {
            Kind::Rx => self.rx += 1,
            Kind::Tx => self.tx += 1,
            Kind::Telemetry if entry.text.contains("TX") => self.tx += 1,
            Kind::Telemetry => self.rx += 1,
            Kind::Error => {
                if self.errors.len() == MAX_ERRORS {
                    self.errors.pop_front();
                }
                self.errors.push_back(entry.clone());
            }
            Kind::Event => {}
        }
        self.write(&entry);
        self.entries.push_back(entry);
        if self.entries.iter().filter(|e| e.kind == Kind::Telemetry).count() > MAX_TELEMETRY
            && let Some(i) = self.entries.iter().position(|e| e.kind == Kind::Telemetry)
        {
            self.entries.remove(i);
        }
        if self.entries.len() > MAX_ENTRIES {
            self.entries.pop_front();
        }
    }

    /// Newest first, so new lines are visible without scrolling.
    pub fn view_text(&self) -> String {
        self.frozen.clone().unwrap_or_else(|| self.newest_first())
    }

    fn newest_first(&self) -> String {
        self.entries.iter().rev().map(Entry::line).collect::<Vec<_>>().join("\n")
    }

    pub fn paused(&self) -> bool {
        self.frozen.is_some()
    }

    pub fn toggle_pause(&mut self) {
        self.frozen = match self.frozen {
            Some(_) => None,
            None => Some(self.newest_first()),
        };
    }

    /// Empty the view. Recent errors and counters stay in the diagnostic report.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.frozen = None;
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn error_lines(&self) -> Vec<String> {
        self.errors.iter().rev().map(Entry::line).collect()
    }

    /// Port readings are only counted in the file: one summary line before the next other event.
    fn write(&mut self, e: &Entry) {
        if self.file.is_none() {
            return;
        }
        if e.kind == Kind::Telemetry {
            self.unwritten_telemetry += u32::from(!e.text.contains("TX"));
            if self.unwritten_telemetry < 360 {
                return;
            }
        }
        let mut text = String::new();
        let day = jiff::Timestamp::from_second(e.at as i64)
            .map(|t| jiff::tz::TimeZone::system().to_datetime(t).date().to_string())
            .unwrap_or_default();
        if self.unwritten_telemetry > 0 {
            text = format!("{day} {}  ({} power readings received)\n", time_label(e.at, true), self.unwritten_telemetry);
            self.unwritten_telemetry = 0;
        }
        if e.kind != Kind::Telemetry {
            text.push_str(&format!("{day} {}\n", e.line()));
        }
        // Logging must never disturb monitoring: on any I/O error the line is simply not written.
        let _ = self.append(&text);
    }

    fn append(&self, text: &str) -> std::io::Result<()> {
        let Some(path) = &self.file else { return Ok(()) };
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        if fs::metadata(path).is_ok_and(|m| m.len() > MAX_FILE_BYTES) {
            let old = path.with_extension("1.log");
            let _ = fs::remove_file(&old);
            fs::rename(path, old)?;
        }
        let mut f: File = OpenOptions::new().create(true).append(true).open(path)?;
        f.write_all(text.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn telemetry_never_pushes_out_events_and_pause_keeps_collecting() {
        let mut log = ActivityLog::default();
        log.push("STATE Connected", 1.0);
        for i in 0..2000 {
            log.push("RX AA 06 (63B)", 2.0 + f64::from(i));
        }
        assert!(log.view_text().contains("STATE Connected"));
        assert_eq!(log.len(), MAX_TELEMETRY + 1);
        assert_eq!(log.rx, 2000);
        log.toggle_pause();
        let frozen = log.view_text();
        log.push("WRITE timer [failed] no answer", 3000.0);
        assert_eq!(log.view_text(), frozen);
        log.toggle_pause();
        assert!(log.view_text().starts_with(&time_label(3000.0, true)));
        log.clear();
        assert!(log.view_text().is_empty());
        assert_eq!(log.error_lines().len(), 1, "errors survive clearing the view");
    }

    #[test]
    fn file_counts_readings_and_keeps_events() {
        let tmp = tempfile::tempdir().unwrap();
        let mut log = ActivityLog::new(Some(tmp.path().to_path_buf()));
        for i in 0..5 {
            log.push("RX AA 06 (63B)  1.0 W", f64::from(i));
        }
        log.push("POLICY night monitoring: dark · C0:FF:EE:12:34:56", 6.0);
        let text = fs::read_to_string(tmp.path().join(FILE_NAME)).unwrap();
        assert!(text.contains("(5 power readings received)"));
        assert!(text.contains("POLICY night monitoring: dark · <mac>"));
        assert_eq!(text.lines().count(), 2);
    }
}
