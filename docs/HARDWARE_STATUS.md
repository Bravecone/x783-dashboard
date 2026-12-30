# Hardware compatibility and limitations

X783 Dashboard is developed and tested with a physical **UGREEN Nexode Pro 300W (X783)** charger (product ID `030002`, MCU firmware 58). Compatibility with other firmware versions has not been established, and other UGREEN charger models are not supported.

## Verified capabilities on physical hardware

The features below have been tested against a physical X783 charger. *Confirmed by the charger* means the charger acknowledged the command and returned the updated value on read-back; visible screen effects are verified separately by inspection because the charger does not report whether its screen is currently lit.

| Capability | Verification summary |
|---|---|
| **Live monitoring** | Verified over both UGREEN Cloud and local Bluetooth LE in sustained everyday operation, with automatic recovery after network interruptions and without inventing missing readings. |
| **Connecting an existing Cloud charger** | Verified from a fresh user profile through to live readings without overwriting charger settings (only clock sync runs as configured). |
| **Pairing a new or factory-reset charger** | Verified end to end through the setup wizard (account registration, Wi-Fi configuration, licence installation and live Cloud readings), including recovery and cleanup after an incorrect Wi-Fi password. |
| **Charging modes** | *Adaptive*, *Thermal-Safe*, *Priority C1* and *Priority C1+C3* confirmed by read-back. |
| **Display controls** | Brightness, screen idle timeout (1, 5, 10, 30 minutes and *Never*), clock visibility, 12/24-hour format, and clock position confirmed by read-back; clock synchronisation is acknowledged by the charger. Display changes were also checked by eye on the charger's screen. |
| **Power and energy** | A ten-minute load of about 10 W on USB-C1: accumulated energy agreed with the displayed power over time, and the port returned to 0 W after unplugging. This checks the calculation, not the accuracy of the charger's own measurement. |
| **Wallpapers** | Selecting stored built-in wallpapers and uploading/replacing a custom wallpaper over UGREEN Cloud confirmed by read-back. |
| **Daily brightness schedule** | Scheduled brightness transitions, edited schedules, manual overrides and resuming the schedule confirmed by read-back. |
| **Night mode** | *Dim clock*, *Clock only* and *Screen off* (with *Keep screen dark*, *Periodic sampling* and *Continuous*), plus automatic morning restoration including after app restarts or closing the app during the night window. |
| **Interrupted commands & transport switching** | Clear per-command outcome reporting when connectivity drops without duplicate retries; manual switching between Cloud and Bluetooth verified. |

## Not yet completely verified on hardware

These scenarios pass automated tests with a simulated charger and have partial hardware coverage, but the full end-to-end case on physical hardware remains open:

* A full overnight *Screen off* run in the Rust version, and a night window spanning Windows sleep/wake
* A *Dim clock* night window that ends while the application is closed
* Independent power and energy accuracy comparison against an external inline power meter under steady load
* Every individual status and error message as displayed in the running application (they are covered by automated tests only in part)
* Manual offline import of an official UGREEN app package during setup (automated download has been verified)

## Known limitations

* **Host-driven schedules:** The daily brightness schedule and night mode are executed by X783 Dashboard, not stored inside the charger. The application must be running (minimised to the system tray is sufficient) and connected when transitions occur.
* **Offline night transitions:** If the application is closed or offline when a night window ends, night display settings remain active until the application reconnects.
* **Last-night summary:** The overnight summary is held in memory only and is cleared when the application exits.
* **One custom wallpaper:** In every upload tested, a new picture replaced the previous custom one. No way to keep a second one was found. Uploading requires UGREEN Cloud.
* **One charger at a time:** X783 Dashboard monitors one configured charger at a time.
* **Telemetry resolution:** Reported power and current values match the charger's own telemetry resolution (current reported in 0.1 A steps).
* **Manual transport switching:** Switching between UGREEN Cloud and local Bluetooth is always manual; the application never switches transports automatically.
* **Language:** The interface is currently available in English only.
