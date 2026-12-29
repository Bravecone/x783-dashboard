//! Optional CSV telemetry export with legacy column-prefix compatibility (`R3..R7 -> C4..DC`).
//!
//! Exact behavioural port of `desktop/x783_dashboard/csvlog.py`:
//! - Column order never changes: `timestamp, total_W, mode, 8 x [V, A, W, flag], raw_frame`.
//! - Legacy headers (`R3/R4/R5/R7`) remain append-compatible and normalize on read.
//! - Unknown CSV layouts are never mixed; a new `_2.csv`, `_3.csv` file is chosen.
//! - One file per day and charger profile tag (`x783_telemetry_[<tag>_]YYYYMMDD.csv`).

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use jiff::tz::TimeZone;
use x783_protocol::{PortSnapshot, port_identities};

pub const FIELDS: [&str; 4] = ["V", "A", "W", "flag"];

pub fn legacy_alias(prefix: &str) -> &str {
    match prefix {
        "R3" => "C4",
        "R4" => "C5",
        "R5" => "C6",
        "R7" => "DC",
        other => other,
    }
}

/// Canonical CSV header column names.
pub fn header(prefixes: Option<&[&str]>) -> Vec<String> {
    let owned_defaults: Vec<String>;
    let prefs: Vec<&str> = match prefixes {
        Some(p) => p.to_vec(),
        None => {
            owned_defaults = port_identities().into_iter().map(|i| i.short).collect();
            owned_defaults.iter().map(String::as_str).collect()
        }
    };
    let mut cols = vec!["timestamp".into(), "total_W".into(), "mode".into()];
    for p in prefs {
        for f in FIELDS {
            cols.push(format!("{p}_{f}"));
        }
    }
    cols.push("raw_frame".into());
    cols
}

/// Normalize legacy `R3_V` -> `C4_V` column names.
pub fn normalize_column(name: &str) -> String {
    if let Some((prefix, field)) = name.split_once('_')
        && FIELDS.contains(&field)
    {
        return format!("{}_{field}", legacy_alias(prefix));
    }
    name.to_string()
}

/// True if `existing` matches the current header layout (allowing legacy aliases).
pub fn is_compatible(existing: &[String]) -> bool {
    let normalized: Vec<String> = existing.iter().map(|c| normalize_column(c)).collect();
    normalized == header(None)
}

fn split_csv_line(line: &str) -> Vec<String> {
    // Simple RFC 4180 parser sufficient for numeric/ASCII telemetry CSVs (including quoted fields).
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = line.trim_end_matches(['\r', '\n']).chars().peekable();
    let mut in_quotes = false;
    while let Some(c) = chars.next() {
        if in_quotes {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == ',' {
            out.push(std::mem::take(&mut cur));
        } else if c == '"' && cur.is_empty() {
            in_quotes = true;
        } else {
            cur.push(c);
        }
    }
    out.push(cur);
    out
}

fn format_csv_field(field: &str) -> String {
    if field.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}

fn format_csv_row(fields: &[String]) -> String {
    let joined = fields
        .iter()
        .map(|f| format_csv_field(f))
        .collect::<Vec<_>>()
        .join(",");
    format!("{joined}\r\n")
}

/// Read all rows of a telemetry CSV (current or legacy header) with normalized column keys.
pub fn read_rows(path: &Path) -> io::Result<Vec<BTreeMap<String, String>>> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut first = String::new();
    if reader.read_line(&mut first)? == 0 {
        return Ok(Vec::new());
    }
    let cols: Vec<String> = split_csv_line(&first)
        .into_iter()
        .map(|c| normalize_column(&c))
        .collect();
    let mut rows = Vec::new();
    let mut line = String::new();
    while reader.read_line(&mut line)? > 0 {
        if !line.trim().is_empty() {
            let vals = split_csv_line(&line);
            let mut map = BTreeMap::new();
            for (k, v) in cols.iter().zip(vals) {
                map.insert(k.clone(), v);
            }
            rows.push(map);
        }
        line.clear();
    }
    Ok(rows)
}

fn ends_in_a_row(path: &Path) -> Option<bool> {
    let mut f = File::open(path).ok()?;
    f.seek(SeekFrom::End(-1)).ok()?;
    let mut last = [0u8];
    f.read_exact(&mut last).ok()?;
    Some(last[0] == b'\n')
}

/// Daily rotating telemetry CSV writer, isolated per charger profile tag.
#[derive(Debug)]
pub struct CsvTelemetryLogger {
    pub directory: PathBuf,
    pub tag: String,
    pub path: Option<PathBuf>,
    pub mode_label: String,
    day: Option<String>,
    file: Option<File>,
}

impl CsvTelemetryLogger {
    pub fn new(directory: impl Into<PathBuf>, tag: &str) -> Self {
        let clean_tag: String = tag
            .chars()
            .filter(|c| c.is_alphanumeric())
            .take(16)
            .collect();
        Self {
            directory: directory.into(),
            tag: clean_tag,
            path: None,
            mode_label: String::new(),
            day: None,
            file: None,
        }
    }

    pub fn choose_path(&self, day: &str) -> PathBuf {
        let prefix = if self.tag.is_empty() {
            format!("x783_telemetry_{day}")
        } else {
            format!("x783_telemetry_{}_{day}", self.tag)
        };
        let mut n = 1usize;
        let mut candidate = self.directory.join(format!("{prefix}.csv"));
        while candidate.exists() {
            let size = fs::metadata(&candidate).map(|m| m.len()).unwrap_or(0);
            if size == 0 {
                return candidate;
            }
            let first = File::open(&candidate)
                .ok()
                .and_then(|f| {
                    let mut r = BufReader::new(f);
                    let mut s = String::new();
                    r.read_line(&mut s).ok().map(|_| split_csv_line(&s))
                })
                .unwrap_or_default();
            if is_compatible(&first) {
                return candidate;
            }
            n += 1;
            candidate = self.directory.join(format!("{prefix}_{n}.csv"));
        }
        candidate
    }

    fn open_day(&mut self, day: &str) -> io::Result<()> {
        self.close();
        fs::create_dir_all(&self.directory)?;
        let path = self.choose_path(day);
        let is_new = !path.exists() || fs::metadata(&path).map(|m| m.len()).unwrap_or(0) == 0;
        // A disk that became full can leave half a row, which the next one must not continue
        let torn = !is_new && ends_in_a_row(&path) == Some(false);
        let mut file = OpenOptions::new().create(true).append(true).open(&path)?;
        if torn {
            file.write_all(b"\r\n")?;
        }
        if is_new {
            file.write_all(format_csv_row(&header(None)).as_bytes())?;
            file.flush()?;
        }
        self.path = Some(path);
        self.file = Some(file);
        self.day = Some(day.to_string());
        Ok(())
    }

    /// Open the file of the day, to find out whether recording is possible at all.
    pub fn probe(&mut self, now: f64) -> io::Result<()> {
        let day = TimeZone::system().to_datetime(Timestamp::from_second(now as i64).unwrap_or(Timestamp::UNIX_EPOCH));
        self.open_day(&format!("{:04}{:02}{:02}", day.year(), day.month(), day.day()))
    }

    /// Append one reading. After an error the file is opened anew with the next one.
    pub fn write(&mut self, snap: &PortSnapshot) -> io::Result<()> {
        let res = self.append(snap);
        if res.is_err() {
            self.close();
        }
        res
    }

    fn append(&mut self, snap: &PortSnapshot) -> io::Result<()> {
        let secs = snap.timestamp.floor() as i64;
        let millis = ((snap.timestamp - (secs as f64)) * 1000.0).round().clamp(0.0, 999.0) as i32;
        let ts = Timestamp::from_second(secs).unwrap_or(Timestamp::UNIX_EPOCH);
        let local = TimeZone::system().to_datetime(ts);
        let day = format!("{:04}{:02}{:02}", local.year(), local.month(), local.day());
        if self.day.as_deref() != Some(day.as_str()) {
            self.open_day(&day)?;
        }
        let stamp_iso = format!(
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}",
            local.year(),
            local.month(),
            local.day(),
            local.hour(),
            local.minute(),
            local.second(),
            millis
        );
        let mut row = Vec::with_capacity(3 + snap.ports.len() * 4 + 1);
        row.push(stamp_iso);
        row.push(format!("{:.1}", snap.total_watts));
        row.push(self.mode_label.clone());
        for p in &snap.ports {
            row.push(format!("{:.1}", p.volts));
            row.push(format!("{:.1}", p.amps));
            row.push(format!("{:.1}", p.watts));
            row.push(p.flag.to_string());
        }
        row.push(snap.raw_frame.clone());
        if let Some(ref mut f) = self.file {
            f.write_all(format_csv_row(&row).as_bytes())?;
            f.flush()?;
        }
        Ok(())
    }

    pub fn close(&mut self) {
        self.file = None;
        self.day = None;
    }
}
