fn main() {
    // The telemetry simulator is development tooling: always in debug builds (so the test suite
    // covers it), in release builds only with `--features simulator`, which build_dev.ps1 passes.
    println!("cargo::rustc-check-cfg=cfg(simulator)");
    println!("cargo::rerun-if-env-changed=PROFILE");
    let feature = std::env::var_os("CARGO_FEATURE_SIMULATOR").is_some();
    let debug = std::env::var("PROFILE").is_ok_and(|p| p == "debug");
    if feature || debug {
        println!("cargo::rustc-cfg=simulator");
    }
    slint_build::compile("ui/app.slint").expect("failed to compile ui/app.slint");
}
