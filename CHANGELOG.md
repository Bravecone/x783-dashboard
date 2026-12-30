# Changes

Development versions. None of them was released.

**In short, since r5.5.0:** a new setup window that has paired a factory-reset charger several times, a new Flyout, honest wording for every state of the connection, a clear result for every change, and a series of tests on the real charger with the corrections it led to.

## 2.0.0-r5.6.15 (30 December 2026)
Release candidate. Nothing else changed since r5.6.14.
* *Wallpapers*: each built-in wallpaper is listed once, with its preview, also when the charger reports it under a second id. *Custom wallpaper* shows only the picture that an upload replaces.

## 2.0.0-r5.6.14 (30 December 2026)
Release candidate. Nothing else changed since r5.6.13.
* Adopt the MIT licence for original project source and add attribution to Bravecone. Third-party components retain their respective licences.
* *System*, *About*, the version data of the program and the crates name the author and the MIT licence. `Build-Package.ps1` puts `LICENSE.txt` into the portable ZIP.

## 2.0.0-r5.6.13 (30 December 2026)
* *System* says that the app is unofficial, shows that it is made with Slint, and opens the licences of the components. The first page of the setup says it as well.
* `Build-Package.ps1` makes a portable ZIP with a README and all licence texts. It was started in Windows Sandbox, a Windows without developer tools. **No program has been released.**
* A test of the clock no longer fails now and then; the program was right.

## 2.0.0-r5.6.12 (29 December 2026)
Corrections from a day of tests with the real charger (r5.6.11 and r5.6.12):
* A change asked for while the app is talking to the charger is sent at once instead of up to ten seconds later.
* The charger sometimes leaves a question unanswered. The app asks once more before it gives up; the command itself is still sent only once.
* After a change between Cloud and Bluetooth the app says *connecting* until the first reading.
* The question before an upload names only the picture that is really replaced.
* A setup that a wrong Wi-Fi password stopped leaves an entry in the UGREEN account. It is listed under *Devices* as *Setup not finished* and can be removed there.

## 2.0.0-r5.6.10 (28 December 2026)
* **Failures are told:** settings that cannot be saved or read, a CSV recording that stops, a sign-in that is not kept, a refused change of the connection, and an app that cannot start.
* **Charging mode:** every change ends in a clear result, which stays until the next change or until it is dismissed.
* **Cloud:** after an error of the network or the service the connection is recognised again. Before, changes were refused until the app was started again.
* The clock of the charger is set again after an interrupted attempt.
* Errors of the Cloud are explained in words, with a next step.
* Settings that cannot be read are never overwritten.

## 2.0.0-r5.6.9 (27 December 2026)
* **Flyout:** a larger graph, and one menu for style and colours.
* New installations start with the dark theme, a green accent and Rainbow graphs. Existing settings are kept.
* Delayed, paused, offline and connecting states are named the same way in the Overview and the Flyout; old values are marked as last known.
* **Bluetooth check:** visible progress and a clear result in the Overview, the Flyout and *Devices*. Missing readings are shaded neutrally in the graphs.
* **Setup:** new window for connecting or pairing a charger, used to pair a factory-reset charger. A setup that stops says how far it got and what to do next.
* **Wallpapers:** own illustrations of the built-in wallpapers.
* Marks for a change between Cloud and Bluetooth appear in the graphs when there was one.
* The distributed program needs no Visual C++ runtime and refuses development options.

## 2.0.0-r5.5.0 (25 December 2026)
* **Display & Night Studio:** four workspaces for display, schedule, night and wallpapers.
* The daily schedule can be edited: entries, levels and time zone, with the mouse, in the graph or with the keyboard.
* *Dim clock* really dims the screen at night. It is off until switched on, and the own level comes back in the morning.
* Summary of the last night, and names for custom wallpapers.

## Before
* **r5.4.x:** Appearance Studio; corrections to manual changes, wallpaper replacement and file dialogs.
* **r5.3.x:** new Overview, Flyout and tray menu; history of the connection in the graphs; the simulator.
* **Up to r5.2:** the native application replaces an earlier Python application: protocol, Cloud and Bluetooth engines, setup of new chargers.
