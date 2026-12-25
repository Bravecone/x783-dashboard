//! Cloud transition diagnostics matching `desktop/x783_dashboard/cloud_diag.py`.
//!
//! Emits concise scrubbed `"cloud-diag: ..."` transition lines, de-duplicating repeated
//! incident errors and capping offline reminders to `STILL_OFFLINE_EVERY_S = 600 s`.

use std::collections::VecDeque;

use x783_core::logsafe;

pub const WRITE_WINDOW_S: f64 = 600.0;
pub const STILL_OFFLINE_EVERY_S: f64 = 600.0;
const MAX_DETAIL_CHARS: usize = 160;

#[derive(Debug, Default)]
pub struct CloudDiagnostics {
    missing_active: bool,
    offline_since: Option<f64>,
    last_offline_reminder: f64,
    incident_key: Option<String>,
    incident_since: Option<f64>,
    recent_writes: VecDeque<(f64, String)>,
}

impl CloudDiagnostics {
    pub fn new() -> Self {
        Self::default()
    }

    fn clean(text: &str) -> String {
        let scrubbed = logsafe::scrub(text);
        scrubbed.chars().take(MAX_DETAIL_CHARS).collect()
    }

    pub fn note_write(&mut self, now: f64, kind: &str) {
        self.recent_writes.push_back((now, kind.to_string()));
        while let Some((ts, _)) = self.recent_writes.front() {
            if now - *ts > WRITE_WINDOW_S {
                self.recent_writes.pop_front();
            } else {
                break;
            }
        }
    }

    fn recent_write_summary(&mut self, now: f64) -> String {
        while let Some((ts, _)) = self.recent_writes.front() {
            if now - *ts > WRITE_WINDOW_S {
                self.recent_writes.pop_front();
            } else {
                break;
            }
        }
        if self.recent_writes.is_empty() {
            "none".into()
        } else {
            self.recent_writes
                .iter()
                .map(|(_, k)| k.as_str())
                .collect::<Vec<_>>()
                .join(",")
        }
    }

    pub fn note_missing_reply(&mut self) -> Option<String> {
        if !self.missing_active {
            self.missing_active = true;
            Some("cloud-diag: first missing reply from charger".into())
        } else {
            None
        }
    }

    pub fn note_reply_resumed(&mut self) -> Option<String> {
        if self.missing_active {
            self.missing_active = false;
            Some("cloud-diag: charger replies resumed".into())
        } else {
            None
        }
    }

    pub fn note_offline(&mut self, now: f64, status: i64) -> Option<String> {
        if self.offline_since.is_none() {
            self.offline_since = Some(now);
            self.last_offline_reminder = now;
            let writes = self.recent_write_summary(now);
            return Some(format!(
                "cloud-diag: charger went offline in cloud (status={status}, recent_writes={writes})"
            ));
        }
        if now - self.last_offline_reminder >= STILL_OFFLINE_EVERY_S {
            self.last_offline_reminder = now;
            let elapsed = (now - self.offline_since.unwrap_or(now)).round() as u64;
            return Some(format!(
                "cloud-diag: charger still offline in cloud (status={status}, elapsed={elapsed}s)"
            ));
        }
        None
    }

    pub fn note_online(&mut self, now: f64) -> Option<String> {
        if let Some(since) = self.offline_since.take() {
            let elapsed = (now - since).round() as u64;
            return Some(format!(
                "cloud-diag: charger back online in cloud (after {elapsed}s)"
            ));
        }
        None
    }

    /// Returns `(is_info_level, line)` — INFO on first/changed error, DEBUG on repeat.
    pub fn note_incident(&mut self, now: f64, key: &str, detail: &str) -> (bool, String) {
        let clean_detail = Self::clean(detail);
        if self.incident_key.as_deref() != Some(key) {
            self.incident_key = Some(key.to_string());
            if self.incident_since.is_none() {
                self.incident_since = Some(now);
            }
            (
                true,
                format!("cloud-diag: incident {key}: {clean_detail}"),
            )
        } else {
            (
                false,
                format!("cloud-diag: incident ongoing {key}: {clean_detail}"),
            )
        }
    }

    pub fn note_recovered(&mut self, now: f64) -> Option<String> {
        let key = self.incident_key.take()?;
        let elapsed = self
            .incident_since
            .take()
            .map_or(0, |s| (now - s).round() as u64);
        Some(format!(
            "cloud-diag: incident {key} recovered (after {elapsed}s)"
        ))
    }
}
