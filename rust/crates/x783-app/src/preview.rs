//! Example readings for the previews of the Appearance workspace.
//!
//! A small fixed data set, part of every build. It is not the development simulator: nothing runs, no
//! time passes and nothing here is connected to telemetry, history, settings or the charger. The
//! previews only read it.

use jiff::{civil, tz::TimeZone};
use x783_core::connection_log::{ConnectionEvent, ConnectionLoss, LossCause, TransportChange};
use x783_core::history::{Acquisition, paused_from};
use x783_core::transport::TransportKind::{self, Bluetooth, Cloud};
use x783_protocol::{PortIdentity, PortReading, PortSnapshot};

use crate::appearance::PORT_COUNT;
use crate::graphics::{ChartSample, UiHealth};
use crate::power_viz::overview::Window;
use crate::power_viz::transport::TransportHistory;

/// Length of every example.
const RANGE_S: f64 = 300.0;
/// The usual intervals of the application. The Cloud is never asked more often than this.
const CLOUD_POLL_S: f64 = 10.0;
const BLUETOOTH_POLL_S: f64 = 2.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Example {
    SeveralPorts,
    AllPorts,
    OnePort,
    TransportChange,
    NightPause,
    Offline,
}

impl Example {
    pub const ALL: [Self; 6] =
        [Self::SeveralPorts, Self::AllPorts, Self::OnePort, Self::TransportChange, Self::NightPause, Self::Offline];

    pub fn from_index(i: i32) -> Self {
        usize::try_from(i).ok().and_then(|i| Self::ALL.get(i)).copied().unwrap_or(Self::SeveralPorts)
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::SeveralPorts => "Several active ports",
            Self::AllPorts => "All ports active",
            Self::OnePort => "One active port",
            Self::TransportChange => "Cloud to Bluetooth",
            Self::NightPause => "Night pause",
            Self::Offline => "Charger offline",
        }
    }

    pub const fn health(self) -> UiHealth {
        match self {
            Self::NightPause => UiHealth::Paused,
            Self::Offline => UiHealth::Unavailable,
            _ => UiHealth::Live,
        }
    }

    /// Transport and state, as the application words them.
    pub const fn connection(self) -> (&'static str, &'static str) {
        match self {
            Self::NightPause => ("Bluetooth", "paused"),
            Self::Offline => ("Cloud", "offline"),
            Self::TransportChange => ("Bluetooth", ""),
            _ => ("Cloud", ""),
        }
    }

    /// Power of a port `t` seconds into the range: level, start, end.
    const fn load(self, port: usize) -> (f64, f64, f64) {
        const END: f64 = f64::INFINITY;
        match (self, port) {
            (Self::OnePort, 0) => (62.0, 0.0, END),
            (Self::OnePort, _) => (0.0, 0.0, 0.0),
            (Self::AllPorts, 2) => (31.0, 0.0, END),
            (Self::AllPorts, 3) => (22.0, 0.0, END),
            (Self::AllPorts, 5) => (14.0, 0.0, END),
            (Self::AllPorts, 6) => (10.0, 0.0, END),
            (_, 0) => (92.0, 0.0, END),
            (_, 1) => (57.0, 78.0, END),
            (_, 4) => (18.6, 0.0, END),
            (_, 7) => (8.4, 0.0, END),
            // These ports have been in use as well, so that each of them has a graph to show
            (_, 2) => (24.0, 0.0, 128.0),
            (_, 3) => (17.0, 40.0, 206.0),
            (_, 5) => (12.0, 20.0, 164.0),
            _ => (9.0, 96.0, 238.0),
        }
    }
}

/// One example, ready to draw.
pub struct ExampleData {
    pub example: Example,
    pub ports: PortSnapshot,
    pub samples: Vec<ChartSample>,
    pub start: f64,
    pub end: f64,
    pub gaps: Vec<(f64, f64)>,
    events: Vec<ConnectionEvent>,
}

impl ExampleData {
    pub fn new(example: Example) -> Self {
        // Always the same evening, so that pictures can be repeated on any day
        let end = civil::date(2026, 1, 15)
            .at(21, 55, 0, 0)
            .to_zoned_datetime(TimeZone::system())
            .map_or(1_768_510_500.0, |z| z.timestamp().as_second() as f64);
        let start = end - RANGE_S;
        let change = (example == Example::TransportChange).then_some((146.0, 152.0));
        let last = match example {
            Example::NightPause => 196.0,
            Example::Offline => 232.0,
            _ => RANGE_S - 1.0,
        };
        let gaps = if example == Example::NightPause { vec![(start + 197.0, end + 3600.0)] } else { Vec::new() };

        let transport = |t: f64| match change {
            Some((asked, _)) if t >= asked => Bluetooth,
            None if example == Example::NightPause => Bluetooth,
            _ => Cloud,
        };
        let mut samples = Vec::new();
        let mut t = if transport(0.0) == Cloud { CLOUD_POLL_S - 1.0 } else { 1.0 };
        while t <= last {
            let ports = watts(example, t);
            let poll_s = if transport(t) == Cloud { CLOUD_POLL_S } else { BLUETOOTH_POLL_S };
            samples.push(ChartSample {
                timestamp: start + t,
                total: ports.iter().sum(),
                ports,
                planned_gap: false,
                acquired: Acquisition { transport: transport(t), poll_s },
                paused_from: paused_from(start + t, gaps.iter().copied()),
                age_label: String::new(),
            });
            t += poll_s;
            if let Some((asked, first)) = change
                && t >= asked
                && t < first
            {
                t = first + 1.0;
            }
        }
        let events = match (example, change) {
            (_, Some((asked, first))) => vec![ConnectionEvent::Change(TransportChange {
                from: Cloud,
                to: Bluetooth,
                requested: start + asked,
                connected: Some(start + asked + 3.0),
                completed: Some(start + first + 1.0),
                abandoned: None,
            })],
            (Example::Offline, _) => vec![ConnectionEvent::Loss(ConnectionLoss {
                transport: Cloud,
                at: start + last,
                cause: LossCause::Unexpected,
                restored: None,
            })],
            _ => Vec::new(),
        };
        let now = samples.last().map_or([0.0; PORT_COUNT], |s| s.ports);
        Self { example, ports: snapshot(end - 1.0, &now), samples, start, end, gaps, events }
    }

    pub fn window(&self) -> Window<'_> {
        Window { samples: &self.samples, start: self.start, end: self.end, gaps: &self.gaps }
    }

    pub fn transport_history(&self) -> TransportHistory {
        let first = self.samples.first().map(|s| (self.start, s.total, s.acquired));
        TransportHistory::new(&self.window(), first, self.events.iter(), self.example != Example::Offline)
    }

    pub fn kind(&self) -> TransportKind {
        self.samples.last().map_or(Cloud, |s| s.acquired.transport)
    }
}

/// Reading of every port `t` seconds into the range. A sum of slow waves, so it is the same every time.
fn watts(example: Example, t: f64) -> [f32; PORT_COUNT] {
    std::array::from_fn(|p| {
        let (level, from, to) = example.load(p);
        if t < from || t >= to {
            return 0.0;
        }
        let phase = p as f64 * 1.7;
        // Rises over some seconds, then drifts a little, as a charging device does
        let ramp = if from > 0.0 { ((t - from) / 14.0).clamp(0.25, 1.0) } else { 1.0 };
        let wave = 0.055 * (t / 23.0 + phase).sin() + 0.03 * (t / 7.3 + phase * 2.0).sin();
        let slow = if p == 0 { 0.17 * (t / 62.0 - 1.1).sin() } else { 0.0 };
        let w = level * ramp * (1.0 + wave + slow);
        ((w * 10.0).round() / 10.0) as f32
    })
}

fn snapshot(timestamp: f64, watts: &[f32; PORT_COUNT]) -> PortSnapshot {
    // Volts and handshake code of a typical device on each port
    const DEVICE: [(f64, u8); PORT_COUNT] =
        [(20.0, 5), (20.0, 5), (15.0, 5), (9.0, 6), (9.0, 6), (9.0, 1), (5.0, 0), (12.0, 0)];
    let ports: Vec<PortReading> = watts
        .iter()
        .zip(DEVICE)
        .enumerate()
        .map(|(p, (&w, (volts, code)))| {
            let on = w > 0.0;
            let watts = (f64::from(w) * 10.0).round() / 10.0;
            PortReading {
                identity: PortIdentity::for_record(p),
                volts: if on { volts } else { 0.0 },
                amps: if on { watts / volts } else { 0.0 },
                watts,
                flag: u8::from(on),
                extra_byte: (p != PORT_COUNT - 1).then_some(if on { code } else { 0 }),
                raw: String::new(),
            }
        })
        .collect();
    let total_watts = ports.iter().map(|p| p.watts).sum();
    PortSnapshot { timestamp, ports, total_watts, raw_frame: String::new(), warnings: Vec::new() }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn examples_are_repeatable_and_plausible() {
        for e in Example::ALL {
            let (a, b) = (ExampleData::new(e), ExampleData::new(e));
            assert_eq!(a.samples.len(), b.samples.len());
            assert!(a.samples.iter().zip(&b.samples).all(|(x, y)| x.timestamp == y.timestamp && x.ports == y.ports));
            assert!(a.samples.iter().all(|s| s.total > 0.0 && s.total <= 300.0), "{e:?}");
            assert!((a.ports.total_watts as f32 - a.samples.last().unwrap().total).abs() < 0.05, "{e:?}");
            // A port shown on its own always has something to show, except in the one-port example
            for p in 0..PORT_COUNT {
                let used = a.samples.iter().any(|s| s.ports[p] > 1.0);
                assert_eq!(used, e != Example::OnePort || p == 0, "{e:?} port {p}");
            }
        }
        let all = ExampleData::new(Example::AllPorts);
        assert!(all.ports.ports.iter().all(|p| p.watts > 1.0));
        assert_eq!(ExampleData::new(Example::TransportChange).transport_history().changes().count(), 1);
    }
}
