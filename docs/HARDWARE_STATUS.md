# Hardware status and limitations

Version `2.0.0-r5.5.0`. Development uses **one** charger: X783, MCU firmware 58.

| Level | What it covers |
|---|---|
| **Simulated** | All functions, with simulated chargers, clocks and servers in the automated tests |
| **Desktop** | Real windows with simulated data: mouse, keyboard, accessible names, file dialogs |
| **Charger** | Only what the next table says |

## Tried on the charger, with earlier development versions
The engines were checked in December 2026 and have changed since: connection and readings over Bluetooth and Cloud, changes of the charging mode and of display settings with read-back, pauses at night, reconnecting,
switching between Bluetooth and Cloud, and setting up a new charger.

## Not tried on the charger
**None of this counts as working on real hardware, whatever the automated tests say.** The steps are in the [list of hardware checks](display-night-studio/3-HARDWARE-CHECKS.md).

| Open | Check |
|---|---|
| Brightness changes and restoring the own level | 2, 5, 7, 8, 9 |
| Carrying out the schedule | 4, 5 |
| *Clock only* and *Dim clock* | 6, 7 |
| Recovery after a restart and after a lost connection | 8, 9 |
| Screen off | 10 |
| Periodic sampling | 11 |
| Accuracy of the summary of the last night | 12 |
| Built-in and custom wallpapers, upload and replacement | 13, 14 |
| The same over Bluetooth | 15 |
| No additional queries to the charger | 1, 16 |

Also open: a whole night with continuous readings, timeouts of 10 and 30 minutes and *Never*, sleep of the PC during a night, setup with a package file chosen by hand, and many hours of use.

## Limitations
* The charger stores neither schedule nor night. The app has to be running and connected.
* If the app is closed or offline when a night ends, the night settings stay until it is connected again.
* The charger does not report whether its screen is lit. The app only says what it expects.
* The summary of the last night is lost when the app is closed.
* The charger keeps one custom wallpaper. An upload replaces it, and needs the Cloud.
* The app monitors one charger at a time.
* Powers are as exact as the charger reports them: currents in steps of 0.1 A.
* The interface is in English.
* A firmware update, a change of the UGREEN Cloud or of the UGREEN app can stop functions from working.
