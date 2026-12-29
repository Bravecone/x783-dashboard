# Configuration

All user settings are managed inside the application; no configuration files need to be edited by hand.

## First start

| Option | Requirements | Good to know |
|---|---|---|
| **UGREEN Cloud** (existing charger) | Your UGREEN account and internet access; charger already registered to that account | Readings arrive about every 10 seconds. Bluetooth is not used for monitoring. |
| **Local Bluetooth** | A Bluetooth LE adapter in range and no phone connected to the charger | No account and no internet access required. |
| **Set up a new or reset charger** | An unregistered or factory-reset X783, Bluetooth LE, a UGREEN account and the target Wi-Fi credentials | Also requires a compatibility value from the official UGREEN CONNECT app package. When requested, the app downloads the package from UGREEN (or imports a file you choose), verifies its signature, stores only that value encrypted locally and deletes the package. |

UGREEN allows one app-style session per account: signing in on a phone ends the PC's account session, and vice versa. Ongoing Cloud monitoring continues unaffected.

## Optional features (off by default)

Daily brightness schedule, night display, night dimming, charging-mode changes (separate opt-in switches for Bluetooth and Cloud), CSV recording and *Start with Windows* are all off until you enable them.

Schedules and night mode are executed by X783 Dashboard, not by the charger itself. **The application must be running and connected**; leaving it in the system tray is sufficient. For precedence and restoration rules, see [Schedule and night](display-night-studio/1-BEHAVIOUR.md).

## Folders

| Data | Portable application | Development copy (inside repository) |
|---|---|---|
| Settings and encrypted sessions | `%APPDATA%\UGREEN X783 Dashboard` | `%APPDATA%\UGREEN X783 Dashboard\dev` |
| Logs and picture cache | `%LOCALAPPDATA%\UGREEN X783 Dashboard` | `%LOCALAPPDATA%\UGREEN X783 Dashboard\dev` |
| Telemetry CSV files (optional) | `Documents\UGREEN X783 Telemetry` | `Documents\UGREEN X783 Telemetry (development)` |

Encrypted session files use Windows DPAPI and can only be read by the same Windows user on the same PC. If you move to another PC, sign in again.

Because settings live in your Windows user profile rather than beside `x783-app.exe`, replacing the portable folder during an update preserves your configuration. If *Start with Windows* is enabled, turn it off before moving the program folder and turn it back on afterwards.

## Command-line options

| Option | Purpose |
|---|---|
| `--view flyout\|dashboard\|tray` | Choose what opens at startup |
| `--tab overview\|appearance\|display\|devices\|system` | Select the initial dashboard workspace |
| `--theme dark\|light` | Override the initial theme |
| `--settings-dir <folder>` | Store settings and logs in a custom folder |
| `--no-autoconnect` | Start without connecting automatically |
| `--minimized` | Start minimised |
| `--self-test <folder>` | Run headless integrity checks without opening a window or connecting to hardware, and write a report |
| `--version` | Print the application version and exit |

*Developer-only simulator and benchmarking flags (`--demo`, `--sim-speed`, `--bench-live`, `--production-settings`, `--quit-after`) are documented in [Building from source](BUILDING.md#developer-command-line-options).*
