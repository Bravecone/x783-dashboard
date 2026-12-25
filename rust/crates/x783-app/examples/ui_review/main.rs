//! UI review capture: renders the real Slint windows offscreen into PNG files for design review.
//!
//! Development tooling, started by `rust/tools/Capture-UIReview.ps1`. It is an example target, so it
//! is never part of the application. It verifies nothing about behaviour or hardware: that stays in
//! `--self-test`, `tests/` and `launch_acceptance_test.ps1`.
//!
//! Isolation: every capture gets a new controller in its own temporary folder, takes its data from the
//! telemetry simulator and draws into memory. There is no visible window, control pipe, instance lock,
//! connect call or production path, so a running Dashboard is not affected.

#[cfg(simulator)]
mod catalog;
#[cfg(simulator)]
mod harness;

#[cfg(not(simulator))]
fn main() {
    eprintln!("ui_review needs the telemetry simulator: build with --features simulator");
    std::process::exit(2);
}

#[cfg(simulator)]
fn main() {
    match run() {
        Ok(0) => {}
        Ok(_) => std::process::exit(1),
        Err(e) => {
            eprintln!("ui_review: {e}");
            std::process::exit(2);
        }
    }
}

/// Returns the number of failed captures.
#[cfg(simulator)]
fn run() -> Result<usize, String> {
    use std::path::PathBuf;

    let args: Vec<String> = std::env::args().skip(1).collect();
    let value = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let list = |name: &str| -> Vec<String> {
        value(name)
            .map(|v| v.split(',').map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()).collect())
            .unwrap_or_default()
    };

    let scale: f32 = value("--scale").map_or(Ok(1.0), |v| v.parse()).map_err(|_| "--scale is not a number")?;
    if !(1.0..=2.5).contains(&scale) {
        return Err("--scale must be between 1.0 and 2.5, the range the application renders at".into());
    }
    let max = match value("--max-size") {
        Some(v) => catalog::parse_size(&v)?,
        None => (1920.0, 1000.0),
    };
    let profile = value("--profile").unwrap_or_else(|| "quick".into());
    let mut shots = match profile.as_str() {
        "quick" => catalog::all(scale, max).into_iter().filter(|s| s.quick).collect(),
        "full" => catalog::all(scale, max),
        "custom" => catalog::custom(&catalog::Selection {
            workspaces: list("--workspaces"),
            scenarios: list("--scenarios"),
            sizes: list("--sizes"),
            themes: list("--themes"),
            styles: list("--styles"),
            scale,
            max,
        })?,
        other => return Err(format!("unknown profile {other}")),
    };
    if let Some(only) = value("--only") {
        let only = only.to_ascii_lowercase();
        shots.retain(|s| s.id.contains(&only));
    }
    if shots.is_empty() {
        return Err("nothing matches this selection".into());
    }
    let mut ids: Vec<&str> = shots.iter().map(|s| s.id.as_str()).collect();
    ids.sort_unstable();
    if let Some(w) = ids.windows(2).find(|w| w[0] == w[1]) {
        return Err(format!("duplicate capture id {}", w[0]));
    }
    if args.iter().any(|a| a == "--list") {
        shots.iter().for_each(|s| println!("{}", s.id));
        return Ok(0);
    }
    let limit: usize = value("--limit").and_then(|v| v.parse().ok()).unwrap_or(250);
    if shots.len() > limit {
        return Err(format!("{} captures selected, more than the limit of {limit}", shots.len()));
    }

    let out = PathBuf::from(value("--out").ok_or("--out <directory> is required")?);
    harness::capture_all(&shots, &out)
}
