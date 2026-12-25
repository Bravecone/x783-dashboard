# X783 Dashboard

A native Windows dashboard for the **UGREEN Nexode Pro 300W (X783)** charger, written in Rust with [Slint](https://slint.dev).
Published by the X783 Dashboard Project.
It shows live power for every port, and controls the charger's screen, clock, wallpaper and daily brightness, over Bluetooth or through the UGREEN Cloud.

> **Unofficial.** This is an independent project. It is not made, endorsed or supported by UGREEN and has no affiliation with UGREEN.
> "UGREEN" and "Nexode" are trademarks of their owner and only name the hardware this software works with.

> **Development version (`2.0.0-r5.5.0`).** There is no release to download. The Display & Night functions have been tested with simulated chargers only,
> see [Hardware status](docs/HARDWARE_STATUS.md). **No licence has been chosen yet**, see [Licence](#licence).

![Overview with simulated data](docs/screenshots/overview.png)

All pictures on this page show simulated data.

## Features

| | |
|---|---|
| **Overview** | Total and per-port power, load, average, peak and energy; line, pixel and bar graphs over 1 minute to 1 hour; marks for gaps and for changes between Cloud and Bluetooth |
| **Flyout** | A small window at the tray icon in five styles, with the ports and the charging mode |
| **Appearance Studio** | Styles, themes, port colours and icons, each with a preview that cannot change the charger |
| **Display & Night Studio** | Brightness, timeout and clock; a daily brightness schedule; a night window that dims the clock or turns the screen off; wallpapers |
| **Charging mode** | Adaptive, Thermal-Safe, Priority C1, Priority C1+C3. Off by default, confirmed before sending |
| **Connection** | Bluetooth without an account, or the UGREEN Cloud with your UGREEN account. Never both, and never switched on its own |
| **Setup** | Finds a configured charger, or sets up a new one with its Wi-Fi |
| **Recording** | Optional CSV files, one per day |
| **Simulator** | Development builds run without any charger |

Every change is sent once, acknowledged by the charger and read back. What the charger did not confirm is not shown as active.

| Flyout | Appearance Studio |
|---|---|
| ![Flyout](docs/screenshots/flyout.png) | ![Appearance Studio](docs/screenshots/appearance-studio.png) |

| Display | Schedule |
|---|---|
| ![Display](docs/screenshots/display-night-display.png) | ![Schedule](docs/screenshots/display-night-schedule.png) |
| **Night** | **Wallpapers** |
| ![Night](docs/screenshots/display-night-night.png) | ![Wallpapers](docs/screenshots/display-night-wallpapers.png) |

There is a light theme as well: [Overview](docs/screenshots/overview-light.png), [Flyout](docs/screenshots/flyout-light.png).

## Supported hardware and platform

| | |
|---|---|
| Charger | UGREEN Nexode Pro 300W **X783** (product id `030002`). Developed with **one** unit, MCU firmware 58. Other revisions and firmware versions are untested |
| Other UGREEN chargers | Not supported. Setup recognises and refuses them |
| Windows | 10 or 11, 64-bit (x64). Developed and tested on Windows 11 |
| Bluetooth | A Bluetooth LE adapter, for the Bluetooth connection and for setting up a new charger |
| Cloud | A UGREEN account and Internet access, only for the Cloud connection |

## Try it without a charger

Install [Rust](https://rustup.rs) and the *Desktop development with C++* workload of the Visual Studio Build Tools, then:

```powershell
git clone <address of this repository>
cd <folder>\rust
cargo run --release --locked --features simulator -- --demo dynamic --view dashboard
```

The simulator uses a temporary profile and connects to nothing. Details, tests and a build for a real charger: [Build and install](docs/BUILDING.md).

## Documents

| | |
|---|---|
| [Build and install](docs/BUILDING.md) | Requirements, build, tests, removal |
| [Configuration](docs/CONFIGURATION.md) | First start, settings, folders, command line |
| [Troubleshooting](docs/TROUBLESHOOTING.md) | Charger not found, Cloud, night |
| [Hardware status and limitations](docs/HARDWARE_STATUS.md) | What was tried on a real charger, what was not |
| [Architecture](docs/ARCHITECTURE.md) | Crates, data flow, safety rules |
| [Schedule and night](docs/display-night-studio/1-BEHAVIOUR.md) | Which brightness applies when |
| [Roadmap](docs/ROADMAP.md) · [Changes](CHANGELOG.md) | |
| [Contributing](CONTRIBUTING.md) · [Security](SECURITY.md) · [Third-party notices](THIRD_PARTY_NOTICES.md) | |

## Use at your own risk

The software sends commands to a mains-powered device over an interface that its manufacturer does not document. A firmware update can change that interface at any time.
Changing the charging mode can interrupt charging for a moment. There is no warranty of any kind.

## Licence

**No licence has been chosen yet. Until there is a `LICENSE` file, all rights are reserved**: the source may be read here, but there is no permission to use, change or distribute it.
The components it depends on have their own licences: [Third-party notices](THIRD_PARTY_NOTICES.md).
