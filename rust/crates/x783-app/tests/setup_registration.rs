//! The whole registration through the controller of the setup window: account, gateway, encrypted Bluetooth session,
//! journal, Cloud monitoring. The charger and the servers are simulated, everything between them is the real code.
//!
//! r5.5.0 and r5.6.0 had tests for the window and for the protocol, but none for the way between them. There a
//! registration stopped every time before it began.
#![cfg(simulator)]

#[path = "../../x783-onboarding/tests/sim/mod.rs"]
mod sim;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde_json::{Value, json};
use sim::*;
use tempfile::TempDir;
use x783_app::buildinfo::{BuildKind, RuntimePaths};
use x783_app::setup::{Connection, FailureKind, FirstReading, Journey, Remedy, SetupEvent, SetupServers, SetupStep, simulated_check};
use x783_app::state::AppController;
use x783_cloud::account::session_to_record;
use x783_cloud::http::BoxFuture as CloudFuture;
use x783_cloud::{
    AccountIdentity, AccountSession, AccountSessionManager, AuthBroker, CloudError, HttpRequest,
    HttpResponse, HttpTransport,
};
use x783_core::dpapi::{AccountSessionStore, CloudSessionStore, FactorStore};
use x783_onboarding::{Frame, GatewayTransport, OnboardingHttp, QUERY, SET};

const EMAIL: &str = "someone@example.com";
static ONE: Mutex<()> = Mutex::new(());

/// UGREEN as the application's own Cloud client sees it: sign-in to the gateway, list of chargers, readings.
struct Ugreen {
    state: Arc<Mutex<MockCloudState>>,
    things: Arc<MockGatewayTransport>,
    /// The charger's last answer to the monitoring: its time and frame
    last: Mutex<Option<(f64, Vec<u8>)>>,
    gateway_down: AtomicBool,
    gateway_sign_ins: AtomicUsize,
}

impl HttpTransport for Ugreen {
    fn request<'a>(&'a self, req: HttpRequest) -> CloudFuture<'a, Result<HttpResponse, CloudError>> {
        Box::pin(async move {
            let url = req.url.split('?').next().unwrap().to_string();
            let body: Value = if url.ends_with("/variety/getAppInfo") {
                json!({"code": 100000, "data": {"appKey": "k", "appSecret": "s", "oauthClientId": "c", "appGatewayDomain": "gw.ugreeniot.com", "authFlag": "3C"}})
            } else if url.ends_with("/oauth/authorize") {
                json!({"code": 100000, "data": {"code": "one-time"}})
            } else if url.ends_with("/account/third/login") {
                self.gateway_sign_ins.fetch_add(1, SeqCst);
                if self.gateway_down.load(SeqCst) {
                    json!({"code": 500, "data": null})
                } else {
                    json!({"code": 200, "data": {"accessToken": "gw", "refreshToken": "gr", "accessTokenExpireTime": (clock() + 7200.0) * 1000.0}})
                }
            } else if url.ends_with("/variety/deviceList") {
                let api = MockAccountHttp { region: "america".into(), state: self.state.clone(), scope: None };
                api.request("GET", "/app/v1/variety/deviceList", BTreeMap::new(), None).await.unwrap()
            } else if url.ends_with("/properties/set") {
                let sent: Value = serde_json::from_slice(&req.body.unwrap_or_default()).unwrap();
                let raw = hex::decode(sent["params"]["items"]["PT_data"].as_str().unwrap_or_default()).unwrap_or_default();
                if let Ok(q) = x783_protocol::parse_frame(&raw) {
                    let reply = match (q.sof, q.cmd) {
                        (QUERY, 1) => {
                            let mut d = vec![0, 58, 100, 5];
                            d.extend([0u8; 36]);
                            d.extend(*b"\0\0\0FCA4BD");
                            d.push(0);
                            d
                        }
                        (QUERY, 6) => vec![0; 63],
                        _ => vec![0],
                    };
                    *self.last.lock().unwrap() = Some((clock(), Frame::new(q.sof, q.cmd, reply).encode().unwrap()));
                }
                json!({"code": 200, "data": null})
            } else if let (true, Some((at, frame))) = (url.ends_with("/properties/get/all"), self.last.lock().unwrap().clone()) {
                json!({"code": 200, "data": {"propertyMap": {"PT_data": [{"time": (at * 1000.0) as i64, "value": hex::encode_upper(frame)}]}}})
            } else if url.contains("/client/thing/") {
                self.things.post(&url, BTreeMap::new(), req.body.unwrap_or_default()).await.map_or(json!({"code": 500}), |r| Value::Object(r.data))
            } else {
                json!({"code": 100000, "data": {}})
            };
            Ok(HttpResponse { status: 200, headers: BTreeMap::new(), body: serde_json::to_vec(&body).unwrap() })
        })
    }
    fn abort(&self) {}
    fn reset(&self) {}
    fn is_aborted(&self) -> bool {
        false
    }
}

struct Bench {
    c: AppController,
    radio: Arc<MockOnboardingRadio>,
    ugreen: Arc<Ugreen>,
    tmp: TempDir,
    _one: MutexGuard<'static, ()>,
}

impl Bench {
    /// Signed in, with the setup component, a checked charger and the Cloud chosen. **No stored gateway session**, as
    /// on every PC that is set up for the first time.
    fn new(faults: SimFaults) -> Self {
        let one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new().unwrap();
        let d = tmp.path();
        let jwt = |exp: f64| {
            let part = |v: Value| URL_SAFE_NO_PAD.encode(v.to_string());
            format!("{}.{}.sig", part(json!({"alg": "HS256"})), part(json!({"exp": exp as i64})))
        };
        let expires_at = (clock() + 3600.0).floor();
        let session = AccountSession {
            token: jwt(expires_at),
            user_id: "user1".into(),
            country_code: "US".into(),
            expires_at,
            refresh_token: "r".into(),
        };
        let settings = d.join("settings");
        std::fs::create_dir_all(&settings).unwrap();
        AccountSessionStore::save(&settings, &session_to_record(AccountIdentity::App, "america", EMAIL, Some(&session), "", 1)).unwrap();
        let mut c = AppController::new(
            RuntimePaths {
                build_kind: BuildKind::DevBuild,
                use_production: false,
                settings_dir: settings.clone(),
                local_dir: d.join("local"),
                shared_lock_dir: d.join("lock"),
                csv_default_dir: d.join("csv"),
                provisioning_dir: d.join("prov"),
                custom_settings_dir: true,
                instance_badge: String::new(),
                app_user_model_id: "X783Dashboard.Test",
            },
            Some(true),
        );
        std::fs::create_dir_all(d.join("prov")).unwrap();
        let factor = x783_onboarding::ProvisioningDir::new(d.join("prov")).factor_path();
        FactorStore::new(&factor).store(&SIM_FACTOR).unwrap();

        let state = Arc::new(Mutex::new(MockCloudState {
            bound: false,
            bind1_count: 0,
            bind2_count: 0,
            reject_bind1_code: None,
            sent_routes: Vec::new(),
        }));
        let things = Arc::new(MockGatewayTransport { online: Mutex::new(true), now_s: 0.0, queried: Mutex::new(false) });
        let ugreen = Arc::new(Ugreen {
            state: state.clone(),
            things: things.clone(),
            last: Mutex::new(None),
            gateway_down: AtomicBool::new(false),
            gateway_sign_ins: AtomicUsize::new(0),
        });
        let mut radio = MockOnboardingRadio::new(faults);
        radio.live = true;
        let radio = Arc::new(radio);
        c.ble_radio = radio.clone();
        c.http_transport = ugreen.clone();
        // The Cloud engine is built again, so that it uses the servers of the test
        c.settings.auto_connect = false;
        c.select_transport(1);
        c.auth_broker = AuthBroker::new(AccountSessionManager::with_retry_delay(&settings, ugreen.clone(), 0.0));
        c.setup_servers = SetupServers {
            account: Arc::new(move |region, scope| {
                Ok(Arc::new(MockAccountHttp { region: region.into(), state: state.clone(), scope }) as Arc<dyn OnboardingHttp>)
            }),
            gateway: Arc::new(move |_| Ok(things.clone() as Arc<dyn GatewayTransport>)),
            settle: Duration::from_millis(5),
        };
        c.open_setup_flow();
        c.setup.journey = Some(Journey::NewCharger);
        c.setup.connection = Some(Connection::Cloud);
        c.setup.step = SetupStep::Connection;
        c.setup.checked = Some((simulated_check(SIM_ADDR), "UGREEN X783".into()));
        c.setup_continue();
        let mut b = Self { c, radio, ugreen, tmp, _one: one };
        b.until("account read", |c| c.setup.account_read);
        b
    }

    fn until(&mut self, what: &str, done: impl Fn(&AppController) -> bool) {
        let t = Instant::now();
        while !done(&self.c) {
            let s = &self.c.setup;
            assert!(t.elapsed() < Duration::from_secs(20), "{what}: {:?} {:?} {} {} | {:?} {} | {}", s.step, s.failure, s.error_text, s.report, self.c.telemetry.conn_state, self.c.telemetry.status_detail, self.log());
            self.c.drain_setup_events();
            self.c.tick();
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn read_wifi(&mut self) {
        self.c.setup_continue();
        self.until("Wi-Fi list", |c| c.setup.step == SetupStep::Wifi);
    }

    fn register(&mut self) {
        self.c.setup_register(SIM_SSID.into(), SIM_PASS.into());
        assert!(self.c.setup.provisioning_locked, "{}", self.c.setup.error_text);
        self.end();
    }

    fn end(&mut self) {
        self.until("end of the registration", |c| !c.setup.provisioning_locked);
    }

    fn sets(&self) -> Vec<u8> {
        self.radio.commands_seen.lock().unwrap().iter().filter(|c| c.0 == SET).map(|c| c.1).collect()
    }

    fn binds(&self) -> (usize, usize) {
        let s = self.ugreen.state.lock().unwrap();
        (s.bind1_count, s.bind2_count)
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.tmp.path().join("settings/logs/dashboard-native.log")).unwrap()
    }

    fn done(&mut self) {
        let (step, failure) = (self.c.setup.step, self.c.setup.failure);
        assert_eq!((step, failure), (SetupStep::Done, None), "{} {}", self.c.setup.error_text, self.c.setup.report);
        self.until("a reading through the Cloud", |c| c.setup.first_reading == FirstReading::Received);
        assert!(self.c.is_cloud_mode());
        assert_eq!(self.c.settings.active_data.address, "C0:FF:EE:12:34:56");
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        self.c.shutdown();
    }
}

/// A complete registration, started from the window.
#[test]
fn a_first_registration_ends_with_a_reading_through_the_cloud() {
    let mut b = Bench::new(SimFaults::default());
    assert!(CloudSessionStore::load(&b.tmp.path().join("settings")).is_none(), "nothing stored that could hide the defect");
    b.read_wifi();
    assert!(b.sets().is_empty() && b.binds() == (0, 0), "the list of networks only reads");
    b.register();
    assert_eq!((b.sets(), b.binds()), (vec![7, 8], (1, 1)), "each step once, and never SET 0D");
    b.done();
    assert!(b.log().contains("registered, online and answering"));
}

#[test]
fn a_registration_that_sent_nothing_says_so_and_can_be_repeated_at_once() {
    let mut b = Bench::new(SimFaults::default());
    b.read_wifi();
    b.ugreen.gateway_down.store(true, SeqCst);
    b.register();
    assert_eq!(b.c.setup.failure, Some(FailureKind::NotAttempted));
    assert_eq!(b.c.setup.stages, [3, 0, 0, 0, 0], "it stopped at the checks, not at the registration");
    assert_eq!((b.sets(), b.binds()), (vec![], (0, 0)), "and that is true");
    assert_eq!(b.c.setup.remedy(), Remedy::TryAgain);
    assert!(!b.c.setup.error_text.is_empty());

    b.ugreen.gateway_down.store(false, SeqCst);
    b.c.setup_continue();
    assert_eq!(b.c.setup.step, SetupStep::Progress, "the network is not asked for again");
    b.end();
    b.done();
}

#[test]
fn a_refusal_of_ugreen_leaves_the_charger_alone_and_a_new_attempt_works() {
    let mut b = Bench::new(SimFaults::default());
    b.read_wifi();
    b.ugreen.state.lock().unwrap().reject_bind1_code = Some(100123);
    b.register();
    assert_eq!(b.c.setup.failure, Some(FailureKind::AccountRejected));
    assert_eq!((b.sets(), b.c.setup.stages), (vec![], [2, 3, 0, 0, 0]));
    assert!(b.c.setup.report.contains("100123") && b.c.setup.report.contains("BLUETOOTH rejected"), "{}", b.c.setup.report);

    b.ugreen.state.lock().unwrap().reject_bind1_code = None;
    b.c.setup_continue();
    b.until("account read again", |c| c.setup.step == SetupStep::Prepare && c.setup.account_read && !c.setup.busy);
    assert!(!b.c.setup.reset_needed, "the charger was not changed");
    b.read_wifi();
    b.register();
    b.done();
    assert_eq!(b.binds(), (2, 1));
}

#[test]
fn after_a_wrong_wifi_password_only_a_reset_opens_a_new_attempt() {
    let mut b = Bench::new(SimFaults { reject_wifi_status: Some(1), ..Default::default() });
    b.read_wifi();
    b.register();
    assert_eq!((b.c.setup.failure, b.c.setup.stages), (Some(FailureKind::WifiFailed), [2, 2, 3, 0, 0]), "{}", b.c.setup.report);
    assert_eq!((b.sets(), b.binds()), (vec![7], (1, 0)));
    assert!(b.log().contains("WifiFailed"), "the log tells what happened");
    for secret in [SIM_PASS, SIM_SSID, SIM_SERIAL, SIM_MAC, SIM_ADDR, EMAIL, "example.com", "user1"] {
        assert!(!b.c.setup.report.contains(secret) && !b.log().contains(secret), "private: {secret}");
    }

    b.c.setup_continue();
    b.until("account read again", |c| c.setup.step == SetupStep::Prepare && c.setup.account_read && !c.setup.busy);
    b.c.setup_continue();
    assert_eq!(b.c.setup.step, SetupStep::Prepare, "not without the confirmation of the reset");
    assert_eq!(b.binds(), (1, 0));
    b.c.setup_toggle_reset_confirmed();
    b.radio.faults.lock().unwrap().reject_wifi_status = None;
    b.read_wifi();
    b.register();
    b.done();
    assert_eq!(b.binds(), (2, 1));
}

/// Everything was sent, but the charger is not online yet: only asked for, never registered a second time.
#[test]
fn a_missing_confirmation_is_only_asked_for_again() {
    let mut b = Bench::new(SimFaults::default());
    b.read_wifi();
    *b.ugreen.things.online.lock().unwrap() = false;
    b.register();
    assert_eq!((b.c.setup.failure, b.c.setup.stages), (Some(FailureKind::ConfirmationPending), [2, 2, 2, 2, 3]), "{}", b.c.setup.report);
    let before = (b.sets(), b.binds());

    b.c.setup_continue();
    b.until("first answer", |c| !c.setup.busy);
    assert!(b.c.setup.status_text.starts_with("Not confirmed"), "{}", b.c.setup.status_text);
    assert_eq!(b.c.setup.step, SetupStep::Progress);
    *b.ugreen.things.online.lock().unwrap() = true;
    b.c.setup_continue();
    b.until("confirmed", |c| c.setup.step == SetupStep::Done);
    b.done();
    assert_eq!((b.sets(), b.binds()), before, "nothing was sent again");
}

/// 26 December 2026 on the real charger: its Wi-Fi had no internet. It answered the licence with an error, kept it
/// all the same and was online as soon as the network let it through.
#[test]
fn a_charger_without_internet_is_confirmed_later_without_sending_anything_again() {
    let mut b = Bench::new(SimFaults { licence_answer: Some(5), ..Default::default() });
    b.read_wifi();
    *b.ugreen.things.online.lock().unwrap() = false;
    b.register();
    assert_eq!((b.c.setup.failure, b.c.setup.stages), (Some(FailureKind::LicenceUnclear), [2, 2, 2, 3, 0]), "{}", b.c.setup.report);
    assert!(b.c.setup.report.contains("licence answer 05") && b.log().contains("licence answer 05"), "{}", b.c.setup.report);
    let before = (b.sets(), b.binds());

    b.c.setup_continue();
    b.until("first answer", |c| !c.setup.busy);
    assert!(b.c.setup.status_text.contains("internet"), "{}", b.c.setup.status_text);
    *b.ugreen.things.online.lock().unwrap() = true;
    b.c.setup_continue();
    b.until("confirmed", |c| c.setup.step == SetupStep::Done);
    b.done();
    assert_eq!((b.sets(), b.binds()), before, "nothing was sent again");
    assert!(!b.c.pending_journal_banner, "and it is closed");
}

/// The charger got into the account in another way: the existing registration is used, not a second one made.
#[test]
fn a_charger_that_is_already_in_the_account_is_not_registered_again() {
    let mut b = Bench::new(SimFaults::default());
    b.read_wifi();
    b.ugreen.state.lock().unwrap().bound = true;
    b.register();
    assert_eq!((b.c.setup.failure, b.c.setup.remedy()), (Some(FailureKind::NotAttempted), Remedy::Prepare), "{}", b.c.setup.report);
    b.c.setup_continue();
    b.until("account read again", |c| c.setup.account_read && !c.setup.busy);
    assert_eq!(b.c.setup.listed(), Some(0));
    b.c.setup_use_registration();
    b.until("connected", |c| c.setup.step == SetupStep::Done);
    b.done();
    assert_eq!((b.sets(), b.binds()), (vec![], (0, 0)));
}

/// An answer that arrives after the window was closed does not register or connect anything.
#[test]
fn a_late_answer_after_closing_is_dropped() {
    let mut b = Bench::new(SimFaults::default());
    let late = b.c.setup.reply();
    assert!(b.c.close_setup_flow());
    b.c.open_setup_flow();
    late.send(SetupEvent::ResetNeeded);
    b.c.drain_setup_events();
    assert!(!b.c.setup.reset_needed && b.c.setup.step == SetupStep::Welcome);
}
