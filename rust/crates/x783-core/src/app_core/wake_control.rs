//! UI-agnostic handler for local control-channel diagnostic commands
//! (`desktop/x783_dashboard/app_core/wake_control.py`).

use jiff::Timestamp;
use jiff::tz::TimeZone;

use crate::app_core::display::{DisplayCoordinator, DisplayTickContext, QUIET_TEST_MAX_S};
use crate::clock_init::{ClockAttemptRecord, ClockHold, HoldStatus};
use crate::config::Settings;
use crate::display_trace::DisplayTrace;
use crate::night::{BLE_SAMPLE, BLE_STAY_DARK, SAMPLE_INTERVALS_MIN};
use crate::transport::{ConnState, QuietStatus};

pub const WAKE_PAUSE_S: f64 = 180.0;

#[derive(Debug, Clone, PartialEq)]
pub enum WakeCommandEffect {
    HoldPolling(f64),
    ClockHoldChanged,
    NightTestChanged,
}

#[derive(Debug, Clone)]
pub struct WakeCommandReply {
    pub reply: String,
    pub effects: Vec<WakeCommandEffect>,
}

pub struct WakeControlHandler {
    pub app_version: String,
    pub hold: ClockHold,
}

impl WakeControlHandler {
    pub fn new(app_version: impl Into<String>, hold: ClockHold) -> Self {
        Self {
            app_version: app_version.into(),
            hold,
        }
    }

    pub fn trace_context(
        &self,
        is_cloud: bool,
        poll_s: f64,
        settings: &Settings,
        display: &mut DisplayCoordinator,
        now: f64,
    ) -> serde_json::Map<String, serde_json::Value> {
        let mut map = serde_json::Map::new();
        map.insert("version".into(), self.app_version.clone().into());
        map.insert(
            "transport".into(),
            (if is_cloud { "cloud" } else { "bluetooth" }).into(),
        );
        map.insert("poll_interval_s".into(), poll_s.into());
        map.insert(
            "night_mode".into(),
            settings.active_data.night_mode.clone().into(),
        );
        map.insert(
            "night".into(),
            format!(
                "{}-{}",
                settings.active_data.night_start, settings.active_data.night_end
            )
            .into(),
        );
        map.insert("night_state".into(), display.night.status(now).state.into());
        map
    }

    pub fn pause(
        &self,
        pause: bool,
        who: &str,
        is_cloud: bool,
        conn_state: ConnState,
        trace: &mut DisplayTrace,
        now: f64,
    ) -> WakeCommandReply {
        if is_cloud || conn_state != ConnState::Connected {
            return WakeCommandReply {
                reply: "refused: needs a connected Bluetooth charger".into(),
                effects: Vec::new(),
            };
        }
        let secs = if pause { WAKE_PAUSE_S } else { 0.0 };
        let msg = if pause {
            format!("Bluetooth readings paused for {WAKE_PAUSE_S:.0} s by {who}")
        } else {
            format!("Bluetooth readings resumed by {who}")
        };
        trace.note(&msg, serde_json::Map::new(), now);
        WakeCommandReply {
            reply: if pause {
                format!("paused {WAKE_PAUSE_S:.0}")
            } else {
                "resumed".into()
            },
            effects: vec![WakeCommandEffect::HoldPolling(secs)],
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn handle(
        &self,
        cmd: &str,
        ctx: &DisplayTickContext,
        poll_s: f64,
        polling_hold_left: f64,
        quiet_status: &QuietStatus,
        last_clock: Option<&ClockAttemptRecord>,
        settings: &mut Settings,
        trace: &mut DisplayTrace,
        display: &mut DisplayCoordinator,
    ) -> WakeCommandReply {
        let parts: Vec<&str> = cmd.split_whitespace().collect();
        if parts.len() == 3 && parts[0] == "trace" && parts[1] == "start" {
            let Ok(seconds) = parts[2].parse::<f64>() else {
                return WakeCommandReply {
                    reply: "error seconds".into(),
                    effects: Vec::new(),
                };
            };
            let mut context = self.trace_context(ctx.is_cloud, poll_s, settings, display, ctx.now);
            context.insert("started_by".into(), "control channel".into());
            return match trace.start(seconds, context, ctx.now) {
                Ok(path) => WakeCommandReply {
                    reply: format!(
                        "ok {}",
                        path.file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    ),
                    effects: Vec::new(),
                },
                Err(e) => WakeCommandReply {
                    reply: format!("error {e}"),
                    effects: Vec::new(),
                },
            };
        }
        if parts == ["trace", "stop"] {
            let s = trace.stop("stopped over the control channel", ctx.now);
            return WakeCommandReply {
                reply: format!("ok {}", DisplayTrace::describe(s.as_ref())),
                effects: Vec::new(),
            };
        }
        if parts == ["pause"] || parts == ["resume"] {
            let mut r = self.pause(
                parts[0] == "pause",
                "the control channel",
                ctx.is_cloud,
                ctx.conn_state,
                trace,
                ctx.now,
            );
            if !r.reply.starts_with("refused") {
                r.reply = format!("ok {}", r.reply);
            }
            return r;
        }
        if parts.first() == Some(&"night-test") {
            let mut effects = Vec::new();
            if parts == ["night-test", "off"] {
                display.quiet_test = None;
            } else if parts == ["night-test", "dark"] {
                display.quiet_test = Some((
                    BLE_STAY_DARK.to_string(),
                    settings.active_data.night_sample_min,
                    ctx.now + QUIET_TEST_MAX_S,
                ));
            } else if parts.len() == 3
                && parts[1] == "sample"
                && let Ok(mins) = parts[2].parse::<u16>()
                && SAMPLE_INTERVALS_MIN.contains(&mins)
            {
                display.quiet_test = Some((
                    BLE_SAMPLE.to_string(),
                    mins,
                    ctx.now + QUIET_TEST_MAX_S,
                ));
            } else {
                return WakeCommandReply {
                    reply: "error night-test dark | sample <5|10|15|30|60> | off".into(),
                    effects: Vec::new(),
                };
            }
            let _ = display.tick(ctx, settings, None);
            effects.push(WakeCommandEffect::NightTestChanged);
            let test_label = display
                .quiet_test
                .as_ref()
                .map_or("off", |t| t.0.as_str());
            let quiet_label = display.quiet_mode.as_deref().unwrap_or("-");
            return WakeCommandReply {
                reply: format!("ok night-test {test_label} quiet={quiet_label}"),
                effects,
            };
        }
        if parts.first() == Some(&"clock-hold") {
            return self.clock_hold_command(&parts[1..], last_clock, ctx.now);
        }
        if parts == ["wake", "status"] {
            let file_name = trace
                .path
                .as_ref()
                .and_then(|p| p.file_name())
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| "-".into());
            let qmode = quiet_status.mode.map_or("-", |m| m.as_str());
            return WakeCommandReply {
                reply: format!(
                    "ok trace={} file={} transport={} state={} pause_left={:.0} quiet={} burst={}",
                    if trace.active() { "on" } else { "off" },
                    file_name,
                    if ctx.is_cloud { "cloud" } else { "bluetooth" },
                    ctx.conn_state.as_str(),
                    polling_hold_left,
                    qmode,
                    u8::from(quiet_status.burst),
                ),
                effects: Vec::new(),
            };
        }
        WakeCommandReply {
            reply: "error unknown command".into(),
            effects: Vec::new(),
        }
    }

    pub fn clock_hold_command(
        &self,
        args: &[&str],
        last_clock: Option<&ClockAttemptRecord>,
        now: f64,
    ) -> WakeCommandReply {
        if args.len() == 2 && args[0] == "on" {
            let Ok(hours) = args[1].parse::<f64>() else {
                return WakeCommandReply {
                    reply: "error invalid hours".into(),
                    effects: Vec::new(),
                };
            };
            return match self.hold.start(hours, "control channel", now) {
                Ok(rec) => {
                    let st = HoldStatus {
                        until: rec.until,
                        started: rec.started,
                        by: rec.by,
                        suppressed: 0,
                    };
                    WakeCommandReply {
                        reply: format!("ok {}", Self::clock_hold_text(&st)),
                        effects: vec![WakeCommandEffect::ClockHoldChanged],
                    }
                }
                Err(e) => WakeCommandReply {
                    reply: format!("error {e}"),
                    effects: Vec::new(),
                },
            };
        }
        if args == ["off"] {
            let was = self.hold.stop();
            return WakeCommandReply {
                reply: format!("ok off{}", if was { "" } else { " (no hold was active)" }),
                effects: vec![WakeCommandEffect::ClockHoldChanged],
            };
        }
        if args == ["status"] {
            let st = self.hold.status(now);
            let at = last_clock
                .filter(|l| l.at > 0.0)
                .map(|l| {
                    let dt = TimeZone::system().to_datetime(
                        Timestamp::from_second(l.at.floor() as i64).unwrap_or(Timestamp::UNIX_EPOCH),
                    );
                    format!("{:02}:{:02}:{:02}", dt.hour(), dt.minute(), dt.second())
                })
                .unwrap_or_else(|| "-".into());
            let status_s = last_clock.map_or("-", |l| l.status.as_str());
            let reason_s = last_clock
                .map(|l| l.reason.replace(' ', "_"))
                .unwrap_or_else(|| "-".into());
            let head = match st {
                Some(ref s) => format!("ok {}", Self::clock_hold_text(s)),
                None => "ok off".into(),
            };
            return WakeCommandReply {
                reply: format!("{head} last={status_s}:{reason_s}@{at}"),
                effects: Vec::new(),
            };
        }
        WakeCommandReply {
            reply: "error clock-hold on <hours> | off | status".into(),
            effects: Vec::new(),
        }
    }

    pub fn clock_hold_text(st: &HoldStatus) -> String {
        let dt = TimeZone::system().to_datetime(
            Timestamp::from_second(st.until.floor() as i64).unwrap_or(Timestamp::UNIX_EPOCH),
        );
        format!(
            "on until={:04}-{:02}-{:02} {:02}:{:02} suppressed={}",
            dt.year(),
            dt.month(),
            dt.day(),
            dt.hour(),
            dt.minute(),
            st.suppressed
        )
    }
}
