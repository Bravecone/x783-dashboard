# Configuration

Everything is set in the app. Nothing has to be edited by hand.

## First start
| | Needs | Good to know |
|---|---|---|
| **Bluetooth** | A charger in range, and no phone connected to it | No account, no Internet |
| **UGREEN Cloud** | Your UGREEN account; the charger already registered to it | Readings about every 10 seconds. Bluetooth is not used |
| **Set up a new charger** | A charger that belongs to no account, a UGREEN account, its Wi-Fi name and password | Also needs a value from the official UGREEN CONNECT app package. The app downloads the package from UGREEN **when you ask it to**, or reads a file you choose, checks its signature, keeps only that value (encrypted) and deletes the package |

UGREEN allows one app session per account: signing in on a phone ends the session on the PC, and the other way round. Monitoring goes on.

## Off until you switch it on
Daily brightness schedule, night display, dimming at night, charging mode changes (one switch each for Bluetooth and Cloud), CSV recording, start with Windows.

Schedule and night are carried out by the app, not by the charger. **It has to be running and connected**; the tray icon is enough.
What applies when: [Schedule and night](display-night-studio/1-BEHAVIOUR.md).

## Folders
| | Installed copy | Development copy (inside the repository) |
|---|---|---|
| Settings and encrypted sessions | `%APPDATA%\UGREEN X783 Dashboard` | `%APPDATA%\UGREEN X783 Dashboard\dev` |
| Logs, picture cache | `%LOCALAPPDATA%\UGREEN X783 Dashboard` | `%LOCALAPPDATA%\UGREEN X783 Dashboard\dev` |
| CSV files | `Documents\UGREEN X783 Telemetry` | `Documents\UGREEN X783 Telemetry (development)` |

The encrypted files can only be read by the same Windows user on the same PC. After moving to another PC, sign in again.

## Command line
| Option | |
|---|---|
| `--view flyout\|dashboard\|tray` | What to show at the start |
| `--tab overview\|appearance\|display\|devices\|system` | Page of the dashboard |
| `--theme dark\|light` | |
| `--settings-dir <folder>` | Another folder for settings and logs |
| `--no-autoconnect`, `--minimized` | |
| `--self-test <folder>` | Checks the program without a window or connection, and writes a report |
| `--demo <scenario>`, `--sim-speed 1..240` | Simulator, only in builds that contain it: `idle`, `single`, `multi`, `near-capacity`, `dynamic`, `trickle`, `plug-unplug`, `irregular`, `connection-loss`, `overnight` and others |
| `--bench-live`, `--production-settings`, `--quit-after` | For development, only in builds with the simulator. Other builds refuse them |
| `--version` | |
