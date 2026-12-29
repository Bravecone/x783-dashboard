# Build and install

There are no ready-made builds. Everything below runs in PowerShell on 64-bit Windows 10 or 11.

## Requirements
| | |
|---|---|
| Rust | [rustup](https://rustup.rs). The version is fixed in `rust-toolchain.toml` and downloaded by the first `cargo` command |
| C++ compiler | *Desktop development with C++* of the Visual Studio 2022 Build Tools, or Visual Studio |
| Disk | About 25 GB for all checks below. `cargo clean` frees it again |
| Internet | For the first build, to download the dependencies |

Nothing else is needed: no charger, no account, no Bluetooth and no file from UGREEN. Start `cargo` inside the `rust` folder, otherwise the fixed version is not found.

## Build
```powershell
cd rust
cargo build --release --locked                        # as it would be distributed, without the simulator
cargo build --release --locked --features simulator   # for development
```
The result is one file, `rust\target\release\x783-app.exe`.

`cargo build` writes the folders of your PC, including your Windows user name, into the program. For a program that you give to somebody else, use
`pwsh -File .\rust\tools\Build-Distribution.ps1` (PowerShell 7, from the top folder). It leaves them out and searches the result; the program is in `rust\target\distribution\x86_64-pc-windows-msvc\release`. It also links the C runtime in, so that the program starts on a PC without the Visual C++ runtime. Icon and version data need `rc.exe` of the Windows SDK.
`rust\tools\Build-Package.ps1` then puts it into a ZIP with a README and the licences of all components.

## Run
```powershell
.\target\release\x783-app.exe --view dashboard                  # your charger
.\target\release\x783-app.exe --demo dynamic --view dashboard   # simulated, only with the simulator feature
```
A build inside this folder is a **development copy**: it has its own settings and cannot start with Windows. [Configuration](CONFIGURATION.md) lists the folders.

## Install, update, remove
There is no installer yet. To install, copy `x783-app.exe` to a folder of your own outside this repository, for example `%LOCALAPPDATA%\Programs\X783 Dashboard`, and start it there. It then uses its
normal settings. To update, exit the app from the tray menu and replace the file. The file is not signed, so Windows may show a warning.

To remove it: switch off *Start with Windows*, exit, and delete the file and the folders named in [Configuration](CONFIGURATION.md#folders).

## Checks
```powershell
cd rust
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace                                             # debug, with the simulator
cargo test --locked --workspace --release --features x783-app/simulator     # release, with the simulator
cargo test --locked --workspace --release                                   # release, as distributed
$out = "$env:TEMP\x783-selftest"
Start-Process .\target\release\x783-app.exe "--self-test `"$out`"" -Wait -PassThru | Select-Object ExitCode   # 0 is good
```
* Run the release tests one after the other; each links several large programs. `-j 4` reduces the memory needed.
* **No test contacts a charger or the UGREEN Cloud**, and none needs an account or hardware. They pass at any time of day and in any time zone.
* A `--target-dir` has to be below `rust`, or a test takes the build for an installed one.
* One test reads official UGREEN app packages if they are present. They are not part of this repository, and the test passes without them.

## Pictures of the interface
`pwsh -File .\rust\tools\Capture-UIReview.ps1 -Profile Quick -Open` (PowerShell 7, from the top folder) draws every page and state with simulated data, without opening the app.
