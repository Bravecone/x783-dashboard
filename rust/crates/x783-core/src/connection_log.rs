//! What happened to the connection during the last hour, for graphs and explanations.
//!
//! This records lifecycle events only. Which transport made a reading is known from the reading
//! itself (`History`), so an event never changes the meaning of a reading. A change of transport and a
//! gap in the readings are independent facts: either can occur without the other.
//!
//! A change of transport has three separate moments: requested, connected, and the first valid reading.
//! Only the last one completes it. Events live in memory and carry no address, account or free text.

use std::collections::VecDeque;

use crate::history::MAX_WINDOW_S;
use crate::transport::{ConnState, TransportKind};

/// Far more than an hour of ordinary use produces; the oldest events go first.
const MAX_EVENTS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TransportChange {
    /// The transport that supplied the last readings, or the selected one if there were none.
    pub from: TransportKind,
    pub to: TransportKind,
    pub requested: f64,
    /// The link was established. Withdrawn if it is lost again before the first reading.
    pub connected: Option<f64>,
    /// First valid reading over the new transport. The change counts as made from here on.
    pub completed: Option<f64>,
    /// Given up before that, because the user went back.
    pub abandoned: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LossCause {
    /// Not requested by this application; the reason is not known here.
    Unexpected,
    /// Disconnected on request, or paused for a simulation.
    Requested,
    /// The computer had been asleep.
    Resume,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ConnectionLoss {
    pub transport: TransportKind,
    pub at: f64,
    pub cause: LossCause,
    /// Connected again over the same transport.
    pub restored: Option<f64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PollingChange {
    pub transport: TransportKind,
    pub at: f64,
    pub from_s: f64,
    pub to_s: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ConnectionEvent {
    Change(TransportChange),
    Loss(ConnectionLoss),
    Polling(PollingChange),
}

impl ConnectionEvent {
    /// When it took effect: a completed change with its first reading, everything else when it began.
    pub fn at(&self) -> f64 {
        match self {
            Self::Change(c) => c.completed.unwrap_or(c.requested),
            Self::Loss(l) => l.at,
            Self::Polling(p) => p.at,
        }
    }

    /// The last moment this event says something about; `None` while it goes on.
    fn ended(&self) -> Option<f64> {
        match self {
            Self::Change(c) => c.completed.or(c.abandoned),
            Self::Loss(l) => l.restored,
            Self::Polling(p) => Some(p.at),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ConnectionLog {
    events: VecDeque<ConnectionEvent>,
    /// Periods without readings by design (night display): start and, once over, end.
    suspensions: VecDeque<(f64, Option<f64>)>,
    /// The transport that supplied the latest reading, or the one selected at the start.
    current: TransportKind,
    link_up: bool,
    expected_loss: Option<LossCause>,
    /// Kept beyond the hour of the graphs: how the present transport came to be the one in use.
    last_change: Option<TransportChange>,
}

impl ConnectionLog {
    pub fn new(selected: TransportKind) -> Self {
        Self {
            events: VecDeque::new(),
            suspensions: VecDeque::new(),
            current: selected,
            link_up: false,
            expected_loss: None,
            last_change: None,
        }
    }

    /// The latest completed change, however long ago.
    pub fn last_change(&self) -> Option<&TransportChange> {
        self.last_change.as_ref()
    }

    /// The loss the connection has not come back from. A requested change is not one: see `pending`.
    pub fn ongoing_loss(&self) -> Option<&ConnectionLoss> {
        if self.link_up || self.pending().is_some() {
            return None;
        }
        self.events.iter().rev().find_map(|e| match e {
            ConnectionEvent::Loss(l) => Some(l),
            _ => None,
        }).filter(|l| l.restored.is_none() && l.transport == self.current)
    }

    pub fn events(&self) -> impl DoubleEndedIterator<Item = &ConnectionEvent> {
        self.events.iter()
    }

    /// The change that was requested and has not delivered a reading yet.
    pub fn pending(&self) -> Option<&TransportChange> {
        self.events.iter().rev().find_map(|e| match e {
            ConnectionEvent::Change(c) => Some(c),
            _ => None,
        }).filter(|c| c.completed.is_none() && c.abandoned.is_none())
    }

    fn pending_mut(&mut self) -> Option<&mut TransportChange> {
        self.events.iter_mut().rev().find_map(|e| match e {
            ConnectionEvent::Change(c) => Some(c),
            _ => None,
        }).filter(|c| c.completed.is_none() && c.abandoned.is_none())
    }

    fn push(&mut self, event: ConnectionEvent) {
        if self.events.len() == MAX_EVENTS {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }

    /// The user selected another transport. Nothing has been switched yet.
    pub fn request(&mut self, to: TransportKind, now: f64) {
        self.link_up = false;
        self.expected_loss = None;
        if let Some(open) = self.pending_mut() {
            if open.to == to {
                return;
            }
            open.abandoned = Some(now);
        }
        if to != self.current {
            self.push(ConnectionEvent::Change(TransportChange {
                from: self.current,
                to,
                requested: now,
                connected: None,
                completed: None,
                abandoned: None,
            }));
        }
    }

    /// The next loss is known to have this cause.
    pub fn expect_loss(&mut self, cause: LossCause) {
        self.expected_loss = Some(cause);
    }

    /// Engines may report a state repeatedly, for example on each new attempt.
    pub fn on_state(&mut self, state: ConnState, now: f64) {
        let up = state == ConnState::Connected;
        if let Some(open) = self.pending_mut() {
            open.connected = if up { open.connected.or(Some(now)) } else { None };
        } else if up && !self.link_up {
            if let Some(ConnectionEvent::Loss(l)) =
                self.events.iter_mut().rev().find(|e| matches!(e, ConnectionEvent::Loss(_)))
                && l.transport == self.current
            {
                l.restored = l.restored.or(Some(now));
            }
        } else if !up && self.link_up {
            let cause = self.expected_loss.take().unwrap_or(LossCause::Unexpected);
            self.push(ConnectionEvent::Loss(ConnectionLoss {
                transport: self.current,
                at: now,
                cause,
                restored: None,
            }));
        }
        self.link_up = up;
    }

    /// A valid reading arrived over `transport`.
    pub fn on_reading(&mut self, transport: TransportKind, ts: f64) {
        self.expected_loss = None;
        if let Some(open) = self.pending_mut()
            && open.to == transport
        {
            // The first reading proves the link, even if the engine reports it a moment later
            open.connected = open.connected.map(|c| c.min(ts)).or(Some(ts));
            open.completed = Some(ts);
            self.last_change = Some(*open);
        }
        self.current = transport;
        self.prune(ts);
    }

    pub fn on_polling(&mut self, transport: TransportKind, from_s: f64, to_s: f64, now: f64) {
        self.push(ConnectionEvent::Polling(PollingChange { transport, at: now, from_s, to_s }));
    }

    /// Readings are suspended on purpose from now on. Repeating it changes nothing.
    pub fn suspend(&mut self, now: f64) {
        if self.suspensions.back().is_none_or(|s| s.1.is_some()) {
            self.suspensions.push_back((now, None));
        }
    }

    pub fn resume(&mut self, now: f64) {
        if let Some(last) = self.suspensions.back_mut() {
            last.1 = last.1.or(Some(now));
        }
        self.prune(now);
    }

    pub fn suspensions(&self) -> impl Iterator<Item = (f64, Option<f64>)> + '_ {
        self.suspensions.iter().copied()
    }

    /// Suspended periods with an open one lasting until `end`.
    pub fn paused(&self, end: f64) -> impl Iterator<Item = (f64, f64)> + '_ {
        self.suspensions.iter().map(move |&(a, b)| (a, b.unwrap_or(end)))
    }

    fn prune(&mut self, now: f64) {
        let cutoff = now - MAX_WINDOW_S;
        while self.suspensions.front().is_some_and(|s| s.1.is_some_and(|end| end < cutoff)) {
            self.suspensions.pop_front();
        }
        // A loss that never ended was overtaken by a change of transport, so by the event after it
        while let Some(e) = self.events.front()
            && e.ended().or_else(|| self.events.get(1).map(ConnectionEvent::at)).is_some_and(|end| end < cutoff)
        {
            self.events.pop_front();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ConnState::{Connected, Connecting, Disconnected, Discovering, Reconnecting};
    use TransportKind::{Bluetooth, Cloud};

    fn on_cloud() -> ConnectionLog {
        let mut log = ConnectionLog::new(Cloud);
        log.on_state(Connecting, 0.0);
        log.on_state(Connected, 1.0);
        log.on_reading(Cloud, 2.0);
        assert_eq!(log.events().count(), 0, "the first connection is not a change");
        log
    }

    fn changes(log: &ConnectionLog) -> Vec<TransportChange> {
        log.events().filter_map(|e| if let ConnectionEvent::Change(c) = e { Some(*c) } else { None }).collect()
    }

    fn losses(log: &ConnectionLog) -> Vec<ConnectionLoss> {
        log.events().filter_map(|e| if let ConnectionEvent::Loss(l) = e { Some(*l) } else { None }).collect()
    }

    #[test]
    fn a_change_is_complete_only_with_its_first_reading() {
        let mut log = on_cloud();
        log.request(Bluetooth, 10.0);
        log.on_state(Disconnected, 11.0); // the old engine has stopped
        log.on_state(Discovering, 11.0);
        log.on_state(Connecting, 12.0);
        let c = *log.pending().unwrap();
        assert_eq!((c.from, c.to, c.requested, c.connected, c.completed), (Cloud, Bluetooth, 10.0, None, None));
        log.on_state(Connected, 13.0);
        assert_eq!((log.pending().unwrap().connected, log.pending().unwrap().completed), (Some(13.0), None));
        log.on_reading(Bluetooth, 14.0);
        log.on_state(Connected, 14.1); // Bluetooth reports it again with the first reading
        assert!(log.pending().is_none());
        let c = changes(&log)[0];
        assert_eq!((c.connected, c.completed, c.abandoned), (Some(13.0), Some(14.0), None));
        assert_eq!(losses(&log), [], "leaving the old transport is not a loss");
    }

    #[test]
    fn a_link_lost_before_its_first_reading_does_not_complete_the_change() {
        let mut log = on_cloud();
        log.request(Bluetooth, 10.0);
        log.on_state(Connected, 13.0);
        log.on_state(Reconnecting, 15.0);
        assert_eq!(log.pending().unwrap().connected, None);
        assert_eq!(losses(&log), []);
        log.on_state(Connected, 20.0);
        log.on_reading(Bluetooth, 21.0);
        assert_eq!((changes(&log)[0].connected, changes(&log)[0].completed), (Some(20.0), Some(21.0)));
    }

    #[test]
    fn a_failed_change_stays_failed_after_the_return() {
        let mut log = on_cloud();
        log.request(Bluetooth, 10.0);
        log.on_state(Discovering, 11.0);
        log.on_state(Reconnecting, 30.0);
        log.request(Cloud, 40.0);
        log.on_state(Disconnected, 40.0);
        log.on_state(Connected, 42.0);
        log.on_reading(Cloud, 43.0);
        let all = changes(&log);
        assert_eq!(all.len(), 1, "back on the Cloud is not a second change: {all:?}");
        assert_eq!((all[0].completed, all[0].abandoned), (None, Some(40.0)));
        // The next successful change starts from the transport that supplied the readings
        log.request(Bluetooth, 50.0);
        log.on_reading(Bluetooth, 55.0);
        assert_eq!(changes(&log)[1].from, Cloud);
        assert_eq!(changes(&log)[1].completed, Some(55.0));
    }

    #[test]
    fn what_goes_on_is_known_however_long_ago_it_began() {
        let mut log = on_cloud();
        assert!(log.last_change().is_none() && log.ongoing_loss().is_none());
        log.request(Bluetooth, 10.0);
        log.on_state(Disconnected, 11.0);
        assert!(log.last_change().is_none() && log.ongoing_loss().is_none(), "asked for, not made, and not a loss");
        log.on_state(Connected, 13.0);
        log.on_reading(Bluetooth, 14.0);
        let late = 14.0 + 3.0 * MAX_WINDOW_S;
        log.on_reading(Bluetooth, late);
        assert_eq!(log.events().count(), 0, "it has left every graph");
        assert_eq!(log.last_change().map(|c| (c.from, c.to, c.completed)), Some((Cloud, Bluetooth, Some(14.0))));

        log.on_state(Reconnecting, late + 5.0);
        assert_eq!(log.ongoing_loss().map(|l| (l.transport, l.at)), Some((Bluetooth, late + 5.0)));
        log.on_state(Connecting, late + 2.0 * MAX_WINDOW_S);
        assert!(log.ongoing_loss().is_some(), "still not back");
        log.on_state(Connected, late + 2.0 * MAX_WINDOW_S + 1.0);
        assert!(log.ongoing_loss().is_none());
        assert_eq!(log.last_change().and_then(|c| c.completed), Some(14.0), "the same transport came back: no change");
    }

    #[test]
    fn a_loss_is_recorded_once_with_its_cause() {
        let mut log = on_cloud();
        log.on_state(Reconnecting, 10.0);
        log.on_state(Reconnecting, 20.0);
        log.on_state(Connecting, 25.0);
        assert_eq!(losses(&log), [ConnectionLoss { transport: Cloud, at: 10.0, cause: LossCause::Unexpected, restored: None }]);
        log.on_state(Connected, 30.0);
        log.on_state(Connected, 31.0);
        assert_eq!(losses(&log)[0].restored, Some(30.0));
        log.expect_loss(LossCause::Requested);
        log.on_state(Disconnected, 40.0);
        assert_eq!(losses(&log)[1].cause, LossCause::Requested);
        // Another transport brings readings, but not this connection back
        log.request(Bluetooth, 50.0);
        log.on_state(Connected, 51.0);
        log.on_reading(Bluetooth, 52.0);
        assert_eq!(losses(&log)[1].restored, None);
        // An announced cause does not outlive the next reading
        log.expect_loss(LossCause::Resume);
        log.on_reading(Bluetooth, 54.0);
        log.on_state(Reconnecting, 60.0);
        assert_eq!(losses(&log)[2].cause, LossCause::Unexpected);
    }

    #[test]
    fn suspensions_and_events_age_out() {
        let mut log = on_cloud();
        log.suspend(100.0);
        log.suspend(110.0);
        assert_eq!(log.paused(120.0).collect::<Vec<_>>(), [(100.0, 120.0)]);
        log.resume(200.0);
        log.resume(210.0);
        assert_eq!(log.suspensions().collect::<Vec<_>>(), [(100.0, Some(200.0))]);
        log.on_polling(Cloud, 10.0, 30.0, 300.0);
        log.on_state(Reconnecting, 400.0); // not over yet
        log.on_reading(Cloud, 3850.0);
        assert_eq!((log.suspensions().count(), log.events().count()), (0, 2));
        log.on_reading(Cloud, 3950.0);
        assert_eq!(log.events().count(), 1, "an open loss is kept");
        for i in 0..1000 {
            log.on_polling(Cloud, 10.0, 30.0, 4000.0 + f64::from(i));
        }
        assert_eq!(log.events().count(), MAX_EVENTS);
    }
}
