//! Development-only telemetry simulator (compiled only with `cfg(simulator)`, see `build.rs`).
//!
//! [`SimEngine`] is a third [`TransportBackend`]. It encodes real `AA 01` / `AA 06` frames, decodes
//! them with the production parser and sends them through the same Cloud or Bluetooth event channel
//! as the live engines, so ingestion, schedules, night policy and rendering are the production code.
//! It owns no radio, socket, account or session: while it is the active transport nothing can reach
//! a charger. Time is virtual, so a night can be played back in minutes and runs are repeatable.

use std::time::Instant;

use tokio::sync::mpsc;
use x783_ble::{BleEvent, BleWriteStage};
use x783_cloud::{CloudEvent, WriteOutcomeStage};
use x783_core::brightness::parse_time;
use x783_core::clock_init::ClockAttemptRecord;
use x783_core::config::Settings;
use x783_core::night;
use x783_core::timezone::AppZone;
use x783_core::transport::{
    BLUETOOTH_CAPABILITIES, CLOUD_CAPABILITIES, ConnState, DisplayWriteRequest, QuietMode, QuietStatus,
    TransportBackend, TransportCapabilities, TransportKind,
};
use x783_protocol::{N_PORTS, SOF_QUERY, build_frame, parse_frame, parse_port_frame, parse_state_frame};

/// Synthetic, locally administered address: never a real charger.
pub const SIM_ADDRESS: &str = "02:00:00:00:07:83";
pub const SIM_NAME: &str = "Simulated charger";
pub const SPEEDS: [f64; 4] = [1.0, 10.0, 60.0, 240.0];
/// Largest virtual step handed to the application at once, below its 30 s sleep/resume detector.
pub const MAX_STEP_S: f64 = 5.0;
/// Fixed virtual time for repeatable renders (2026-06-15 08:30 UTC).
pub const FIXTURE_TIME: f64 = 1_781_512_200.0;
const SAMPLE_BURST_S: f64 = 45.0;
const STATE_EVERY_S: f64 = 60.0;
const WRITE_TAKES_S: f64 = 2.0;
/// Time from leaving one transport until the other one is connected.
const HANDOVER_S: f64 = 3.0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scenario {
    Idle,
    SinglePort,
    MultiPort,
    NearCapacity,
    Dynamic,
    Trickle,
    PlugUnplug,
    IrregularPolling,
    ConnectionLoss,
    Overnight,
    ExtendedHistory,
    ProviderSwitch,
    RepeatedSwitch,
    SwitchWithGaps,
    FailedSwitch,
    LinkLoss,
    PollingChange,
}

impl Scenario {
    pub const ALL: [Self; 17] = [
        Self::Idle,
        Self::SinglePort,
        Self::MultiPort,
        Self::NearCapacity,
        Self::Dynamic,
        Self::Trickle,
        Self::PlugUnplug,
        Self::IrregularPolling,
        Self::ConnectionLoss,
        Self::Overnight,
        Self::ExtendedHistory,
        Self::ProviderSwitch,
        Self::RepeatedSwitch,
        Self::SwitchWithGaps,
        Self::FailedSwitch,
        Self::LinkLoss,
        Self::PollingChange,
    ];

    pub const fn slug(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::SinglePort => "single",
            Self::MultiPort => "multi",
            Self::NearCapacity => "near-capacity",
            Self::Dynamic => "dynamic",
            Self::Trickle => "trickle",
            Self::PlugUnplug => "plug-unplug",
            Self::IrregularPolling => "irregular",
            Self::ConnectionLoss => "connection-loss",
            Self::Overnight => "overnight",
            Self::ExtendedHistory => "extended-history",
            Self::ProviderSwitch => "provider-switch",
            Self::RepeatedSwitch => "repeated-switch",
            Self::SwitchWithGaps => "switch-with-gaps",
            Self::FailedSwitch => "failed-switch",
            Self::LinkLoss => "link-loss",
            Self::PollingChange => "polling-change",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Idle => "All ports idle",
            Self::SinglePort => "One active port",
            Self::MultiPort => "Several active ports",
            Self::NearCapacity => "Near capacity",
            Self::Dynamic => "Dynamic load",
            Self::Trickle => "Trickle charging",
            Self::PlugUnplug => "Plug and unplug",
            Self::IrregularPolling => "Irregular polling",
            Self::ConnectionLoss => "Stale and lost link",
            Self::Overnight => "Overnight",
            Self::ExtendedHistory => "Full hour of history",
            Self::ProviderSwitch => "Cloud/Bluetooth switch",
            Self::RepeatedSwitch => "Repeated switching",
            Self::SwitchWithGaps => "Switch with missing readings",
            Self::FailedSwitch => "Failed switch and recovery",
            Self::LinkLoss => "Connection loss, same transport",
            Self::PollingChange => "Changed polling interval",
        }
    }

    /// Slugs plus the names of the former `--demo` fixtures.
    pub fn parse(s: &str) -> Option<Self> {
        let s = s.trim().to_ascii_lowercase();
        Self::ALL.into_iter().find(|x| x.slug() == s).or(match s.as_str() {
            "heavy" => Some(Self::MultiPort),
            "stale" | "outage" => Some(Self::ConnectionLoss),
            "night" => Some(Self::Overnight),
            _ => None,
        })
    }

    /// History generated before the scenario is shown.
    pub const fn preload_s(self) -> f64 {
        match self {
            Self::ExtendedHistory => 3600.0,
            Self::Overnight => 1500.0,
            _ => 900.0,
        }
    }

    const fn bluetooth(self) -> bool {
        matches!(self, Self::Trickle | Self::PlugUnplug | Self::ExtendedHistory | Self::LinkLoss | Self::PollingChange)
    }

    /// Seconds between two changes of transport.
    const fn switch_period_s(self) -> Option<f64> {
        match self {
            Self::ProviderSwitch => Some(180.0),
            Self::RepeatedSwitch => Some(45.0),
            Self::SwitchWithGaps => Some(240.0),
            _ => None,
        }
    }

    /// About the connection rather than the load: four ports charge without a break whatever happens
    /// to it, and the readings have the spacing seen on real hardware.
    pub const fn about_connection(self) -> bool {
        matches!(
            self,
            Self::ProviderSwitch
                | Self::RepeatedSwitch
                | Self::SwitchWithGaps
                | Self::FailedSwitch
                | Self::LinkLoss
                | Self::PollingChange
        )
    }

    pub const fn provider(self) -> TransportKind {
        if self.bluetooth() { TransportKind::Bluetooth } else { TransportKind::Cloud }
    }

    /// Virtual start time for `real_now`. Overnight begins at 22:25, before the scheduled night.
    pub fn start_time(self, real_now: f64) -> f64 {
        if self != Self::Overnight {
            return real_now;
        }
        let zone = AppZone::resolve("");
        zone.instant(zone.local(real_now).date(), 22 * 60 + 25)
    }

    /// Volts, amps and protocol code of one port, a pure function of scenario time.
    fn port(self, port: usize, t: f64) -> (f64, f64, u8) {
        const PD: u8 = 5;
        const PPS: u8 = 6;
        const OFF: (f64, f64, u8) = (0.0, 0.0, 0);
        let wave = |period: f64, phase: f64| (std::f64::consts::TAU * (t / period + phase)).sin();
        let ripple = |amp: f64| amp * noise(port as u64, (t / 4.0).floor() as i64);
        // Constant-current phase, then a taper as the battery fills, repeating.
        let laptop = |amps: f64, cycle: f64| {
            let x = t.rem_euclid(cycle) / cycle;
            if x < 0.6 { amps } else { amps * (1.0 - 1.9 * (x - 0.6)).max(0.12) }
        };
        let load = if self.about_connection() && port != 2 { Self::MultiPort } else { self };
        match (load, port) {
            (Self::Idle, _) => OFF,
            (Self::SinglePort | Self::ExtendedHistory, 0) => (20.0, laptop(3.2, 2400.0) + ripple(0.15), PD),
            (Self::ExtendedHistory, 1) if t.rem_euclid(1500.0) < 900.0 => (9.0, 1.9 + ripple(0.1), PPS),
            (Self::ExtendedHistory, 6) if t.rem_euclid(900.0) < 420.0 => (5.0, 0.9, 0),
            (Self::MultiPort | Self::Overnight | Self::ConnectionLoss, 0) => {
                (20.0, 4.6 + 0.4 * wave(170.0, 0.0) + ripple(0.12), PD)
            }
            (Self::MultiPort | Self::ConnectionLoss, 1) => {
                (20.0, 2.9 + 0.35 * wave(110.0, 0.3) + ripple(0.1), PD)
            }
            (Self::MultiPort, 2) if t.rem_euclid(420.0) > 160.0 => (15.0, 2.6 + ripple(0.1), PD),
            (Self::MultiPort, 4) => (9.0, 2.0 + ripple(0.1), PPS),
            (Self::MultiPort, 7) => (12.0, 0.7, 0),
            (Self::NearCapacity, 0) => (28.0, 4.7 + ripple(0.1), PD),
            (Self::NearCapacity, 1) => (20.0, 4.6 + ripple(0.15), PD),
            (Self::NearCapacity, 2) => (20.0, 2.3 + 0.3 * wave(90.0, 0.1), PD),
            (Self::NearCapacity, 5) => (9.0, 1.2, PPS),
            (Self::Dynamic, 0) => (20.0, (2.6 + 2.2 * wave(75.0, 0.0) + ripple(0.5)).max(0.0), PD),
            (Self::Dynamic, 1) => (15.0, (1.6 + 1.5 * wave(48.0, 0.4) + ripple(0.4)).max(0.0), PD),
            (Self::Dynamic, 3) if noise(9, (t / 55.0).floor() as i64) > 0.0 => (20.0, 3.4 + ripple(0.6), PD),
            // The charger resolves 0.1 A, so trickle loads alternate between zero and one step.
            (Self::Trickle, 5) => (5.0, if noise(5, (t / 3.0).floor() as i64) > -0.2 { 0.1 } else { 0.0 }, 0),
            (Self::Trickle, 6) => (5.0, 0.1, 0),
            (Self::PlugUnplug, 0) if t.rem_euclid(120.0) < 75.0 => (20.0, 3.1 + ripple(0.1), PD),
            (Self::PlugUnplug, 1) if (t + 40.0).rem_euclid(170.0) < 60.0 => (9.0, 2.1, PPS),
            (Self::PlugUnplug, 6) if (t + 15.0).rem_euclid(95.0) < 30.0 => (5.0, 1.0, 0),
            (Self::IrregularPolling, 0) => (15.0, 1.9 + ripple(0.1), PD),
            (Self::IrregularPolling, 2) if t.rem_euclid(300.0) < 140.0 => (9.0, 1.4, PPS),
            _ => OFF,
        }
    }
}

/// Repeatable noise in `-1..=1` (SplitMix64 of the inputs; no global state, no clock).
fn noise(seed: u64, step: i64) -> f64 {
    let mut z = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) ^ (step as u64).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    ((z ^ (z >> 31)) >> 11) as f64 / (1u64 << 52) as f64 - 1.0
}

/// How the simulated charger or link answers a write instead of carrying it out. The texts are those of the
/// real engines, so the same words are classified.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WriteFault {
    /// The charger answers with an error status.
    Refused,
    /// Acknowledged, but the charger keeps its old value.
    NotTaken,
    /// The command was carried out, its read-back never came.
    NoReadback,
    /// The command was lost, and the request ran into its time limit.
    Lost,
    /// The connection never says what became of it.
    Silent,
    /// The link is lost before the command is sent, and stays down for 30 s.
    LinkLost,
}

#[derive(Debug, Clone)]
struct Device {
    brightness: u8,
    timer: u8,
    screensaver: [u8; 9],
    mode: (u8, u8),
    /// The one place for a custom wallpaper.
    custom: Option<[u8; 6]>,
    /// Last request that reached the device: any of them lights the screen, as on the hardware.
    woken_at: f64,
}

#[derive(Debug, Clone)]
enum Write {
    Brightness(u8),
    Display(DisplayWriteRequest),
    Mode(u8, u8),
    Clock,
}

enum Sink {
    Cloud(mpsc::UnboundedSender<CloudEvent>),
    Ble(mpsc::UnboundedSender<BleEvent>),
}

/// Receiver matching the simulated provider, for the application's normal event slots.
pub enum SimReceiver {
    Cloud(mpsc::UnboundedReceiver<CloudEvent>),
    Ble(mpsc::UnboundedReceiver<BleEvent>),
}

pub struct SimEngine {
    pub scenario: Scenario,
    /// Exact per-port watts that replace the scenario's model (rendering fixtures).
    pub fixed_watts: Option<[f32; N_PORTS]>,
    pub speed: f64,
    kind: TransportKind,
    sink: Sink,
    start: f64,
    now: f64,
    anchor: (Instant, f64),
    state: ConnState,
    want: bool,
    device: Device,
    poll_s: f64,
    next_poll: f64,
    /// A transport that was just selected is not connected before this.
    connect_at: f64,
    next_state: f64,
    pending: Option<(f64, Write)>,
    /// What happens to every write until it is set to `None` again.
    pub fault: Option<WriteFault>,
    /// Pictures uploaded to the simulated charger. Deleted with it, never among the real ones.
    pub pictures: Option<tempfile::TempDir>,
    /// Simulated Cloud offline (status=3) timestamp, when set by test or UI review fixtures.
    pub cloud_offline_since: Option<f64>,
    down_until: f64,
    quiet: Option<QuietMode>,
    quiet_interval: f64,
    next_burst: f64,
    burst_until: f64,
    pub charger_requests: u64,
}

fn channel(kind: TransportKind) -> (Sink, SimReceiver) {
    match kind {
        TransportKind::Cloud => {
            let (tx, rx) = mpsc::unbounded_channel();
            (Sink::Cloud(tx), SimReceiver::Cloud(rx))
        }
        TransportKind::Bluetooth => {
            let (tx, rx) = mpsc::unbounded_channel();
            (Sink::Ble(tx), SimReceiver::Ble(rx))
        }
    }
}

impl SimEngine {
    /// Virtual time starts `preload_s` early so the caller can generate history before showing it.
    pub fn new(scenario: Scenario, speed: f64, start: f64) -> (Self, SimReceiver) {
        let kind = scenario.provider();
        let (sink, rx) = channel(kind);
        let begin = start - scenario.preload_s();
        let mut screensaver = *b"\x01\x01\x00FCA4BD";
        screensaver[0] = 1;
        (
            Self {
                scenario,
                fixed_watts: None,
                speed: speed.clamp(1.0, SPEEDS[SPEEDS.len() - 1]),
                kind,
                sink,
                start: begin,
                now: begin,
                anchor: (Instant::now(), begin),
                state: ConnState::Disconnected,
                want: true,
                device: Device {
                    brightness: 80,
                    timer: 5,
                    screensaver,
                    mode: (0, 0),
                    custom: None,
                    woken_at: begin,
                },
                poll_s: 10.0,
                next_poll: begin,
                connect_at: begin,
                next_state: begin,
                pending: None,
                fault: None,
                pictures: None,
                cloud_offline_since: None,
                down_until: 0.0,
                quiet: None,
                quiet_interval: 600.0,
                next_burst: 0.0,
                burst_until: 0.0,
                charger_requests: 0,
            },
            rx,
        )
    }

    /// Settings of the simulated charger. Nothing from the real configuration is copied.
    pub fn settings(scenario: Scenario) -> Settings {
        let mut s = Settings::default();
        let profile = s.new_profile(SIM_ADDRESS, SIM_NAME, None);
        s.add_profile(profile, true);
        s.transport = scenario.provider().as_str().into();
        s.mode_control_enabled = true;
        s.cloud_mode_control_enabled = true;
        s.csv_enabled = false;
        s.active_data.brightness_schedule_enabled = false;
        s.active_data.night_mode = if scenario == Scenario::Overnight {
            night::MODE_DARK.into()
        } else {
            night::MODE_OFF.into()
        };
        s.active_data.night_start = "22:30".into();
        s.active_data.night_end = "06:30".into();
        debug_assert!(parse_time(&s.active_data.night_start).is_some());
        s
    }

    pub fn now(&self) -> f64 {
        self.now
    }

    pub fn kind(&self) -> TransportKind {
        self.kind
    }

    /// Continue from the current virtual time at real pace (after preloading or a speed change).
    pub fn sync_clock(&mut self) {
        self.anchor = (Instant::now(), self.now);
    }

    pub fn set_speed(&mut self, speed: f64) {
        self.speed = speed.clamp(1.0, SPEEDS[SPEEDS.len() - 1]);
        self.sync_clock();
    }

    /// Virtual time that should have been reached by now.
    pub fn target_time(&self) -> f64 {
        self.anchor.1 + self.anchor.0.elapsed().as_secs_f64() * self.speed
    }

    /// Provider the scenario wants at this moment, if it differs from the active one.
    pub fn provider_change(&self) -> Option<TransportKind> {
        if self.scenario == Scenario::FailedSwitch {
            // Every 5 min: Bluetooth is tried for 40 s, never answers, and the Cloud is selected again
            let trying = (240.0..280.0).contains(&(self.now - self.start).rem_euclid(300.0));
            let want = if trying { TransportKind::Bluetooth } else { TransportKind::Cloud };
            return (want != self.kind).then_some(want);
        }
        let period = self.scenario.switch_period_s()?;
        let want = if ((self.now - self.start) / period) as i64 % 2 == 0 {
            TransportKind::Cloud
        } else {
            TransportKind::Bluetooth
        };
        (want != self.kind).then_some(want)
    }

    /// Polling interval the scenario sets at this moment, if it differs from the one in use.
    pub fn polling_change(&self) -> Option<f64> {
        if self.scenario != Scenario::PollingChange {
            return None;
        }
        let want = [2.0, 5.0, 10.0][((self.now - self.start) / 240.0) as usize % 3];
        (want != self.poll_s).then_some(want)
    }

    pub fn switch_provider(&mut self, kind: TransportKind) -> SimReceiver {
        let (sink, rx) = channel(kind);
        self.kind = kind;
        self.sink = sink;
        self.state = ConnState::Disconnected;
        self.pending = None;
        self.quiet = None;
        self.connect_at = self.now + if self.scenario == Scenario::SwitchWithGaps { 40.0 } else { HANDOVER_S };
        self.next_poll = self.connect_at;
        self.next_state = self.now;
        rx
    }

    /// The simulated LCD: lit until the timeout after the last request, or while the clock shows.
    pub fn screen_lit(&self) -> bool {
        self.device.screensaver[0] == 1
            || self.device.timer == 0
            || self.now - self.device.woken_at < 60.0 * f64::from(self.device.timer)
    }

    fn emit_state(&mut self, state: ConnState, detail: &str) {
        if self.state == state {
            return;
        }
        self.state = state;
        let detail = format!("simulated: {detail}");
        match &self.sink {
            Sink::Cloud(tx) => drop(tx.send(CloudEvent::StateChanged { state, detail })),
            Sink::Ble(tx) => drop(tx.send(BleEvent::StateChanged { state, detail })),
        }
    }

    fn emit_outcome(&self, kind: &str, confirmed: bool, detail: &str) {
        let (cloud, ble) = if confirmed {
            (WriteOutcomeStage::Confirmed, BleWriteStage::Confirmed)
        } else {
            (WriteOutcomeStage::Applying, BleWriteStage::Applying)
        };
        self.emit_stage(kind, cloud, ble, &format!("simulated: {detail}"));
    }

    fn emit_stage(&self, kind: &str, cloud: WriteOutcomeStage, ble: BleWriteStage, detail: &str) {
        let (kind, detail) = (kind.to_string(), detail.to_string());
        match &self.sink {
            Sink::Cloud(tx) => drop(tx.send(CloudEvent::WriteOutcome { kind, stage: cloud, detail })),
            Sink::Ble(tx) => drop(tx.send(BleEvent::WriteOutcome { kind, stage: ble, detail })),
        }
    }

    /// The charger clock has its own record, as with the real engines.
    fn emit_clock(&self, status: &str, detail: &str) {
        let rec = ClockAttemptRecord {
            reason: "manual".into(),
            status: status.into(),
            detail: detail.into(),
            at: self.now,
            offset: None,
            sent: "time of this PC".into(),
            transport: "simulated".into(),
        };
        match &self.sink {
            Sink::Cloud(tx) => drop(tx.send(CloudEvent::ClockInit(rec))),
            Sink::Ble(tx) => drop(tx.send(BleEvent::ClockInit(rec))),
        }
    }

    /// A finished upload: the new picture takes the only place, and the screen if the old one was on it.
    pub fn install_wallpaper(&mut self, id: &str) {
        let Ok(id) = <[u8; 6]>::try_from(id.as_bytes()) else { return };
        if self.device.custom.is_some_and(|old| old[..] == self.device.screensaver[3..9]) {
            self.device.screensaver[3..9].copy_from_slice(&id);
        }
        self.device.custom = Some(id);
        if self.state == ConnState::Connected {
            self.send_device_state();
        }
    }

    fn log(&self, line: String) {
        match &self.sink {
            Sink::Cloud(tx) => drop(tx.send(CloudEvent::FrameLog(line))),
            Sink::Ble(tx) => drop(tx.send(BleEvent::Diagnostic(line))),
        }
    }

    fn touch(&mut self) {
        self.device.woken_at = self.now;
        self.charger_requests += 1;
    }

    fn send_device_state(&mut self) {
        self.touch();
        let d = &self.device;
        let mut data = vec![0u8; 86];
        data[1] = 58;
        data[2] = d.brightness;
        data[3] = d.timer;
        data[4] = d.mode.0;
        data[5] = d.mode.1;
        data[40..49].copy_from_slice(&d.screensaver);
        let mut stored = vec![*b"FCA4BD", *b"31F207", *b"1D451E", *b"C41073"];
        stored.extend(d.custom);
        data[49] = stored.len() as u8;
        for (i, id) in stored.iter().enumerate() {
            data[50 + 6 * i..56 + 6 * i].copy_from_slice(id);
        }
        let parsed = build_frame(SOF_QUERY, 0x01, &data)
            .and_then(|raw| parse_frame(&raw))
            .and_then(|f| parse_state_frame(&f, self.now));
        if let Ok(st) = parsed {
            self.log(format!("RX AA 01 ({}B)", data.len()));
            match &self.sink {
                Sink::Cloud(tx) => drop(tx.send(CloudEvent::DeviceState(st))),
                Sink::Ble(tx) => drop(tx.send(BleEvent::DeviceState(st))),
            }
        }
    }

    fn send_ports(&mut self) {
        self.touch();
        let t = self.now - self.start;
        let mut data = vec![0u8; 63];
        for i in 0..N_PORTS {
            let (volts, amps, proto) = match self.fixed_watts {
                Some(w) => {
                    let w = f64::from(w[i]);
                    let v = if w > 60.0 { 20.0 } else if w > 25.0 { 15.0 } else if w > 8.0 { 9.0 } else { 5.0 };
                    if w > 0.05 { (v, w / v, if w > 25.0 { 5 } else if w > 8.0 { 6 } else { 0 }) } else { (0.0, 0.0, 0) }
                }
                None => self.scenario.port(i, t),
            };
            let tenths = |v: f64| ((v * 10.0).round() as u16).to_be_bytes();
            let step_amps = (amps.max(0.0) * 10.0).round() / 10.0;
            let watts = self.fixed_watts.map_or(volts * step_amps, |w| f64::from(w[i]));
            data[7 * i..7 * i + 2].copy_from_slice(&tenths(volts));
            data[7 * i + 2..7 * i + 4].copy_from_slice(&tenths(step_amps));
            data[7 * i + 4..7 * i + 6].copy_from_slice(&tenths(watts));
            data[7 * i + 6] = u8::from(volts > 0.0);
            if i < 7 {
                data[56 + i] = proto;
            }
        }
        let parsed = build_frame(SOF_QUERY, 0x06, &data)
            .and_then(|raw| parse_frame(&raw))
            .and_then(|f| parse_port_frame(&f, self.now));
        if let Ok(snapshot) = parsed {
            match &self.sink {
                Sink::Cloud(tx) => {
                    let _ = tx.send(CloudEvent::PortSnapshot { snapshot, reply_time_s: self.now });
                    let _ = tx.send(CloudEvent::FrameLog("RX AA 06 (63B)".into()));
                }
                Sink::Ble(tx) => {
                    let _ = tx.send(BleEvent::PortSnapshot { snapshot, raw_hex: String::new() });
                }
            }
        }
    }

    /// Link behaviour of the scenario: `(reachable, answering)`.
    fn link(&self) -> (bool, bool) {
        if self.now < self.connect_at || self.now < self.down_until {
            return (false, false);
        }
        if self.scenario == Scenario::SwitchWithGaps {
            // Readings missing in the middle of each stretch, longer than its transport tolerates
            let missing = if self.kind == TransportKind::Cloud { 45.0 } else { 18.0 };
            let into = (self.now - self.start).rem_euclid(240.0) - 120.0;
            return (true, !(0.0..missing).contains(&into));
        }
        if self.scenario == Scenario::FailedSwitch {
            return (self.found(), self.found());
        }
        if self.scenario == Scenario::LinkLoss {
            // Every 5 min: 35 s without a link, and later 5 s, which misses no reading that is due
            let into = (self.now - self.start).rem_euclid(300.0);
            let up = !(90.0..125.0).contains(&into) && !(210.0..215.0).contains(&into);
            return (up, up);
        }
        if self.scenario != Scenario::ConnectionLoss {
            return (true, true);
        }
        // The cycle starts healthy when the scenario comes on screen.
        match (self.now - self.start - self.scenario.preload_s()).rem_euclid(240.0) {
            x if x < 100.0 => (true, true),
            x if x < 170.0 => (true, false),
            x if x < 205.0 => (false, false),
            _ => (true, true),
        }
    }

    /// Whether the active transport can find the charger at all.
    fn found(&self) -> bool {
        self.scenario != Scenario::FailedSwitch || self.kind == TransportKind::Cloud
    }

    fn next_poll_delay(&self) -> f64 {
        if self.scenario == Scenario::IrregularPolling {
            let step = (self.now * 0.5) as i64;
            // 11-17 s Cloud round trips, with an occasional missed reply.
            let miss = if noise(3, step) > 0.86 { 34.0 } else { 0.0 };
            return 14.0 + 3.0 * noise(2, step) + miss;
        }
        if self.scenario.about_connection() {
            // A Cloud cycle takes 12-16 s, as measured on the charger. Bluetooth is assumed to keep its interval.
            let jitter = noise(4, (self.now * 2.0) as i64);
            return match self.kind {
                TransportKind::Cloud => self.poll_s + 4.0 + 2.0 * jitter,
                TransportKind::Bluetooth => self.poll_s + if jitter > 0.6 { 0.5 } else { 0.0 },
            };
        }
        self.poll_s
    }

    fn finish_write(&mut self, w: Write) {
        let manual_clock = matches!(w, Write::Clock);
        if let Some(fault) = self.fault {
            let failed = (WriteOutcomeStage::Failed, BleWriteStage::Failed, "failed");
            let unknown = (WriteOutcomeStage::Unknown, BleWriteStage::Unknown, "unknown");
            let ((cloud, ble, status), detail) = match fault {
                WriteFault::Refused => (failed, "charger rejected the command (status 0x01)"),
                WriteFault::NotTaken => (failed, "read-back mismatch: the charger kept its old value"),
                WriteFault::NoReadback => (unknown, "acknowledged; read-back unavailable (nothing resent)"),
                WriteFault::Lost => (unknown, "cloud write uncertain (nothing resent): request timed out"),
                WriteFault::Silent | WriteFault::LinkLost => return,
            };
            if fault == WriteFault::NotTaken {
                self.send_device_state();
            }
            if fault == WriteFault::NoReadback {
                self.carry_out(&w);
            }
            if manual_clock {
                self.emit_clock(status, detail);
            } else {
                self.emit_stage(w.kind(), cloud, ble, detail);
            }
            return;
        }
        let kind = self.carry_out(&w);
        self.send_device_state();
        if manual_clock {
            self.emit_clock("accepted", "acknowledged");
        } else {
            self.emit_outcome(kind, true, "confirmed by read-back");
        }
    }

    fn carry_out(&mut self, w: &Write) -> &'static str {
        match w {
            Write::Brightness(l) => {
                self.device.brightness = *l;
                "brightness"
            }
            Write::Mode(code, mask) => {
                self.device.mode = (*code, *mask);
                "mode"
            }
            Write::Clock => "time",
            Write::Display(req) => match req {
                DisplayWriteRequest::Timer(m) => {
                    self.device.timer = *m;
                    "timer"
                }
                DisplayWriteRequest::Clock(on) => {
                    self.device.screensaver[0] = u8::from(*on);
                    "clock"
                }
                DisplayWriteRequest::Appearance { time_24h, clock_style, wallpaper } => {
                    self.device.screensaver[1] = u8::from(*time_24h);
                    self.device.screensaver[2] = *clock_style;
                    if wallpaper.len() == 6 {
                        self.device.screensaver[3..9].copy_from_slice(wallpaper.as_bytes());
                    }
                    "appearance"
                }
                DisplayWriteRequest::Time => "time",
            },
        }
    }

    fn queue(&mut self, kind: &str, w: Write) {
        if self.state != ConnState::Connected {
            self.emit_stage(
                kind,
                WriteOutcomeStage::Failed,
                BleWriteStage::Failed,
                "not sent: the charger is not connected",
            );
            return;
        }
        if self.pending.is_some() {
            self.emit_stage(
                kind,
                WriteOutcomeStage::Busy,
                BleWriteStage::Busy,
                "another configuration change is already in progress",
            );
            return;
        }
        if self.fault == Some(WriteFault::LinkLost) {
            self.down_until = self.now + 30.0;
        }
        self.touch();
        self.log(format!("TX SET {kind} (simulated)"));
        self.emit_outcome(kind, false, "sending command");
        self.pending = Some((self.now + WRITE_TAKES_S, w));
    }

    /// Advance the simulated charger and link to `to` (at most [`MAX_STEP_S`] ahead).
    pub fn advance(&mut self, to: f64) {
        while self.now < to {
            self.now = (self.now + 0.5).min(to);
            self.step();
        }
    }

    fn step(&mut self) {
        if !self.want {
            self.emit_state(ConnState::Disconnected, "disconnected");
            return;
        }
        let (reachable, answering) = self.link();
        if !reachable {
            if let Some((_, w)) = self.pending.take()
                && !matches!(w, Write::Clock)
            {
                self.emit_stage(
                    w.kind(),
                    WriteOutcomeStage::Failed,
                    BleWriteStage::Failed,
                    "not sent: the connection was interrupted",
                );
            }
            if matches!(self.state, ConnState::Disconnected | ConnState::Discovering | ConnState::Connecting) {
                // Bluetooth has to find the charger first, as the real engine reports it
                if self.kind == TransportKind::Bluetooth && self.now < self.connect_at - 1.0 || !self.found() {
                    self.emit_state(ConnState::Discovering, "searching for the charger");
                } else {
                    self.emit_state(ConnState::Connecting, "connecting");
                }
            } else {
                self.emit_state(ConnState::Reconnecting, "link lost");
            }
            return;
        }
        if self.state != ConnState::Connected {
            self.emit_state(ConnState::Connected, "connected");
            self.next_state = self.now;
            self.next_poll = self.now;
        }
        if let Some((due, _)) = self.pending
            && self.now >= due
            && let Some((_, w)) = self.pending.take()
        {
            self.finish_write(w);
        }
        match self.quiet {
            Some(QuietMode::Dark) => return,
            Some(QuietMode::Sample) => {
                if self.now >= self.next_burst {
                    self.burst_until = self.now + SAMPLE_BURST_S;
                    self.next_burst = self.now + self.quiet_interval;
                }
                if self.now >= self.burst_until {
                    return;
                }
            }
            None => {
                if answering && self.now >= self.next_state {
                    self.next_state = self.now + STATE_EVERY_S;
                    self.send_device_state();
                }
            }
        }
        if self.now >= self.next_poll {
            self.next_poll = self.now + self.next_poll_delay();
            if answering {
                self.send_ports();
            }
        }
    }
}

fn display_kind(req: &DisplayWriteRequest) -> &'static str {
    match req {
        DisplayWriteRequest::Timer(_) => "timer",
        DisplayWriteRequest::Clock(_) => "clock",
        DisplayWriteRequest::Appearance { .. } => "appearance",
        DisplayWriteRequest::Time => "time",
    }
}

impl Write {
    fn kind(&self) -> &'static str {
        match self {
            Self::Brightness(_) => "brightness",
            Self::Mode(..) => "mode",
            Self::Clock => "time",
            Self::Display(req) => display_kind(req),
        }
    }
}

impl TransportBackend for SimEngine {
    fn capabilities(&self) -> TransportCapabilities {
        match self.kind {
            TransportKind::Cloud => CLOUD_CAPABILITIES,
            TransportKind::Bluetooth => BLUETOOTH_CAPABILITIES,
        }
    }
    fn state(&self) -> ConnState {
        self.state
    }
    fn start(&mut self) {}
    fn connect(&mut self) {
        self.want = true;
    }
    fn disconnect(&mut self, _timeout_s: Option<f64>) -> bool {
        self.want = false;
        true
    }
    fn shutdown(&mut self, _timeout_s: f64, _verify_release: bool) -> bool {
        self.want = false;
        true
    }
    fn set_poll_interval(&mut self, seconds: f64) {
        self.poll_s = seconds.max(1.0);
    }
    fn set_auto_reconnect(&mut self, _enabled: bool) {}
    fn set_quiet(&mut self, mode: Option<QuietMode>, interval_s: f64) {
        if self.quiet == mode && (mode != Some(QuietMode::Sample) || self.quiet_interval == interval_s) {
            return;
        }
        self.quiet = mode;
        self.quiet_interval = interval_s.max(60.0);
        self.next_burst = self.now + self.quiet_interval;
        self.burst_until = 0.0;
        self.next_state = self.now;
        self.next_poll = self.now;
    }
    fn quiet_status(&self) -> QuietStatus {
        let sampling = self.quiet == Some(QuietMode::Sample);
        let burst = sampling && self.now < self.burst_until;
        QuietStatus {
            mode: self.quiet,
            interval_s: self.quiet_interval,
            burst,
            next_burst_in: (sampling && !burst).then_some((self.next_burst - self.now).max(0.0)),
        }
    }
    fn request_state_read(&mut self) {
        if self.state == ConnState::Connected {
            self.send_device_state();
        }
    }
    fn request_mode_change(&mut self, code: u8, priority_mask: Option<u8>) {
        self.queue("mode", Write::Mode(code, priority_mask.unwrap_or(0)));
    }
    fn request_brightness(&mut self, level: u8) {
        self.queue("brightness", Write::Brightness(level));
    }
    fn request_display(&mut self, req: DisplayWriteRequest) {
        self.queue(display_kind(&req), Write::Display(req));
    }
    fn request_clock_sync(&mut self) -> Result<(), String> {
        if self.state != ConnState::Connected {
            return Err("the charger is not connected".into());
        }
        if self.pending.is_some() {
            return Err("another configuration change is already in progress".into());
        }
        self.queue("time", Write::Clock);
        Ok(())
    }
    fn has_session(&self) -> bool {
        true
    }
    fn health(&self) -> Option<x783_core::connectivity::CloudHealth> {
        if self.kind != TransportKind::Cloud {
            return None;
        }
        let problem = self.cloud_offline_since.map(|since| x783_core::connectivity::CloudProblem {
            kind: x783_core::connectivity::P_OFFLINE.into(),
            since: Some(since),
        });
        Some(x783_core::connectivity::CloudHealth {
            last_reply: Some(self.now),
            last_answer: Some(self.now),
            problem,
            ..Default::default()
        })
    }
}
