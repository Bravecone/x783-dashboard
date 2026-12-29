//! Explicit switch between the real charger and the development simulator.
//!
//! Starting a simulation first shuts the hardware engine down and moves everything that belongs to
//! the real charger (settings, telemetry, schedules, log, CSV writer) aside. Stopping it drops the
//! simulated state and restores the original, so neither can leak into the other.

use super::*;
use slint::Model;
use crate::sim::{FIXTURE_TIME, MAX_STEP_S, Scenario, SimEngine, SimReceiver, WriteFault};

pub struct RealState {
    settings: Settings,
    telemetry: TelemetryStore,
    display: DisplayCoordinator,
    activity: ActivityLog,
    mode_status_text: String,
    stored_wallpapers: Vec<String>,
    was_connected: bool,
}

impl AppController {
    /// The simulator is compiled in and this is not a production profile.
    pub fn simulator_available(&self) -> bool {
        !self.paths.use_production
    }

    pub fn simulation(&self) -> Option<&SimEngine> {
        match &self.transport {
            ActiveTransport::Simulated(e) => Some(e),
            _ => None,
        }
    }

    /// What the simulated charger or link does with every write from now on.
    pub fn set_write_fault(&mut self, fault: Option<WriteFault>) {
        if let Some(e) = self.simulation_mut() {
            e.fault = fault;
        }
    }

    pub(super) fn install_simulated_wallpaper(&mut self, id: &str, jpeg: &[u8]) {
        if let Some(e) = self.simulation_mut() {
            if e.pictures.is_none() {
                e.pictures = tempfile::TempDir::new().ok();
            }
            if let Some(dir) = &e.pictures {
                let _ = download_and_cache_preview_sync_write(dir.path(), id, jpeg, 0);
            }
            e.install_wallpaper(id);
        }
    }

    /// An upload belongs to the charger it was made for, real or simulated.
    fn forget_wallpaper_upload(&mut self) {
        self.wallpaper_thumbs.clear();
        self.wallpaper_screen_rgb.clear();
        self.last_tft_cache = None;
        self.wp_replace = None;
        self.wp_last_uploaded_id.clear();
        self.wp_last_uploaded_md5.clear();
        self.wp_duplicate_detected = false;
        self.wp_stage_text.clear();
        self.wp_error_text.clear();
        self.wp_upload_state =
            if self.wp_prepared.is_some() { WallpaperUploadState::Ready } else { WallpaperUploadState::Empty };
    }

    fn simulation_mut(&mut self) -> Option<&mut SimEngine> {
        match &mut self.transport {
            ActiveTransport::Simulated(e) => Some(e),
            _ => None,
        }
    }

    pub fn start_simulation(&mut self, scenario: Scenario, speed: f64) -> Result<(), String> {
        let start = scenario.start_time(now_epoch_s());
        self.start_simulation_at(scenario, speed, start, None)
    }

    /// Steady exact per-port load for rendering checks.
    pub fn start_fixed_load(&mut self, watts: [f32; PORT_COUNT]) -> Result<(), String> {
        self.start_simulation_at(Scenario::MultiPort, 1.0, FIXTURE_TIME, Some(watts))
    }

    pub fn start_simulation_at(
        &mut self,
        scenario: Scenario,
        speed: f64,
        start: f64,
        fixed_watts: Option<[f32; PORT_COUNT]>,
    ) -> Result<(), String> {
        if !self.simulator_available() {
            return Err("The simulator is not available for the production profile.".into());
        }
        if self.simulated() {
            self.simulation_notice.clear();
        } else {
            if let Some(why) = self.busy_reason() {
                return Err(format!("Not started: {why}."));
            }
            self.set_real_state_aside()?;
        }

        self.forget_wallpaper_upload();
        let mono = self.started_at.elapsed().as_secs_f64();
        let (mut engine, rx) = SimEngine::new(scenario, speed, start);
        engine.fixed_watts = fixed_watts;
        self.settings = SimEngine::settings(scenario);
        engine.set_poll_interval(self.settings.effective_poll_interval());
        self.telemetry = TelemetryStore::new(self.settings.acquisition(), mono);
        self.display = DisplayCoordinator::new(&self.settings, engine.now());
        self.activity = ActivityLog::new(None);
        self.y_scale_tracker.reset();
        self.clear_inspector();
        self.transport = ActiveTransport::Simulated(Box::new(engine));
        self.attach_sim_receiver(rx);
        self.push_log(format!("SIMULATED {} at {speed:.0}x", scenario.label()));

        self.advance_simulation_to(start);
        if let Some(e) = self.simulation_mut() {
            e.sync_clock();
        }
        Ok(())
    }

    pub(super) fn sync_simulator(&self, win: &FullDashboardWindow) {
        win.set_simulator_available(self.simulator_available());
        win.set_simulation_notice(self.simulation_notice.clone().into());
        if win.get_simulation_scenarios().row_count() == 0 {
            let names: Vec<SharedString> = Scenario::ALL.iter().map(|s| s.label().into()).collect();
            win.set_simulation_scenarios(ModelRc::new(VecModel::from(names)));
        }
        if let Some(e) = self.simulation() {
            let index = Scenario::ALL.iter().position(|s| *s == e.scenario).unwrap_or(0);
            win.set_simulation_scenario(index as i32);
            win.set_simulation_speed(e.speed as f32);
        }
    }

    pub fn set_simulation_speed(&mut self, speed: f64) {
        if let Some(e) = self.simulation_mut() {
            e.set_speed(speed);
        }
    }

    /// Return to the real charger. Nothing recorded during the simulation is kept.
    pub fn stop_simulation(&mut self) {
        let Some(real) = self.real_state.take() else { return };
        self.settings = real.settings;
        self.telemetry = real.telemetry;
        self.display = real.display;
        self.activity = real.activity;
        self.mode_status_text = real.mode_status_text;
        self.stored_wallpapers = real.stored_wallpapers;
        self.forget_wallpaper_upload();
        self.mode_busy = false;
        self.mode_change = None;
        self.confirm_mode = -1;
        self.simulation_notice.clear();
        self.y_scale_tracker.reset();
        self.clear_inspector();
        if let Some(st) = self.telemetry.last_state.clone() {
            self.mirror_device_state(&st);
        }

        let (transport, cloud_rx, ble_rx) = Self::build_transport_engine(
            TransportKind::from_setting(&self.settings.transport),
            self.rt.handle().clone(),
            &self.paths,
            &self.settings,
            self.http_transport.clone(),
            self.ble_radio.clone(),
            self.accounts.clone(),
            self.recent_clock_writes.clone(),
        );
        self.transport = transport;
        self.cloud_rx = cloud_rx;
        self.ble_rx = ble_rx;
        netpolicy::set_cloud_allowed(self.is_cloud_mode());
        self.push_log("SIMULATION ended; monitoring the real charger again");
        if real.was_connected {
            self.try_autoconnect();
        }
    }

    fn set_real_state_aside(&mut self) -> Result<(), String> {
        if !self.ble_probe.stop(7.0) {
            return Err("The Bluetooth check is still stopping. Try again in a few seconds.".into());
        }
        self.ble_probe_busy = false;
        self.ble_check.cancel_active();
        let was_connected = self.transport.as_backend().state() != ConnState::Disconnected;
        let bluetooth = matches!(self.transport, ActiveTransport::Bluetooth(_));
        let backend = self.transport.as_backend_mut();
        backend.disconnect(None);
        let stopped = backend.shutdown(STOP_TIMEOUT_S, bluetooth);
        if bluetooth && (!stopped || backend.stop_report().link_closed == Some(false)) {
            self.unreleased_ble_reason = "The Bluetooth disconnect did not complete.".into();
            return Err(format!("{} {RELEASE_ACTION}", self.unreleased_ble_reason));
        }
        netpolicy::set_cloud_allowed(false);
        self.finish_open_changes();
        self.mode_change = None;
        self.cloud_rx = None;
        self.ble_rx = None;
        self.ble_rssi = None;
        let mono = self.started_at.elapsed().as_secs_f64();
        self.telemetry.connection.expect_loss(LossCause::Requested);
        self.on_conn_state(ConnState::Disconnected, "paused for a simulation", mono, now_epoch_s());
        self.display.reset_quiet_on_transport_switch();
        self.push_log("SIMULATION started; the real charger is not monitored or controlled");
        self.save_settings();

        let blank = Settings::default();
        let now = now_epoch_s();
        self.real_state = Some(Box::new(RealState {
            telemetry: std::mem::replace(&mut self.telemetry, TelemetryStore::new(self.settings.acquisition(), mono)),
            display: std::mem::replace(&mut self.display, DisplayCoordinator::new(&blank, now)),
            settings: std::mem::replace(&mut self.settings, blank),
            activity: std::mem::take(&mut self.activity),
            mode_status_text: self.mode_status_text.clone(),
            stored_wallpapers: self.stored_wallpapers.clone(),
            was_connected,
        }));
        Ok(())
    }

    fn attach_sim_receiver(&mut self, rx: SimReceiver) {
        (self.cloud_rx, self.ble_rx) = match rx {
            SimReceiver::Cloud(rx) => (Some(rx), None),
            SimReceiver::Ble(rx) => (None, Some(rx)),
        };
    }

    /// Play the simulation up to the present, in steps the application treats as ordinary ticks.
    pub(super) fn advance_simulation(&mut self) {
        if let Some(to) = self.simulation().map(SimEngine::target_time) {
            self.advance_simulation_to(to);
        }
    }

    pub fn advance_simulation_to(&mut self, to: f64) {
        while let Some(now) = self.simulation().map(SimEngine::now)
            && now < to
        {
            if let Some(kind) = self.simulation().and_then(SimEngine::provider_change) {
                self.switch_simulated_provider(kind);
            }
            if let Some(poll) = self.simulation().and_then(SimEngine::polling_change) {
                self.settings.poll_interval = poll;
                self.telemetry.set_acquisition(self.settings.acquisition(), now);
                if let Some(e) = self.simulation_mut() {
                    e.set_poll_interval(poll);
                }
                self.push_log(format!("SIMULATED polling interval changed to {poll:.0} s"));
            }
            // Connection events are recorded when they are processed: once a second, as with the real engines
            let step = if self.simulation().is_some_and(|e| e.scenario.about_connection()) { 1.0 } else { MAX_STEP_S };
            let next = (now + step).min(to);
            if let Some(e) = self.simulation_mut() {
                e.advance(next);
            }
            self.pump(next);
        }
    }

    /// The same bookkeeping as a real transport switch, without any engine to tear down.
    pub(super) fn switch_simulated_provider(&mut self, kind: TransportKind) {
        let Some(now) = self.simulation().map(SimEngine::now) else { return };
        self.telemetry.connection.request(kind, now);
        let Some(e) = self.simulation_mut() else { return };
        let rx = e.switch_provider(kind);
        self.attach_sim_receiver(rx);
        self.settings.transport = kind.as_str().into();
        self.display.reset_quiet_on_transport_switch();
        let poll = self.settings.effective_poll_interval();
        self.telemetry.set_acquisition(self.settings.acquisition(), now);
        if let Some(e) = self.simulation_mut() {
            e.set_poll_interval(poll);
        }
        let mono = self.started_at.elapsed().as_secs_f64();
        self.on_conn_state(ConnState::Disconnected, "transport switched", mono, now);
        self.push_log(format!("Switched transport to {}", kind.display_name()));
    }

    /// Put a simulated Cloud charger into/out of `P_OFFLINE` (status 3) so Dashboard and Flyout
    /// exercise the full real `UiHealth::Unavailable` presentation path without synthetic UI overrides.
    pub fn set_simulated_cloud_offline(&mut self, offline: bool) {
        let now = self.now();
        let mono = self.started_at.elapsed().as_secs_f64();
        let Some(sim) = self.simulation_mut() else {
            return;
        };
        if offline {
            sim.cloud_offline_since = Some(now);
            self.on_conn_state(
                ConnState::Reconnecting,
                "charger offline in the UGREEN cloud (status 3); checking again in 60 s",
                mono,
                now,
            );
        } else {
            sim.cloud_offline_since = None;
            self.on_conn_state(ConnState::Connected, "connected via UGREEN Cloud", mono, now);
        }
    }
}
