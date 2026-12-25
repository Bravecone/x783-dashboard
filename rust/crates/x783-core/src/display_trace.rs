//! Bounded JSONL display-wake diagnostic trace writer.
//!
//! Exact behavioural port of `desktop/x783_dashboard/display_trace.py`.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;

use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};
use x783_protocol::{SOF_NOTIFY, SOF_QUERY, SOF_SET};

pub const DEFAULT_DURATION_S: f64 = 10.0 * 60.0;
pub const MAX_DURATION_S: f64 = 30.0 * 60.0;
pub const MAX_EVENTS: usize = 20_000;
pub const MAX_BYTES: usize = 4_000_000;

pub const MARK_LIT: &str = "screen lit up";
pub const MARK_DARK: &str = "screen went dark";
pub const MARK_CLOCK: &str = "charger clock reading";
pub const MARK_NOTE: &str = "note";

/// Classify a hex-encoded wire frame as `(sof, cmd, "read" | "write" | "notify" | "other")`.
pub fn classify_frame(hex_str: &str) -> (Option<u8>, Option<u8>, &'static str) {
    let Ok(raw) = hex::decode(hex_str) else {
        return (None, None, "other");
    };
    if raw.len() < 2 {
        return (None, None, "other");
    }
    let kind = match raw[0] {
        SOF_QUERY => "read",
        SOF_SET => "write",
        SOF_NOTIFY => "notify",
        _ => "other",
    };
    (Some(raw[0]), Some(raw[1]), kind)
}

pub fn frame_label(sof: Option<u8>, cmd: Option<u8>) -> String {
    match (sof, cmd) {
        (Some(s), Some(c)) => format!("{s:02X} {c:02X}"),
        _ => "?".into(),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SentStat {
    pub count: usize,
    pub median_interval_s: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TraceSummary {
    pub duration_s: f64,
    pub events: usize,
    pub sent: BTreeMap<String, SentStat>,
    pub marks: usize,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub lit_marks_seconds_after_last_tx: Vec<f64>,
}

/// Bounded owner-started JSONL wake trace.
#[derive(Debug)]
pub struct DisplayTrace {
    pub folder: PathBuf,
    file: Option<File>,
    pub path: Option<PathBuf>,
    pub started_at: Option<f64>,
    pub ends_at: Option<f64>,
    pub events: usize,
    pub bytes: usize,
    pub stop_reason: String,
    tx: BTreeMap<String, Vec<f64>>,
    last_tx: Option<(f64, String, &'static str)>,
    marks: Vec<serde_json::Value>,
    pub last_summary: Option<TraceSummary>,
}

impl DisplayTrace {
    pub fn new(folder: impl Into<PathBuf>) -> Self {
        Self {
            folder: folder.into(),
            file: None,
            path: None,
            started_at: None,
            ends_at: None,
            events: 0,
            bytes: 0,
            stop_reason: String::new(),
            tx: BTreeMap::new(),
            last_tx: None,
            marks: Vec::new(),
            last_summary: None,
        }
    }

    pub fn active(&self) -> bool {
        self.file.is_some()
    }

    pub fn start(
        &mut self,
        duration_s: f64,
        context: serde_json::Map<String, serde_json::Value>,
        now: f64,
    ) -> std::io::Result<PathBuf> {
        if self.active() {
            self.stop("restarted", now);
        }
        let duration = duration_s.clamp(30.0, MAX_DURATION_S);
        fs::create_dir_all(&self.folder)?;
        let ts = Timestamp::from_second(now.floor() as i64).unwrap_or(Timestamp::UNIX_EPOCH);
        let dt = TimeZone::system().to_datetime(ts);
        let name = format!(
            "display-trace-{:04}{:02}{:02}-{:02}{:02}{:02}.jsonl",
            dt.year(),
            dt.month(),
            dt.day(),
            dt.hour(),
            dt.minute(),
            dt.second()
        );
        let path = self.folder.join(name);
        let file = OpenOptions::new().create(true).append(true).open(&path)?;
        self.file = Some(file);
        self.path = Some(path.clone());
        self.started_at = Some(now);
        self.ends_at = Some(now + duration);
        self.events = 0;
        self.bytes = 0;
        self.stop_reason.clear();
        self.tx.clear();
        self.last_tx = None;
        self.marks.clear();

        let mut rec = context;
        rec.insert("ev".into(), "note".into());
        rec.insert("what".into(), "trace started".into());
        rec.insert("duration_s".into(), duration.into());
        self.write_record(rec, now, false);
        Ok(path)
    }

    pub fn stop(&mut self, reason: &str, now: f64) -> Option<TraceSummary> {
        if !self.active() {
            return None;
        }
        let summary = self.summary(now);
        let mut rec = serde_json::Map::new();
        rec.insert("ev".into(), "note".into());
        rec.insert("what".into(), "trace stopped".into());
        rec.insert("reason".into(), reason.into());
        rec.insert(
            "summary".into(),
            serde_json::to_value(&summary).unwrap_or(serde_json::Value::Null),
        );
        self.write_record(rec, now, true);
        self.file = None;
        self.stop_reason = reason.to_string();
        self.last_summary = Some(summary.clone());
        Some(summary)
    }

    pub fn check(&mut self, now: f64) {
        if self.active() && self.ends_at.is_some_and(|e| now >= e) {
            self.stop("duration reached", now);
        }
    }

    pub fn frame(&mut self, direction: &str, hex_str: &str, note: &str, ts: f64, transport: &str) {
        if !self.active() {
            return;
        }
        let (sof, cmd, kind) = classify_frame(hex_str);
        let label = frame_label(sof, cmd);
        let mut rec = serde_json::Map::new();
        rec.insert("ev".into(), direction.into());
        rec.insert("frame".into(), label.clone().into());
        rec.insert("kind".into(), kind.into());
        rec.insert("note".into(), note.into());
        if !transport.is_empty() {
            rec.insert("transport".into(), transport.into());
        }
        if direction == "tx" {
            rec.insert("hex".into(), hex_str.to_ascii_lowercase().into());
            self.tx.entry(label.clone()).or_default().push(ts);
            self.last_tx = Some((ts, label, kind));
        } else if matches!((sof, cmd), (Some(SOF_QUERY), Some(0x01 | 0x06)))
            || sof == Some(SOF_SET)
        {
            rec.insert("hex".into(), hex_str.to_ascii_lowercase().into());
        } else {
            rec.insert("length".into(), (hex_str.len() / 2).into());
        }
        self.write_record(rec, ts, false);
    }

    pub fn status(&mut self, state: &str, detail: &str, now: f64) {
        if !self.active() {
            return;
        }
        let mut rec = serde_json::Map::new();
        rec.insert("ev".into(), "status".into());
        rec.insert("state".into(), state.into());
        rec.insert("detail".into(), detail.into());
        self.write_record(rec, now, false);
    }

    pub fn request(&mut self, origin: &str, kind: &str, value: &str, now: f64) {
        if !self.active() {
            return;
        }
        let mut rec = serde_json::Map::new();
        rec.insert("ev".into(), "request".into());
        rec.insert("origin".into(), origin.into());
        rec.insert("kind".into(), kind.into());
        rec.insert("value".into(), value.into());
        self.write_record(rec, now, false);
    }

    pub fn note(
        &mut self,
        what: &str,
        extra: serde_json::Map<String, serde_json::Value>,
        now: f64,
    ) {
        if !self.active() {
            return;
        }
        let mut rec = extra;
        rec.insert("ev".into(), "note".into());
        rec.insert("what".into(), what.into());
        self.write_record(rec, now, false);
    }

    pub fn mark(
        &mut self,
        what: &str,
        extra: serde_json::Map<String, serde_json::Value>,
        now: f64,
    ) -> Option<serde_json::Value> {
        if !self.active() {
            return None;
        }
        let mut rec = extra;
        rec.insert("ev".into(), "mark".into());
        rec.insert("what".into(), what.into());
        if let Some((tx_t, ref frame, kind)) = self.last_tx {
            let secs = ((now - tx_t) * 1000.0).round() / 1000.0;
            rec.insert(
                "last_tx".into(),
                serde_json::json!({
                    "frame": frame,
                    "kind": kind,
                    "seconds_before": secs,
                }),
            );
        }
        let val = serde_json::Value::Object(rec.clone());
        self.marks.push(val.clone());
        self.write_record(rec, now, false);
        Some(val)
    }

    /// Record a charger clock observation (`HH:MM` or `HH:MM:SS`) with across-midnight difference.
    pub fn clock_reading(
        &mut self,
        shown: &str,
        local_now: DateTime,
        now: f64,
    ) -> Result<Option<serde_json::Value>, &'static str> {
        let parts: Vec<i32> = shown
            .trim()
            .split(':')
            .map(|p| p.parse::<i32>().map_err(|_| "enter the time as HH:MM or HH:MM:SS"))
            .collect::<Result<_, _>>()?;
        if !(2..=3).contains(&parts.len())
            || !(0..=23).contains(&parts[0])
            || !(0..=59).contains(&parts[1])
            || (parts.len() == 3 && !(0..=59).contains(&parts[2]))
        {
            return Err("enter the time as HH:MM or HH:MM:SS");
        }
        let seen_s = parts[0] * 3600 + parts[1] * 60 + if parts.len() == 3 { parts[2] } else { 0 };
        let pc_s = i32::from(local_now.hour()) * 3600
            + i32::from(local_now.minute()) * 60
            + i32::from(local_now.second());
        let mut diff = seen_s - pc_s;
        if diff > 12 * 3600 {
            diff -= 86400;
        } else if diff < -12 * 3600 {
            diff += 86400;
        }
        let mut extra = serde_json::Map::new();
        extra.insert("shown".into(), shown.trim().into());
        extra.insert(
            "pc".into(),
            format!(
                "{:02}:{:02}:{:02}",
                local_now.hour(),
                local_now.minute(),
                local_now.second()
            )
            .into(),
        );
        extra.insert("difference_s".into(), diff.into());
        extra.insert(
            "resolution".into(),
            (if parts.len() == 2 { "minutes" } else { "seconds" }).into(),
        );
        Ok(self.mark(MARK_CLOCK, extra, now))
    }

    pub fn summary(&self, now: f64) -> TraceSummary {
        let duration_s = self
            .started_at
            .map_or(0.0, |s| ((now - s) * 10.0).round() / 10.0);
        let mut sent = BTreeMap::new();
        for (label, times) in &self.tx {
            let mut gaps: Vec<f64> = times.windows(2).map(|w| w[1] - w[0]).collect();
            gaps.sort_by(f64::total_cmp);
            let median = if gaps.is_empty() {
                None
            } else {
                let mid = gaps.len() / 2;
                let m = if gaps.len() % 2 == 1 {
                    gaps[mid]
                } else {
                    (gaps[mid - 1] + gaps[mid]) / 2.0
                };
                Some((m * 100.0).round() / 100.0)
            };
            sent.insert(
                label.clone(),
                SentStat {
                    count: times.len(),
                    median_interval_s: median,
                },
            );
        }
        let lit_marks = self
            .marks
            .iter()
            .filter_map(|m| {
                if m.get("what").and_then(|v| v.as_str()) == Some(MARK_LIT) {
                    m.get("last_tx")
                        .and_then(|lt| lt.get("seconds_before"))
                        .and_then(|v| v.as_f64())
                } else {
                    None
                }
            })
            .collect();
        TraceSummary {
            duration_s,
            events: self.events,
            sent,
            marks: self.marks.len(),
            lit_marks_seconds_after_last_tx: lit_marks,
        }
    }

    pub fn describe(summary: Option<&TraceSummary>) -> String {
        let Some(s) = summary else {
            return "no trace".into();
        };
        let sent = if s.sent.is_empty() {
            "nothing sent".to_string()
        } else {
            s.sent
                .iter()
                .map(|(k, v)| match v.median_interval_s {
                    Some(m) => format!("{k} ×{} every {m} s", v.count),
                    None => format!("{k} ×{}", v.count),
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        format!(
            "{:.0} s, {} events; sent: {sent}; {} observation(s)",
            s.duration_s, s.events, s.marks
        )
    }

    fn write_record(
        &mut self,
        mut rec: serde_json::Map<String, serde_json::Value>,
        ts: f64,
        force: bool,
    ) {
        if self.file.is_none() {
            return;
        }
        let secs = ts.floor() as i64;
        let ms = ((ts - (secs as f64)) * 1000.0).round().clamp(0.0, 999.0) as i32;
        let dt = TimeZone::system().to_datetime(
            Timestamp::from_second(secs).unwrap_or(Timestamp::UNIX_EPOCH),
        );
        rec.insert("t".into(), (((ts * 1000.0).round()) / 1000.0).into());
        rec.insert(
            "local".into(),
            format!(
                "{:02}:{:02}:{:02}.{:03}",
                dt.hour(),
                dt.minute(),
                dt.second(),
                ms
            )
            .into(),
        );
        let line = format!(
            "{}\n",
            serde_json::to_string(&serde_json::Value::Object(rec)).unwrap_or_default()
        );
        if !force && (self.events >= MAX_EVENTS || self.bytes + line.len() > MAX_BYTES) {
            self.stop("size limit reached", ts);
            return;
        }
        let write_err = if let Some(ref mut f) = self.file {
            f.write_all(line.as_bytes()).and_then(|_| f.flush()).err()
        } else {
            None
        };
        self.events += 1;
        self.bytes += line.len();
        if let Some(err) = write_err {
            self.stop(&format!("write failed: {err}"), ts);
        }
    }
}
