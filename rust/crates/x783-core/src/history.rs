//! Bounded in-memory telemetry history for graphs and sparklines (zero `numpy`, zero heap churn).

use std::collections::VecDeque;

use serde::{Deserialize, Serialize};

use crate::transport::TransportKind;

pub const MAX_WINDOW_S: f64 = 60.0 * 60.0;

/// Longest interval between two readings that still counts as measured: three polls, at least 10 s.
pub fn gap_limit_s(poll_s: f64) -> f64 {
    (3.0 * poll_s).max(10.0)
}

/// How a reading was acquired. It belongs to the reading: later changes of the transport or the
/// polling interval must not alter what the reading means.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Acquisition {
    pub transport: TransportKind,
    pub poll_s: f64,
}

impl Acquisition {
    /// A reading holds until the next one, but for no longer than this.
    pub fn gap_limit_s(&self) -> f64 {
        gap_limit_s(self.poll_s)
    }
}

/// Start of the suspension that limits a reading made at `ts`: the next one, or the one it lies in.
/// Infinite if there is none.
pub fn paused_from(ts: f64, suspensions: impl IntoIterator<Item = (f64, f64)>) -> f64 {
    suspensions
        .into_iter()
        .filter(|&(_, end)| end > ts)
        .fold(f64::INFINITY, |least, (start, _)| least.min(start.max(ts)))
}

/// Whether the time from a reading to the next one was measured. Sessions, energy, coverage and graphs
/// all use this one rule. The reading has to arrive within the limit of the way the earlier one was
/// acquired, with no suspension in between. A change of transport or a short loss of the link alone
/// does not make a gap; missing readings do.
pub fn measured(from: f64, acquired: Acquisition, to: f64, paused_from: f64) -> bool {
    to > from && to - from <= acquired.gap_limit_s() && to <= paused_from
}

/// A stretch of readings acquired the same way, up to the next epoch.
#[derive(Debug, Clone, Copy)]
struct Epoch {
    /// Number of the first reading, counted from the start of the history.
    first: u64,
    acquisition: Acquisition,
}

/// Insert a `NaN` midpoint between samples more than `max_dt` apart so charts show gaps honestly.
pub fn with_gaps(t: &[f64], y: &[f64], max_dt: f64) -> (Vec<f64>, Vec<f64>) {
    let n = t.len().min(y.len());
    if n < 2 {
        return (t[..n].to_vec(), y[..n].to_vec());
    }
    let mut out_t = Vec::with_capacity(n);
    let mut out_y = Vec::with_capacity(n);
    for i in 0..n {
        if i > 0 && t[i] - t[i - 1] > max_dt {
            out_t.push((t[i - 1] + t[i]) / 2.0);
            out_y.push(f64::NAN);
        }
        out_t.push(t[i]);
        out_y.push(y[i]);
    }
    (out_t, out_y)
}

/// Trailing mean of readings in `(t_i - window_s, t_i]`, restarting cleanly after any gap `> max_dt`
/// or `NaN` marker (never bridges missing data).
pub fn rolling_mean(t: &[f64], y: &[f64], window_s: f64, max_dt: f64) -> Vec<f64> {
    let n = t.len().min(y.len());
    let mut out = vec![f64::NAN; n];
    if n == 0 {
        return out;
    }

    let mut seg_start = 0usize;
    while seg_start < n {
        if !y[seg_start].is_finite() {
            seg_start += 1;
            continue;
        }
        let mut seg_end = seg_start + 1;
        while seg_end < n && y[seg_end].is_finite() && (t[seg_end] - t[seg_end - 1]) <= max_dt {
            seg_end += 1;
        }
        let len = seg_end - seg_start;
        let mut csum = Vec::with_capacity(len + 1);
        csum.push(0.0f64);
        let mut acc = 0.0f64;
        for &val in &y[seg_start..seg_end] {
            acc += val;
            csum.push(acc);
        }
        let ts = &t[seg_start..seg_end];
        for i in 0..len {
            let threshold = ts[i] - window_s;
            // searchsorted(ts, threshold, side="right") -> first index where ts[lo] > threshold
            let lo = ts.partition_point(|&x| x <= threshold);
            let count = (i + 1 - lo) as f64;
            out[seg_start + i] = (csum[i + 1] - csum[lo]) / count;
        }
        seg_start = seg_end;
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct WindowStats {
    pub peak: f64,
    pub avg: f64,
}

#[derive(Debug, Clone)]
pub struct HistoryWindow {
    pub timestamps: Vec<f64>,
    pub total: Vec<f64>,
    pub ports: Vec<Vec<f64>>,
    pub acquired: Vec<Acquisition>,
}

/// Electrical readings captured at the same instant as a power sample.
/// Keep raw frames, addresses and device identifiers out of chart history.
#[derive(Debug, Clone, Copy)]
pub struct ElectricalReading {
    pub volts: f32,
    pub amps: f32,
    pub protocol: Option<u8>,
}

/// Bounded ring buffer keeping at most `MAX_WINDOW_S` seconds and `max_points` samples.
#[derive(Debug, Clone)]
pub struct History {
    pub n_ports: usize,
    max_points: usize,
    t: VecDeque<f64>,
    total: VecDeque<f64>,
    ports: VecDeque<Vec<f64>>,
    electrical: VecDeque<Vec<ElectricalReading>>,
    /// Applies to readings that are still to come.
    acquisition: Acquisition,
    /// Every epoch holds at least one reading, so this stays as short as the number of changes.
    epochs: VecDeque<Epoch>,
    /// Readings that have aged out: the number of the oldest one kept.
    dropped: u64,
}

impl Default for History {
    fn default() -> Self {
        // The fastest supported Bluetooth poll interval is 0.5 s. Include both endpoints.
        Self::new(x783_protocol::N_PORTS, (MAX_WINDOW_S / 0.5) as usize + 1)
    }
}

impl History {
    pub fn new(n_ports: usize, max_points: usize) -> Self {
        Self {
            n_ports,
            max_points: max_points.max(1),
            t: VecDeque::new(),
            total: VecDeque::new(),
            ports: VecDeque::new(),
            electrical: VecDeque::new(),
            acquisition: Acquisition { transport: TransportKind::Bluetooth, poll_s: 2.0 },
            epochs: VecDeque::new(),
            dropped: 0,
        }
    }

    /// Set how the next readings are acquired. Readings already kept are not affected.
    pub fn set_acquisition(&mut self, acquisition: Acquisition) {
        self.acquisition = acquisition;
    }

    /// The acquisition of each reading from index `start` on.
    fn acquired_from(&self, start: usize) -> impl Iterator<Item = Acquisition> + '_ {
        let start = self.dropped + start as u64;
        let end = self.dropped + self.t.len() as u64;
        self.epochs.iter().enumerate().flat_map(move |(i, e)| {
            let next = self.epochs.get(i + 1).map_or(end, |n| n.first);
            std::iter::repeat_n(e.acquisition, next.saturating_sub(e.first.max(start)) as usize)
        })
    }

    fn drop_oldest(&mut self) {
        self.t.pop_front();
        self.total.pop_front();
        self.ports.pop_front();
        self.electrical.pop_front();
        self.dropped += 1;
        if self.epochs.get(1).is_some_and(|next| next.first <= self.dropped) {
            self.epochs.pop_front();
        }
    }

    pub fn len(&self) -> usize {
        self.t.len()
    }

    /// Time and acquisition of the latest reading.
    pub fn latest(&self) -> Option<(f64, Acquisition)> {
        Some((*self.t.back()?, self.epochs.back()?.acquisition))
    }

    pub fn is_empty(&self) -> bool {
        self.t.is_empty()
    }

    /// Add one sample; ignores out-of-order timestamps (`timestamp < last`).
    pub fn add(&mut self, timestamp: f64, total_watts: f64, port_watts: &[f64]) {
        self.add_with_readings(timestamp, total_watts, port_watts, Vec::new());
    }

    pub fn electrical_at(&self, timestamp: f64) -> Option<&[ElectricalReading]> {
        let i = self.t.binary_search_by(|t| t.total_cmp(&timestamp)).ok()?;
        Some(&self.electrical[i])
    }

    pub fn add_with_readings(
        &mut self,
        timestamp: f64,
        total_watts: f64,
        port_watts: &[f64],
        readings: Vec<ElectricalReading>,
    ) {
        if let Some(&last) = self.t.back()
            && timestamp < last
        {
            return;
        }
        if self.t.len() == self.max_points {
            self.drop_oldest();
        }
        if self.epochs.back().is_none_or(|e| e.acquisition != self.acquisition) {
            let first = self.dropped + self.t.len() as u64;
            self.epochs.push_back(Epoch { first, acquisition: self.acquisition });
        }
        self.t.push_back(timestamp);
        self.total.push_back(total_watts);
        let mut row = Vec::with_capacity(self.n_ports);
        for i in 0..self.n_ports {
            row.push(port_watts.get(i).copied().unwrap_or(0.0));
        }
        self.ports.push_back(row);
        self.electrical.push_back(readings);

        let cutoff = timestamp - MAX_WINDOW_S;
        while let Some(&front) = self.t.front() {
            if front < cutoff {
                self.drop_oldest();
            } else {
                break;
            }
        }
    }

    /// Borrow charger totals without cloning a full hour of per-port samples.
    pub fn totals_since(&self, cutoff: f64) -> impl Iterator<Item = (f64, f64, Acquisition)> + '_ {
        let start = self.t.partition_point(|&ts| ts < cutoff);
        self.t
            .range(start..)
            .zip(self.total.range(start..))
            .zip(self.acquired_from(start))
            .map(|((&ts, &watts), acquired)| (ts, watts, acquired))
    }

    /// Previous point for clipping the chart at its left edge, never a new sample.
    pub fn before(&self, cutoff: f64, port: Option<usize>) -> Option<(f64, f32, Acquisition)> {
        let i = self.t.partition_point(|&ts| ts < cutoff).checked_sub(1)?;
        let watts = match port {
            Some(p) => *self.ports[i].get(p)?,
            None => self.total[i],
        };
        Some((self.t[i], watts as f32, self.acquired_from(i).next()?))
    }

    /// Return samples with `timestamp >= now - seconds`.
    pub fn window(&self, seconds: f64, now: f64) -> HistoryWindow {
        if self.t.is_empty() {
            return HistoryWindow {
                timestamps: Vec::new(),
                total: Vec::new(),
                ports: Vec::new(),
                acquired: Vec::new(),
            };
        }
        let cutoff = now - seconds;
        // searchsorted(t, cutoff, side="left") -> first index where t[idx] >= cutoff
        let start = self.t.partition_point(|&ts| ts < cutoff);
        HistoryWindow {
            timestamps: self.t.iter().skip(start).copied().collect(),
            total: self.total.iter().skip(start).copied().collect(),
            ports: self.ports.iter().skip(start).cloned().collect(),
            acquired: self.acquired_from(start).collect(),
        }
    }

    pub fn recent_port(&self, index: usize, n: usize) -> Vec<f64> {
        let skip = self.ports.len().saturating_sub(n);
        self.ports
            .iter()
            .skip(skip)
            .map(|p| p.get(index).copied().unwrap_or(0.0))
            .collect()
    }

    pub fn clear(&mut self) {
        self.t.clear();
        self.total.clear();
        self.ports.clear();
        self.electrical.clear();
        self.epochs.clear();
        self.dropped = 0;
    }

    /// Mean over the readings, not over time: a mix of polling intervals favours the shorter one.
    /// Kept as in the Python app; the Dashboard shows averages over measured time instead.
    pub fn stats(&self, seconds: f64, now: f64) -> WindowStats {
        let w = self.window(seconds, now);
        if w.total.is_empty() {
            return WindowStats { peak: 0.0, avg: 0.0 };
        }
        let peak = w
            .total
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        let avg = w.total.iter().sum::<f64>() / (w.total.len() as f64);
        WindowStats { peak, avg }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_hour_at_fastest_poll_rate() {
        let mut h = History::default();
        for i in 0..=7201 {
            h.add(i as f64 * 0.5, 1., &[1.]);
        }
        assert_eq!(h.len(), 7201);
        assert_eq!(h.t.front(), Some(&0.5));
    }

    #[test]
    fn keeps_electrical_data_aligned_across_hour_and_count_limits() {
        let mut h = History::new(1, 3);
        for t in [0., 1800., 3600., 3601., 3602.] {
            h.add_with_readings(t, 1., &[1.], vec![ElectricalReading {
                volts: t as f32, amps: 0.1, protocol: Some(5),
            }]);
            if t == 3600. {
                assert_eq!(h.window(3600., t).timestamps, [0., 1800., 3600.]);
            }
        }
        assert!(h.electrical_at(1800.).is_none());
        assert_eq!(h.electrical_at(3601.).unwrap()[0].volts, 3601.);
        h.clear();
        h.add(4000., 0., &[0.]);
        assert!(h.electrical_at(4000.).unwrap().is_empty());
    }

    const CLOUD: Acquisition = Acquisition { transport: TransportKind::Cloud, poll_s: 10. };
    const BLE: Acquisition = Acquisition { transport: TransportKind::Bluetooth, poll_s: 2. };

    #[test]
    fn readings_keep_the_acquisition_they_were_made_with() {
        let mut h = History::new(1, 100);
        h.set_acquisition(CLOUD);
        h.add(0., 1., &[1.]);
        h.add(13., 1., &[1.]);
        let before = h.window(3600., 13.).acquired;
        h.set_acquisition(BLE);
        assert_eq!(h.window(3600., 13.).acquired, before, "a change alone alters nothing");
        // A transport that delivered no reading leaves no trace
        h.set_acquisition(CLOUD);
        h.add(26., 1., &[1.]);
        assert_eq!(h.epochs.len(), 1);
        h.set_acquisition(BLE);
        h.add(26., 1., &[1.]); // the same instant, but another transport
        h.add(28., 1., &[1.]);
        assert_eq!(h.window(3600., 28.).acquired, [CLOUD, CLOUD, CLOUD, BLE, BLE]);
        assert_eq!(h.window(2., 28.).acquired, [CLOUD, BLE, BLE]);
        assert_eq!(h.totals_since(27.).map(|r| r.2).collect::<Vec<_>>(), [BLE]);
        assert_eq!(h.before(26., None).unwrap().2, CLOUD);
        assert_eq!(h.before(28., None).unwrap().2, BLE);
        h.clear();
        h.add(30., 1., &[1.]);
        assert_eq!(h.window(3600., 30.).acquired, [BLE]);
    }

    #[test]
    fn one_rule_decides_what_was_measured() {
        let none = f64::INFINITY;
        assert!(measured(0., CLOUD, 30., none) && !measured(0., CLOUD, 30.1, none));
        assert!(measured(0., BLE, 10., none) && !measured(0., BLE, 13., none));
        assert!(!measured(5., CLOUD, 5., none));
        // Suspended before, during, around and after the reading
        assert_eq!(paused_from(20., [(1., 10.)]), none);
        assert_eq!(paused_from(20., [(1., 10.), (25., 27.), (40., 50.)]), 25.);
        assert_eq!(paused_from(20., [(15., 22.)]), 20.);
        assert!(!measured(20., CLOUD, 29., 25.), "a short suspension is not measured either");
        assert!(measured(20., CLOUD, 25., 25.));
        assert!(!measured(20., CLOUD, 21., 20.));
    }

    #[test]
    fn epochs_age_out_with_their_readings() {
        let mut h = History::new(1, 50);
        let kind = |i: u32| if (i / 7).is_multiple_of(2) { CLOUD } else { BLE };
        for i in 0..1000 {
            h.set_acquisition(kind(i));
            h.add(f64::from(i), 1., &[1.]);
            assert!(h.epochs.len() <= 50 / 7 + 2, "bounded by the readings kept");
            let expected: Vec<_> = (i.saturating_sub(49)..=i).map(kind).collect();
            assert_eq!(h.window(3600., f64::from(i)).acquired, expected);
        }
        // By age rather than by number
        h.add(9000., 1., &[1.]);
        assert_eq!((h.len(), h.epochs.len()), (1, 1));
    }
}
