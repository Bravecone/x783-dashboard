# Building from source

This guide is for developers and contributors who want to compile, package or test X783 Dashboard from source on 64-bit Windows 10 or 11.

> **Looking to run the app without compiling?** Ordinary users are intended to use the portable Windows ZIP from GitHub Releases once published — no installer, compiler or administrator rights required. See [Getting started](../README.md#getting-started).

## Requirements

| Requirement | Details |
|---|---|
| **Rust** | [rustup](https://rustup.rs). The toolchain version is pinned in `rust-toolchain.toml` and downloaded automatically on the first `cargo` command. |
| **C++ build tools** | *Desktop development with C++* workload from Visual Studio 2022 Build Tools (or Visual Studio), including the Windows SDK (`rc.exe`) for icon and version resources. |
| **PowerShell** | PowerShell 7 (`pwsh`) for the distribution, packaging and UI-review scripts. |
| **Disk space** | About 25 GB when running all build and test targets below. `cargo clean` frees it afterwards. |
| **Internet** | Needed on the first build to fetch crate dependencies. |

No physical charger, UGREEN account, Bluetooth adapter or UGREEN file is required to build or run the automated tests. Always run `cargo` inside the `rust` directory so `rustup` picks up `rust-toolchain.toml`.

## Production application vs. development simulator

X783 Dashboard distinguishes strictly between the **production application** meant for end users and the **development build** with the telemetry simulator:

| | Production build (default) | Development build (`--features simulator`) |
|---|---|---|
| **Audience** | End users monitoring a physical X783 | Developers testing UI, layouts or edge cases without hardware |
| **Simulator engine & UI controls** | Compiled out completely | Enabled (`--demo` flag and *System* page controls) |
| **Developer CLI flags** (`--demo`, `--sim-speed`, `--bench-live`, `--production-settings`, `--quit-after`) | Refused with exit code 1 | Enabled |
| **Settings & data** | User profile when run outside the repository; isolated `dev` profile while inside it | Isolated `dev` profile; simulator never writes real CSV files or wallpaper caches |
| **C runtime** | Statically linked by `Build-Distribution.ps1` (runs on clean Windows without Visual C++ Redistributable) | Standard Cargo build |

Normal users should never be given a simulator-enabled build.

## Compile

```powershell
cd rust
cargo build --release --locked                        # production build (no simulator)
cargo build --release --locked --features simulator   # development build with simulator
```

The compiled executable is `rust\target\release\x783-app.exe`.

## Run from a build folder

```powershell
.\target\release\x783-app.exe --view dashboard                  # connect to a real charger
.\target\release\x783-app.exe --demo dynamic --view dashboard   # simulator only (--features simulator)
```

An executable launched from inside this repository automatically runs as a **development copy**: it uses isolated settings, logs and CSV folders and cannot register *Start with Windows*. See [Configuration](CONFIGURATION.md#folders).

To run your own production build as a normal portable application, copy `x783-app.exe` to a folder outside the repository (for example `%LOCALAPPDATA%\Programs\X783 Dashboard`) and launch it there.

## Developer command-line options

The flags below exist **only** in developer builds compiled with `--features simulator`. Production builds refuse them with exit code 1:

| Option | Purpose |
|---|---|
| `--demo <scenario>` | Start with synthetic telemetry (`idle`, `single`, `multi`, `near-capacity`, `dynamic`, `trickle`, `plug-unplug`, `irregular`, `connection-loss`, `overnight` and others) |
| `--sim-speed 1..240` | Accelerate simulated time |
| `--bench-live` | Measure idle/UI resource usage on synthetic load |
| `--production-settings`, `--quit-after` | Isolated developer testing and scripted exit helpers |

## Distribution build and portable ZIP

A plain `cargo build` embeds local build paths (including your Windows user name) inside the executable. To produce a clean, portable Windows build without local paths or external Visual C++ runtime requirements, run from the repository root:

```powershell
pwsh -File .\rust\tools\Build-Distribution.ps1
```

This writes `rust\target\distribution\x86_64-pc-windows-msvc\release\x783-app.exe` and verifies that the simulator, developer options, local user paths and external VC++ runtime dependencies are absent.

To assemble the portable Windows ZIP (with `README.txt`, `LICENSES.txt`, `LICENSE.txt` and a `.sha256` checksum file) in `rust\target\package\`:

```powershell
pwsh -File .\rust\tools\Build-Package.ps1
```

The script stops if `LICENSE.txt` or the licence text of a component is missing. If you distribute a build, keep both licence files with it; Slint has attribution conditions of its own, see [Third-party notices](../THIRD_PARTY_NOTICES.md).

## Verification and tests

```powershell
cd rust
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace                                             # debug, with simulator
cargo test --locked --workspace --release --features x783-app/simulator     # release, with simulator
cargo test --locked --workspace --release                                   # release, production configuration
$out = "$env:TEMP\x783-selftest"
Start-Process .\target\release\x783-app.exe "--self-test `"$out`"" -Wait -PassThru | Select-Object ExitCode   # 0 = pass
```

* Run release test commands one at a time rather than concurrently (`-j 4` lowers peak memory usage).
* **No automated test contacts a charger or UGREEN Cloud**, and none requires hardware or an account. Tests pass in any time zone.
* Keep any custom `--target-dir` inside `rust\` so tests recognise the build as a development copy.
* One test exercises official UGREEN app packages if present locally; they are not included in this repository and the test passes without them.

## Offscreen UI review captures

To render every workspace, state and theme with simulated data without opening a window:

```powershell
pwsh -File .\rust\tools\Capture-UIReview.ps1 -Profile Quick -Open
```
