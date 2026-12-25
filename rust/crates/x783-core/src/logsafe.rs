//! Keep secrets and identifiers out of log lines, error messages, and diagnostics.
//!
//! Exact port of `desktop/x783_dashboard/cloud/logsafe.py` including M1.2 bounded secret eviction:
//! - Caps total remembered values at [`MAX_KNOWN`] (256) with LRU/insertion-order eviction.
//! - Caps high-churn rotating secret labels (`token`, `iot-token`, `refresh-token`, `signed-url`,
//!   `oauth-code`, `gateway-key`) at [`MAX_PER_ROTATING_LABEL`] (4) values per label.
//! - Scrubs exact remembered values (longest first) and regex patterns (URL queries, Bearer tokens,
//!   JWTs, emails, MAC addresses, >=24-char hex runs, >=40-char base64 runs).

use std::sync::{LazyLock, Mutex};

use regex::Regex;

pub const MAX_KNOWN: usize = 256;
pub const MAX_PER_ROTATING_LABEL: usize = 4;

const ROTATING_LABELS: &[&str] = &[
    "token",
    "iot-token",
    "refresh-token",
    "signed-url",
    "oauth-code",
    "gateway-key",
];

static PATTERNS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    vec![
        (
            Regex::new(r#"(https?://[^\s/?#"']+)([^\s?#"']*)\?[^\s"']*"#).unwrap(),
            "${1}${2}?<redacted>",
        ),
        (
            Regex::new(r"(?i)bearer\s+[A-Za-z0-9._~+/=-]+").unwrap(),
            "Bearer <token>",
        ),
        (
            Regex::new(r"eyJ[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]*").unwrap(),
            "<jwt>",
        ),
        (
            Regex::new(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}").unwrap(),
            "<email>",
        ),
        (
            Regex::new(r"(?i)\b(?:[0-9a-f]{2}[:-]){5}[0-9a-f]{2}\b").unwrap(),
            "<mac>",
        ),
        (Regex::new(r"\b[0-9A-Fa-f]{24,}\b").unwrap(), "<hex>"),
        (
            Regex::new(r"[A-Za-z0-9+/]{40,}={0,2}").unwrap(),
            "<base64>",
        ),
    ]
});

/// Thread-safe bounded secret redactor.
#[derive(Debug, Default)]
pub struct LogRedactor {
    /// Ordered oldest -> newest `(value, label)` pairs so eviction matches Python dict order.
    known: Mutex<Vec<(String, String)>>,
}

impl LogRedactor {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn remember(&self, value: &str, label: &str) {
        let trimmed = value.trim();
        if trimmed.len() < 4 {
            return;
        }
        let mut guard = self.known.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|(v, _)| v != trimmed);
        guard.push((trimmed.to_string(), label.to_string()));

        if ROTATING_LABELS.contains(&label) {
            let count = guard.iter().filter(|(_, l)| l == label).count();
            if count > MAX_PER_ROTATING_LABEL {
                let mut to_drop = count - MAX_PER_ROTATING_LABEL;
                guard.retain(|(_, l)| {
                    if l == label && to_drop > 0 {
                        to_drop -= 1;
                        false
                    } else {
                        true
                    }
                });
            }
        }
        while guard.len() > MAX_KNOWN {
            guard.remove(0);
        }
    }

    pub fn forget(&self, value: &str) {
        let trimmed = value.trim();
        let mut guard = self.known.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|(v, _)| v != trimmed);
    }

    pub fn forget_label(&self, label: &str) {
        let mut guard = self.known.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|(_, l)| l != label);
    }

    pub fn forget_all(&self) {
        let mut guard = self.known.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }

    pub fn known_len(&self) -> usize {
        self.known.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn scrub(&self, text: &str) -> String {
        let mut known = {
            let guard = self.known.lock().unwrap_or_else(|e| e.into_inner());
            guard.clone()
        };
        // Longest value first so shorter substrings do not break longer tokens
        known.sort_by_key(|a| std::cmp::Reverse(a.0.len()));
        let mut out = text.to_string();
        for (value, label) in known {
            if out.contains(&value) {
                let clean_label = label.trim_matches(|c| c == '<' || c == '>');
                out = out.replace(&value, &format!("<{clean_label}>"));
            }
        }
        for (re, repl) in PATTERNS.iter() {
            out = re.replace_all(&out, *repl).into_owned();
        }
        out
    }
}

static PUBLIC_PATTERNS: LazyLock<Vec<(Regex, &'static str)>> = LazyLock::new(|| {
    vec![
        // Paths contain user names and spaces, so everything to the end of the line goes.
        (Regex::new(r#"(?i)\b[a-z]:[\\/][^\r\n"]*"#).unwrap(), "<path>"),
        (Regex::new(r#"\\\\[^\s"]+[^\r\n"]*"#).unwrap(), "<path>"),
        (
            Regex::new(r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b").unwrap(),
            "<id>",
        ),
        (Regex::new(r"\bS-1-\d+(?:-\d+){2,}\b").unwrap(), "<sid>"),
        (
            Regex::new(r"(?i)\b[0-9a-f]{1,4}(?::[0-9a-f]{1,4}){4,7}\b|(?:\b[0-9a-f]{1,4}(?::[0-9a-f]{1,4})*)?::[0-9a-f]{1,4}(?::[0-9a-f]{1,4})*").unwrap(),
            "<ip>",
        ),
        (Regex::new(r"\b\d{1,3}(?:\.\d{1,3}){3}\b").unwrap(), "<ip>"),
        // A MAC address without separators, then serial-like and token-like runs.
        (Regex::new(r"(?i)\b[0-9a-f]{12}\b").unwrap(), "<id>"),
        (Regex::new(r"\b[A-Za-z0-9_]{18,}\b").unwrap(), "<id>"),
    ]
});

/// Redaction for text meant to be shared publicly: everything [`scrub`] removes, plus file paths,
/// IP addresses, bare hardware addresses, long identifiers and the given private words (user,
/// computer and charger names).
pub fn scrub_public(text: &str, private_words: &[String]) -> String {
    let mut out = scrub(text);
    for (re, repl) in PUBLIC_PATTERNS.iter() {
        out = re.replace_all(&out, *repl).into_owned();
    }
    let mut words: Vec<&str> = private_words.iter().map(|w| w.trim()).filter(|w| w.len() >= 2).collect();
    words.sort_by_key(|w| std::cmp::Reverse(w.len()));
    for word in words {
        if let Ok(re) = Regex::new(&format!(r"(?i)\b{}\b", regex::escape(word))) {
            out = re.replace_all(&out, "<private>").into_owned();
        }
    }
    out
}

/// Process-wide redactor matching module-level `logsafe`.
pub static GLOBAL_REDACTOR: LazyLock<LogRedactor> = LazyLock::new(LogRedactor::new);

pub fn remember(value: &str, label: &str) {
    GLOBAL_REDACTOR.remember(value, label);
}

pub fn forget(value: &str) {
    GLOBAL_REDACTOR.forget(value);
}

pub fn forget_label(label: &str) {
    GLOBAL_REDACTOR.forget_label(label);
}

pub fn forget_all() {
    GLOBAL_REDACTOR.forget_all();
}

pub fn scrub(text: &str) -> String {
    GLOBAL_REDACTOR.scrub(text)
}
