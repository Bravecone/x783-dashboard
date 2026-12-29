//! The setup window with real clicks and keys, and its controller against a charger, a Bluetooth adapter and an
//! account that misbehave. No network, no hardware: everything UGREEN would answer is played by the test.
#![cfg(simulator)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{self, Key, PointerEventButton, WindowAdapter, WindowEvent};
use slint::{ComponentHandle, LogicalPosition, PhysicalSize, Rgb8Pixel, SharedString};
use tempfile::TempDir;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use x783_app::SetupWizardWindow;
use x783_app::buildinfo::{BuildKind, RuntimePaths};
use x783_app::setup::{
    AfterSignIn, Connection, FailureKind, FirstReading, Journey, SetupEvent, SetupStep, classify_failure, simulated_check,
    wire_setup,
};
use x783_app::state::{AppController, now_epoch_s};
use x783_ble::{Advertisement, BleConnection, BleError, BleRadio, BoxFuture, ScanMode, WindowsLinkStatus};
use x783_cloud::AccountChargerEntry;
use x783_core::netpolicy;
use x783_onboarding::{FactorStatus, SurveyResult, WifiNetwork};
use x783_protocol::{QUERY_PORTS, QUERY_STATE, SET_TIME, SOF_QUERY, SOF_SET, build_frame, parse_frame};

const HERE: &str = "02:00:00:00:07:83";
const OTHER: &str = "C0:FF:EE:00:00:84";
const PORTS: &str = "aa06003f00c90011015501000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000500000000000001ea";

// ------------------------------------------------------------------------------------------ a charger over Bluetooth

#[derive(Default)]
struct Radio {
    no_adapter: AtomicBool,
    silent: AtomicBool,
    refuses: AtomicBool,
    two: AtomicBool,
    connects: AtomicUsize,
    /// Commands that change something
    writes: Arc<Mutex<Vec<u8>>>,
}

struct Link {
    out: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    up: AtomicBool,
    gone: watch::Sender<bool>,
    writes: Arc<Mutex<Vec<u8>>>,
}

impl BleConnection for Link {
    fn address(&self) -> &str {
        HERE
    }
    fn mtu(&self) -> u16 {
        247
    }
    fn is_connected(&self) -> bool {
        self.up.load(SeqCst)
    }
    fn subscribe_disconnect(&self) -> watch::Receiver<bool> {
        self.gone.subscribe()
    }
    fn start_notify(&self) -> BoxFuture<'_, Result<mpsc::UnboundedReceiver<Vec<u8>>, BleError>> {
        let (tx, rx) = mpsc::unbounded_channel();
        *self.out.lock().unwrap() = Some(tx);
        Box::pin(async move { Ok(rx) })
    }
    fn stop_notify(&self) -> BoxFuture<'_, Result<(), BleError>> {
        self.out.lock().unwrap().take();
        Box::pin(async { Ok(()) })
    }
    fn write_with_response<'a>(&'a self, data: &'a [u8]) -> BoxFuture<'a, Result<(), BleError>> {
        Box::pin(async move {
            let f = parse_frame(data)?;
            if f.sof == SOF_SET {
                self.writes.lock().unwrap().push(f.cmd);
            }
            let reply = match (f.sof, f.cmd) {
                (SOF_QUERY, QUERY_STATE) => {
                    let mut d = vec![0, 58, 100, 5];
                    d.extend([0u8; 36]);
                    d.extend(*b"\0\0\0FCA4BD");
                    d.push(0);
                    build_frame(SOF_QUERY, QUERY_STATE, &d)?
                }
                (SOF_QUERY, QUERY_PORTS) => hex::decode(PORTS).unwrap(),
                (sof, cmd) => build_frame(sof, cmd, &[0])?,
            };
            if let Some(tx) = self.out.lock().unwrap().as_ref() {
                let _ = tx.send(reply);
            }
            Ok(())
        })
    }
    fn disconnect_and_release(&self) -> BoxFuture<'_, Result<(), BleError>> {
        self.up.store(false, SeqCst);
        Box::pin(async { Ok(()) })
    }
}

fn advert(address: &str, last: u8) -> Advertisement {
    let mut m = vec![1, 1, 3, 0, 2, 2, 0, 0, 0, 7, last];
    m.extend([0, 0]);
    Advertisement {
        address: address.into(),
        bluetooth_address: x783_ble::parse_bluetooth_address(address).unwrap(),
        name: None,
        rssi: Some(-52),
        service_uuids: vec![],
        manufacturer_data: BTreeMap::from([(x783_protocol::advert::UGREEN_CID_LE, m)]),
        timestamp: now_epoch_s(),
    }
}

impl BleRadio for Radio {
    fn adapter_le_supported(&self) -> BoxFuture<'_, Result<bool, BleError>> {
        Box::pin(async { Ok(!self.no_adapter.load(SeqCst)) })
    }
    fn watch_advertisements(
        &self,
        mode: ScanMode,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<mpsc::UnboundedReceiver<Advertisement>, BleError>> {
        assert!(matches!(mode, ScanMode::Passive), "setup only listens");
        let (tx, rx) = mpsc::unbounded_channel();
        if !self.silent.load(SeqCst) {
            let _ = tx.send(advert(HERE, 0x83));
            if self.two.load(SeqCst) {
                let _ = tx.send(advert(OTHER, 0x84));
            }
        }
        // The scan ends when the sender is gone, so that a test need not wait 10 s
        Box::pin(async move {
            tokio::spawn(async move {
                let _ = tokio::time::timeout(Duration::from_millis(80), cancel.cancelled()).await;
                drop(tx);
            });
            Ok(rx)
        })
    }
    fn connect<'a>(
        &'a self,
        _: u64,
        _: &'a str,
        _: Duration,
    ) -> BoxFuture<'a, Result<Arc<dyn BleConnection>, BleError>> {
        self.connects.fetch_add(1, SeqCst);
        Box::pin(async move {
            if self.refuses.load(SeqCst) {
                return Err(BleError::Timeout("test".into()));
            }
            Ok(Arc::new(Link {
                out: Mutex::new(None),
                up: AtomicBool::new(true),
                gone: watch::channel(false).0,
                writes: self.writes.clone(),
            }) as Arc<dyn BleConnection>)
        })
    }
    fn windows_link_status(&self, _: u64) -> BoxFuture<'_, WindowsLinkStatus> {
        Box::pin(async { WindowsLinkStatus::Disconnected })
    }
}

// ------------------------------------------------------------------------------------------ the bench

/// The switch that lets anything reach the internet belongs to the whole process, so one test at a time.
static ONE: Mutex<()> = Mutex::new(());

struct Bench {
    c: Rc<RefCell<AppController>>,
    radio: Arc<Radio>,
    tmp: TempDir,
    _one: MutexGuard<'static, ()>,
}

fn paths(tmp: &TempDir) -> RuntimePaths {
    let d = tmp.path();
    RuntimePaths {
        build_kind: BuildKind::DevBuild,
        use_production: false,
        settings_dir: d.join("settings"),
        local_dir: d.join("local"),
        shared_lock_dir: d.join("lock"),
        csv_default_dir: d.join("csv"),
        provisioning_dir: d.join("prov"),
        custom_settings_dir: true,
        instance_badge: String::new(),
        app_user_model_id: "X783Dashboard.Test",
    }
}

fn controller(tmp: &TempDir, radio: &Arc<Radio>) -> AppController {
    let mut c = AppController::new(paths(tmp), Some(true));
    c.ble_radio = radio.clone();
    // The engine was built with the radio of this PC: build it again with that of the test, for the saved charger
    let kind = i32::from(c.settings.transport == "bluetooth");
    let auto = std::mem::replace(&mut c.settings.auto_connect, false);
    c.select_transport(1 - kind);
    c.select_transport(kind);
    c.settings.auto_connect = auto;
    c.save_settings();
    c
}

impl Bench {
    fn new() -> Self {
        let one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let (tmp, radio) = (TempDir::new().unwrap(), Arc::new(Radio::default()));
        let mut c = controller(&tmp, &radio);
        c.open_setup_flow();
        Self { c: Rc::new(RefCell::new(c)), radio, tmp, _one: one }
    }

    fn with<R>(&self, f: impl FnOnce(&mut AppController) -> R) -> R {
        f(&mut self.c.borrow_mut())
    }

    fn step(&self) -> SetupStep {
        self.c.borrow().setup.step
    }

    fn error(&self) -> String {
        self.c.borrow().setup.error_text.clone()
    }

    fn until(&self, what: &str, done: impl Fn(&AppController) -> bool) {
        let t = Instant::now();
        while !done(&self.c.borrow()) {
            assert!(t.elapsed() < Duration::from_secs(20), "{what}: {} {:?} {}", self.error(), done_state(&self.c.borrow()), self.c.borrow().telemetry.status_detail);
            self.with(|c| {
                c.drain_setup_events();
                c.tick();
            });
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// What UGREEN or the charger answers to the running operation.
    fn answer(&self, ev: SetupEvent) {
        self.with(|c| {
            c.setup.reply().send(ev);
            c.drain_setup_events();
        });
    }

    fn found_and_checked(&self, journey: i32) {
        self.with(|c| {
            c.setup_choose_journey(journey);
            c.setup_continue();
        });
        self.until("search", |c| c.setup.scan_done);
        self.with(|c| c.setup_continue());
        self.until("check", |c| c.setup.checked.is_some());
        if journey == 1 {
            self.with(|c| c.setup_continue());
            assert_eq!(self.step(), SetupStep::Connection);
        }
    }

    /// On the page before the registration, signed in as far as the flow knows, with everything ready.
    fn at_wifi(&self) {
        self.found_and_checked(1);
        self.with(|c| {
            c.setup_choose_connection(1);
            c.setup_continue();
        });
        assert_eq!(self.step(), SetupStep::Prepare);
        self.answer(SetupEvent::WifiRead(Box::new(survey(HERE))));
        assert_eq!(self.step(), SetupStep::Wifi);
    }

    fn writes(&self) -> Vec<u8> {
        self.radio.writes.lock().unwrap().clone()
    }
}

fn done_state(c: &AppController) -> x783_core::transport::ConnState {
    c.telemetry.conn_state
}

impl Drop for Bench {
    fn drop(&mut self) {
        self.c.borrow_mut().shutdown();
    }
}

fn survey(address: &str) -> SurveyResult {
    let net = |s: &str, rssi, locked| WifiNetwork { ssid: s.into(), rssi, locked };
    SurveyResult {
        address: address.into(),
        mac: address.replace(':', ""),
        serial: String::new(),
        networks: vec![net("Example Guest", -70, false), net("Example Home", -45, true)],
    }
}

fn listed(name: &str, address: &str, online: bool) -> AccountChargerEntry {
    AccountChargerEntry {
        address: address.into(),
        iot_id: "iot-1".into(),
        name: name.into(),
        device_code: String::new(),
        online: Some(online),
    }
}

fn account(chargers: Vec<AccountChargerEntry>) -> SetupEvent {
    SetupEvent::AccountRead { region: "europe".into(), chargers }
}

// ------------------------------------------------------------------------------------------ the window

struct Headless(Rc<MinimalSoftwareWindow>);
impl platform::Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

struct Ui {
    w: SetupWizardWindow,
    sw: Rc<MinimalSoftwareWindow>,
    size: (u32, u32),
}

impl Ui {
    fn new(b: &Bench) -> Self {
        let sw = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        platform::set_platform(Box::new(Headless(sw.clone()))).unwrap();
        let size = (720, 536);
        sw.set_size(PhysicalSize::new(size.0, size.1));
        let w = SetupWizardWindow::new().unwrap();
        let refresh: Rc<dyn Fn()> = {
            let (c, w) = (b.c.clone(), w.as_weak());
            Rc::new(move || c.borrow_mut().sync_setup_window(&w.unwrap()))
        };
        wire_setup(&w, &b.c, &refresh);
        refresh();
        w.show().unwrap();
        let ui = Self { w, sw, size };
        ui.pump(b);
        ui
    }

    fn draw(&self) {
        let mut px = vec![Rgb8Pixel::new(0, 0, 0); (self.size.0 * self.size.1) as usize];
        platform::update_timers_and_animations();
        self.sw.request_redraw();
        self.sw.draw_if_needed(|r| {
            r.render(&mut px, self.size.0 as usize);
        });
    }

    /// What the application does four times a second while the window is open.
    fn pump(&self, b: &Bench) {
        for _ in 0..4 {
            b.with(|c| {
                c.drain_setup_events();
                c.sync_setup_window(&self.w);
            });
            self.draw();
        }
    }

    fn click(&self, b: &Bench, x: f32, y: f32) {
        let position = LogicalPosition::new(x, y);
        let button = PointerEventButton::Left;
        for e in [
            WindowEvent::PointerMoved { position },
            WindowEvent::PointerPressed { position, button },
            WindowEvent::PointerReleased { position, button },
        ] {
            self.w.window().dispatch_event(e);
        }
        self.pump(b);
    }

    fn key(&self, b: &Bench, k: impl Into<SharedString>) {
        let text: SharedString = k.into();
        self.w.window().dispatch_event(WindowEvent::KeyPressed { text: text.clone() });
        self.w.window().dispatch_event(WindowEvent::KeyReleased { text });
        self.pump(b);
    }
}

/// The defect of r5.5.0: "Local Bluetooth" went back to "UGREEN Cloud" within a quarter of a second, because a click
/// changed only the window and the next refresh wrote the old value of the controller over it.
#[test]
fn a_click_on_the_first_page_stays_chosen() {
    let b = Bench::new();
    let ui = Ui::new(&b);
    assert_eq!(ui.w.get_journey(), -1, "nothing is chosen or recommended");
    assert!(!ui.w.get_main_ready());
    for (row, journey) in [(2, Journey::Bluetooth), (0, Journey::Account), (1, Journey::NewCharger), (2, Journey::Bluetooth)] {
        ui.click(&b, 300., 116. + row as f32 * 80.);
        assert_eq!(b.c.borrow().setup.journey, Some(journey));
        assert_eq!(ui.w.get_journey(), row, "still chosen after four refreshes");
    }
    assert!(ui.w.get_main_ready());
    assert_eq!(b.step(), SetupStep::Welcome, "choosing alone goes nowhere");
}

#[test]
fn the_keyboard_alone_reaches_every_choice() {
    let b = Bench::new();
    let ui = Ui::new(&b);
    ui.key(&b, Key::Return);
    assert_eq!(b.step(), SetupStep::Welcome, "nothing chosen, nothing happens");
    ui.key(&b, Key::DownArrow);
    ui.key(&b, Key::DownArrow);
    assert_eq!(ui.w.get_journey(), 1);
    ui.key(&b, Key::UpArrow);
    ui.key(&b, Key::UpArrow);
    assert_eq!(ui.w.get_journey(), 2);
    ui.key(&b, Key::DownArrow);
    ui.key(&b, Key::DownArrow);
    assert_eq!(ui.w.get_journey(), 1);
    ui.key(&b, Key::Return);
    assert_eq!(b.step(), SetupStep::Find);
    b.until("search", |c| c.setup.scan_done);
    ui.pump(&b);
    ui.key(&b, Key::Return);
    b.until("check", |c| c.setup.checked.is_some());
    ui.pump(&b);
    ui.key(&b, Key::Return);
    assert_eq!(b.step(), SetupStep::Connection);
    assert_eq!(ui.w.get_connection(), -1, "nothing recommended");
    ui.key(&b, Key::RightArrow);
    assert_eq!(ui.w.get_connection(), 0);
    ui.key(&b, Key::RightArrow);
    assert_eq!(ui.w.get_connection(), 1);
    ui.key(&b, Key::LeftArrow);
    ui.key(&b, Key::Escape);
    assert_eq!(b.step(), SetupStep::Find, "Escape goes back");
}

/// The list of the account had the same defect: the first charger came back and would have been connected.
#[test]
fn the_second_charger_of_an_account_stays_chosen() {
    let b = Bench::new();
    let ui = Ui::new(&b);
    ui.click(&b, 300., 116.);
    ui.click(&b, 660., 507.); // Continue
    assert_eq!(b.step(), SetupStep::SignIn);
    b.answer(account(vec![listed("One", HERE, true), listed("Two", OTHER, true)]));
    ui.pump(&b);
    assert_eq!((b.step(), ui.w.get_account_selected()), (SetupStep::AccountList, -1));
    assert!(!ui.w.get_main_ready(), "with two chargers the owner chooses");
    let before = ui.w.get_accounts();
    ui.click(&b, 300., 190.);
    assert_eq!(ui.w.get_account_selected(), 1);
    assert_eq!(b.c.borrow().setup.selected_account, Some(1));
    assert!(ui.w.get_accounts() == before, "an unchanged list is not replaced: its rows keep the focus");
    assert_eq!(b.radio.connects.load(SeqCst), 0, "no Bluetooth on this way");
}

#[test]
fn what_was_typed_is_not_overwritten_and_the_password_is_forgotten() {
    let b = Bench::new();
    let ui = Ui::new(&b);
    b.with(|c| {
        c.setup_choose_journey(0);
        c.setup_continue();
    });
    ui.pump(&b);
    for k in ["a", "@", "b"] {
        ui.key(&b, k);
    }
    assert_eq!(ui.w.get_email(), "a@b", "the field has the focus and keeps the text");
    ui.w.set_region("europe".into());
    ui.pump(&b);
    assert_eq!(ui.w.get_region(), "europe");
    ui.key(&b, Key::Return);
    ui.key(&b, "x");
    assert_eq!(ui.w.get_password(), "x");
    // The simulated account refuses, without any network
    b.with(|c| c.start_simulation(x783_app::sim::Scenario::Idle, 1.0).unwrap());
    ui.key(&b, Key::Return);
    assert_eq!(ui.w.get_password(), "");
    assert!(b.error().contains("simulated"));
}

// ------------------------------------------------------------------------------------------ Bluetooth

#[test]
fn local_use_connects_without_account_internet_or_registration_and_survives_a_restart() {
    let b = Bench::new();
    b.found_and_checked(2);
    assert_eq!(b.writes(), Vec::<u8>::new(), "search and check only read");
    assert_eq!(b.c.borrow().setup.connection, Some(Connection::Bluetooth));
    b.with(|c| c.setup_continue());
    assert_eq!(b.step(), SetupStep::Done, "Bluetooth was chosen on the first page and is not asked for again");
    assert_eq!(b.c.borrow().setup.first_reading, FirstReading::Waiting, "no claim before a reading");
    b.until("first reading", |c| c.setup.first_reading == FirstReading::Received);
    assert!(!netpolicy::cloud_allowed());
    assert!(b.writes().iter().all(|w| *w == SET_TIME), "only the clock is set: {:?}", b.writes());
    b.with(|c| {
        assert!(c.close_setup_flow());
        assert_eq!((c.settings.transport.as_str(), c.settings.active_data.address.as_str()), ("bluetooth", HERE));
        assert!(!c.auth_broker.snapshot().signed_in && !c.provisioning_dir().unconfirmed_setup(None));
        c.shutdown();
    });
    assert!(!b.tmp.path().join("prov/journal.sqlite").exists(), "no registration was begun");

    let again = controller(&b.tmp, &b.radio);
    *b.c.borrow_mut() = again;
    b.with(|c| {
        assert!(c.settings.active().is_some(), "no setup at the next start");
        c.try_autoconnect();
    });
    b.until("reading after the restart", |c| c.telemetry.last_ports.is_some());
}

#[test]
fn a_reading_from_before_does_not_count_as_connected() {
    let b = Bench::new();
    b.found_and_checked(2);
    b.radio.refuses.store(true, SeqCst);
    b.with(|c| c.setup_continue());
    let mut old = simulated_check(HERE).ports;
    old.timestamp = now_epoch_s() - 30.0;
    b.with(|c| {
        c.telemetry.last_ports = Some(old);
        c.drain_setup_events();
        assert_eq!(c.setup.first_reading, FirstReading::Waiting);
        c.setup.waiting_since = now_epoch_s() - 46.0;
        c.telemetry.last_ports = None;
        c.drain_setup_events();
        assert_eq!(c.setup.first_reading, FirstReading::Overdue, "said plainly instead of waiting for ever");
    });
    b.radio.refuses.store(false, SeqCst);
    b.until("late reading", |c| c.setup.first_reading == FirstReading::Received);
}

#[test]
fn bluetooth_failures_are_explained_and_can_be_repeated() {
    let b = Bench::new();
    b.radio.no_adapter.store(true, SeqCst);
    b.with(|c| {
        c.setup_choose_journey(1);
        c.setup_continue();
    });
    b.until("search", |c| c.setup.scan_done);
    assert!(b.error().contains("Switch it on in Windows"), "{}", b.error());

    b.radio.no_adapter.store(false, SeqCst);
    b.radio.silent.store(true, SeqCst);
    b.with(|c| c.setup_search());
    b.until("search", |c| c.setup.scan_done);
    b.with(|c| {
        assert!(c.setup.found.is_empty() && c.setup.error_text.is_empty());
        c.setup_continue();
        assert_eq!(c.setup.step, SetupStep::Find, "nothing to check");
    });

    b.radio.silent.store(false, SeqCst);
    b.radio.two.store(true, SeqCst);
    b.with(|c| c.setup_search());
    b.until("search", |c| c.setup.scan_done);
    b.with(|c| assert_eq!((c.setup.found.len(), c.setup.selected_found), (2, None), "with two the owner chooses"));

    b.radio.refuses.store(true, SeqCst);
    b.with(|c| {
        c.setup_choose_found(0);
        c.setup_continue();
    });
    b.until("check", |c| !c.setup.busy);
    assert!(b.error().contains("did not answer"), "{}", b.error());
    b.radio.refuses.store(false, SeqCst);
    b.with(|c| c.setup_continue());
    b.until("check", |c| c.setup.checked.is_some());
    assert_eq!(b.error(), "");
    b.with(|c| {
        c.setup_choose_found(1);
        assert!(c.setup.checked.is_none(), "a check belongs to one charger");
    });
}

#[test]
fn a_cancelled_operation_cannot_come_back() {
    let b = Bench::new();
    b.with(|c| {
        c.setup_choose_journey(1);
        c.setup_continue();
        let late = c.setup.reply();
        c.setup_cancel();
        assert!(!c.setup.scanning && c.setup.status_text.contains("Nothing was changed"));
        late.send(SetupEvent::Checked(Box::new(simulated_check(OTHER))));
        c.drain_setup_events();
        assert!(c.setup.checked.is_none(), "the late answer is dropped");
        c.setup_search();
    });
    b.until("search again", |c| c.setup.scan_done && c.setup.found.len() == 1);
    b.with(|c| {
        c.setup_go_back();
        assert_eq!((c.setup.step, c.setup.journey), (SetupStep::Welcome, Some(Journey::NewCharger)));
    });
}

/// r5.5.0 left the charger disconnected when setup was opened and closed again.
#[test]
fn leaving_setup_brings_the_old_monitoring_back() {
    let b = Bench::new();
    b.found_and_checked(2);
    b.with(|c| c.setup_continue());
    b.until("first reading", |c| c.setup.first_reading == FirstReading::Received);
    b.with(|c| {
        assert!(c.close_setup_flow());
        c.open_setup_flow();
        c.setup_choose_journey(1);
        c.setup_continue();
    });
    b.until("search", |c| c.setup.scan_done);
    let since = now_epoch_s();
    b.with(|c| assert!(c.close_setup_flow()));
    b.until("reading again", |c| c.telemetry.last_ports.as_ref().is_some_and(|p| p.timestamp > since));
    assert!(!netpolicy::cloud_allowed());
}

// ------------------------------------------------------------------------------------------ account and registration

#[test]
fn an_existing_cloud_charger_needs_only_the_account() {
    let b = Bench::new();
    b.with(|c| {
        c.setup_choose_journey(0);
        c.setup_continue();
        assert_eq!(c.setup.step, SetupStep::SignIn);
        c.setup_sign_in("europe".into(), " ".into(), "x".into());
        assert!(c.setup.error_text.contains("Enter the e-mail address") && !c.setup.busy);
    });
    b.answer(SetupEvent::Failed { message: "The sign-in did not succeed: test".into(), code: "sign_in" });
    assert_eq!((b.step(), b.error().is_empty()), (SetupStep::SignIn, false), "the page stays, with the reason");
    b.answer(account(vec![listed("Desk", HERE, true)]));
    b.with(|c| {
        assert_eq!((c.setup.step, c.setup.selected_account), (SetupStep::AccountList, Some(0)));
        assert!(c.setup.error_text.is_empty());
    });
    b.answer(SetupEvent::SignInNeeded { notice: "ended".into(), then: AfterSignIn::AccountList });
    assert_eq!(b.step(), SetupStep::SignIn, "an ended session asks again");
    assert_eq!(b.radio.connects.load(SeqCst), 0);
    b.with(|c| {
        c.setup_go_back();
        assert_eq!(c.setup.step, SetupStep::Welcome);
    });
    assert!(!netpolicy::cloud_allowed(), "taken back: offline as before");
}

#[test]
fn a_registration_needs_the_choice_of_the_cloud_and_the_confirmation() {
    let b = Bench::new();
    let refused = |c: &mut AppController| {
        c.setup_register("Example Home".into(), "password".into());
        assert!(!c.setup.provisioning_locked && c.setup.step != SetupStep::Progress);
    };
    b.with(refused);
    b.found_and_checked(1);
    b.with(|c| {
        assert_eq!(c.setup.connection, None, "a new charger: nothing is preselected");
        c.setup_continue();
        assert_eq!(c.setup.step, SetupStep::Connection);
        refused(c);
        // Bluetooth, although a list of networks is there
        c.setup.survey = Some(survey(HERE));
        c.setup_choose_connection(0);
        refused(c);
        c.setup.step = SetupStep::Wifi;
        refused(c);
        // The Cloud, but another charger answered
        c.setup.connection = Some(Connection::Cloud);
        c.setup.survey = Some(survey(OTHER));
        refused(c);
        assert!(c.setup.error_text.contains("different charger"));
        c.setup.survey = Some(survey(HERE));
        c.setup_register(" ".into(), "password".into());
        assert!(c.setup.error_text.contains("Choose the Wi-Fi network"));
        c.setup_register("Example Home".into(), "".into());
        assert!(c.setup.error_text.contains("password"));
        assert_eq!(c.setup.step, SetupStep::Wifi);
    });
    assert!(b.writes().is_empty() && !b.tmp.path().join("prov/journal.sqlite").exists());
}

#[test]
fn a_registration_is_only_prepared_when_it_can_work() {
    let b = Bench::new();
    b.found_and_checked(1);
    b.with(|c| {
        c.setup_choose_connection(1);
        c.setup_continue();
        assert_eq!(c.setup.step, SetupStep::Prepare);
        assert!(!c.setup.material.as_ref().unwrap().ready, "read when the page opens");
    });
    b.answer(account(vec![listed("Desk", HERE, false)]));
    b.with(|c| {
        c.setup.material = Some(FactorStatus { ready: true, unreadable: false, provenance: Default::default() });
        assert_eq!((c.setup.step, c.setup.listed()), (SetupStep::Prepare, Some(0)));
        assert!(!c.setup.prepared(true), "still in the account: UGREEN would refuse");
        c.setup.account_chargers = vec![listed("Another", OTHER, true)];
        assert!(c.setup.prepared(true) && !c.setup.prepared(false));
        c.setup.reset_needed = true;
        assert!(!c.setup.prepared(true));
        c.setup_toggle_reset_confirmed();
        assert!(c.setup.prepared(true));
        c.setup_go_back();
        assert_eq!(c.setup.step, SetupStep::Connection);
    });
    assert!(!netpolicy::cloud_allowed(), "the Cloud was taken back");
    b.with(|c| c.setup_choose_connection(0));
    b.with(|c| c.setup_continue());
    b.until("local after all", |c| c.setup.first_reading == FirstReading::Received);
}

#[test]
fn while_the_charger_is_changed_nothing_closes_or_goes_back() {
    let b = Bench::new();
    b.at_wifi();
    b.with(|c| {
        let names: Vec<_> = c.setup.survey.as_ref().unwrap().networks.iter().map(|n| n.ssid.clone()).collect();
        assert_eq!(names, ["Example Home", "Example Guest"], "the strongest first");
        assert_eq!(c.setup.selected_wifi, None);
        c.setup_choose_wifi(1);
        assert_eq!(c.setup.prefill_ssid.as_deref(), Some("Example Guest"));
        c.setup.step = SetupStep::Progress;
        c.setup.provisioning_locked = true;
        c.setup_go_back();
        c.setup_cancel();
        c.setup_continue();
        assert!(!c.close_setup_flow() && c.setup.open);
        assert_eq!(c.setup.step, SetupStep::Progress);
    });
}

#[test]
fn a_stopped_registration_offers_only_what_is_safe() {
    let journal = |list: &[(&str, &str)]| list.iter().map(|(a, b)| (a.to_string(), b.to_string())).collect::<BTreeMap<_, _>>();
    let [bind, wifi, online, licence] = ["BLUETOOTH", "BLE_WIFI", "WIFI", "BLE_LICENSE"];
    let (yes, no, open) = ("accepted", "rejected", "uncertain");
    use FailureKind as K;
    for (entries, kind) in [
        (vec![], K::NotAttempted),
        (vec![(bind, no)], K::AccountRejected),
        (vec![(bind, open)], K::AccountUnknown),
        (vec![(bind, yes)], K::WifiNotAttempted),
        (vec![(bind, yes), (wifi, open)], K::WifiFailed),
        (vec![(bind, yes), (wifi, no)], K::WifiFailed),
        (vec![(bind, yes), (wifi, yes)], K::WifiFailed),
        (vec![(bind, yes), (wifi, yes), (online, no)], K::WifiFailed),
        (vec![(bind, yes), (wifi, yes), (online, yes)], K::LicenceFailed),
        (vec![(bind, yes), (wifi, yes), (online, yes), (licence, no)], K::LicenceFailed),
        (vec![(bind, yes), (wifi, yes), (online, yes), (licence, open)], K::LicenceUnclear),
        (vec![(bind, yes), (wifi, yes), (online, yes), (licence, yes)], K::ConfirmationPending),
        (vec![(wifi, yes)], K::Unknown),
        (vec![("SOMETHING", yes)], K::Unknown),
    ] {
        assert_eq!(classify_failure(&journal(&entries)), kind, "{entries:?}");
        assert_eq!(kind == K::NotAttempted, entries.is_empty(), "only an empty journal proves that nothing was sent");
    }

    let b = Bench::new();
    b.at_wifi();
    let fail = |kind, code: &str| {
        b.with(|c| {
            c.setup.step = SetupStep::Progress;
            c.setup.connection = Some(Connection::Cloud);
            c.setup.provisioning_locked = true;
            c.setup.stages = [1, 0, 0, 0, 0];
        });
        b.answer(SetupEvent::RegistrationFailed { kind, code: code.into(), message: "why".into(), journal: String::new() });
        b.with(|c| {
            assert!(!c.setup.provisioning_locked && c.setup.error_text == "why");
            assert!(c.setup.report.contains(code) && c.setup.report.contains(&format!("{kind:?}")));
        });
    };
    fail(K::NotAttempted, "pre_bind_wifi_unavailable");
    b.with(|c| assert_eq!(c.setup.stages, [3, 0, 0, 0, 0], "stopped at the checks, not at the registration"));
    b.with(|c| c.setup_continue());
    assert_eq!(b.step(), SetupStep::Wifi, "another network is needed");

    fail(K::NotAttempted, "target_still_bound_before_first_time_test");
    b.with(|c| c.setup_continue());
    assert_eq!(b.step(), SetupStep::Prepare, "the account is the reason");

    fail(K::LicenceUnclear, "device_command_rejected");
    b.with(|c| assert_eq!(c.setup.stages, [2, 2, 2, 3, 0], "a licence without a confirmation gets no tick"));
    b.with(|c| c.setup_continue());
    b.with(|c| assert_eq!((c.setup.step, c.setup.after_sign_in), (SetupStep::SignIn, AfterSignIn::CheckEarlier), "asks UGREEN"));

    fail(K::ConfirmationPending, "cloud_device_not_online");
    b.with(|c| assert_eq!(c.setup.stages, [2, 2, 2, 2, 3]));
    b.with(|c| c.setup_continue());
    b.with(|c| assert_eq!((c.setup.step, c.setup.after_sign_in), (SetupStep::SignIn, AfterSignIn::CheckEarlier), "asks UGREEN"));

    for (kind, stages) in [
        (K::AccountUnknown, [2, 3, 0, 0, 0]),
        (K::WifiNotAttempted, [2, 2, 3, 0, 0]),
        (K::WifiFailed, [2, 2, 3, 0, 0]),
        (K::LicenceFailed, [2, 2, 2, 3, 0]),
        (K::Unknown, [3, 0, 0, 0, 0]),
    ] {
        fail(kind, "x");
        b.with(|c| {
            assert_eq!(c.setup.stages, stages, "{kind:?}");
            c.setup_go_back();
            assert_eq!(c.setup.step, SetupStep::Progress, "no way back into a second registration");
            c.setup_continue();
            assert_eq!(c.setup.step, SetupStep::Prepare, "first what UGREEN knows");
            assert!(c.setup.reset_needed && !c.setup.reset_confirmed && !c.setup.prepared(true));
        });
    }
}

/// An ended session during the preparation keeps the charger and the network.
#[test]
fn a_new_sign_in_returns_to_where_it_was_needed() {
    let b = Bench::new();
    b.at_wifi();
    b.with(|c| c.setup.provisioning_locked = true);
    b.answer(SetupEvent::SignInNeeded { notice: "ended".into(), then: AfterSignIn::Wifi });
    b.with(|c| assert!(c.setup.step == SetupStep::SignIn && !c.setup.provisioning_locked));
    b.answer(account(vec![]));
    b.with(|c| {
        assert_eq!(c.setup.step, SetupStep::Wifi);
        assert!(c.setup.survey.is_some() && c.setup.may_register().is_ok());
        assert!(!c.setup.provisioning_locked, "the owner confirms again; nothing starts by itself");
    });
}

/// The Cloud is blocked, or the charger is offline: no claim, and the way out is named.
#[test]
fn a_blocked_cloud_is_not_called_connected() {
    let b = Bench::new();
    b.with(|c| {
        c.settings.auto_connect = false;
        c.select_transport(0);
        c.setup.connection = Some(Connection::Cloud);
        c.setup.step = SetupStep::Done;
        c.setup.waiting_since = now_epoch_s() - 60.0;
        c.drain_setup_events();
        assert_eq!(c.setup.first_reading, FirstReading::Waiting, "the Cloud gets longer than Bluetooth");
        c.setup.waiting_since = now_epoch_s() - 91.0;
        c.drain_setup_events();
        assert_eq!(c.setup.first_reading, FirstReading::Overdue);
        assert!(c.close_setup_flow());
    });
    assert_eq!(b.radio.connects.load(SeqCst), 0, "never falls back to Bluetooth by itself");
}

/// Registered, but no session for readings: said as it is, and the ordinary way to get one is opened.
#[test]
fn registered_without_a_session_is_not_called_connected() {
    let b = Bench::new();
    b.at_wifi();
    b.answer(SetupEvent::Registered { name: "Desk".into(), address: HERE.into(), link: None });
    b.with(|c| {
        assert_ne!(c.setup.step, SetupStep::Done);
        assert_eq!(c.setup.journey, Some(Journey::Account));
    });
}

/// The limit that made every registration of r5.5.0 fail before it began: it asked for 12 polls, 10 are allowed.
#[test]
fn the_telemetry_check_of_a_registration_is_within_its_limits() {
    let src = include_str!("../src/setup/jobs.rs");
    let polls: Vec<u32> = src
        .match_indices("job.telemetry(")
        .map(|(i, _)| {
            let call = &src[i..i + src[i..].find(')').unwrap()];
            call.rsplit(',').next().unwrap().trim().parse().unwrap()
        })
        .collect();
    assert_eq!(polls.len(), 2);
    assert!(polls.iter().all(|p| (1..=10).contains(p)), "{polls:?}");
}
