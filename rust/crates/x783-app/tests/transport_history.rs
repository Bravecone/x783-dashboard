//! Readings acquired earlier keep their meaning when the transport or the polling interval changes.
//! Everything runs on the simulated clock; no charger, radio or account is involved.
#![cfg(simulator)]

use std::cell::RefCell;
use std::rc::Rc;

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{self, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, PhysicalSize, Rgb8Pixel};
use tempfile::TempDir;
use x783_app::{FullDashboardWindow, QuickFlyoutWindow};
use x783_app::appearance::TransportDisplay;
use x783_app::buildinfo::{BuildKind, RuntimePaths};
use x783_app::graphics::ChartSample;
use x783_app::power_viz::overview::Window;
use x783_app::power_viz::transport::{Label, SpanKind, TransportHistory, colour};
use x783_app::power_viz::{contiguous_segments, detect_latest_power_event};
use x783_app::sim::{FIXTURE_TIME, Scenario};
use x783_app::state::AppController;
use x783_core::connection_log::{ConnectionEvent, ConnectionLoss, TransportChange};
use x783_core::transport::{ConnState, TransportKind};

const CLOUD: i32 = 0;
const BLUETOOTH: i32 = 1;

struct Headless(Rc<MinimalSoftwareWindow>);
impl platform::Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

struct Bench {
    ctrl: AppController,
    win: FullDashboardWindow,
    sw: Rc<MinimalSoftwareWindow>,
    _tmp: TempDir,
}

impl Bench {
    fn new(scenario: Scenario) -> Self {
        let sw = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        // Only the first bench of a test sets it
        let _ = platform::set_platform(Box::new(Headless(sw.clone())));
        sw.set_size(slint::PhysicalSize::new(1060, 700));
        let tmp = TempDir::new().unwrap();
        let mut ctrl = AppController::new(
            RuntimePaths {
                build_kind: BuildKind::DevBuild,
                use_production: false,
                settings_dir: tmp.path().join("settings"),
                local_dir: tmp.path().join("local"),
                shared_lock_dir: tmp.path().join("lock"),
                csv_default_dir: tmp.path().join("csv"),
                provisioning_dir: tmp.path().join("prov"),
                custom_settings_dir: true,
                instance_badge: String::new(),
                app_user_model_id: "X783Dashboard.App.Dev",
            },
            Some(true),
        );
        ctrl.start_simulation_at(scenario, 1.0, scenario.start_time(FIXTURE_TIME), None).unwrap();
        Self { ctrl, win: FullDashboardWindow::new().unwrap(), sw, _tmp: tmp }
    }

    fn play(&mut self, seconds: f64) {
        let to = self.ctrl.now() + seconds;
        self.ctrl.advance_simulation_to(to);
    }

    /// Energy, average, peak and coverage as the Overview words them, and what hovering reports.
    fn shown(&mut self) -> Vec<String> {
        self.ctrl.sync_dashboard(&self.win);
        let mut out: Vec<String> = vec![
            self.win.get_hour_energy().into(),
            self.win.get_hour_peak().into(),
            self.win.get_hour_coverage().into(),
            self.win.get_overview_average().into(),
            self.win.get_overview_peak().into(),
        ];
        for i in 0..=80 {
            self.ctrl.inspect_overview(&self.win, Some(i as f32 / 80.0), 0);
            out.push(self.win.get_scrub_text().into());
        }
        self.ctrl.inspect_overview(&self.win, Some(-1.0), 0);
        out
    }

    /// Readings of a fixed period, as the graphs receive them.
    fn readings(&self, from: f64, to: f64) -> Vec<ChartSample> {
        let h = self.ctrl.telemetry.history.window(3600.0, self.ctrl.now());
        (0..h.timestamps.len())
            .filter(|&i| (from..to).contains(&h.timestamps[i]))
            .map(|i| ChartSample {
                timestamp: h.timestamps[i],
                total: h.total[i] as f32,
                ports: std::array::from_fn(|p| h.ports[i][p] as f32),
                planned_gap: false,
                acquired: h.acquired[i],
                paused_from: f64::INFINITY,
                age_label: String::new(),
            })
            .collect()
    }

    /// Everything derived from the readings of a fixed period.
    fn meaning(&self, from: f64, to: f64) -> String {
        let samples = self.readings(from, to);
        let s = Window { samples: &samples, start: from, end: to, gaps: &[] }.stats(None);
        format!(
            "{:?} {} {} {:?} {:?}",
            s.peak,
            s.seconds,
            s.watt_seconds,
            contiguous_segments(&samples),
            detect_latest_power_event(&samples).map(|e| e.0),
        )
    }

    /// Intervals without readings that count as gaps.
    fn gaps(&self) -> Vec<(TransportKind, f64)> {
        self.readings(0.0, f64::MAX)
            .windows(2)
            .filter(|p| !p[0].holds_until(p[1].timestamp))
            .map(|p| (p[0].acquired.transport, p[1].timestamp - p[0].timestamp))
            .collect()
    }

    /// The timeline of the last `seconds`, as the graphs receive it.
    fn timeline(&self, seconds: f64) -> TransportHistory {
        let end = self.ctrl.now();
        let gaps: Vec<_> = self.ctrl.telemetry.connection.paused(end).collect();
        let samples = self.readings(end - seconds, f64::MAX);
        let window = Window { samples: &samples, start: end - seconds, end, gaps: &gaps };
        TransportHistory::new(
            &window,
            self.ctrl.telemetry.history.before(end - seconds, None),
            self.ctrl.telemetry.connection.events(),
            self.ctrl.telemetry.conn_state == ConnState::Connected,
        )
    }

    fn changes(&self) -> Vec<TransportChange> {
        let of = |e: &ConnectionEvent| if let ConnectionEvent::Change(c) = e { Some(*c) } else { None };
        self.ctrl.telemetry.connection.events().filter_map(of).collect()
    }

    fn losses(&self) -> Vec<ConnectionLoss> {
        let of = |e: &ConnectionEvent| if let ConnectionEvent::Loss(l) = e { Some(*l) } else { None };
        self.ctrl.telemetry.connection.events().filter_map(of).collect()
    }

    /// First readings over another transport than the reading before.
    fn boundaries(&self) -> Vec<(f64, TransportKind)> {
        self.readings(0.0, f64::MAX)
            .windows(2)
            .filter(|p| p[0].acquired.transport != p[1].acquired.transport)
            .map(|p| (p[1].timestamp, p[1].acquired.transport))
            .collect()
    }

    /// What the strip says at time `ts` when it shows the last `seconds`.
    fn told(&self, ts: f64, seconds: f64) -> String {
        let x = (ts - (self.ctrl.now() - seconds)) / seconds;
        self.timeline(seconds).describe(x as f32, 575.0)
    }

    /// Start, measured and unmeasured time and energy of every open session.
    fn sessions(&self) -> Vec<(f64, f64, f64, f64)> {
        (0..8)
            .filter_map(|p| self.ctrl.telemetry.port_states.get(p)?.session.as_ref())
            .map(|s| (s.start, s.measured_s, s.unmeasured_s, s.energy_wh))
            .collect()
    }
}

#[test]
fn a_switch_to_bluetooth_does_not_change_what_the_cloud_measured() {
    let mut b = Bench::new(Scenario::IrregularPolling);
    b.play(1500.0);
    let before = b.shown();
    b.ctrl.select_transport(BLUETOOTH);
    assert_eq!(b.shown(), before);
}

#[test]
fn a_switch_to_the_cloud_does_not_bridge_bluetooth_gaps() {
    let mut b = Bench::new(Scenario::ExtendedHistory);
    for _ in 0..20 {
        b.play(60.0);
        let _ = b.ctrl.toggle_connect();
        b.play(18.0);
        let _ = b.ctrl.toggle_connect();
    }
    let before = b.shown();
    b.ctrl.select_transport(CLOUD);
    assert_eq!(b.shown(), before);
}

#[test]
fn switching_there_and_back_within_one_interval_leaves_no_mark() {
    let mut b = Bench::new(Scenario::IrregularPolling);
    b.play(600.0);
    let (from, to) = (b.ctrl.now() - 600.0, b.ctrl.now());
    let (shown, meaning) = (b.shown(), b.meaning(from, to));
    for transport in [BLUETOOTH, CLOUD, BLUETOOTH, CLOUD] {
        b.ctrl.select_transport(transport);
        assert_eq!(b.shown(), shown);
    }
    b.play(120.0);
    assert_eq!(b.meaning(from, to), meaning);
    let kinds = b.readings(0.0, f64::MAX).iter().all(|s| s.acquired.transport == TransportKind::Cloud);
    assert!(kinds, "Bluetooth delivered no reading");
}

#[test]
fn repeated_switching_never_changes_a_finished_minute() {
    let mut b = Bench::new(Scenario::RepeatedSwitch);
    let t0 = b.ctrl.now();
    let mut finished: Vec<(f64, String)> = Vec::new();
    let mut transports = std::collections::BTreeSet::new();
    for step in 1..=240 {
        b.play(5.0);
        transports.insert(b.ctrl.is_cloud_mode());
        for (from, meaning) in &finished {
            assert_eq!(&b.meaning(*from, from + 60.0), meaning, "minute at {}", from - t0);
        }
        if step % 12 == 0 {
            let from = b.ctrl.now() - 60.0;
            finished.push((from, b.meaning(from, from + 60.0)));
        }
    }
    assert_eq!((transports.len(), finished.len()), (2, 20));
    assert_eq!(b.gaps(), [], "every handover delivered its next reading in time");
    // 46 handovers later: the same four sessions, all of their time accounted for
    let sessions = b.sessions();
    assert_eq!(sessions.len(), 4);
    let last = b.readings(0.0, f64::MAX).last().unwrap().timestamp;
    for (start, measured, unmeasured, energy) in sessions {
        assert!(last - start > 2000.0);
        assert!((measured + unmeasured - (last - start)).abs() < 1e-6);
        assert!(energy > 0.0);
        assert_eq!(unmeasured, 0.0, "no reading was missed, so nothing is unmeasured");
    }
}

#[test]
fn a_seamless_handover_shows_no_gap_and_ends_no_session() {
    let mut b = Bench::new(Scenario::ProviderSwitch);
    let started: Vec<f64> = b.sessions().iter().map(|s| s.0).collect();
    b.play(1200.0);
    assert_eq!(b.gaps(), []);
    let samples = b.readings(0.0, f64::MAX);
    assert_eq!(contiguous_segments(&samples), [(0, samples.len() - 1)]);
    assert_eq!(b.sessions().iter().map(|s| s.0).collect::<Vec<_>>(), started);
    // Realistic spacing, unlike the even 10 s of the other scenarios
    let spacing = |kind| {
        let of: Vec<f64> = samples
            .windows(2)
            .filter(|p| p.iter().all(|s| s.acquired.transport == kind))
            .map(|p| p[1].timestamp - p[0].timestamp)
            .collect();
        (of.iter().copied().fold(f64::MAX, f64::min), of.iter().copied().fold(0.0, f64::max))
    };
    let (cloud, ble) = (spacing(TransportKind::Cloud), spacing(TransportKind::Bluetooth));
    assert!(cloud.0 >= 12.0 && cloud.1 <= 16.5 && cloud.1 - cloud.0 > 2.0, "{cloud:?}");
    assert_eq!(ble, (2.0, 2.5));
}

#[test]
fn genuine_gaps_stay_gaps_on_both_transports_and_during_a_handover() {
    let mut b = Bench::new(Scenario::SwitchWithGaps);
    b.play(60.0); // 960 s: two stretches of each transport
    let t0 = b.ctrl.now() - 960.0;
    let gaps = b.gaps();
    // In the middle of each of the four stretches, and at the three changes between them
    assert_eq!(gaps.len(), 7, "{gaps:?}");
    let of = |kind| gaps.iter().filter(|g| g.0 == kind).map(|g| g.1).collect::<Vec<_>>();
    assert!(of(TransportKind::Cloud).iter().all(|&s| s > 40.0), "{gaps:?}");
    assert!(of(TransportKind::Bluetooth).iter().any(|&s| s < 30.0), "{gaps:?}");

    // Nothing is invented: no reading of 0 W, and energy only for the time between held readings
    let samples = b.readings(0.0, f64::MAX);
    assert!(samples.iter().all(|s| s.total > 100.0));
    let stats = Window { samples: &samples, start: t0, end: b.ctrl.now(), gaps: &[] }.stats(None);
    let span = samples.last().unwrap().timestamp - samples[0].timestamp;
    let missing: f64 = gaps.iter().map(|g| g.1).sum();
    assert!((stats.seconds - (span - missing)).abs() < 1e-6);
    // Charging went on throughout
    assert_eq!(b.sessions().len(), 4);
    assert!(b.sessions().iter().all(|s| s.0 < t0 + 1.0));
}

#[test]
fn a_switch_during_stay_dark_keeps_the_pause_planned() {
    let mut b = Bench::new(Scenario::Overnight);
    b.play(1500.0); // 22:50, dark since 22:30
    assert!(b.ctrl.readings_suspended());
    let sessions = b.sessions();
    assert!(!sessions.is_empty());
    let before = b.shown();
    b.ctrl.select_transport(BLUETOOTH);
    assert_eq!(b.shown(), before);
    b.play(1200.0);
    assert_eq!(b.ctrl.telemetry.conn_state, ConnState::Connected);
    assert!(b.ctrl.readings_suspended(), "Bluetooth keeps the screen dark as well");
    assert_eq!(b.sessions().iter().map(|s| s.0).collect::<Vec<_>>(), sessions.iter().map(|s| s.0).collect::<Vec<_>>());
    let dark = b.ctrl.now() - 1000.0;
    assert!(b.readings(dark, f64::MAX).is_empty());
}

#[test]
fn sessions_and_graphs_agree_on_every_interval() {
    // Losses, switches, gaps, polling changes, a night pause and manual disconnects
    for scenario in Scenario::ALL {
        let mut b = Bench::new(scenario);
        for step in 0..30 {
            b.play(37.0);
            if step % 7 == 3 {
                let _ = b.ctrl.toggle_connect();
                b.play(if step % 2 == 0 { 6.0 } else { 50.0 });
                let _ = b.ctrl.toggle_connect();
            }
        }
        let samples = b.readings(0.0, f64::MAX);
        let (start, end) = (samples[0].timestamp, b.ctrl.now());
        let gaps: Vec<_> = b.ctrl.telemetry.connection.paused(end).collect();
        let window = Window { samples: &samples, start, end, gaps: &gaps };
        let mut compared = 0;
        for port in 0..8 {
            let Some(s) = b.ctrl.telemetry.port_states.get(port).and_then(|p| p.session.as_ref()) else { continue };
            // Compare equal periods: the history ends after an hour, and the interval in which a charge
            // begins or ends belongs to the graph but not to the session
            if s.start != start || samples.iter().any(|r| r.ports[port] <= 0.0) {
                continue;
            }
            let g = window.stats(Some(port));
            assert!((g.seconds - s.measured_s).abs() < 1e-3, "{scenario:?} port {port}: {} and {}", g.seconds, s.measured_s);
            let (graph, session) = (g.watt_seconds / 3600.0, s.energy_wh);
            assert!((graph - session).abs() < 1e-4 * session.max(1.0), "{scenario:?} port {port}: {graph} and {session} Wh");
            compared += 1;
        }
        let steady = matches!(scenario, Scenario::MultiPort | Scenario::Overnight | Scenario::ConnectionLoss) || scenario.about_connection();
        assert!(!steady || compared > 0, "{scenario:?}");
    }
}

#[test]
fn every_change_is_completed_by_the_first_reading_over_the_new_transport() {
    for scenario in [Scenario::ProviderSwitch, Scenario::RepeatedSwitch, Scenario::SwitchWithGaps] {
        let mut b = Bench::new(scenario);
        b.play(600.0);
        let done: Vec<_> = b.changes().iter().filter_map(|c| Some((c.completed?, c.to))).collect();
        assert_eq!(done, b.boundaries(), "{scenario:?}");
        assert!(done.len() >= 6);
        for c in b.changes().iter().filter(|c| c.completed.is_some()) {
            let (connected, completed) = (c.connected.unwrap(), c.completed.unwrap());
            assert!(c.requested < connected && connected <= completed, "{c:?}");
            assert_ne!(c.from, c.to);
        }
        assert_eq!(b.losses(), [], "leaving a transport on request is not a loss");
        // Both directions occur
        for to in [TransportKind::Cloud, TransportKind::Bluetooth] {
            assert!(done.iter().any(|d| d.1 == to));
        }
    }
}

#[test]
fn a_requested_change_is_not_shown_as_made() {
    let mut b = Bench::new(Scenario::MultiPort);
    b.play(60.0);
    b.ctrl.select_transport(BLUETOOTH);
    let asked = b.ctrl.now();
    let pending = *b.ctrl.telemetry.connection.pending().unwrap();
    assert_eq!((pending.requested, pending.connected, pending.completed), (asked, None, None));
    let t = b.timeline(300.0);
    assert_eq!(t.changes().count(), 0);
    assert!(t.spans.iter().all(|s| s.kind != SpanKind::Read(TransportKind::Bluetooth)));
    let told = b.told(asked - 0.5, 300.0);
    assert!(told.starts_with("Switching to Bluetooth") && told.contains("Not connected yet"), "{told}");

    b.play(10.0);
    let c = b.changes()[0];
    assert_eq!(b.boundaries(), [(c.completed.unwrap(), TransportKind::Bluetooth)]);
    let told = b.told(c.completed.unwrap(), 300.0);
    assert!(told.starts_with("Cloud → Bluetooth\nRequested "), "{told}");
    assert!(told.contains("First reading ") && told.ends_with("No readings missed"), "{told}");
}

#[test]
fn a_change_with_missing_readings_says_how_long() {
    let mut b = Bench::new(Scenario::SwitchWithGaps);
    b.play(60.0);
    let c = b.changes().into_iter().rfind(|c| c.completed.is_some()).unwrap();
    let done = c.completed.unwrap();
    let last = b.readings(0.0, done).last().unwrap().timestamp;
    let told = b.told(done, 300.0);
    assert!(told.ends_with(&format!("{} s without readings", (done - last) as u64)), "{told}");
    // The gap itself is neutral, and pointing at it names the change it belongs to
    let t = b.timeline(300.0);
    let gap = t.spans.iter().find(|s| s.end == done).unwrap();
    assert_eq!((gap.start, gap.kind), (last, SpanKind::Missing));
    assert_eq!(b.told((last + done) / 2.0, 300.0), told);
    // A gap in the middle of a stretch has nothing to do with a change
    let other = t.spans.iter().find(|s| s.kind == SpanKind::Missing && s.end != done).unwrap();
    let told = b.told((other.start + other.end) / 2.0, 300.0);
    assert!(told.starts_with("No readings for") && told.ends_with("The connection stayed up"), "{told}");
}

#[test]
fn a_failed_switch_leaves_a_gap_but_no_change() {
    let mut b = Bench::new(Scenario::FailedSwitch);
    b.play(20.0);
    assert_eq!(b.boundaries(), [], "Bluetooth never delivered a reading");
    let changes = b.changes();
    assert_eq!(changes.len(), 3);
    assert!(changes.iter().all(|c| c.completed.is_none() && c.connected.is_none() && c.abandoned.is_some()));
    assert_eq!(b.losses(), []);
    let t = b.timeline(300.0);
    assert_eq!(t.changes().count(), 0, "nothing is marked in the graph");
    let told = b.told(changes[2].requested, 300.0);
    assert!(told.starts_with("Cloud → Bluetooth did not complete") && told.contains("Back to Cloud"), "{told}");
    assert!(told.contains("without readings"), "{told}");
    // While it is being tried
    b.play(230.0);
    assert!(b.ctrl.telemetry.connection.pending().is_some());
    assert_eq!(b.sessions().len(), 4);
}

#[test]
fn a_loss_is_no_change_of_transport_and_not_always_a_gap() {
    let mut b = Bench::new(Scenario::LinkLoss);
    b.play(2.0);
    assert_eq!((b.changes(), b.boundaries()), (vec![], vec![]));
    let losses = b.losses();
    assert_eq!(losses.len(), 6);
    let told = |l: &ConnectionLoss| b.told(l.at, 300.0);
    let (long, short) = (losses[4], losses[5]);
    assert!((34.0..=36.5).contains(&(long.restored.unwrap() - long.at)), "{long:?}");
    assert!(told(&long).starts_with("Bluetooth connection lost") && told(&long).contains("without readings"), "{}", told(&long));
    assert!((4.0..=6.5).contains(&(short.restored.unwrap() - short.at)), "{short:?}");
    assert!(told(&short).ends_with("No readings missed"), "{}", told(&short));
    assert_eq!(b.gaps().len(), 3, "only the long losses are gaps");
    assert_eq!(b.sessions().len(), 4);
}

#[test]
fn a_polling_change_is_recorded_and_alters_nothing_earlier() {
    let mut b = Bench::new(Scenario::PollingChange);
    b.play(70.0);
    let polling: Vec<_> = b
        .ctrl
        .telemetry
        .connection
        .events()
        .map(|e| if let ConnectionEvent::Polling(p) = e { (p.from_s, p.to_s) } else { panic!("{e:?}") })
        .collect();
    assert_eq!(polling, [(2.0, 5.0), (5.0, 10.0), (10.0, 2.0), (2.0, 5.0)]);
    assert_eq!((b.gaps(), b.changes()), (vec![], vec![]));
    assert!(b.sessions().iter().all(|s| s.2 == 0.0));
    let at = b.ctrl.telemetry.connection.events().last().unwrap().at();
    assert!(b.told(at, 300.0).contains("From every 2 s to every 5 s"), "{}", b.told(at, 300.0));
}

#[test]
fn a_night_pause_is_shown_as_paused_and_not_as_missing() {
    let mut b = Bench::new(Scenario::Overnight);
    b.play(900.0); // 22:40, dark since 22:30
    let pause = b.ctrl.telemetry.connection.suspensions().next().unwrap();
    assert_eq!(pause.1, None);
    let told = b.told(pause.0 + 100.0, 900.0);
    assert!(told.starts_with("Readings paused for the night display") && told.ends_with("to now"), "{told}");
    assert!(b.timeline(900.0).labels(575.0).iter().any(|l| l.text == "Paused"));
    b.play(8.2 * 3600.0); // 06:51, resumed at 06:30
    let (from, to) = b.ctrl.telemetry.connection.suspensions().next().unwrap();
    assert!(to.unwrap() - from > 7.9 * 3600.0);
    assert_eq!(b.changes(), []);
    assert!(b.told(to.unwrap() - 60.0, 3600.0).starts_with("Readings paused"));
}

#[test]
fn the_timeline_is_complete_and_its_names_never_overlap() {
    for scenario in Scenario::ALL {
        let mut b = Bench::new(scenario);
        for _ in 0..4 {
            b.play(431.0);
            for seconds in [60.0, 300.0, 900.0, 3600.0] {
                let t = b.timeline(seconds);
                let end = b.ctrl.now();
                assert_eq!((t.spans[0].start, t.spans.last().unwrap().end), (end - seconds, end), "{scenario:?}");
                assert!(t.spans.windows(2).all(|p| p[0].end == p[1].start && p[0].kind != p[1].kind), "{scenario:?}");
                for axis in [360.0, 575.0, 1700.0] {
                    let labels = t.labels(axis);
                    assert!(labels.windows(2).all(|p: &[Label]| p[0].x + p[0].width <= p[1].x + 1e-5), "{scenario:?} {labels:?}");
                    let need = |l: &Label| 5.0 * l.text.len() as f32;
                    assert!(labels.iter().all(|l| l.width * axis >= need(l) && l.x >= 0.0 && l.x + l.width <= 1.0 + 1e-5));
                    for i in 0..=60 {
                        assert!(!t.describe(i as f32 / 60.0, axis).is_empty(), "{scenario:?} at {i}");
                    }
                }
            }
        }
    }
}

#[test]
fn hiding_transport_history_is_remembered_and_removes_only_that() {
    let mut b = Bench::new(Scenario::RepeatedSwitch);
    b.ctrl.sync_dashboard(&b.win);
    let pixels = |w: &FullDashboardWindow| w.get_viz_image().to_rgba8().unwrap();
    let (marked, size) = (pixels(&b.win), b.win.get_plot_h());
    assert!(b.win.get_show_transport(), "changes lie in the range");
    b.ctrl.inspect_transport(&b.win, 0.5);
    assert!(!b.win.get_strip_text().is_empty());
    let shown = b.shown();

    b.ctrl.set_overview_history(TransportDisplay::Never);
    let hidden = b.shown();
    assert!(!b.win.get_show_transport() && b.ctrl.appearance.flyout_transport);
    assert_eq!(b.win.get_strip_text(), "");
    assert_ne!(pixels(&b.win).as_bytes(), marked.as_bytes(), "the marks are gone");
    assert_eq!(b.win.get_plot_h(), size, "the graph keeps its size");
    assert_eq!(hidden[..5], shown[..5], "energy, peak, coverage and average do not depend on it");
    let saved = x783_app::appearance::load(&b.ctrl.paths.settings_dir);
    assert!(!saved.overview_transport && saved.flyout_transport);
}

/// Ranges of the graph, in the order of their buttons.
const RANGES: [f64; 4] = [60.0, 300.0, 900.0, 3600.0];

impl Bench {
    /// Whether the Overview shows its transport history over range `i`, and how many changes it marks.
    fn seen(&mut self, i: usize) -> (bool, usize) {
        use slint::Model;
        self.ctrl.history_window = i as i32;
        self.ctrl.sync_dashboard(&self.win);
        (self.win.get_show_transport(), self.win.get_transport_marks().row_count())
    }

    fn footer(&mut self) -> (String, String) {
        self.ctrl.sync_dashboard(&self.win);
        (self.win.get_reading_age().into(), self.win.get_reading_note().into())
    }
}

#[test]
fn a_stable_connection_shows_no_history_on_either_transport() {
    // The first connection is no change; nor is a restart, which begins with an empty log
    for transport in [CLOUD, BLUETOOTH] {
        let mut b = Bench::new(Scenario::MultiPort);
        if transport == BLUETOOTH {
            b.ctrl.select_transport(BLUETOOTH);
            b.play(3700.0);
        }
        b.play(600.0);
        for i in 0..4 {
            assert_eq!(b.seen(i), (false, 0), "transport {transport}, range {i}");
        }
        let name = if transport == CLOUD { "Cloud" } else { "Bluetooth" };
        assert_eq!(b.win.get_transport_pill_text(), name, "the header still names the transport");
        assert_eq!(b.win.get_transport_pill_state(), "", "and nothing more while it is healthy");
    }
}

#[test]
fn only_a_real_change_of_transport_reveals_the_history() {
    // Losses and reconnections over the same transport, a changed interval, attempts that failed, missing readings, a night
    for scenario in [
        Scenario::LinkLoss, Scenario::PollingChange, Scenario::FailedSwitch, Scenario::ConnectionLoss,
        Scenario::IrregularPolling, Scenario::Overnight, Scenario::ExtendedHistory, Scenario::PlugUnplug,
    ] {
        let mut b = Bench::new(scenario);
        for _ in 0..8 {
            b.play(97.0);
            for i in 0..4 {
                assert_eq!(b.seen(i), (false, 0), "{scenario:?}, range {i}");
            }
        }
        assert_eq!(b.boundaries(), [], "{scenario:?}");
        // They are still told apart where the history is always shown
        b.ctrl.set_overview_history(TransportDisplay::Always);
        assert_eq!(b.seen(1), (true, 0), "{scenario:?}");
    }
}

#[test]
fn a_change_is_shown_exactly_while_it_lies_in_the_range() {
    for (first, second) in [(BLUETOOTH, None), (BLUETOOTH, Some(CLOUD))] {
        let mut b = Bench::new(Scenario::MultiPort);
        b.play(120.0);
        b.ctrl.select_transport(first);
        assert_eq!(b.seen(1), (false, 0), "asked for, not made");
        if let Some(back) = second {
            // Cloud to Bluetooth and back again: the recovery is a change like the first one
            b.play(3700.0);
            assert_eq!(b.seen(3), (false, 0));
            b.ctrl.select_transport(back);
        }
        while b.ctrl.telemetry.connection.pending().is_some() {
            b.play(1.0);
        }
        let done = b.ctrl.telemetry.connection.last_change().unwrap().completed.unwrap();
        let mut left = [false; 4];
        while !left[3] {
            let age = b.ctrl.now() - done;
            for (i, range) in RANGES.into_iter().enumerate() {
                let inside = age <= range;
                assert_eq!(b.seen(i), (inside, usize::from(inside)), "range {i}, {age} s after the change");
                // A wider range brings the same change back, a narrower one hides it again
                left[i] = !inside;
            }
            b.play(if left[2] { 211.0 } else { 7.0 });
        }
        assert!(b.ctrl.telemetry.connection.last_change().is_some(), "Devices and Diagnostics still know it");
        assert!(b.win.get_last_change_text().contains(" → "));
        assert!(b.ctrl.diagnostics_text().contains(if second.is_some() { "Bluetooth → Cloud at" } else { "Cloud → Bluetooth at" }));
    }
}

#[test]
fn several_changes_are_all_marked_and_leave_one_by_one() {
    let mut b = Bench::new(Scenario::MultiPort);
    b.play(60.0);
    for transport in [BLUETOOTH, CLOUD, BLUETOOTH] {
        b.ctrl.select_transport(transport);
        b.play(80.0);
    }
    assert_eq!(b.changes().iter().filter(|c| c.completed.is_some()).count(), 3);
    assert_eq!(b.seen(1), (true, 3));
    let mut counts = vec![3];
    while b.seen(1).0 {
        b.play(5.0);
        let n = b.seen(1).1;
        if counts.last() != Some(&n) {
            counts.push(n);
        }
    }
    assert_eq!(counts, [3, 2, 1, 0]);
    assert_eq!(b.seen(2), (true, 3), "the longer range still holds them");
}

#[test]
fn the_choice_changes_only_what_is_drawn_and_never_moves_the_graph() {
    let mut b = Bench::new(Scenario::MultiPort);
    b.play(60.0);
    b.ctrl.select_transport(BLUETOOTH);
    b.play(100.0);
    b.ctrl.history_window = 1;
    let mut seen = Vec::new();
    for display in TransportDisplay::ALL {
        b.ctrl.set_overview_history(display);
        let values = b.shown()[..5].to_vec();
        seen.push((values, b.win.get_plot_w(), b.win.get_plot_h(), b.meaning(0.0, f64::MAX), b.sessions()));
        assert_eq!(b.win.get_show_transport(), display != TransportDisplay::Never);
        assert_eq!(x783_app::appearance::load(&b.ctrl.paths.settings_dir).overview_history, display, "saved at once");
    }
    assert!(seen.windows(2).all(|p| p[0] == p[1]));

    // Appearing and disappearing moves nothing below the strip. Without its place, as with "Never", the times would move
    b.win.show().unwrap();
    b.sw.set_size(PhysicalSize::new(1060, 700));
    let picture = |b: &mut Bench, display| {
        b.ctrl.set_overview_history(display);
        b.ctrl.sync_dashboard(&b.win);
        let mut px = vec![Rgb8Pixel::new(0, 0, 0); 1060 * 700];
        platform::update_timers_and_animations();
        b.sw.request_redraw();
        b.sw.draw_if_needed(|r| {
            r.render(&mut px, 1060);
        });
        px
    };
    let shown = picture(&mut b, TransportDisplay::OnChange);
    assert!(b.win.get_show_transport());
    b.ctrl.telemetry.connection = x783_core::connection_log::ConnectionLog::new(TransportKind::Bluetooth);
    let hidden = picture(&mut b, TransportDisplay::OnChange);
    assert!(!b.win.get_show_transport());
    let never = picture(&mut b, TransportDisplay::Never);
    let lowest = |other: &[Rgb8Pixel]| {
        (0..700).rev().find(|y| (90..640).any(|x| shown[y * 1060 + x] != other[y * 1060 + x])).unwrap()
    };
    assert!(lowest(&never) >= lowest(&hidden) + 8, "{} and {}", lowest(&never), lowest(&hidden));
}

#[test]
fn what_still_goes_on_is_named_whatever_the_graph_shows() {
    for display in TransportDisplay::ALL {
        let mut b = Bench::new(Scenario::MultiPort);
        b.ctrl.set_overview_history(display);
        b.play(120.0);
        let (state, note) = b.footer();
        assert!(state.starts_with("Updated ") && state.ends_with("s ago") && note.starts_with(" (every ~"), "{state} / {note}");

        // A change that does not succeed
        let mut f = Bench::new(Scenario::FailedSwitch);
        f.ctrl.set_overview_history(display);
        f.play(250.0);
        let (state, note) = f.footer();
        assert_eq!(state, "Switching to Bluetooth");
        assert!(note.starts_with(" since "), "{note}");

        // A connection that does not come back, long after its loss left the graph
        let _ = b.ctrl.toggle_connect();
        b.play(3900.0);
        assert_eq!(b.seen(3), (display == TransportDisplay::Always, 0));
        let (state, note) = b.footer();
        assert_eq!(state, "Disconnected");
        assert!(note.starts_with(" since "), "{note}");
        assert!(b.ctrl.diagnostics_text().contains("Disconnected since "));
        assert_eq!(b.win.get_transport_pill_state(), "disconnected");
    }
    let mut b = Bench::new(Scenario::LinkLoss);
    while b.ctrl.telemetry.connection.ongoing_loss().is_none() {
        b.play(1.0);
    }
    assert_eq!(b.footer().0, "Bluetooth connection lost");
    assert!(!b.win.get_show_transport());
    while b.ctrl.telemetry.connection.ongoing_loss().is_some() {
        b.play(1.0);
    }
    b.play(4.0);
    assert!(b.footer().0.starts_with("Updated "));
}

#[test]
fn badges_stand_on_the_changes_and_their_names_have_room() {
    let (mut named, mut bare, mut flipped) = (0, 0, 0);
    for scenario in Scenario::ALL {
        let mut b = Bench::new(scenario);
        for _ in 0..4 {
            b.play(431.0);
            for seconds in [60.0, 300.0, 900.0, 3600.0] {
                let t = b.timeline(seconds);
                let start = b.ctrl.now() - seconds;
                let changes: Vec<(f32, TransportKind)> =
                    t.changes().map(|c| (((c.completed.unwrap() - start) / seconds) as f32, c.to)).collect();
                for axis in [360.0f32, 575.0, 1700.0] {
                    let taken = (axis * 0.4, axis * 0.4 + 144.0);
                    for m in t.marks(axis, Some(taken)) {
                        let own = changes.iter().position(|c| (c.0 - m.x).abs() < 1e-5 && c.1 == m.to);
                        let own = own.unwrap_or_else(|| panic!("{scenario:?}: {m:?} is no change"));
                        let others = changes.iter().enumerate().filter(|(i, _)| *i != own).map(|(_, c)| c.0 * axis);
                        let x = m.x * axis;
                        assert!(others.clone().all(|o| (o - x).abs() >= 35.9), "{scenario:?}: crowded changes keep a tick only");
                        if m.text.is_empty() {
                            bare += 1;
                            continue;
                        }
                        named += 1;
                        flipped += usize::from(m.left);
                        let to = if m.to == TransportKind::Cloud { "Bluetooth → Cloud" } else { "Cloud → Bluetooth" };
                        assert_eq!(m.text, to);
                        let (from, to) = if m.left { (x - 109.0, x - 9.0) } else { (x + 9.0, x + 109.0) };
                        assert!(from >= -0.01 && to <= axis + 0.01, "{scenario:?}: {m:?} leaves the graph");
                        assert!(others.clone().all(|o| o + 8.9 <= from || o - 8.9 >= to), "{scenario:?}: {m:?} covers a change");
                        assert!(from >= taken.1 - 0.01 || to <= taken.0 + 0.01, "{scenario:?}: {m:?} covers the power label");
                    }
                }
            }
        }
        if matches!(scenario, Scenario::FailedSwitch | Scenario::LinkLoss | Scenario::PollingChange) {
            assert!(b.timeline(3600.0).marks(575.0, None).is_empty(), "{scenario:?} has no completed change");
        }
    }
    assert!(named > 50 && bare > 10 && flipped > 5, "{named} named, {bare} bare, {flipped} on the left");
}

#[test]
fn the_flyout_strip_explains_itself_within_the_graph() {
    let Bench { mut ctrl, sw, _tmp, .. } = {
        let mut b = Bench::new(Scenario::SwitchWithGaps);
        b.play(100.0);
        b
    };
    ctrl.flyout_open = true;
    let ctrl = Rc::new(RefCell::new(ctrl));
    let fly = QuickFlyoutWindow::new().unwrap();
    let (c, w) = (ctrl.clone(), fly.as_weak());
    fly.on_inspect_transport(move || c.borrow().inspect_flyout_transport(&w.unwrap()));
    // As in the application: the graph is drawn again once the layout knows its size
    let (c, w) = (ctrl.clone(), fly.as_weak());
    fly.on_viz_viewport_changed(move || {
        if let Ok(mut c) = c.try_borrow_mut() {
            c.sync_viz_only(Some(&w.unwrap()));
        }
    });
    fly.show().unwrap();

    for (width, height) in [(440usize, 608usize), (360, 560)] {
        sw.set_size(PhysicalSize::new(width as u32, height as u32));
        let draw = || {
            let mut buf = vec![Rgb8Pixel::new(0, 0, 0); width * height];
            for _ in 0..3 {
                platform::update_timers_and_animations();
                sw.request_redraw();
                sw.draw_if_needed(|r| {
                    r.render(&mut buf, width);
                });
            }
            buf
        };
        let point = |x: f32, y: f32| {
            sw.dispatch_event(WindowEvent::PointerMoved { position: LogicalPosition::new(x, y) });
        };
        for style in [1, 2, 4] {
            point(5.0, 5.0);
            ctrl.borrow_mut().set_viz_style(style);
            ctrl.borrow_mut().sync_flyout(&fly);
            draw();
            let rest = draw();
            assert!(fly.get_transport_strip() && fly.get_strip_at() < 0.0);
            assert_eq!(fly.get_strip_text(), "");

            // The strip is found by its Bluetooth colour: the lowest such row belongs to it
            let (r, g, b) = colour(TransportKind::Bluetooth, true);
            let blue = |p: &Rgb8Pixel| p.r.abs_diff(r) < 3 && p.g.abs_diff(g) < 3 && p.b.abs_diff(b) < 3;
            let row = (0..height).rev().find(|y| rest[y * width..(y + 1) * width].iter().filter(|p| blue(p)).count() > 20);
            let y = row.expect("the strip is drawn");
            let left = 25.0 + fly.get_strip_x0();
            let axis = fly.get_strip_w();

            // The pointer reads the same time axis as the strip shows: blue means Bluetooth
            for x in (left as usize + 2..(left + axis) as usize - 2).step_by(7) {
                point(x as f32, y as f32);
                draw();
                assert!((fly.get_strip_at() - (x as f32 - left) / axis).abs() < 1e-3, "style {style}: {} at {x}", fly.get_strip_at());
                let said = fly.get_strip_text();
                assert!(!said.is_empty());
                let around = &rest[y * width + x - 8..y * width + x + 9];
                if around.iter().all(blue) {
                    assert!(said.starts_with("Bluetooth"), "style {style} at {x}: {said}");
                }
            }

            // After a short delay the tooltip appears. It covers no control, and stays inside the window
            for at in [0.0, 0.5, 1.0] {
                point(left + axis * at, y as f32);
                draw();
                std::thread::sleep(std::time::Duration::from_millis(230));
                let shown = draw();
                assert!(fly.get_strip_tip_shown());
                let changed = |least: u8| -> Vec<(usize, usize)> {
                    let by = |i: usize| {
                        let (a, b) = (shown[i], rest[i]);
                        a.r.abs_diff(b.r).max(a.g.abs_diff(b.g)).max(a.b.abs_diff(b.b))
                    };
                    (0..width * height).filter(|&i| by(i) >= least).map(|i| (i % width, i / width)).collect()
                };
                // Its shadow fades out before the row of controls below, which starts 8 px under the strip
                let all = changed(1);
                assert!(all.len() > 2000, "style {style} at {at}: only {} pixels", all.len());
                let (top, end) = (all[0].1, all.last().unwrap().1);
                assert!(top > 85 && end <= y + 8, "style {style} at {at}: rows {top} to {end}, strip at {y}");
                // At the edge of the window lies at most the shadow
                let margin = |&(x, _): &(usize, usize)| !(10..width - 10).contains(&x);
                assert!(!changed(25).iter().any(margin), "style {style} at {at} reaches the edge");
            }

            // Leaving the strip removes it
            point(5.0, 5.0);
            assert!(draw() == rest, "style {style}: something stayed behind");
            assert!(!fly.get_strip_tip_shown());
        }
    }

    // A gauge has no time axis, and the setting removes strip and explanation together
    ctrl.borrow_mut().set_viz_style(3);
    ctrl.borrow_mut().sync_flyout(&fly);
    assert!(!fly.get_transport_strip());
    ctrl.borrow_mut().set_viz_style(2);
    ctrl.borrow_mut().set_flyout_history(TransportDisplay::Never);
    ctrl.borrow_mut().sync_flyout(&fly);
    assert!(!fly.get_transport_strip());
}

/// The graph of the Flyout and whether its strip is shown, over range `i`.
fn flyout(b: &mut Bench, fly: &QuickFlyoutWindow, i: usize) -> (bool, Vec<u8>) {
    b.ctrl.history_window = i as i32;
    b.ctrl.sync_flyout(fly);
    (fly.get_transport_strip(), fly.get_viz_image().to_rgba8().unwrap().as_bytes().to_vec())
}

#[test]
fn the_flyout_follows_the_same_rule_with_a_choice_of_its_own() {
    for style in [1, 2, 4] {
        let mut b = Bench::new(Scenario::MultiPort);
        let fly = QuickFlyoutWindow::new().unwrap();
        b.ctrl.flyout_open = true;
        b.ctrl.set_viz_style(style);
        b.play(120.0);
        for i in 0..4 {
            assert!(!flyout(&mut b, &fly, i).0, "a stable connection, style {style}, range {i}");
        }
        b.ctrl.select_transport(BLUETOOTH);
        assert!(!flyout(&mut b, &fly, 1).0, "asked for, not made");
        while b.ctrl.telemetry.connection.pending().is_some() {
            b.play(1.0);
        }
        let done = b.ctrl.telemetry.connection.last_change().unwrap().completed.unwrap();
        for step in [0.0, 40.0, 30.0, 300.0, 700.0, 2700.0] {
            b.play(step);
            let age = b.ctrl.now() - done;
            for (i, range) in RANGES.into_iter().enumerate() {
                assert_eq!(flyout(&mut b, &fly, i).0, age <= range, "style {style}, range {i}, {age} s after the change");
                // Without a choice of its own the Overview would differ here
                assert_eq!(b.seen(i).0, age <= range);
            }
        }

        // Each has its own choice, saved at once
        for overview in TransportDisplay::ALL {
            for own in TransportDisplay::ALL {
                b.ctrl.set_overview_history(overview);
                b.ctrl.set_flyout_history(own);
                assert_eq!(flyout(&mut b, &fly, 1).0, own == TransportDisplay::Always, "{own:?} beside {overview:?}");
                assert_eq!(b.seen(1).0, overview == TransportDisplay::Always, "{overview:?} beside {own:?}");
                let saved = x783_app::appearance::load(&b.ctrl.paths.settings_dir);
                assert_eq!((saved.overview_history, saved.flyout_history), (overview, own));
            }
        }
    }
}

#[test]
fn the_history_of_the_flyout_moves_nothing_and_covers_no_reading() {
    for style in [1, 2, 4] {
        let mut b = Bench::new(Scenario::SwitchWithGaps);
        let fly = QuickFlyoutWindow::new().unwrap();
        b.ctrl.flyout_open = true;
        b.ctrl.set_viz_style(style);
        b.play(100.0);
        let mut seen = Vec::new();
        for own in [TransportDisplay::Always, TransportDisplay::OnChange, TransportDisplay::Never] {
            b.ctrl.set_flyout_history(own);
            let (shown, px) = flyout(&mut b, &fly, 1);
            assert_eq!(shown, own != TransportDisplay::Never);
            seen.push((px, fly.get_plot_w(), fly.get_plot_h(), b.meaning(0.0, f64::MAX), b.sessions()));
        }
        assert!(seen[0] == seen[1], "style {style}");
        let (with, without) = (&seen[0], &seen[2]);
        assert!((with.1, with.2, &with.3, &with.4) == (without.1, without.2, &without.3, &without.4), "style {style}");
        // Above the plot nothing differs, and in it only the narrow marks of the changes
        let image = fly.get_viz_image().size();
        let (w, h) = (image.width as usize, image.height as usize);
        let scale = h as f32 / fly.get_plot_h();
        let differs = |x: usize, y: usize| with.0[(y * w + x) * 4..][..4] != without.0[(y * w + x) * 4..][..4];
        let (top, bottom) = ((19.0 * scale) as usize, h - (10.0 * scale) as usize);
        assert!(!(0..top).any(|y| (0..w).any(|x| differs(x, y))), "style {style}");
        let columns = (0..w).filter(|&x| (top..bottom).any(|y| differs(x, y))).count();
        assert!(columns as f32 <= 6.0 * scale, "style {style}: {columns} columns differ in the plot");
        assert!((bottom..h).any(|y| (0..w).any(|x| differs(x, y))), "style {style}: the strip");
    }
}

/// Inspect the lower part of a graph for planned-pause indigo, neutral-slate missing-telemetry
/// dashes, and forbidden legacy amber/brown shading.
fn dashes(px: &[u8], w: usize) -> (usize, usize, usize) {
    let (mut pause, mut missing_slate, mut legacy_amber) = (0, 0, 0);
    let rows = px.len() / 4 / w;
    for p in px[rows * 4 / 5 * w * 4..].as_chunks::<4>().0 {
        // As seen on the dark card: a colour that is nearly transparent marks nothing.
        let seen = |i: usize, card: i32| (i32::from(p[i]) * i32::from(p[3]) + card * (255 - i32::from(p[3]))) / 255;
        let (r, g, b) = (seen(0, 22), seen(1, 26), seen(2, 33));
        let is_pause = b > r + 45 && b > g + 40 && r > 60;
        let is_amber = r > b + 40 && r > g + 25;
        // Neutral cool-slate dashed baseline / pixel-matrix missing base cell (clearly brighter than
        // unlit track/grid rules, low chroma, neither indigo pause nor amber warning nor green trace).
        let is_slate = !is_pause
            && !is_amber
            && r >= 72
            && g >= 80
            && b >= 90
            && b >= r
            && (b - r) <= 35
            && (g - r).abs() <= 20
            && (b - g).abs() <= 25;
        pause += usize::from(is_pause);
        missing_slate += usize::from(is_slate);
        legacy_amber += usize::from(is_amber);
    }
    (pause, missing_slate, legacy_amber)
}

#[test]
fn a_pause_and_missing_readings_differ_whatever_the_history_shows() {
    for display in TransportDisplay::ALL {
        for style in [1, 2, 4] {
            let seen = |scenario: Scenario, seconds: f64| {
                let mut b = Bench::new(scenario);
                let fly = QuickFlyoutWindow::new().unwrap();
                b.ctrl.flyout_open = true;
                // Use a green trace so the whole-bottom-row classifier only counts gap markings
                // (Rainbow PixelCurrent draws live orange/violet LED cells right down to the baseline).
                b.ctrl.set_colour_theme(0);
                b.ctrl.set_viz_style(style);
                b.ctrl.set_flyout_history(display);
                b.ctrl.set_overview_history(display);
                b.play(seconds);
                let _ = b.seen(1);
                let over = b.win.get_viz_image();
                let own = flyout(&mut b, &fly, 1).1;
                let size = |i: slint::Image| i.size().width as usize;
                (dashes(over.to_rgba8().unwrap().as_bytes(), size(over)), dashes(&own, size(fly.get_viz_image())))
            };
            let (over, own) = seen(Scenario::Overnight, 900.0);
            assert!(over.0 > 60 && own.0 > 60, "{display:?}, style {style}: a night pause {over:?} {own:?}");
            assert!(over.2 == 0 && own.2 == 0, "{display:?}, style {style}: no amber in night pause {over:?} {own:?}");
            let (over, own) = seen(Scenario::ConnectionLoss, 240.0);
            assert!(over.1 > 40 && own.1 > 40 && own.0 == 0, "{display:?}, style {style}: neutral slate missing {over:?} {own:?}");
            assert!(over.2 == 0 && own.2 == 0, "{display:?}, style {style}: no legacy amber/brown in historical outage {over:?} {own:?}");
        }
    }
}
