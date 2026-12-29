//! What became of things the user asked for, in words, at the place where they were asked for.

use super::*;

/// The engines need at most three queries and one command. Far beyond that nobody will answer any more.
const MODE_ANSWER_S: f64 = 120.0;
/// A good result is shown for a while; a failure stays until the next change or until it is dismissed.
const MODE_CONFIRMED_S: f64 = 60.0;

/// A change of the charging mode, from the click to its result.
#[derive(Debug, Clone, PartialEq)]
pub struct ModeChange {
    pub target: i32,
    pub stage: ChangeStage,
    pub text: String,
    /// When it was asked for, then when its result came.
    pub at: f64,
}

impl ModeChange {
    fn name(&self) -> &'static str {
        MODE_LABELS[self.target.clamp(0, 3) as usize]
    }

    /// 0 good, 1 open or not sent, 2 failed. For the colour, which is never the colour of a success after a failure.
    pub fn tone(&self) -> i32 {
        match self.stage {
            ChangeStage::Sending | ChangeStage::Confirmed => 0,
            ChangeStage::TimedOut | ChangeStage::Unverified | ChangeStage::NotSent => 1,
            ChangeStage::Refused | ChangeStage::Failed => 2,
        }
    }
}

/// First letter as at the beginning of a sentence.
pub(super) fn sentence(text: &str) -> String {
    let mut c = text.chars();
    c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
}

impl AppController {
    /// The result to show, if there is one.
    pub fn mode_result(&self) -> Option<&ModeChange> {
        self.mode_change.as_ref().filter(|c| c.stage != ChangeStage::Sending && !c.text.is_empty())
    }

    pub fn dismiss_mode_result(&mut self) {
        if !self.mode_busy {
            self.mode_change = None;
        }
    }

    pub fn mode_change_started(&mut self, target: i32) {
        self.mode_busy = true;
        self.mode_status_text = format!("Applying {}…", MODE_LABELS[target.clamp(0, 3) as usize]);
        self.mode_change =
            Some(ModeChange { target, stage: ChangeStage::Sending, text: String::new(), at: self.now() });
    }

    /// By the names of the four buttons: the charger's own label is the same for both priority modes.
    fn reported_mode(&self) -> Option<String> {
        let st = self.telemetry.last_state.as_ref()?;
        Some(match st.mode_code {
            0x00 | 0x01 | 0x03 => MODE_LABELS[self.active_mode.clamp(0, 3) as usize].into(),
            _ => st.mode_label.clone(),
        })
    }

    pub(super) fn mode_change_result(&mut self, status: &str, detail: &str, now: f64) {
        let stage = ChangeStage::of_result(status, detail);
        if stage == ChangeStage::Sending {
            return;
        }
        self.mode_busy = false;
        if let Some(st) = self.telemetry.last_state.clone() {
            self.mirror_mode(&st);
        }
        let Some(mut change) = self.mode_change.take() else { return };
        if stage == ChangeStage::Confirmed {
            return;
        }
        let name = change.name();
        let active = self.reported_mode();
        change.text = match stage {
            ChangeStage::Refused => {
                let still = active.map_or(String::new(), |a| format!(" {a} is still active."));
                format!("Refused by the charger: {name}.{still}")
            }
            ChangeStage::NotSent => {
                let why = detail.strip_prefix("not sent: ").unwrap_or(detail);
                let lost = why.contains("connect") || why.contains("Cloud");
                let next = if lost { "Try again when it is connected." } else { "Try again." };
                format!("Not sent: {name}. {}. {next}", sentence(why))
            }
            ChangeStage::TimedOut | ChangeStage::Unverified => {
                format!("Not confirmed: {name}. It may have been applied; the next reading shows it.")
            }
            _ => not_applied(name, active),
        };
        change.stage = stage;
        change.at = now;
        self.mode_change = Some(change);
    }

    /// A reading made after an open result tells what became of the change.
    pub(super) fn settle_mode_change(&mut self, st: &x783_protocol::StateSnapshot, now: f64) {
        let active = self.active_mode;
        let reported = self.reported_mode();
        let Some(change) = self.mode_change.as_mut() else { return };
        if !change.stage.is_open() || st.timestamp <= change.at {
            return;
        }
        change.at = now;
        (change.stage, change.text) = if active == change.target {
            (ChangeStage::Confirmed, format!("The charger now reports {}.", change.name()))
        } else {
            (ChangeStage::Failed, not_applied(change.name(), reported))
        };
    }

    /// Every change ends, also when no engine ever answers.
    pub(super) fn tick_mode_change(&mut self, now: f64) {
        let Some((stage, at)) = self.mode_change.as_ref().map(|c| (c.stage, c.at)) else { return };
        if stage == ChangeStage::Sending && now - at > MODE_ANSWER_S {
            self.push_log("WRITE mode [unknown] no result from the connection; it is not sent again");
            self.mode_change_result("unknown", "no result from the connection", now);
        } else if stage == ChangeStage::Confirmed && now - at > MODE_CONFIRMED_S {
            self.mode_change = None;
        }
    }

    /// The engine is about to be dropped: read the results it has already sent, then end what is still open.
    pub(super) fn finish_open_changes(&mut self) {
        let now = self.now();
        let mut results = Vec::new();
        let mut clocks = Vec::new();
        while let Some(Ok(ev)) = self.cloud_rx.as_mut().map(mpsc::UnboundedReceiver::try_recv) {
            match ev {
                CloudEvent::WriteOutcome { kind, stage, detail } => results.push((kind, stage.as_str(), detail)),
                CloudEvent::ClockInit(rec) => clocks.push(rec),
                _ => {}
            }
        }
        while let Some(Ok(ev)) = self.ble_rx.as_mut().map(mpsc::UnboundedReceiver::try_recv) {
            match ev {
                BleEvent::WriteOutcome { kind, stage, detail } => results.push((kind, stage.as_str(), detail)),
                BleEvent::ClockInit(rec) => clocks.push(rec),
                _ => {}
            }
        }
        for (kind, stage, detail) in results {
            self.apply_write_outcome(&kind, stage, &detail, now);
        }
        for rec in clocks {
            self.push_log(format!("CLOCK SET 06 [{}] {}", rec.status, rec.detail));
            let (_, effects) = self.display.on_clock_init(rec, &mut self.settings);
            self.apply_display_effects(effects);
        }
        if self.mode_busy {
            self.push_log("WRITE mode [unknown] the connection was changed before a result came");
            self.mode_change_result("unknown", "the connection was changed", now);
        }
    }
}

fn not_applied(name: &str, active: Option<String>) -> String {
    match active {
        Some(a) => format!("Not applied: {name}. The charger still reports {a}."),
        None => format!("Not applied: {name}."),
    }
}

// ------------------------------------------------------------------ The quiet line for failures in the background

/// What a notice is about; the first of them is shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum NoticeKind {
    SettingsReset,
    NotSaved,
    CsvStopped,
    Connection,
    Folder,
    LastRun,
    CsvAgain,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Notice {
    pub kind: NoticeKind,
    pub text: String,
    /// Buttons for what the user can do, at most two.
    pub actions: &'static [&'static str],
    /// 0 good news, 1 a failure.
    pub tone: i32,
    until: Option<f64>,
    dismissed: bool,
}

/// What a button of a notice asks the window for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoticeRequest {
    Done,
    OpenFolder(PathBuf),
    /// The page with the chargers of the account.
    OpenDevices,
}

/// Recording to CSV, as far as it goes wrong.
#[derive(Debug, Default)]
pub(super) struct CsvHealth {
    failed: u32,
    since: Option<f64>,
    /// Shown at the switch.
    pub note: String,
}

/// Three readings in a row: a single hiccup is no notice.
const CSV_FAILS: u32 = 3;
const SAVE_AGAIN: Duration = Duration::from_secs(1);
const SAVE_LATER: Duration = Duration::from_secs(60);

/// Files that hold settings and could not be written.
#[derive(Debug, Default)]
pub(super) struct Unsaved {
    settings: Option<String>,
    appearance: Option<String>,
    tried: u32,
    next: Option<Instant>,
}

impl AppController {
    /// The notice to show, if there is one.
    pub fn notice(&self) -> Option<&Notice> {
        self.notices.iter().filter(|n| !n.dismissed).min_by_key(|n| n.kind)
    }

    /// For the tray, which is all there is while no window is open.
    pub fn failure_in_short(&self) -> Option<&'static str> {
        let has = |k| self.notices.iter().any(|n| n.kind == k);
        if has(NoticeKind::NotSaved) || self.settings_untouched {
            Some("Settings are not being saved")
        } else if has(NoticeKind::CsvStopped) {
            Some("CSV recording has stopped")
        } else {
            None
        }
    }

    /// A notice that was dismissed stays away until its failure is over and comes anew.
    pub fn raise_notice(&mut self, kind: NoticeKind, text: String, for_s: Option<f64>) {
        let (actions, tone): (&'static [&'static str], i32) = match kind {
            NoticeKind::SettingsReset if self.settings_untouched => (&["Open folder"], 1),
            NoticeKind::SettingsReset => (&["Connect a charger you already use", "Open folder"], 1),
            NoticeKind::NotSaved => (&["Try again"], 1),
            NoticeKind::CsvStopped | NoticeKind::LastRun => (&["Open folder"], 1),
            NoticeKind::Connection | NoticeKind::Folder => (&[], 1),
            NoticeKind::CsvAgain => (&[], 0),
        };
        let until = for_s.map(|s| self.now() + s);
        if let Some(n) = self.notices.iter_mut().find(|n| n.kind == kind) {
            (n.text, n.until) = (text, until);
        } else {
            self.notices.push(Notice { kind, text, actions, tone, until, dismissed: false });
        }
    }

    pub(super) fn clear_notice(&mut self, kind: NoticeKind) {
        self.notices.retain(|n| n.kind != kind);
    }

    pub fn dismiss_notice(&mut self) {
        let Some(kind) = self.notice().map(|n| n.kind) else { return };
        if matches!(kind, NoticeKind::NotSaved | NoticeKind::CsvStopped) {
            // Still going on: only hidden
            if let Some(n) = self.notices.iter_mut().find(|n| n.kind == kind) {
                n.dismissed = true;
            }
        } else {
            self.clear_notice(kind);
        }
    }

    pub fn act_on_notice(&mut self, button: usize) -> NoticeRequest {
        let Some((kind, action)) = self.notice().and_then(|n| Some((n.kind, *n.actions.get(button)?))) else {
            return NoticeRequest::Done;
        };
        match (kind, action) {
            (NoticeKind::NotSaved, _) => {
                self.save_again();
                NoticeRequest::Done
            }
            (NoticeKind::CsvStopped, _) => NoticeRequest::OpenFolder(PathBuf::from(&self.settings.csv_dir)),
            (NoticeKind::LastRun, _) => {
                self.clear_notice(kind);
                NoticeRequest::OpenFolder(self.paths.log_dir())
            }
            (_, "Open folder") => NoticeRequest::OpenFolder(self.paths.settings_dir.clone()),
            _ => NoticeRequest::OpenDevices,
        }
    }

    pub fn folder_did_not_open(&mut self) {
        let text = "The folder could not be opened. It may have been removed, or its drive is not connected.";
        self.raise_notice(NoticeKind::Folder, text.into(), Some(60.0));
    }

    pub fn licences_did_not_open(&mut self) {
        let text = "The licences could not be opened. They are in the file LICENSES.txt beside the program.";
        self.raise_notice(NoticeKind::Folder, text.into(), Some(60.0));
    }

    pub(super) fn tick_notices(&mut self, now: f64) {
        self.notices.retain(|n| n.until.is_none_or(|u| now < u));
        if self.unsaved.next.is_some_and(|t| Instant::now() >= t) {
            self.save_again();
        }
        if self.sessions_checked.elapsed() >= SAVE_LATER {
            self.sessions_checked = Instant::now();
            self.accounts.retry_saving();
            if let Some(cloud) = self.transport.as_cloud() {
                cloud.retry_saving_session();
            }
        }
    }

    pub(super) fn sync_notice(&self, set: impl FnOnce(SharedString, SharedString, SharedString, i32)) {
        let action = |n: &Notice, i: usize| n.actions.get(i).map_or(SharedString::new(), |a| (*a).into());
        match self.notice() {
            Some(n) => set(n.text.as_str().into(), action(n, 0), action(n, 1), n.tone),
            None => set(SharedString::new(), SharedString::new(), SharedString::new(), 0),
        }
    }

    /// The entry as it was brought up to date at the start.
    pub fn autostart_checked(&mut self, res: &crate::autostart::AutostartSyncResult) {
        if res.failed {
            self.push_log(format!("AUTOSTART: {}", res.message));
            self.autostart_note = "Windows did not allow the change.".into();
        }
    }

    /// The switch shows what Windows really has.
    pub(super) fn autostart_result(&mut self, wanted: bool, res: &crate::autostart::AutostartSyncResult) {
        self.settings.autostart_enabled = if res.failed { !wanted } else { wanted };
        self.autostart_note = if res.failed {
            "Windows did not allow the change.".into()
        } else if !wanted && matches!(res.owner, AutostartOwner::OtherCopy { target_exists: true, .. }) {
            "Another copy of the app starts with Windows. Switch it on here to use this copy instead.".into()
        } else {
            String::new()
        };
    }

    // -------------------------------------------------------------------------------------------------- saving

    pub(super) fn settings_saved(&mut self, res: std::io::Result<()>) {
        self.unsaved.settings = res.err().map(|e| x783_core::plain::io_reason(&e));
        self.after_saving();
    }

    pub(super) fn appearance_saved(&mut self, res: std::io::Result<()>) {
        self.unsaved.appearance = res.err().map(|e| x783_core::plain::io_reason(&e));
        self.after_saving();
    }

    fn after_saving(&mut self) {
        let Some(why) = self.unsaved.settings.clone().or_else(|| self.unsaved.appearance.clone()) else {
            if self.unsaved.tried > 0 {
                self.push_log("SETTINGS saved again");
            }
            self.unsaved = Unsaved::default();
            self.clear_notice(NoticeKind::NotSaved);
            return;
        };
        // The first failure may be a file that was held for a moment
        if self.unsaved.next.is_none() {
            self.unsaved.next = Some(Instant::now() + SAVE_AGAIN);
            self.push_log(format!("SETTINGS could not be saved: {why}"));
        }
        if self.unsaved.tried > 0 {
            let text = format!("Settings could not be saved: {why}. Changes are lost when the app is closed.");
            self.raise_notice(NoticeKind::NotSaved, text, None);
        }
    }

    /// The button, and by itself after a second and then every minute.
    pub fn save_again(&mut self) {
        self.unsaved.tried += 1;
        self.unsaved.next = Some(Instant::now() + SAVE_LATER);
        let (settings, appearance) = (self.unsaved.settings.is_some(), self.unsaved.appearance.is_some());
        if settings {
            self.save_settings();
        }
        if appearance {
            self.save_appearance();
        }
    }

    /// Say at the start what became of the settings. Nobody may believe that the charger has to be set up anew.
    pub(super) fn tell_about_settings(&mut self, state: config::LoadState) {
        self.settings_untouched = state == config::LoadState::Untouched;
        let earlier = self.settings.active().is_none()
            && !self.settings.charger_selection_removed
            && config::unreadable_copy_exists(&self.paths.settings_dir);
        if self.settings_untouched {
            let text = "The settings could not be read, for example because another program is using the file. \
                        Nothing is saved now, so that they are not lost. Start the app again.";
            self.push_log("SETTINGS could not be read; they are left as they are");
            self.raise_notice(NoticeKind::SettingsReset, text.into(), None);
        } else if state == config::LoadState::Reset || earlier {
            let text = "The settings could not be read and were set back. A copy was kept in the settings folder. \
                        A charger that was set up before is still registered: do not reset it.";
            self.push_log("SETTINGS were damaged and set back; a copy was kept");
            self.raise_notice(NoticeKind::SettingsReset, text.into(), None);
        }
    }

    /// The app looks new, but it is not: setup must not open by itself.
    pub fn settings_were_lost(&self) -> bool {
        self.notices.iter().any(|n| n.kind == NoticeKind::SettingsReset)
    }

    /// Below the account: signed in, but not for the next start.
    pub(super) fn unsaved_sign_in(&self) -> Option<&'static str> {
        let cloud = self.transport.as_cloud().is_some_and(CloudEngine::session_unsaved);
        (cloud || self.accounts.unsaved()).then_some(
            "You are signed in, but this could not be saved. You will have to sign in again after a restart.",
        )
    }

    // ------------------------------------------------------------------------------------------- CSV recording

    /// Why nothing is recorded although the switch is on, or nothing.
    pub fn csv_note(&self) -> &str {
        &self.csv_health.note
    }

    /// The switch was turned on: try the file at once, not with the first reading.
    pub(super) fn check_csv_now(&mut self) {
        let now = self.now();
        self.csv_health = CsvHealth::default();
        self.clear_notice(NoticeKind::CsvStopped);
        self.clear_notice(NoticeKind::CsvAgain);
        if let Some(e) = self.telemetry.probe_csv(now) {
            self.csv_health.note = format!("On, but not recording: {}.", x783_core::plain::io_reason(&e));
        }
    }

    pub(super) fn note_csv(&mut self, res: Option<std::io::Error>, at: f64) {
        if self.telemetry.csv.is_none() {
            return;
        }
        let clock = |c: &Self, t: f64| c.display.night.format_time(t, at);
        if let Some(e) = res {
            let why = x783_core::plain::io_reason(&e);
            self.csv_health.failed += 1;
            let since = *self.csv_health.since.get_or_insert(at);
            self.csv_health.note = format!("On, but not recording: {why}.");
            if self.csv_health.failed == CSV_FAILS {
                self.push_log(format!("CSV recording could not write: {why}"));
            }
            if self.csv_health.failed >= CSV_FAILS {
                self.clear_notice(NoticeKind::CsvAgain);
                let text = format!("CSV recording stopped at {}: {why}. It goes on by itself when that is over.", clock(self, since));
                self.raise_notice(NoticeKind::CsvStopped, text, None);
            }
            return;
        }
        let was = std::mem::take(&mut self.csv_health);
        if was.failed >= CSV_FAILS && let Some(since) = was.since {
            self.clear_notice(NoticeKind::CsvStopped);
            let text = format!("Recording to CSV again. Readings from {} to {} are missing.", clock(self, since), clock(self, at));
            self.push_log("CSV recording again");
            self.raise_notice(NoticeKind::CsvAgain, text, Some(600.0));
        }
    }
}
