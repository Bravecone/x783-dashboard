# Hardware status

Version `2.0.0-r5.6.13`. X783 Dashboard is developed and tested with a physical UGREEN Nexode Pro 300W X783 (MCU firmware 58) and is used with it every day.
A planned series of tests on this charger was completed on 29 December 2026.
Compatibility with other firmware versions has not been established; other UGREEN chargers are not supported.

## Tested on the charger

Most of these tests ran with `2.0.0-r5.6.10` to `r5.6.12`; some earlier ones were not repeated, because nothing they cover has changed. `r5.6.13` changes nothing about the charger or its connections.

| Function | How it was tested |
|---|---|
| Live monitoring over the UGREEN Cloud and Bluetooth | Everyday use over the Cloud, once 25 hours without a pause; test runs over both connections, the longest over Bluetooth with 879 readings in 29 minutes |
| Pairing a factory-reset charger, with account, Wi-Fi and Cloud | Three times in a row through the logic of the setup window, up to live readings; 35 to 46 seconds for the registration |
| A wrong Wi-Fi password during setup | Twice: named as the reason, nothing repeated; afterwards removed in the app and paired |
| Connecting a charger that is already registered, with new user data | First reading after 13 seconds, nothing written but the clock |
| Charging mode | Adaptive and Thermal-Safe over both connections, Priority C1 and Priority C1+C3 over the Cloud, confirmed by the charger |
| Brightness, screen timeout (1 and 5 minutes), clock position, clock sync | Changed over both connections, confirmed by the charger; settings are also changed in normal use |
| Clock on or off, 12 or 24 hours, timeouts of 10 and 30 minutes and *Never*, choosing a stored wallpaper | Over the Cloud, confirmed by the charger |
| Uploading and replacing a custom wallpaper | Several times; listed and used by the charger |
| Daily brightness schedule | Scheduled levels, an edited schedule, a change by hand and *Resume*, confirmed by the charger |
| Dimming the screen at night | Dimmed at night and brightened again in the morning, confirmed by the charger |
| *Screen off* at night with *Keep screen dark* | Dark screen seen. For 40 minutes the app sent nothing to the charger, checked in its network traffic; then readings and clock returned by themselves. Also after a restart, and when the night ended while the app was closed |
| *Clock only*, *Continuous* and *Periodic sampling* at night, summary of the last night | In short windows of 3 to 13 minutes |
| Losing the internet and getting it back | 21 interruptions of 1 to 60 minutes, 15 of them with Bluetooth in between: back in the Cloud each time without help, no reading invented for the time between |
| Changes while the charger has no internet | One clear result each, also when the connection broke right after a command; nothing sent twice |
| Switching between Bluetooth and Cloud | Recovered without a power cycle in the test runs. A charger that stays offline after a Bluetooth session: [Troubleshooting](TROUBLESHOOTING.md#the-cloud) |

*Confirmed by the charger* means that it acknowledged the change and reported the new value when read back. The charger does not report what its screen looks like, so visible effects are checked by eye.

## Not covered yet

The functions below work in automated tests with a simulated charger, and most of their parts were tested on the real one. What is missing is the complete case:

* A whole night with *Screen off* with this version, and a night in which the PC sleeps
* A night with *Dim clock* that ends while the app is closed. With *Screen off* this was tested
* Power and energy compared with a measuring device
* An app package for the setup that is chosen by hand instead of downloaded
* More than 25 hours without a pause

## Limitations

* The app carries out the schedule and the night, not the charger. It has to be running and connected; the tray is enough.
* If the app is closed or offline when a night ends, the night settings stay until it is connected again.
* The summary of the last night is lost when the app is closed.
* The charger keeps one custom wallpaper. An upload replaces it, and needs the Cloud.
* The app monitors one charger at a time.
* Power values are as exact as the charger reports them: currents in steps of 0.1 A.
* The interface is in English.
