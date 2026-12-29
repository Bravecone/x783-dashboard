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
    program_details();
    slint_build::compile("ui/app.slint").expect("failed to compile ui/app.slint");
}

/// Icon, version and publisher as Windows shows them. Build-Distribution.ps1 checks that a program for others has them.
fn program_details() {
    println!("cargo::rerun-if-changed=assets/x783.ico");
    println!("cargo::rerun-if-changed=src/buildinfo.rs");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let source = std::fs::read_to_string("src/buildinfo.rs").expect("src/buildinfo.rs");
    let version = source.split_once("APP_VERSION: &str = \"").and_then(|(_, s)| s.split_once('"')).expect("APP_VERSION").0;
    // 2.0.0-r5.6.6 becomes 2.0.0.566
    let mut parts = [0u64; 4];
    let (main, step) = version.split_once("-r").unwrap_or((version, "0"));
    for (part, text) in parts.iter_mut().zip(main.split('.')) {
        *part = text.parse().unwrap_or(0);
    }
    parts[3] = step.replace('.', "").parse().unwrap_or(0);
    let number = parts.iter().fold(0, |all, p| all << 16 | p);

    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/x783.ico")
        .set_version_info(winresource::VersionInfo::FILEVERSION, number)
        .set_version_info(winresource::VersionInfo::PRODUCTVERSION, number)
        .set("FileVersion", version)
        .set("ProductVersion", version)
        .set("ProductName", "X783 Dashboard")
        .set("FileDescription", "X783 Dashboard (unofficial)")
        .set("CompanyName", "X783 Dashboard Project")
        .set("LegalCopyright", "Copyright (c) 2026 Bravecone. MIT License.")
        .set("OriginalFilename", "x783-app.exe");
    if let Err(e) = res.compile() {
        println!("cargo::warning=no icon and version data in the program: {e}");
    }
}
