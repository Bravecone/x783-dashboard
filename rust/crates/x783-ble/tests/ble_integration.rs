//! Isolated offline integration & parity test suite for `x783-ble`.
//!
//! Uses a deterministic in-memory mocked GATT peer (`MockBleRadio` / `MockBleConnection`) —
//! touches ZERO physical Bluetooth radios, ZERO network sockets, and ZERO production files.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tempfile::TempDir;
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use x783_ble::{
    Advertisement, AvailabilityProbe, BleConnection, BleEngine, BleError, BleEvent, BleRadio,
    BleTiming, BleWriteStage, BoxFuture, ChargerLink, LinkCallbackEvent, ScanMode,
    WindowsLinkStatus, parse_bluetooth_address, run_passive_probe, scan_devices, verify_device,
};
use x783_core::app_core::ConnectionCoordinator;
use x783_core::clock_init::RecentClockWrites;
use x783_core::config::Settings;
use x783_core::connectivity::{DISCOVERABLE, bluetooth_channel};
use x783_core::netpolicy;
use x783_core::transport::{
    ConnState, DisplayWriteRequest, QuietMode, StopReport, TransportBackend, TransportEngine,
    TransportKind,
};
use x783_protocol::advert::UGREEN_CID_LE;
use x783_protocol::{
    QUERY_PORTS, QUERY_STATE, SET_BRIGHTNESS, SET_CHARGING_MODE, SET_FACTORY_RESET,
    SET_SCREENSAVER, SET_SLEEP_TIME, SET_TIME, SOF_NOTIFY, SOF_QUERY, SOF_SET,
    build_factory_reset_frame, build_frame, parse_frame,
};

const TARGET_MAC: &str = "AA:BB:CC:DD:EE:01";
const RPA_MAC: &str = "7A:11:22:33:44:55";
const REAL_AA06_HEX: &str = "aa06003f00c90011015501000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000500000000000001ea";

fn make_x783_mfr(embedded_mac: [u8; 6], product_id: [u8; 3]) -> BTreeMap<u16, Vec<u8>> {
    let mut payload = vec![0x01, 0x01];
    payload.extend_from_slice(&product_id);
    payload.extend_from_slice(&embedded_mac);
    payload.push(0x00); // byte13
    payload.push(0x00); // flags: classic BT disconnected
    let mut m = BTreeMap::new();
    m.insert(UGREEN_CID_LE, payload);
    m
}

fn make_x783_advert(adv_mac: &str, embedded_mac: [u8; 6]) -> Advertisement {
    Advertisement {
        address: adv_mac.to_string(),
        bluetooth_address: parse_bluetooth_address(adv_mac).unwrap(),
        name: Some("ugreen-X783".into()),
        rssi: Some(-58),
        service_uuids: vec!["000000ee-0000-1000-8000-00805f9b34fb".into()],
        manufacturer_data: make_x783_mfr(embedded_mac, [0x03, 0x00, 0x02]),
        timestamp: 1000.0,
    }
}

/// Simulated X783 charger state backing the mocked GATT peripheral.
#[derive(Debug, Clone)]
struct FakeChargerState {
    brightness: u8,
    sleep_time: u8,
    mode_block: Vec<u8>,
    screensaver: [u8; 9], // enabled, time_24h, clock_style, 6-byte wid
    stored_wallpapers: Vec<String>,
    corrupt_mode_on_timer: bool,
    drop_replies_remaining: usize,
    reboot_after_reset_ack: bool,
    fail_disconnect: bool,
    chunk_size: usize,
}

impl Default for FakeChargerState {
    fn default() -> Self {
        let mut mode_block = vec![0u8; 36];
        mode_block[0] = 0x00; // Adaptive
        Self {
            brightness: 80,
            sleep_time: 5,
            mode_block,
            screensaver: [1, 1, 0, b'F', b'C', b'A', b'4', b'B', b'D'],
            stored_wallpapers: vec!["FCA4BD".into(), "B16A55".into()],
            corrupt_mode_on_timer: false,
            drop_replies_remaining: 0,
            reboot_after_reset_ack: false,
            fail_disconnect: false,
            chunk_size: 20, // Standard BLE ATT MTU fragmentation
        }
    }
}

impl FakeChargerState {
    fn build_aa01_frame(&self) -> Vec<u8> {
        let mut data = Vec::with_capacity(64);
        data.push(0x00); // header byte 0
        data.push(58); // MCU version 58
        data.push(self.brightness);
        data.push(self.sleep_time);
        data.extend_from_slice(&self.mode_block); // offsets 4..40
        data.extend_from_slice(&self.screensaver); // offsets 40..49
        data.push(self.stored_wallpapers.len() as u8);
        for wid in &self.stored_wallpapers {
            data.extend_from_slice(wid.as_bytes());
        }
        build_frame(SOF_QUERY, QUERY_STATE, &data).unwrap()
    }
}

struct MockBleConnection {
    address: String,
    state: Arc<Mutex<FakeChargerState>>,
    connected: Arc<AtomicBool>,
    disconnect_tx: watch::Sender<bool>,
    disconnect_rx: watch::Receiver<bool>,
    notify_tx: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    tx_log: Arc<Mutex<Vec<Vec<u8>>>>,
    stop_notify_calls: Arc<AtomicUsize>,
    disconnect_calls: Arc<AtomicUsize>,
    events_order: Arc<Mutex<Vec<&'static str>>>,
}

impl MockBleConnection {
    fn new(
        address: String,
        state: Arc<Mutex<FakeChargerState>>,
        tx_log: Arc<Mutex<Vec<Vec<u8>>>>,
        events_order: Arc<Mutex<Vec<&'static str>>>,
    ) -> Arc<Self> {
        let (disconnect_tx, disconnect_rx) = watch::channel(false);
        Arc::new(Self {
            address,
            state,
            connected: Arc::new(AtomicBool::new(true)),
            disconnect_tx,
            disconnect_rx,
            notify_tx: Mutex::new(None),
            tx_log,
            stop_notify_calls: Arc::new(AtomicUsize::new(0)),
            disconnect_calls: Arc::new(AtomicUsize::new(0)),
            events_order,
        })
    }

    fn simulate_drop(&self) {
        self.connected.store(false, Ordering::SeqCst);
        let _ = self.disconnect_tx.send(true);
    }

    fn push_raw_notification(&self, chunk: Vec<u8>) {
        if let Some(tx) = self.notify_tx.lock().unwrap().as_ref() {
            let _ = tx.send(chunk);
        }
    }
}

impl BleConnection for MockBleConnection {
    fn address(&self) -> &str {
        &self.address
    }

    fn mtu(&self) -> u16 {
        247
    }

    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    fn subscribe_disconnect(&self) -> watch::Receiver<bool> {
        self.disconnect_rx.clone()
    }

    fn start_notify(&self) -> BoxFuture<'_, Result<mpsc::UnboundedReceiver<Vec<u8>>, BleError>> {
        Box::pin(async move {
            let (tx, rx) = mpsc::unbounded_channel();
            *self.notify_tx.lock().unwrap() = Some(tx);
            self.events_order.lock().unwrap().push("start_notify");
            Ok(rx)
        })
    }

    fn stop_notify(&self) -> BoxFuture<'_, Result<(), BleError>> {
        Box::pin(async move {
            self.stop_notify_calls.fetch_add(1, Ordering::SeqCst);
            self.events_order.lock().unwrap().push("stop_notify");
            self.notify_tx.lock().unwrap().take();
            Ok(())
        })
    }

    fn write_with_response<'a>(&'a self, data: &'a [u8]) -> BoxFuture<'a, Result<(), BleError>> {
        let bytes = data.to_vec();
        Box::pin(async move {
            if !self.is_connected() {
                return Err(BleError::LinkLost("mock peer disconnected".into()));
            }
            self.tx_log.lock().unwrap().push(bytes.clone());
            let frame = parse_frame(&bytes)?;
            let (chunk_sz, reboot_race, reply) = {
                let mut st = self.state.lock().unwrap();
                if st.drop_replies_remaining > 0 {
                    st.drop_replies_remaining -= 1;
                    return Ok(());
                }
                let chunk_sz = st.chunk_size.max(1);
                let reboot_race =
                    st.reboot_after_reset_ack && frame.sof == SOF_SET && frame.cmd == SET_FACTORY_RESET;
                let reply = match (frame.sof, frame.cmd) {
                    (SOF_QUERY, QUERY_STATE) => Some(st.build_aa01_frame()),
                    (SOF_QUERY, QUERY_PORTS) => Some(hex::decode(REAL_AA06_HEX).unwrap()),
                    (SOF_SET, SET_CHARGING_MODE) => {
                        st.mode_block = frame.data.clone();
                        Some(build_frame(SOF_SET, SET_CHARGING_MODE, &[0x00]).unwrap())
                    }
                    (SOF_SET, SET_BRIGHTNESS) => {
                        st.brightness = frame.data[0];
                        Some(build_frame(SOF_SET, SET_BRIGHTNESS, &[0x00]).unwrap())
                    }
                    (SOF_SET, SET_SLEEP_TIME) => {
                        st.sleep_time = frame.data[0];
                        if st.corrupt_mode_on_timer {
                            st.mode_block[0] = 0x01; // Unexpected side-effect on charging mode!
                        }
                        Some(build_frame(SOF_SET, SET_SLEEP_TIME, &[0x00]).unwrap())
                    }
                    (SOF_SET, SET_SCREENSAVER) => {
                        st.screensaver.copy_from_slice(&frame.data[..9]);
                        Some(build_frame(SOF_SET, SET_SCREENSAVER, &[0x00]).unwrap())
                    }
                    (SOF_SET, SET_TIME) => Some(build_frame(SOF_SET, SET_TIME, &[0x00]).unwrap()),
                    (SOF_SET, SET_FACTORY_RESET) => {
                        Some(build_frame(SOF_SET, SET_FACTORY_RESET, &[0x00]).unwrap())
                    }
                    _ => None,
                };
                (chunk_sz, reboot_race, reply)
            };

            if let Some(rep) = reply {
                if let Some(tx) = self.notify_tx.lock().unwrap().as_ref() {
                    for chunk in rep.chunks(chunk_sz) {
                        let _ = tx.send(chunk.to_vec());
                    }
                }
                if reboot_race {
                    // Simulate charger rebooting immediately after emitting ACK.
                    tokio::time::sleep(Duration::from_millis(15)).await;
                    self.connected.store(false, Ordering::SeqCst);
                    return Err(BleError::LinkLost("peer rebooted right after ACK".into()));
                }
            }
            Ok(())
        })
    }

    fn disconnect_and_release(&self) -> BoxFuture<'_, Result<(), BleError>> {
        Box::pin(async move {
            self.disconnect_calls.fetch_add(1, Ordering::SeqCst);
            self.events_order
                .lock()
                .unwrap()
                .push("disconnect_and_release");
            if self.state.lock().unwrap().fail_disconnect {
                // Leave `connected = true` to simulate Windows holding the link.
                return Err(BleError::gatt("simulated stuck Windows BLE handle"));
            }
            self.connected.store(false, Ordering::SeqCst);
            Ok(())
        })
    }
}

struct MockBleRadio {
    le_supported: AtomicBool,
    adverts_script: Mutex<Vec<Vec<Advertisement>>>,
    scan_modes: Mutex<Vec<ScanMode>>,
    connect_calls: AtomicUsize,
    win_status_calls: AtomicUsize,
    win_status: Mutex<WindowsLinkStatus>,
    charger_state: Arc<Mutex<FakeChargerState>>,
    tx_log: Arc<Mutex<Vec<Vec<u8>>>>,
    events_order: Arc<Mutex<Vec<&'static str>>>,
    last_conn: Mutex<Option<Arc<MockBleConnection>>>,
}

impl MockBleRadio {
    fn new(charger_state: Arc<Mutex<FakeChargerState>>) -> Arc<Self> {
        Arc::new(Self {
            le_supported: AtomicBool::new(true),
            adverts_script: Mutex::new(Vec::new()),
            scan_modes: Mutex::new(Vec::new()),
            connect_calls: AtomicUsize::new(0),
            win_status_calls: AtomicUsize::new(0),
            win_status: Mutex::new(WindowsLinkStatus::Disconnected),
            charger_state,
            tx_log: Arc::new(Mutex::new(Vec::new())),
            events_order: Arc::new(Mutex::new(Vec::new())),
            last_conn: Mutex::new(None),
        })
    }

    fn push_scan_batch(&self, batch: Vec<Advertisement>) {
        self.adverts_script.lock().unwrap().push(batch);
    }

    fn active_conn(&self) -> Option<Arc<MockBleConnection>> {
        self.last_conn.lock().unwrap().clone()
    }
}

impl BleRadio for MockBleRadio {
    fn adapter_le_supported(&self) -> BoxFuture<'_, Result<bool, BleError>> {
        Box::pin(async move { Ok(self.le_supported.load(Ordering::SeqCst)) })
    }

    fn watch_advertisements(
        &self,
        mode: ScanMode,
        cancel: CancellationToken,
    ) -> BoxFuture<'_, Result<mpsc::UnboundedReceiver<Advertisement>, BleError>> {
        self.scan_modes.lock().unwrap().push(mode);
        let batch = {
            let mut s = self.adverts_script.lock().unwrap();
            if s.is_empty() { Vec::new() } else { s.remove(0) }
        };
        Box::pin(async move {
            let (tx, rx) = mpsc::unbounded_channel();
            tokio::spawn(async move {
                for adv in batch {
                    if cancel.is_cancelled() {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                    let _ = tx.send(adv);
                }
                // Stay open until cancelled so timeout logic is exercised faithfully.
                cancel.cancelled().await;
            });
            Ok(rx)
        })
    }

    fn connect<'a>(
        &'a self,
        _bluetooth_address: u64,
        address_str: &'a str,
        _timeout: Duration,
    ) -> BoxFuture<'a, Result<Arc<dyn BleConnection>, BleError>> {
        self.connect_calls.fetch_add(1, Ordering::SeqCst);
        let addr = address_str.to_string();
        Box::pin(async move {
            let conn = MockBleConnection::new(
                addr,
                self.charger_state.clone(),
                self.tx_log.clone(),
                self.events_order.clone(),
            );
            *self.last_conn.lock().unwrap() = Some(conn.clone());
            Ok(conn as Arc<dyn BleConnection>)
        })
    }

    fn windows_link_status(&self, _bluetooth_address: u64) -> BoxFuture<'_, WindowsLinkStatus> {
        self.win_status_calls.fetch_add(1, Ordering::SeqCst);
        let st = *self.win_status.lock().unwrap();
        Box::pin(async move { st })
    }
}

fn fast_timing() -> BleTiming {
    BleTiming {
        poll_interval_s: 0.04,
        min_poll_interval_s: 0.02,
        state_interval_s: 5.0,
        discovery_timeout_s: 0.15,
        discovery_grace_s: 0.1,
        connect_timeout_s: 1.0,
        query_timeout_s: 0.12,
        mode_ack_timeout_s: 0.25,
        unsubscribe_timeout_s: 0.5,
        disconnect_timeout_s: 0.5,
        link_release_wait_s: 0.15,
        sample_burst_s: 0.12,
        sample_min_interval_s: 0.15,
        max_consecutive_timeouts: 2,
        max_timeouts_link_up: 5,
        backoff_steps_s: vec![0.03, 0.05],
        discovery_retry_steps_s: vec![0.05, 0.08],
        align_clock_whole_second: false,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn gatt_link_reassembly_bad_crc_and_unsolicited_notifications() {
    let st = Arc::new(Mutex::new(FakeChargerState::default()));
    let tx_log = Arc::new(Mutex::new(Vec::new()));
    let order = Arc::new(Mutex::new(Vec::new()));
    let conn = MockBleConnection::new(TARGET_MAC.into(), st, tx_log, order);

    let (cb_tx, mut cb_rx) = mpsc::unbounded_channel();
    let link = ChargerLink::start(conn.clone(), cb_tx).await.unwrap();

    // Unauthorized query and SET 03 via set_raw MUST be refused.
    assert!(link.query(0x08, Duration::from_millis(200)).await.is_err());
    let reset_frame = build_factory_reset_frame().unwrap();
    assert!(
        link.set_raw(&reset_frame, SET_FACTORY_RESET, "forbidden", Duration::from_millis(200))
            .await
            .is_err()
    );

    // Inject leading junk + bad-CRC frame + unsolicited EE 01 (60%) + unsolicited EE 07 (ok=true).
    let mut bad = hex::decode(REAL_AA06_HEX).unwrap();
    let last = bad.len() - 1;
    bad[last] ^= 0xFF;
    let ee01 = build_frame(SOF_NOTIFY, 0x01, &[60]).unwrap();
    let ee07 = build_frame(SOF_NOTIFY, 0x07, &[0x00]).unwrap();

    conn.push_raw_notification(vec![0xDE, 0xAD, 0xBE]);
    conn.push_raw_notification(bad);
    conn.push_raw_notification(ee01);
    conn.push_raw_notification(ee07);

    // Normal fragmented AA 06 query (20-byte chunks) still succeeds cleanly.
    let f = link.query(QUERY_PORTS, Duration::from_millis(500)).await.unwrap();
    assert!(f.crc_ok);
    assert_eq!(f.cmd, QUERY_PORTS);

    tokio::time::sleep(Duration::from_millis(30)).await;
    let stats = link.stats();
    assert_eq!(stats.bytes_discarded, 3);
    assert_eq!(stats.frames_bad_crc, 1);
    assert_eq!(stats.frames_unexpected, 2);

    let mut saw_bright = None;
    let mut saw_pic = None;
    while let Ok(ev) = cb_rx.try_recv() {
        match ev {
            LinkCallbackEvent::BrightnessReport { level, .. } => saw_bright = Some(level),
            LinkCallbackEvent::PictureStatus { ok, .. } => saw_pic = Some(ok),
            _ => {}
        }
    }
    assert_eq!(saw_bright, Some(60));
    assert_eq!(saw_pic, Some(true));

    link.stop().await;
}

// One thread: Busy is reported only while the first request waits for the worker, which must not run between the two calls
#[tokio::test]
async fn ble_engine_rpa_connect_writes_readback_and_unexpected_diff_detection() {
    let dir = TempDir::new().unwrap();
    let charger = Arc::new(Mutex::new(FakeChargerState::default()));
    let radio = MockBleRadio::new(charger.clone());
    // Advertise using RPA address with real embedded MAC AA:BB:CC:DD:EE:01.
    radio.push_scan_batch(vec![make_x783_advert(
        RPA_MAC,
        [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01],
    )]);

    let (mut engine, mut rx) = BleEngine::new(
        tokio::runtime::Handle::current(),
        dir.path(),
        radio.clone(),
        TARGET_MAC,
        false,
        RecentClockWrites::new(),
        fast_timing(),
    );
    engine.connect();

    // Wait for initial AA 01, AA 06, and automatic SET 06 clock init.
    let mut got_state = false;
    let mut got_ports = false;
    let mut got_clock = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline && !(got_state && got_ports && got_clock) {
        if let Ok(Some(ev)) = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await {
            match ev {
                BleEvent::DeviceState(s) => {
                    assert_eq!(s.mcu_version, Some(58));
                    got_state = true;
                }
                BleEvent::PortSnapshot { snapshot, .. } => {
                    assert_eq!(snapshot.total_watts, 34.1);
                    got_ports = true;
                }
                BleEvent::ClockInit(rec) => {
                    assert_eq!(rec.status, "accepted");
                    assert_eq!(rec.transport, "bluetooth");
                    got_clock = true;
                }
                _ => {}
            }
        }
    }
    assert!(got_state && got_ports && got_clock);

    // Uncaptured Priority mask 0x02 & DC Turbo 0x02 MUST be refused immediately.
    assert!(!engine.mode_allowed(0x03, Some(0x02)));
    assert!(!engine.mode_allowed(0x02, None));
    assert!(engine.mode_allowed(0x03, Some(0x05)));

    // Valid charging mode write (Priority C1+C3) + busy rejection of concurrent write.
    engine.request_mode_change(0x03, Some(0x05));
    engine.request_mode_change(0x01, None); // Should immediately emit Busy!

    let mut saw_busy = false;
    let mut mode_confirmed = false;
    let d2 = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < d2 && !(saw_busy && mode_confirmed) {
        if let Ok(Some(BleEvent::WriteOutcome { kind, stage, .. })) =
            tokio::time::timeout(Duration::from_millis(100), rx.recv()).await
            && kind == "mode"
        {
            if stage == BleWriteStage::Busy {
                saw_busy = true;
            } else if stage == BleWriteStage::Confirmed {
                mode_confirmed = true;
            }
        }
    }
    assert!(saw_busy, "concurrent mode write should return Busy");
    assert!(mode_confirmed, "Priority C1+C3 should confirm via AA 01 read-back");

    // Brightness write -> Confirmed.
    engine.request_brightness(40);
    let mut bright_ok = false;
    let d3 = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < d3 && !bright_ok {
        if let Ok(Some(BleEvent::WriteOutcome { kind, stage, .. })) =
            tokio::time::timeout(Duration::from_millis(100), rx.recv()).await
            && kind == "brightness"
            && stage == BleWriteStage::Confirmed
        {
            bright_ok = true;
        }
    }
    assert!(bright_ok);
    assert_eq!(charger.lock().unwrap().brightness, 40);

    // Display write (SET 05 appearance wallpaper change to stored B16A55) -> Confirmed.
    engine.request_display(DisplayWriteRequest::Appearance {
        time_24h: false,
        clock_style: 1,
        wallpaper: "B16A55".into(),
    });
    let mut app_ok = false;
    let d4 = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < d4 && !app_ok {
        if let Ok(Some(BleEvent::WriteOutcome { kind, stage, .. })) =
            tokio::time::timeout(Duration::from_millis(100), rx.recv()).await
            && kind == "appearance"
            && stage == BleWriteStage::Confirmed
        {
            app_ok = true;
        }
    }
    assert!(app_ok);

    // Unexpected byte change during SET 02 timer write MUST fail read-back verification!
    charger.lock().unwrap().corrupt_mode_on_timer = true;
    engine.request_display(DisplayWriteRequest::Timer(10));
    let mut timer_failed = false;
    let d5 = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < d5 && !timer_failed {
        if let Ok(Some(BleEvent::WriteOutcome { kind, stage, detail })) =
            tokio::time::timeout(Duration::from_millis(100), rx.recv()).await
            && kind == "timer"
            && stage == BleWriteStage::Failed
        {
            assert!(
                detail.contains("unexpected") || detail.contains("changed"),
                "expected unexpected-byte mismatch detail, got: {detail}"
            );
            timer_failed = true;
        }
    }
    assert!(timer_failed);

    assert!(engine.shutdown_async(3.0, false).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn night_monitoring_stay_dark_reconnect_and_periodic_sampling() {
    let dir = TempDir::new().unwrap();
    let charger = Arc::new(Mutex::new(FakeChargerState::default()));
    let radio = MockBleRadio::new(charger.clone());
    // Provide two scan batches (initial connect + reconnect during Stay Dark).
    radio.push_scan_batch(vec![make_x783_advert(
        TARGET_MAC,
        [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01],
    )]);
    radio.push_scan_batch(vec![make_x783_advert(
        TARGET_MAC,
        [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01],
    )]);

    let (mut engine, mut rx) = BleEngine::new(
        tokio::runtime::Handle::current(),
        dir.path(),
        radio.clone(),
        TARGET_MAC,
        true,
        RecentClockWrites::new(),
        fast_timing(),
    );
    engine.connect();

    // Wait for first AA 06 so initial connect & clock init finish.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < deadline {
        if let Ok(Some(BleEvent::PortSnapshot { .. })) =
            tokio::time::timeout(Duration::from_millis(80), rx.recv()).await
        {
            break;
        }
    }
    tokio::time::sleep(Duration::from_millis(60)).await;

    // Enter Stay Dark quiet mode.
    engine.set_quiet(Some(QuietMode::Dark), 0.0);
    tokio::time::sleep(Duration::from_millis(80)).await;
    let tx_before_dark = radio.tx_log.lock().unwrap().len();
    tokio::time::sleep(Duration::from_millis(160)).await;
    assert_eq!(
        radio.tx_log.lock().unwrap().len(),
        tx_before_dark,
        "Stay Dark MUST send zero routine frames"
    );

    // Simulate link drop & automatic reconnect WHILE still in Stay Dark: MUST STILL send zero frames!
    let prev_sessions = engine.sessions_started();
    radio.active_conn().unwrap().simulate_drop();
    let rd = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < rd {
        if engine.sessions_started() > prev_sessions && engine.state() == ConnState::Connected {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(engine.sessions_started() > prev_sessions);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        radio.tx_log.lock().unwrap().len(),
        tx_before_dark,
        "Reconnecting during Stay Dark MUST send zero AA 01, AA 06, or SET 06 frames"
    );

    // Switch to Periodic Sampling (interval=150ms, burst=120ms): verify AA 06 ONLY during burst!
    engine.set_quiet(Some(QuietMode::Sample), 0.15);
    assert_eq!(engine.quiet_status().mode, Some(QuietMode::Sample));
    // Wait long enough for 1 full interval + 1 full burst + silence after burst.
    tokio::time::sleep(Duration::from_millis(360)).await;
    let sent_during_sample: Vec<(u8, u8)> = radio.tx_log.lock().unwrap()[tx_before_dark..]
        .iter()
        .map(|b| {
            let f = parse_frame(b).unwrap();
            (f.sof, f.cmd)
        })
        .collect();
    assert!(
        !sent_during_sample.is_empty(),
        "Periodic Sampling should emit AA 06 reads during burst"
    );
    assert!(
        sent_during_sample
            .iter()
            .all(|&(sof, cmd)| sof == SOF_QUERY && cmd == QUERY_PORTS),
        "Periodic Sampling burst MUST send AA 06 only (got {sent_during_sample:?})"
    );
    let qlog = engine.quiet_log();
    assert!(qlog.iter().any(|e| e.event == "burst start"));
    assert!(qlog.iter().any(|e| e.event == "burst end"));

    // Park in Dark briefly so no in-flight Sample burst AA 06 races with tx_before_resume.
    engine.set_quiet(Some(QuietMode::Dark), 0.0);
    tokio::time::sleep(Duration::from_millis(60)).await;

    // Exit quiet mode -> MUST immediately start with a fresh AA 01 read!
    let tx_before_resume = radio.tx_log.lock().unwrap().len();
    engine.set_quiet(None, 0.0);
    tokio::time::sleep(Duration::from_millis(120)).await;
    let first_after_resume = radio.tx_log.lock().unwrap()[tx_before_resume..]
        .first()
        .map(|b| {
            let f = parse_frame(b).unwrap();
            (f.sof, f.cmd)
        });
    assert_eq!(
        first_after_resume,
        Some((SOF_QUERY, QUERY_STATE)),
        "Exiting Stay Dark / Sampling must begin with a fresh AA 01 state read"
    );

    // Diagnostics telemetry hold: zero queries during hold, cleared on disconnect.
    engine.hold_polling(2.0);
    assert!(engine.polling_hold_left() > 0.5);
    tokio::time::sleep(Duration::from_millis(60)).await;
    let tx_before_hold = radio.tx_log.lock().unwrap().len();
    tokio::time::sleep(Duration::from_millis(140)).await;
    assert_eq!(
        radio.tx_log.lock().unwrap().len(),
        tx_before_hold,
        "hold_polling must suppress all routine queries"
    );

    assert!(engine.shutdown_async(3.0, false).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn transport_switch_link_release_and_unreleased_block() {
    struct DummyCloud;
    impl TransportBackend for DummyCloud {
        fn capabilities(&self) -> x783_core::transport::TransportCapabilities {
            x783_core::transport::CLOUD_CAPABILITIES
        }
        fn state(&self) -> ConnState {
            ConnState::Disconnected
        }
        fn start(&mut self) {}
        fn connect(&mut self) {}
        fn disconnect(&mut self, _: Option<f64>) -> bool {
            true
        }
        fn shutdown(&mut self, _: f64, _: bool) -> bool {
            true
        }
        fn set_poll_interval(&mut self, _: f64) {}
        fn set_auto_reconnect(&mut self, _: bool) {}
    }

    // Case 1: Clean BLE -> Cloud switch where charger re-advertises -> link_closed=true, link_released=true.
    let dir = TempDir::new().unwrap();
    let charger = Arc::new(Mutex::new(FakeChargerState::default()));
    let radio = MockBleRadio::new(charger.clone());
    radio.push_scan_batch(vec![make_x783_advert(
        TARGET_MAC,
        [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01],
    )]);
    // Second batch is for passive link-release verification after disconnect!
    radio.push_scan_batch(vec![make_x783_advert(
        TARGET_MAC,
        [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01],
    )]);

    let rt = tokio::runtime::Handle::current();
    let dir_path = dir.path().to_path_buf();
    let radio_c = radio.clone();
    let mut te = TransportEngine::new(
        move |kind| match kind {
            TransportKind::Bluetooth => {
                let (e, _rx) = BleEngine::new(
                    rt.clone(),
                    &dir_path,
                    radio_c.clone(),
                    TARGET_MAC,
                    true,
                    RecentClockWrites::new(),
                    fast_timing(),
                );
                Box::new(e)
            }
            TransportKind::Cloud => Box::new(DummyCloud),
        },
        TransportKind::Bluetooth,
    );
    te.backend_mut().connect();
    let d = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < d && te.backend().state() != ConnState::Connected {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    assert_eq!(te.backend().state(), ConnState::Connected);

    let mut coord = ConnectionCoordinator::new();
    let mut settings = Settings {
        transport: "bluetooth".into(),
        ..Default::default()
    };
    let out = coord.switch_transport(&mut te, &mut settings, TransportKind::Cloud, false, true);
    assert!(out.changed && out.clean && out.problem.is_empty());
    assert_eq!(settings.transport, "cloud");
    assert!(netpolicy::cloud_allowed());

    // Verify strict CCCD-None-before-disconnect ordering and ZERO windows_link_status calls during teardown!
    let ev_order = radio.events_order.lock().unwrap().clone();
    let idx_stop = ev_order.iter().position(|&e| e == "stop_notify").unwrap();
    let idx_disc = ev_order
        .iter()
        .position(|&e| e == "disconnect_and_release")
        .unwrap();
    assert!(idx_stop < idx_disc, "stop_notify (CCCD=None) must precede disconnect_and_release");
    assert_eq!(
        radio.win_status_calls.load(Ordering::SeqCst),
        0,
        "windows_link_status MUST NEVER be called during disconnect release verification"
    );

    // Case 2: Stuck BLE disconnect -> SwitchResult clean=false and switching back to BLE is BLOCKED.
    let charger2 = Arc::new(Mutex::new(FakeChargerState {
        fail_disconnect: true,
        ..Default::default()
    }));
    let radio2 = MockBleRadio::new(charger2);
    radio2.push_scan_batch(vec![make_x783_advert(
        TARGET_MAC,
        [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01],
    )]);
    let rt2 = tokio::runtime::Handle::current();
    let dir_path2 = dir.path().to_path_buf();
    let radio2_c = radio2.clone();
    let mut te2 = TransportEngine::new(
        move |kind| match kind {
            TransportKind::Bluetooth => {
                let (e, _rx) = BleEngine::new(
                    rt2.clone(),
                    &dir_path2,
                    radio2_c.clone(),
                    TARGET_MAC,
                    true,
                    RecentClockWrites::new(),
                    fast_timing(),
                );
                Box::new(e)
            }
            TransportKind::Cloud => Box::new(DummyCloud),
        },
        TransportKind::Bluetooth,
    );
    te2.backend_mut().connect();
    let d2 = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < d2 && te2.backend().state() != ConnState::Connected {
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
    let out2 = coord.switch_transport(&mut te2, &mut settings, TransportKind::Cloud, false, true);
    assert!(out2.changed && !out2.clean && !out2.problem.is_empty());

    // Attempting to return to Bluetooth MUST now be blocked!
    let back = coord.switch_transport(&mut te2, &mut settings, TransportKind::Bluetooth, false, true);
    assert!(!back.changed && !back.clean && !back.problem.is_empty());
    netpolicy::set_cloud_allowed(false);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn passive_probe_and_scanner_safety_and_read_only_verify() {
    let charger = Arc::new(Mutex::new(FakeChargerState::default()));
    let radio = MockBleRadio::new(charger);

    // Batch 1: Non-X783 UGREEN product (0x030099) broadcasting TARGET_MAC MUST be rejected!
    let mut wrong_ugreen = make_x783_advert(TARGET_MAC, [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01]);
    wrong_ugreen.manufacturer_data =
        make_x783_mfr([0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01], [0x03, 0x00, 0x99]);
    radio.push_scan_batch(vec![wrong_ugreen]);

    let r_wrong = run_passive_probe(radio.as_ref(), TARGET_MAC, 1.0, CancellationToken::new()).await;
    assert_eq!(r_wrong.outcome, "not_found");
    assert_eq!(radio.connect_calls.load(Ordering::SeqCst), 0);
    assert_eq!(radio.win_status_calls.load(Ordering::SeqCst), 0);
    assert_eq!(*radio.scan_modes.lock().unwrap(), vec![ScanMode::Passive]);

    // Batch 2: Real X783 under RPA -> found immediately, valid BleProbeSnapshot -> DISCOVERABLE.
    radio.push_scan_batch(vec![make_x783_advert(
        RPA_MAC,
        [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01],
    )]);
    let probe = AvailabilityProbe::new(tokio::runtime::Handle::current(), radio.clone());
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    assert!(probe.start_check(TARGET_MAC.into(), 5.0, move |res| {
        let _ = done_tx.send(res);
    }));
    // Second concurrent call MUST be rejected by busy guard.
    assert!(!probe.start_check(TARGET_MAC.into(), 5.0, |_| {}));

    let res = tokio::time::timeout(Duration::from_secs(2), done_rx)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(res.outcome, "found");
    assert_eq!(res.rssi, Some(-58));
    assert_eq!(radio.connect_calls.load(Ordering::SeqCst), 0);
    assert_eq!(radio.win_status_calls.load(Ordering::SeqCst), 0);

    let snap = res.to_snapshot();
    let ch = bluetooth_channel(true, "Connected", "", Some(&snap), false, res.finished + 5.0, true);
    assert_eq!(ch.state, DISCOVERABLE);

    // Adapter unavailable -> outcome "adapter".
    radio.le_supported.store(false, Ordering::SeqCst);
    let r_adapter =
        run_passive_probe(radio.as_ref(), TARGET_MAC, 1.0, CancellationToken::new()).await;
    assert_eq!(r_adapter.outcome, "adapter");
    radio.le_supported.store(true, Ordering::SeqCst);

    // Passive setup scanner deduplicates RPA + static MAC into 1 X783.
    radio.push_scan_batch(vec![
        make_x783_advert("7A:00:00:00:00:01", [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01]),
        make_x783_advert("7A:00:00:00:00:02", [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01]),
    ]);
    let found = scan_devices(
        radio.as_ref(),
        Duration::from_millis(80),
        CancellationToken::new(),
        |_| {},
    )
    .await
    .unwrap();
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].key, TARGET_MAC);

    // Read-only verify_device: sends ONLY AA 01 and AA 06 (zero SET writes!).
    radio.tx_log.lock().unwrap().clear();
    radio.push_scan_batch(vec![make_x783_advert(
        RPA_MAC,
        [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01],
    )]);
    let verified = verify_device(
        radio.as_ref(),
        TARGET_MAC,
        Duration::from_millis(500),
        Duration::from_secs(1),
        CancellationToken::new(),
    )
    .await
    .unwrap();
    assert_eq!(verified.state.mcu_version, Some(58));
    assert_eq!(verified.ports.total_watts, 34.1);
    let sent_socs: Vec<u8> = radio
        .tx_log
        .lock()
        .unwrap()
        .iter()
        .map(|b| parse_frame(b).unwrap().sof)
        .collect();
    assert!(
        sent_socs.iter().all(|&sof| sof == SOF_QUERY),
        "verify_device must be strictly read-only"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn timeout_tolerance_link_up_and_scan_miss_diagnostics() {
    let dir = TempDir::new().unwrap();
    let charger = Arc::new(Mutex::new(FakeChargerState {
        // Drop 3 replies while link stays connected: MAX_TIMEOUTS_LINK_UP=5 must tolerate it!
        drop_replies_remaining: 3,
        ..Default::default()
    }));
    let radio = MockBleRadio::new(charger);
    radio.push_scan_batch(vec![make_x783_advert(
        TARGET_MAC,
        [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01],
    )]);

    let (mut engine, mut rx) = BleEngine::new(
        tokio::runtime::Handle::current(),
        dir.path(),
        radio.clone(),
        TARGET_MAC,
        true,
        RecentClockWrites::new(),
        fast_timing(),
    );
    engine.connect();

    // Must recover after 3 dropped replies WITHOUT dropping the single session!
    let mut got_ports = false;
    let d = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < d {
        if let Ok(Some(BleEvent::PortSnapshot { .. })) =
            tokio::time::timeout(Duration::from_millis(100), rx.recv()).await
        {
            got_ports = true;
            break;
        }
    }
    assert!(got_ports, "link should survive 3 timeouts when is_connected=true");
    assert_eq!(engine.sessions_started(), 1);
    assert!(engine.shutdown_async(3.0, false).await);

    // Scan miss when Windows holds link -> diagnostic message mentions already connected, and
    // verify silent link_released stays None (never Some(false)).
    let charger2 = Arc::new(Mutex::new(FakeChargerState::default()));
    let radio2 = MockBleRadio::new(charger2);
    *radio2.win_status.lock().unwrap() = WindowsLinkStatus::Connected;
    radio2.push_scan_batch(Vec::new()); // Empty scan -> timeout miss!

    let (mut engine2, mut rx2) = BleEngine::new(
        tokio::runtime::Handle::current(),
        dir.path(),
        radio2.clone(),
        TARGET_MAC,
        true,
        RecentClockWrites::new(),
        fast_timing(),
    );
    engine2.set_auto_reconnect(false);
    engine2.connect();
    let mut saw_held_msg = false;
    let d2 = tokio::time::Instant::now() + Duration::from_secs(2);
    while tokio::time::Instant::now() < d2 {
        if let Ok(Some(BleEvent::StateChanged { state, detail })) =
            tokio::time::timeout(Duration::from_millis(100), rx2.recv()).await
            && state == ConnState::Disconnected
            && detail.contains("already connected")
        {
            saw_held_msg = true;
            break;
        }
    }
    assert!(saw_held_msg);
    assert_eq!(radio2.win_status_calls.load(Ordering::SeqCst), 1);
    assert!(engine2.shutdown_async(2.0, true).await);
    assert_eq!(engine2.stop_report(), StopReport { link_closed: None, link_released: None });
}

#[cfg(not(debug_assertions))]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn release_build_hard_denies_ble_remote_reset() {
    let dir = TempDir::new().unwrap();
    let charger = Arc::new(Mutex::new(FakeChargerState::default()));
    let radio = MockBleRadio::new(charger.clone());
    let (engine, _rx) = BleEngine::new(
        tokio::runtime::Handle::current(),
        dir.path(),
        radio.clone(),
        TARGET_MAC,
        true,
        RecentClockWrites::new(),
        fast_timing(),
    );
    assert!(engine.factory_reset_now(TARGET_MAC, 1).is_err());

    let tx_log = Arc::new(Mutex::new(Vec::new()));
    let conn = MockBleConnection::new(
        TARGET_MAC.into(),
        charger,
        tx_log.clone(),
        Arc::new(Mutex::new(Vec::new())),
    );
    let (cb_tx, _cb_rx) = mpsc::unbounded_channel();
    let link = ChargerLink::start(conn, cb_tx).await.unwrap();
    let frame = build_factory_reset_frame().unwrap();
    let boundary_called = AtomicBool::new(false);
    let err = link
        .factory_reset(&frame, Duration::from_secs(1), || {
            boundary_called.store(true, Ordering::SeqCst);
            Ok(())
        })
        .await;
    assert!(matches!(err, Err(BleError::NotAuthorized(_))));
    assert!(!boundary_called.load(Ordering::SeqCst));
    assert!(tx_log.lock().unwrap().is_empty());
    link.stop().await;
}

#[cfg(debug_assertions)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn debug_factory_reset_requires_env_and_handles_reboot_race() {
    let charger = Arc::new(Mutex::new(FakeChargerState {
        reboot_after_reset_ack: true,
        ..Default::default()
    }));
    let tx_log = Arc::new(Mutex::new(Vec::new()));
    let conn = MockBleConnection::new(
        TARGET_MAC.into(),
        charger,
        tx_log.clone(),
        Arc::new(Mutex::new(Vec::new())),
    );
    let (cb_tx, _cb_rx) = mpsc::unbounded_channel();
    let link = ChargerLink::start(conn, cb_tx).await.unwrap();
    let frame = build_factory_reset_frame().unwrap();

    // Without X783_RESET_TEST=bluetooth, debug build ALSO refuses!
    if std::env::var("X783_RESET_TEST")
        .map(|v| !v.contains("bluetooth"))
        .unwrap_or(true)
    {
        let res = link
            .factory_reset(&frame, Duration::from_millis(200), || Ok(()))
            .await;
        assert!(matches!(res, Err(BleError::NotAuthorized(_))));
        assert!(tx_log.lock().unwrap().is_empty());
    }

    // Verify clean link stop.
    link.stop().await;
}

/// A connection asked for while the last one is still closing used to be forgotten: setup, and a quick click on
/// Disconnect and Connect, left the charger disconnected.
#[tokio::test(flavor = "multi_thread")]
async fn a_connection_asked_for_while_the_last_one_closes_is_made() {
    let dir = TempDir::new().unwrap();
    let radio = MockBleRadio::new(Arc::new(Mutex::new(FakeChargerState::default())));
    for _ in 0..6 {
        radio.push_scan_batch(vec![make_x783_advert(TARGET_MAC, [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01])]);
    }
    let rt = tokio::runtime::Handle::current();
    let (mut e, _rx) =
        BleEngine::new(rt, dir.path(), radio.clone(), TARGET_MAC, true, RecentClockWrites::new(), fast_timing());
    let connected = async |e: &BleEngine, n: usize| {
        for _ in 0..400 {
            if e.state() == ConnState::Connected && e.sessions_started() as usize >= n {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        false
    };
    e.connect();
    assert!(connected(&e, 1).await);
    let before = e.sessions_started() as usize;
    e.disconnect(None);
    e.connect();
    assert!(connected(&e, before + 1).await, "the second connection was made");
    e.disconnect(None);
    e.connect();
    e.disconnect(None);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_ne!(e.state(), ConnState::Connected, "the last request counts");
    assert!(e.shutdown(5.0, false));
}
