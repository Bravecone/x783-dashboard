# X783 Dashboard

A native Windows application for the **UGREEN Nexode Pro 300W (X783)** charger. See what every port is delivering, change the charging mode, and control the charger's screen, clock, wallpaper and night behaviour from your desktop.
It connects over Bluetooth or through the UGREEN Cloud. Written in Rust with [Slint](https://slint.dev), published by the X783 Dashboard Project.

> **Unofficial.** An independent project, not made, endorsed or supported by UGREEN. "UGREEN" and "Nexode" are trademarks of their owner and only name the hardware this software works with.

![Overview with total power and its history](docs/screenshots/overview.png)

## Status

The application is in active development (`2.0.0-r5.6.12`) and is developed and tested with a physical X783. It is in everyday use there, and a planned series of tests on the real device was completed in December 2026:

* **Monitoring** over the Cloud and over Bluetooth, up to 25 hours without a pause
* **Losing the internet** 21 times, for 1 to 60 minutes: the app came back by itself every time
* **Changing settings:** charging modes, brightness, timeout, clock, schedule and wallpapers, each confirmed by the charger
* **Setup:** a charger already in use, three complete pairings after a factory reset, and a wrong Wi-Fi password on purpose
* **Nights** with a dimmed clock, a dark screen and periodic readings

What was tested and how, and the few things that are not covered: [Hardware status](docs/HARDWARE_STATUS.md).

**There is no download yet.** You can [build it from source](docs/BUILDING.md), or [try it without a charger](#try-it-without-a-charger). [No licence has been chosen yet](#licence).

## Features

| | |
|---|---|
| **Overview** | Total and per-port power, load, average, peak and energy, with line, pixel and bar graphs over 1 minute to 1 hour |
| **Flyout** | A compact window at the tray icon: live graph in five styles, all ports and the charging mode |
| **Charging mode** | Adaptive, Thermal-Safe, Priority C1 and Priority C1+C3. Switched on in the settings and confirmed before sending |
| **Display & Night** | Brightness, timeout and clock; a daily brightness schedule; a night window that dims the clock or turns the screen off; wallpapers |
| **Appearance Studio** | Graph styles, palettes, port colours, light and dark theme, with a live preview |
| **Connection** | Bluetooth without an account, or the UGREEN Cloud with your UGREEN account. You choose; the app never switches on its own |
| **Setup** | Connects a charger you already use, or pairs a new or factory-reset one with its Wi-Fi |
| **Recording** | Optional CSV files, one per day |

A change is sent once and read back from the charger. The app shows a setting as active only after the charger has confirmed it.

| Flyout | Appearance Studio |
|---|---|
| ![Flyout](docs/screenshots/flyout.png) | ![Appearance Studio](docs/screenshots/appearance-studio.png) |
| **Display** | **Schedule** |
| ![Brightness, timeout and clock](docs/screenshots/display-night-display.png) | ![Daily brightness schedule](docs/screenshots/display-night-schedule.png) |
| **Night** | **Wallpapers** |
| ![Night window and overnight readings](docs/screenshots/display-night-night.png) | ![Built-in wallpapers](docs/screenshots/display-night-wallpapers.png) |
| **Setup: the start** | **Setup: pairing a charger** |
| ![Choosing how to connect a charger](docs/screenshots/setup-start.png) | ![Progress of a registration](docs/screenshots/setup-progress.png) |

Light theme: [Overview](docs/screenshots/overview-light.png), [Flyout](docs/screenshots/flyout-light.png). All pictures show made-up devices and readings.

## Supported hardware and platform

| | |
|---|---|
| Charger | UGREEN Nexode Pro 300W **X783** (product id `030002`), tested with MCU firmware 58. Compatibility with other firmware versions has not been established |
| Other UGREEN chargers | Not supported. Setup recognises and refuses them |
| Windows | 10 or 11, 64-bit (x64). Developed and tested on Windows 11 |
| Bluetooth | A Bluetooth LE adapter, for the Bluetooth connection and for pairing a new charger |
| Cloud | A UGREEN account and Internet access, only for the Cloud connection |

## Try it without a charger

Install [Rust](https://rustup.rs) and the *Desktop development with C++* workload of the Visual Studio Build Tools, then:

```powershell
git clone <address of this repository>
cd <folder>\rust
cargo run --release --locked --features simulator -- --demo dynamic --view dashboard
```

The simulator uses a temporary profile and connects to nothing. Building for a real charger: [Build and install](docs/BUILDING.md).

## Documents

| | |
|---|---|
| [Build and install](docs/BUILDING.md) | Requirements, build, tests, removal |
| [Configuration](docs/CONFIGURATION.md) | First start, settings, folders, command line |
| [Schedule and night](docs/display-night-studio/1-BEHAVIOUR.md) | Which brightness applies when |
| [Troubleshooting](docs/TROUBLESHOOTING.md) | Charger not found, Cloud, night, changes that fail |
| [Hardware status](docs/HARDWARE_STATUS.md) | What has been tested on the charger, what is still open, known limitations |
| [Architecture](docs/ARCHITECTURE.md) | Crates, data flow, safety rules |
| [Roadmap](docs/ROADMAP.md) and [changes](CHANGELOG.md) | What comes next, what is new |
| [Contributing](CONTRIBUTING.md), [security](SECURITY.md), [third-party notices](THIRD_PARTY_NOTICES.md) | |

## Good to know

The app uses interfaces that UGREEN does not document, so a firmware, app or Cloud update can stop functions from working. Changing the charging mode can interrupt charging for a moment. The software comes without warranty.

## Licence

**No licence has been chosen yet. Until there is a `LICENSE` file, all rights are reserved**: the source may be read here, but there is no permission to use, change or distribute it.
The components it depends on have their own licences: [Third-party notices](THIRD_PARTY_NOTICES.md).
