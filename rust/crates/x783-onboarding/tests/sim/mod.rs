//! A simulated X783 that speaks the encrypted setup protocol, and the servers it is registered with. Used by the
//! tests of this crate and by those of the application (`x783-app/tests/setup_registration.rs`).
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Map, Value, json};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;
use x783_ble::{
    Advertisement as BleAdv, BleConnection, BleError, BleRadio, BoxFuture as BleBoxFuture, ScanMode, WindowsLinkStatus,
};
use x783_onboarding::{
    BoxFuture, Frame, FrameStream, GatewayReply, GatewayTransport, NOTIFY, OnboardingError, OnboardingHttp,
    PacketAssembler, QUERY, SET, TrafficCipher, X783_CATALOG_NAME, expected_aa06_query_hex, packetize,
};

pub fn clock() -> f64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64()
}

pub const SIM_FACTOR: [u8; 16] = [
    0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0xFF, 0x01,
];
pub const SIM_ADDR: &str = "C0:FF:EE:12:34:56";
pub const SIM_MAC: &str = "C0FFEE123456";
pub const SIM_SERIAL: &str = "SYNTHX78300000001";
pub const SIM_SSID: &str = "BenchWiFi24";
pub const SIM_PASS: &str = "BenchPass!99";

#[derive(Default, Clone)]
pub struct SimFaults {
    pub drop_cmd: Option<u8>,
    pub late_cmd: Option<u8>,
    pub late_delay: Duration,
    pub duplicate_ee05: bool,
    pub fail_stop_notify: bool,
    pub reject_wifi_status: Option<u8>,
    /// What the charger says to the licence, which it keeps anyway. Seen on 26 December 2026 without internet
    pub licence_answer: Option<u8>,
}

pub struct MockOnboardingConn {
    pub addr: String,
    pub mtu: u16,
    pub faults: SimFaults,
    pub tx_notify: Mutex<Option<mpsc::UnboundedSender<Vec<u8>>>>,
    pub connected: Mutex<bool>,
    pub disc_tx: watch::Sender<bool>,
    pub disc_rx: watch::Receiver<bool>,
    pub asm: Mutex<PacketAssembler>,
    pub stream: Mutex<FrameStream>,
    pub cipher: Mutex<Option<TrafficCipher>>,
    pub commands_seen: Arc<Mutex<Vec<(u8, u8)>>>,
}

impl MockOnboardingConn {
    pub fn new(addr: &str, faults: SimFaults, commands_seen: Arc<Mutex<Vec<(u8, u8)>>>) -> Self {
        let (disc_tx, disc_rx) = watch::channel(false);
        Self {
            addr: addr.to_string(),
            mtu: 517,
            faults,
            tx_notify: Mutex::new(None),
            connected: Mutex::new(true),
            disc_tx,
            disc_rx,
            asm: Mutex::new(PacketAssembler::new()),
            stream: Mutex::new(FrameStream::new()),
            cipher: Mutex::new(None),
            commands_seen,
        }
    }

    pub fn send_frame(&self, frame: &Frame) {
        let raw = frame.encode().unwrap();
        let chunks = packetize(&raw, 64).unwrap();
        if let Some(tx) = self.tx_notify.lock().unwrap().as_ref() {
            for ch in chunks {
                let _ = tx.send(ch);
            }
        }
    }

    pub fn send_encrypted(&self, sof: u8, cmd: u8, pt: &[u8]) {
        let ct = self
            .cipher
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .encrypt(pt)
            .unwrap();
        self.send_frame(&Frame::new(sof, cmd, ct));
    }

    pub fn handle_frame(&self, frame: Frame) {
        self.commands_seen
            .lock()
            .unwrap()
            .push((frame.sof, frame.cmd));

        if (frame.sof, frame.cmd) == (QUERY, 0xFF) {
            let r1 = frame.data;
            let r2 = vec![0xA5u8; 16];
            let cipher = TrafficCipher::derive(&SIM_FACTOR, &r1, &r2).unwrap();
            let mut echo = Vec::with_capacity(32);
            echo.extend_from_slice(&r1);
            echo.extend_from_slice(&r2);
            let ct = cipher.encrypt(&echo).unwrap();
            *self.cipher.lock().unwrap() = Some(cipher);
            let mut resp = r2;
            resp.extend_from_slice(&ct);
            self.send_frame(&Frame::new(QUERY, 0xFF, resp));
            return;
        }

        // Decrypt incoming command
        let plain = self
            .cipher
            .lock()
            .unwrap()
            .as_mut()
            .unwrap()
            .decrypt(&frame.data)
            .unwrap();

        if self.faults.drop_cmd == Some(frame.cmd) {
            return;
        }

        match (frame.sof, frame.cmd) {
            (QUERY, 5) => {
                self.send_encrypted(QUERY, 5, SIM_SERIAL.as_bytes());
            }
            (QUERY, 4) => {
                let mut list = vec![1u8, SIM_SSID.len() as u8];
                list.extend_from_slice(SIM_SSID.as_bytes());
                list.push((-48i8) as u8);
                list.push(1u8);
                self.send_encrypted(QUERY, 4, &list);
            }
            (SET, 7) => {
                let _ = plain;
                self.send_encrypted(SET, 7, &[0x00]);
                let status = self.faults.reject_wifi_status.unwrap_or(0x00);
                self.send_encrypted(NOTIFY, 5, &[status]);
            }
            (QUERY, 3) => {
                let mut proof = Vec::new();
                proof.extend_from_slice(SIM_SERIAL.as_bytes());
                proof.extend_from_slice(b"1.02");
                proof.extend_from_slice(b"0123456789ABCDEF");
                proof.extend_from_slice(&[2, 0, 2, 6, 1, 2, 1, 9, 1, 5]);
                proof.extend_from_slice(&hex::decode(SIM_MAC).unwrap());
                proof.extend_from_slice(&[3, 0x03, 0x00, 0x02]);
                proof.push(16);
                proof.extend_from_slice(b"SIGBYTES01234567");
                self.send_encrypted(QUERY, 3, &proof);
                if self.faults.duplicate_ee05 {
                    // Reproduce real generation-5/6 duplicate EE 05 right after AA03!
                    self.send_encrypted(NOTIFY, 5, &[0x00]);
                }
            }
            (SET, 8) => {
                if self.faults.late_cmd == Some(8) {
                    let tx = self.tx_notify.lock().unwrap().clone();
                    let ct = self
                        .cipher
                        .lock()
                        .unwrap()
                        .as_ref()
                        .unwrap()
                        .encrypt(&[0x00])
                        .unwrap();
                    let raw = Frame::new(SET, 8, ct).encode().unwrap();
                    let delay = self.faults.late_delay;
                    tokio::spawn(async move {
                        tokio::time::sleep(delay).await;
                        if let Some(t) = tx {
                            let _ = t.send(raw);
                        }
                    });
                } else {
                    self.send_encrypted(SET, 8, &[self.faults.licence_answer.unwrap_or(0x00)]);
                }
            }
            _ => {}
        }
    }
}

impl BleConnection for MockOnboardingConn {
    fn address(&self) -> &str {
        &self.addr
    }
    fn mtu(&self) -> u16 {
        self.mtu
    }
    fn is_connected(&self) -> bool {
        *self.connected.lock().unwrap()
    }
    fn subscribe_disconnect(&self) -> watch::Receiver<bool> {
        self.disc_rx.clone()
    }
    fn start_notify(&self) -> BleBoxFuture<'_, Result<mpsc::UnboundedReceiver<Vec<u8>>, BleError>> {
        Box::pin(async move {
            let (tx, rx) = mpsc::unbounded_channel();
            *self.tx_notify.lock().unwrap() = Some(tx);
            Ok(rx)
        })
    }
    fn stop_notify(&self) -> BleBoxFuture<'_, Result<(), BleError>> {
        Box::pin(async move {
            if self.faults.fail_stop_notify {
                return Err(BleError::gatt("notify release failed"));
            }
            *self.tx_notify.lock().unwrap() = None;
            Ok(())
        })
    }
    fn write_with_response<'a>(&'a self, data: &'a [u8]) -> BleBoxFuture<'a, Result<(), BleError>> {
        let bytes = data.to_vec();
        Box::pin(async move {
            let full = self.asm.lock().unwrap().feed(&bytes).unwrap();
            if let Some(raw) = full {
                let frames = self.stream.lock().unwrap().feed(&raw).unwrap();
                for f in frames {
                    self.handle_frame(f);
                }
            }
            Ok(())
        })
    }
    fn disconnect_and_release(&self) -> BleBoxFuture<'_, Result<(), BleError>> {
        Box::pin(async move {
            *self.connected.lock().unwrap() = false;
            let _ = self.disc_tx.send(true);
            Ok(())
        })
    }
}

pub struct MockOnboardingRadio {
    pub faults: Mutex<SimFaults>,
    pub commands_seen: Arc<Mutex<Vec<(u8, u8)>>>,
    /// Advertise with the time of the PC, as a real charger is heard
    pub live: bool,
}

impl MockOnboardingRadio {
    pub fn new(faults: SimFaults) -> Self {
        Self {
            faults: Mutex::new(faults),
            commands_seen: Arc::new(Mutex::new(Vec::new())),
            live: false,
        }
    }
}

impl BleRadio for MockOnboardingRadio {
    fn adapter_le_supported(&self) -> BleBoxFuture<'_, Result<bool, BleError>> {
        Box::pin(async { Ok(true) })
    }
    fn watch_advertisements(
        &self,
        _mode: ScanMode,
        _cancel: CancellationToken,
    ) -> BleBoxFuture<'_, Result<mpsc::UnboundedReceiver<BleAdv>, BleError>> {
        Box::pin(async move {
            let (tx, rx) = mpsc::unbounded_channel();
            let mut mfr = BTreeMap::new();
            let mut payload = vec![0x01, 0x02, 0x03, 0x00, 0x02];
            payload.extend_from_slice(&hex::decode(SIM_MAC).unwrap());
            payload.extend_from_slice(&[0x00, 0x05]);
            // WinRT LE company id for BE 0x0FA6 is 0xA60F
            mfr.insert(0xA60Fu16, payload);
            let _ = tx.send(BleAdv {
                address: SIM_ADDR.to_string(),
                bluetooth_address: 0xC0FF_EE12_3456,
                name: Some("UGREEN X783".into()),
                rssi: Some(-50),
                service_uuids: vec![],
                manufacturer_data: mfr,
                timestamp: if self.live { clock() } else { 1_900_000_000.0 },
            });
            Ok(rx)
        })
    }
    fn connect<'a>(
        &'a self,
        _bluetooth_address: u64,
        address_str: &'a str,
        _timeout: Duration,
    ) -> BleBoxFuture<'a, Result<Arc<dyn BleConnection>, BleError>> {
        let addr = address_str.to_string();
        let faults = self.faults.lock().unwrap().clone();
        let seen = self.commands_seen.clone();
        Box::pin(async move {
            Ok(Arc::new(MockOnboardingConn::new(&addr, faults, seen)) as Arc<dyn BleConnection>)
        })
    }
    fn windows_link_status(&self, _bluetooth_address: u64) -> BleBoxFuture<'_, WindowsLinkStatus> {
        Box::pin(async { WindowsLinkStatus::Disconnected })
    }
}

pub struct MockCloudState {
    pub bound: bool,
    pub bind1_count: usize,
    pub bind2_count: usize,
    pub reject_bind1_code: Option<i64>,
    pub sent_routes: Vec<(String, String)>,
}

pub struct MockAccountHttp {
    pub region: String,
    pub state: Arc<Mutex<MockCloudState>>,
    pub scope: Option<Arc<Mutex<x783_onboarding::WriteScope>>>,
}

impl OnboardingHttp for MockAccountHttp {
    fn region(&self) -> &str {
        &self.region
    }
    fn request(
        &self,
        method: &str,
        path: &str,
        _headers: BTreeMap<String, String>,
        body: Option<Map<String, Value>>,
    ) -> BoxFuture<'_, Result<Value, OnboardingError>> {
        let m = method.to_string();
        let p = path.to_string();
        Box::pin(async move {
            self.state
                .lock()
                .unwrap()
                .sent_routes
                .push((m.clone(), p.clone()));
            if m == "GET" && p == "/app/v1/variety/getAppInfo" {
                return Ok(json!({"code": 100000, "data": {"sigDomain": "rtcx.ugreeniot.com:443"}}));
            }
            if m == "GET" && p == "/app/v1/variety/deviceList" {
                let bound = self.state.lock().unwrap().bound;
                let list = if bound {
                    vec![json!({
                        "deviceType": "smart_charger",
                        "productSerialNo": "030002",
                        "deviceUniqueCode": SIM_SERIAL,
                        "deviceMac": SIM_MAC,
                        "deviceName": X783_CATALOG_NAME,
                        "extra": {"iotId": "iot-sim-001", "productKey": "pk-sim-001"}
                    })]
                } else {
                    vec![]
                };
                return Ok(json!({"code": 100000, "data": list}));
            }
            if m == "POST" && p == "/app/v1/variety/bind" {
                let body_map = body.unwrap();
                if let Some(ref sc) = self.scope {
                    sc.lock().unwrap().consume_bind(&body_map)?;
                }
                let phase = body_map["extra"]["connectType"].as_i64().unwrap();
                let reply = if phase == 1 {
                    let mut st = self.state.lock().unwrap();
                    st.bind1_count += 1;
                    if let Some(code) = st.reject_bind1_code {
                        json!({"code": code, "data": null})
                    } else {
                        // Reproduce real generation-5/6 bind-1 null cloud identity fields!
                        json!({
                            "code": 100000,
                            "data": {
                                "iotId": null,
                                "productKey": null,
                                "deviceName": null,
                                "ugreenHost": "https://api3.ugreeniot.com",
                                "otaUri": "/ota/v1",
                                "host": "extra-ignored"
                            }
                        })
                    }
                } else {
                    let mut st = self.state.lock().unwrap();
                    st.bind2_count += 1;
                    st.bound = true;
                    json!({
                        "code": 100000,
                        "data": {
                            "iotId": "iot-sim-001",
                            "productKey": "pk-sim-001",
                            "deviceName": X783_CATALOG_NAME,
                            "ugreenHost": "https://api3.ugreeniot.com",
                            "otaUri": "/ota/v1",
                            "encryptData": "ENC_DATA_SIM",
                            "tempPublicKey": "TEMP_PK_SIM",
                            "nonce": "NONCE_SIM"
                        }
                    })
                };
                if let Some(ref sc) = self.scope {
                    sc.lock().unwrap().record_bind_response(&reply);
                }
                return Ok(reply);
            }
            Err(OnboardingError::state("account_http_route_not_permitted"))
        })
    }
    fn close(&self) {}
}

pub struct MockGatewayTransport {
    pub online: Mutex<bool>,
    /// 0: the clock of the PC
    pub now_s: f64,
    pub queried: Mutex<bool>,
}

impl GatewayTransport for MockGatewayTransport {
    fn post(
        &self,
        url: &str,
        _headers: BTreeMap<String, String>,
        raw_body: Vec<u8>,
    ) -> BoxFuture<'_, Result<GatewayReply, OnboardingError>> {
        let u = url.to_string();
        Box::pin(async move {
            let online = *self.online.lock().unwrap();
            let now_s = if self.now_s == 0.0 { clock() } else { self.now_s };
            if u.ends_with("/client/thing/status/get") {
                return Ok(GatewayReply {
                    status: 200,
                    data: json!({"code": 200, "data": {"status": if online { 1 } else { 3 }}})
                        .as_object()
                        .unwrap()
                        .clone(),
                    date: String::new(),
                });
            }
            if u.ends_with("/client/thing/properties/set") {
                let v: Value = serde_json::from_slice(&raw_body).unwrap();
                assert_eq!(
                    v["params"]["items"]["PT_data"].as_str(),
                    Some(expected_aa06_query_hex().as_str())
                );
                *self.queried.lock().unwrap() = true;
                // Reproduce real generation-6 "data": null ack on properties/set!
                return Ok(GatewayReply {
                    status: 200,
                    data: json!({"code": 200, "data": null})
                        .as_object()
                        .unwrap()
                        .clone(),
                    date: String::new(),
                });
            }
            if u.ends_with("/client/thing/properties/get/all") {
                let queried = *self.queried.lock().unwrap();
                let stamp_ms = if queried {
                    (now_s + 0.5) * 1000.0
                } else {
                    (now_s - 30.0) * 1000.0
                };
                let aa06 = Frame::new(QUERY, 6, vec![0u8; 63]).encode().unwrap();
                return Ok(GatewayReply {
                    status: 200,
                    data: json!({
                        "code": 200,
                        "data": {
                            "propertyMap": {
                                "PT_data": [{"time": stamp_ms, "value": hex::encode_upper(aa06)}]
                            }
                        }
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                    date: String::new(),
                });
            }
            Err(OnboardingError::state("gateway_endpoint_not_permitted"))
        })
    }
    fn close(&self) {}
}
