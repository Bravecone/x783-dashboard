# X783 Dashboard

An unofficial native Windows desktop application for the **UGREEN Nexode Pro 300W (X783)** charger. Monitor real-time power and energy delivery across every port, manage charging modes, schedule screen brightness and night behaviour, and customise the charger display directly from your desktop.

**Platform:** Windows 10 / 11 (64-bit) | **Built with:** Rust & [Slint](https://slint.dev) | **Connectivity:** Local Bluetooth LE & UGREEN Cloud

## Supported hardware and platform

| Requirement | Details |
|---|---|
| **Charger** | UGREEN Nexode Pro 300W **X783** (product ID `030002`), tested with MCU firmware 58. Compatibility with other firmware versions has not been established. |
| **Other UGREEN chargers** | Not supported. Setup detects and refuses other models. |
| **Operating system** | Windows 10 or Windows 11, 64-bit (x64). Developed and tested on Windows 11. |
| **Bluetooth** | A Bluetooth LE adapter, required for direct local monitoring and for pairing a new or reset charger. |
| **UGREEN Cloud** | A UGREEN account and internet access, required only if you choose Cloud connectivity or custom wallpaper uploads. |

<p>
  <a href="docs/screenshots/overview.png">
    <img src="docs/screenshots/overview.png" alt="X783 Dashboard Overview showing live total power, 5-minute history graph, port outputs, charger display preview and session summary" width="100%">
  </a>
</p>
<p align="center">
  <em>Overview in dark theme (simulated telemetry). Click any screenshot to view the full-resolution original, or browse the <a href="docs/SCREENSHOTS.md">complete screenshot gallery</a> including light theme.</em>
</p>

## Key features

* **Real-time power and energy monitoring** — Total output, load percentage, rolling average, peak power, per-port readings across all eight outputs (USB-C1 through C6, USB-A, DC), and open charging sessions, with line, pixel and bar graphs from 1 minute to 1 hour.
* **Compact system tray Flyout** — Live power graph in five visual styles, per-port sparklines and charging-mode controls right at the Windows taskbar without opening the main window.
* **Charging mode control** — Switch between *Adaptive*, *Thermal-Safe*, *Priority C1* and *Priority C1+C3* (opt-in in settings, with confirmation before sending).
* **Display, schedules and night mode** — Adjust charger screen brightness, idle timeout and clock format; configure a daily brightness schedule; dim the clock or turn the screen off overnight with automatic morning restoration.
* **Wallpaper management** — Preview and switch built-in wallpapers, or crop and upload a custom 560 × 170 image over UGREEN Cloud.
* **Appearance Studio** — Customise graph styles, colour palettes, port colours, application accent and light or dark theme with an isolated live preview.
* **Guided setup** — Connect a charger already registered to your UGREEN account, connect directly over Bluetooth without an account, or pair a new or factory-reset charger to Wi-Fi.
* **Optional CSV recording** — Save daily telemetry logs locally with no cloud dependency.

Setting-changing commands are sent once, with acknowledgement and read-back where supported. Unconfirmed changes are reported as such.

## Getting started

> **Release status:** X783 Dashboard is prepared as a self-contained portable Windows ZIP (no installer or administrator rights required), but **no public download has been released yet**. See [Licence](#licence) below for current terms.

1. **Download** the portable Windows ZIP from the GitHub Releases page once published.
2. **Extract** the entire archive into a permanent folder such as `%LOCALAPPDATA%\Programs\X783 Dashboard` (do not launch it from inside the ZIP).
3. **Launch** `x783-app.exe`.
4. **Connect** your X783 using the first-run setup wizard (UGREEN Cloud or local Bluetooth).

**Optional integrity check:** You can compare the downloaded archive against the published `.sha256` file using `Get-FileHash .\X783-Dashboard-<version>.zip` in PowerShell. A matching checksum verifies file integrity (that the file was not corrupted or altered after packaging), not publisher authenticity. Because the portable executable is unsigned, Windows Defender SmartScreen may display an unknown-publisher warning; only run downloads obtained directly from the official GitHub Releases page.

**Updating and removing:** To update, exit the application from the system tray and replace the files in your program folder — your settings and encrypted sessions are stored separately in your Windows user profile. To remove it, turn off *Start with Windows*, exit, delete the program folder and optionally remove the user data folders listed in [Configuration](docs/CONFIGURATION.md#folders).

*Developers wanting to compile from source, inspect build configurations or run the developer telemetry simulator without hardware should see [Building from source](docs/BUILDING.md).*

## Cloud and local Bluetooth connectivity

X783 Dashboard supports both ways of reaching the charger. You choose the mode in setup or in *Devices*, and the application **never switches modes automatically**.

| | Local Bluetooth LE | UGREEN Cloud |
|---|---|---|
| **Account & internet** | None required; contacts no servers | UGREEN account and internet access required |
| **Range** | Within Bluetooth range of this PC | Works over Wi-Fi / internet |
| **Typical update cadence** | About every 2 seconds | About every 10 seconds |
| **Bluetooth radio usage** | Direct GATT connection (no Windows pairing) | Unused during monitoring; passive listen-only availability check on demand |
| **Custom wallpaper upload** | Not available (Cloud required) | Supported |
| **Night *Keep screen dark*** | Supported | Supported |

* **Session note:** Signing in on the official UGREEN mobile app has been observed to invalidate the dashboard’s account session while active Cloud monitoring continued. Simultaneous Cloud monitoring from multiple dashboards or integrations on the same account is not supported on current evidence. Passwords are never stored; sessions are encrypted for your Windows user with DPAPI.
* **Bluetooth discovery while online:** While the X783 is online in UGREEN Cloud, it normally stops advertising over Bluetooth, and it accepts only one Bluetooth connection at a time. See [Troubleshooting](docs/TROUBLESHOOTING.md) if the charger is not detected.

## Selected screenshots

<table>
  <tr>
    <td width="300" valign="top">
      <a href="docs/screenshots/flyout.png">
        <img src="docs/screenshots/flyout.png" alt="X783 Dashboard compact system tray Flyout in dark theme" width="280">
      </a>
    </td>
    <td valign="top">
      <h3>Quick monitoring from the system tray</h3>
      <p>The compact tray Flyout stays out of the way until you click the taskbar icon, giving you live total output, a selectable graph style, per-port activity sparklines and charging-mode controls without opening the full dashboard window.</p>
      <p>Also available in <a href="docs/screenshots/flyout-light.png">light theme</a>.</p>
    </td>
  </tr>
</table>

<table>
  <tr>
    <td width="50%" valign="top">
      <a href="docs/screenshots/appearance-studio.png">
        <img src="docs/screenshots/appearance-studio.png" alt="Appearance Studio with live Flyout preview and colour themes" width="100%">
      </a>
      <br>
      <strong>Appearance Studio</strong> — Choose Overview and Flyout graph styles, palettes, port colours and themes with a live preview.
    </td>
    <td width="50%" valign="top">
      <a href="docs/screenshots/display-night-display.png">
        <img src="docs/screenshots/display-night-display.png" alt="Display workspace controlling brightness, timeout and clock" width="100%">
      </a>
      <br>
      <strong>Display</strong> — Control charger screen brightness, idle timeout, clock format, position and manual clock sync.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <a href="docs/screenshots/display-night-schedule.png">
        <img src="docs/screenshots/display-night-schedule.png" alt="Daily brightness schedule editor and graph" width="100%">
      </a>
      <br>
      <strong>Brightness schedule</strong> — Define up to 12 daily brightness steps with an interactive timeline and time-zone selection.
    </td>
    <td width="50%" valign="top">
      <a href="docs/screenshots/display-night-night.png">
        <img src="docs/screenshots/display-night-night.png" alt="Night display settings with Screen off and Keep screen dark" width="100%">
      </a>
      <br>
      <strong>Night mode</strong> — Dim the clock or turn the screen off on a schedule, with <em>Keep screen dark</em> so routine polling does not wake the display.
    </td>
  </tr>
</table>

See all screenshots — including Light theme, Wallpapers, the Setup wizard and the historic Python generation — in the **[Screenshot gallery](docs/SCREENSHOTS.md)**. All current screenshots use synthetic telemetry at a fixed neutral UTC timestamp.

## Project evolution

X783 Dashboard did not begin as a disposable prototype: it grew into a full-featured daily-driver Windows application in Python (PySide6, pyqtgraph and Bleak) that established the protocol handling, hardware write-safety rules, dual Bluetooth/Cloud architecture, DPAPI session protection, scheduling and overnight quiet-display behaviour carried forward into the current Rust rewrite.

| Generation | Period & versions | Highlights |
|---|---|---|
| **Early Python** | October 2026 (`v1.0.0` – `v1.2.0`) | Initial release on 10 October 2026: live Bluetooth LE monitoring, 8-port cards, charging sessions, power history graphs, CSV recording, brightness schedules, charging-mode control and night display (`v1.1.0`). |
| **Mature Python** | October – November 2026 (`v1.3.0` – `v1.5.13`) | Complete daily-use desktop app: UGREEN Cloud monitoring and control, automatic refresh-token renewal, unified account sessions, Windows charger pairing, custom 560 × 170 wallpaper uploads, per-port detail windows and overnight *Stay dark* / *Periodic sampling* on both Bluetooth and Cloud (`v1.5.13`, 16 November 2026). |
| **Rust 2.0** | December 2026 (`2.0.0`) | Native Rust + Slint rebuild as a single executable with lower memory use and faster startup, adding the compact system-tray Flyout, Appearance Studio, Display & Night Studio and a redesigned setup wizard while preserving the proven Python foundations. |

<table>
  <tr>
    <td width="440" valign="top">
      <a href="docs/screenshots/legacy-python-1.5-dashboard.png">
        <img src="docs/screenshots/legacy-python-1.5-dashboard.png" alt="Previous-generation Python X783 Dashboard v1.5.13 showing the equivalent 188.4 W simulated Cloud scenario" width="420">
      </a>
    </td>
    <td valign="top">
      <strong>Previous generation: Python 1.5.13 (PySide6, November 2026)</strong>
      <p>The mature Python application rendered with the same 188.4 W four-port simulated Cloud scenario shown in the Rust 2.0 Overview above (neutral UTC time, synthetic address <code>C0:FF:EE:12:34:56</code>).</p>
      <p>Additional historic screenshots — including the early <code>v1.2.0</code> Bluetooth dashboard, per-port details, Display schedule and Appearance settings — are preserved in the <a href="docs/SCREENSHOTS.md#project-evolution-python-generation">Screenshot gallery</a>.</p>
    </td>
  </tr>
</table>

## Documentation

### For users

| Document | Contents |
|---|---|
| [Screenshot gallery](docs/SCREENSHOTS.md) | Full set of Rust 2.0 dark, light, workspace, setup and historic Python screenshots |
| [Configuration](docs/CONFIGURATION.md) | First start, connection options, data folders and standard command-line options |
| [Schedule and night](docs/display-night-studio/1-BEHAVIOUR.md) | How daily brightness schedules, manual overrides and night restoration interact |
| [Troubleshooting](docs/TROUBLESHOOTING.md) | Charger discovery, Cloud states, display/night behaviour and error notices |
| [Hardware compatibility and limitations](docs/HARDWARE_STATUS.md) | Tested capabilities on X783 hardware, open checks and known limitations |

### For developers

| Document | Contents |
|---|---|
| [Building from source](docs/BUILDING.md) | Toolchain requirements, production vs. simulator builds, static runtime packaging and test suites |
| [Architecture](docs/ARCHITECTURE.md) | Crate layout, data flow and hardware write-safety rules |
| [Roadmap](docs/ROADMAP.md) and [Changelog](CHANGELOG.md) | Project status, planned ideas and version history |
| [Contributing](CONTRIBUTING.md) and [Security](SECURITY.md) | Development rules, privacy guidelines and vulnerability reporting |

## Licence

X783 Dashboard’s original source code is licensed under the [MIT License](LICENSE.txt).

Copyright (c) 2026 Bravecone. Originally developed and maintained by [Bravecone](https://github.com/Bravecone).

You are welcome to use, modify and redistribute the project under the MIT terms. Credit in derivative projects and their documentation is appreciated.

Third-party components retain their own licences, including Slint under its separate royalty-free licence; see [Third-party notices](THIRD_PARTY_NOTICES.md). Portable packages include the project licence (`LICENSE.txt`) and component licence texts (`LICENSES.txt`).

[<img src="https://github.com/slint-ui/slint/raw/master/logo/MadeWithSlint-logo-whitebg.png" alt="Made with Slint" width="120">](https://slint.dev)

## Independent, unofficial application notice

**X783 Dashboard is an independent, unofficial project** published by the X783 Dashboard Project. It is not made, endorsed, sponsored or supported by UGREEN. "UGREEN" and "Nexode" are trademarks of their respective owner and are used solely to identify the compatible hardware.

The application communicates through interfaces that UGREEN does not publicly document, so a firmware, mobile app or Cloud service update may break functionality without notice. Changing the charging mode can momentarily interrupt charging. The software is provided without warranty of any kind.
