//! Diagnostic snapshot: the current state of every subsystem, available from the first frame and
//! while disconnected. Separate from the chronological [`crate::activity::ActivityLog`].

use super::*;
use crate::win_platform::{current_process_metrics, mib};

struct Report(String);

impl Report {
    fn section(&mut self, title: &str) {
        if !self.0.is_empty() {
            self.0.push('\n');
        }
        self.0.push_str(title);
        self.0.push('\n');
    }
    fn row(&mut self, key: &str, value: impl std::fmt::Display) {
        self.0.push_str(&format!("  {key:<19}{value}\n"));
    }
}

fn yes_no(v: bool) -> &'static str {
    if v { "yes" } else { "no" }
}

fn age(at: Option<f64>, now: f64) -> String {
    match at {
        Some(t) => format!("{} ago", x783_core::port_state::format_duration(now - t)),
        None => "none this session".into(),
    }
}

impl AppController {
    pub fn diagnostics_text(&mut self) -> String {
        let now = self.now();
        let mut r = Report(String::with_capacity(2600));

        r.section("Application");
        r.row("Version", format!("{APP_VERSION} ({SOURCE_DIGEST}, {})", self.paths.build_kind.as_str()));
        r.row("Platform", format!("{} {}", std::env::consts::OS, std::env::consts::ARCH));
        r.row("Profile", if self.paths.use_production {
            "production"
        } else if self.paths.custom_settings_dir {
            "isolated"
        } else {
            "development"
        });
        r.row("Uptime", x783_core::port_state::format_duration(self.started_at.elapsed().as_secs_f64()));
        let m = current_process_metrics();
        r.row("Memory", format!("{:.1} MiB private, {} handles", mib(m.private_commit_bytes), m.handle_count));
        r.row("Windows open", match (self.dashboard_open, self.flyout_open) {
            (true, true) => "dashboard, flyout",
            (true, false) => "dashboard",
            (false, true) => "flyout",
            (false, false) => "tray only",
        });
        r.row("Data source", self.data_source_text());

        r.section("Connection");
        r.row("Provider", if self.is_cloud_mode() { "UGREEN Cloud" } else { "Bluetooth" });
        r.row("Charger set up", yes_no(self.settings.active().is_some()));
        r.row("State", self.telemetry.conn_state.as_str());
        if !self.telemetry.status_detail.is_empty() {
            r.row("Detail", &self.telemetry.status_detail);
        }
        r.row("Last change", self.last_change_text(true).unwrap_or_else(|| "none since the start".into()));
        let (state, since) = self.connection_problem().unwrap_or_else(|| ("none".into(), String::new()));
        r.row("Interruption", if since.is_empty() { state } else { format!("{state}{since}") });
        r.row("Auto-connect", yes_no(self.settings.auto_connect));
        if self.is_cloud_mode() {
            r.row("Cloud session", if self.transport.as_backend().has_session() { "stored" } else { "none" });
            if let Some(h) = self.cloud_health() {
                r.row("Sign-in needed", yes_no(h.signin_required));
                r.row("Problem", h.problem.map_or_else(|| "none".into(), |p| p.kind));
            }
            if !self.ble_check.diag_text.is_empty() {
                let detail = match self.ble_check.completed_at {
                    Some(t) => format!("{} ({})", self.ble_check.diag_text, age(Some(t), now)),
                    None => self.ble_check.diag_text.clone(),
                };
                r.row("Bluetooth check", detail);
            }
        } else {
            r.row("Signal", self.ble_rssi.map_or_else(|| "unknown".into(), |v| format!("{v} dBm")));
            r.row("Link release", if self.unreleased_ble_reason.is_empty() { "clean" } else { "not released" });
        }

        r.section("Polling");
        r.row("Interval", format!("{:.1} s", self.settings.effective_poll_interval()));
        if let Some(cloud) = self.transport.as_cloud() {
            let s = cloud.stats().summary();
            r.row("Cloud requests", format!("{} ok, {} failed, {} incidents", s.ok_count, s.fail_count, s.incidents));
            r.row("Latency", format!("{:.0} ms median, {:.0} ms p95", s.median_ms, s.p95_ms));
            let (sent, last) = cloud.charger_frames();
            r.row("Sent to charger", format!("{sent}, last {}", age(last, now)));
        } else if matches!(self.transport, ActiveTransport::Bluetooth(_)) {
            let s = &self.last_ble_stats;
            r.row("Bluetooth frames", format!("{} received, {} bad CRC, {} unexpected", s.frames_rx, s.frames_bad_crc, s.frames_unexpected));
        }
        r.row("Logged frames", format!("{} RX, {} TX", self.activity.rx, self.activity.tx));

        r.section("Telemetry");
        r.row("Health", format!("{:?}", self.ui_health()));
        r.row("Power reading", age(self.telemetry.last_ports.as_ref().map(|p| p.timestamp), now));
        r.row("State reading", age(self.telemetry.last_state.as_ref().map(|s| s.timestamp), now));
        r.row("Last total", self.telemetry.last_ports.as_ref().map_or_else(|| "unknown".into(), |p| format!("{:.1} W", p.total_watts)));
        r.row("Charging mode", self.telemetry.last_state.as_ref().map_or("unknown", |s| s.mode_label.as_str()));
        r.row("Firmware", self.telemetry.last_state.as_ref().and_then(|s| s.mcu_version).map_or_else(|| "unknown".into(), |v| format!("MCU {v}")));

        r.section("Night monitoring");
        let policy = night::ble_policy_label(&self.monitoring.policy).unwrap_or("unknown");
        r.row("Night display", format!("{}, {}–{}", night::mode_label(&self.settings.active_data.night_mode).unwrap_or("unknown"), self.settings.active_data.night_start, self.settings.active_data.night_end));
        r.row("Policy", policy);
        r.row("Suspended", yes_no(self.monitoring.suspended));
        r.row("Why", &self.monitoring.reason);
        r.row("Requested", &self.evidence.requested);
        r.row("Confirmed", &self.evidence.acknowledged);
        r.row("Reported", &self.evidence.reported);
        r.row("Physical screen", &self.evidence.physical);

        r.section("Schedules");
        let n = self.display.night.status(now);
        r.row("Night", if n.last_result.is_empty() { n.state } else { format!("{} ({})", n.state, n.last_result) });
        r.row("Next change", self.display.night.format_time(n.next, now));
        r.row("Daytime backup", if n.backup.is_some() { "held until restored" } else { "none" });
        let b = self.display.brightness.status(now);
        r.row("Brightness", if b.last_result.is_empty() { b.control } else { format!("{} ({})", b.control, b.last_result) });
        r.row("Next brightness", b.next.map_or_else(|| "none".into(), |(t, e)| format!("{} % at {}", e.level, self.display.brightness.format_time(t, now))));
        r.row("Clock", self.display.clock_info.as_ref().map_or_else(|| "not set this session".into(), |c| format!("{} at {}", c.status, c.sent)));

        r.section("History (last hour)");
        let (samples, _, end, gaps) = self.chart_window(3600.0);
        let window = crate::power_viz::overview::Window {
            samples: &samples,
            start: end - 3600.0,
            end,
            gaps: &gaps,
        };
        let stats = window.stats(None);
        r.row("Readings", samples.len());
        r.row("Measured time", format!("{} ({:.0} %)", x783_core::port_state::format_duration(stats.seconds), stats.seconds / 36.0));
        let paused: f64 = gaps.iter().map(|&(a, b)| (b.min(end) - a.max(end - 3600.0)).max(0.0)).sum();
        r.row("Planned pauses", x783_core::port_state::format_duration(paused));
        r.row("Open sessions", { let (peak, session) = self.peak_and_session(); format!("{peak}, {}", lower_first(&session)) });
        r.row("CSV logging", if self.telemetry.csv.is_some() { "on" } else { "off" });

        r.section("Recent errors");
        let errors = self.activity.error_lines();
        if errors.is_empty() {
            r.0.push_str("  none this session\n");
        }
        for e in errors {
            r.0.push_str(&format!("  {e}\n"));
        }
        r.0
    }

    /// The snapshot plus the recent activity, safe to paste into a public issue.
    pub fn public_diagnostics(&mut self) -> String {
        let mut words: Vec<String> = ["USERNAME", "COMPUTERNAME", "USERDOMAIN"]
            .iter()
            .filter_map(|k| std::env::var(k).ok())
            .collect();
        words.extend(self.settings.profiles.iter().map(|p| p.name.clone()));
        words.extend(self.settings.active_data.wallpaper_labels.values().cloned());
        let text = format!(
            "{}\nActivity (newest first)\n{}\n",
            self.diagnostics_text(),
            self.activity.view_text().lines().take(80).collect::<Vec<_>>().join("\n")
        );
        logsafe::scrub_public(&text, &words)
    }
}
