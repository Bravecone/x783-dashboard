# Architecture

One Windows program, six crates in `rust/crates`.

```
x783-app          windows, tray, simulator, self-test (Slint, drawn by the CPU)
 ├─ x783-cloud       UGREEN account, gateway, Cloud monitoring, wallpapers
 ├─ x783-ble         Bluetooth LE through the Windows API
 ├─ x783-onboarding  setting up a new charger; check of the app package
 └─ x783-core        rules and state: schedule, night, sessions, settings; no interface, no network
     └─ x783-protocol   frames, checksums, allowed commands; no input or output
```

* **`TransportBackend`** (`x783-core/src/transport.rs`) is the common interface of Cloud and Bluetooth. Exactly one of them exists at a time. A change waits until the old connection is really closed.
* **`DisplayCoordinator`** (`x783-core/src/app_core/display.rs`) is the only place that decides what is sent to the screen: [schedule and night](display-night-studio/1-BEHAVIOUR.md).
* **`AppController`** (`x783-app/src/state.rs`) connects the core with the windows. Windows are created when they are opened and removed when they are closed.
* **Settings** are a JSON file. Sessions are encrypted with Windows DPAPI. The history is kept in memory; CSV recording is optional.

## Rules for changes on the charger
1. Only commands from the list in `x783-protocol/src/commands.rs`, only to an identified X783.
2. One at a time, sent once: acknowledgement, then read-back. Otherwise the result is *refused*, *unanswered* or *not confirmed*, and nothing is repeated.
3. Values of the owner are saved before the first automatic change.
4. A remote factory reset is refused in release builds.
5. Setting up a charger is recorded in a journal that only grows, so an interrupted setup never repeats an uncertain step.

## The value from the UGREEN app
Setting up a new charger uses an encrypted Bluetooth session. One value that it needs is part of the official UGREEN app. This repository **does not contain** it, nor any other file or key of UGREEN.
`x783-onboarding` reads it on the user's PC from a package whose signature and hashes it knows. Monitoring and all display functions work without it.

## Tests
`rust/golden` holds test vectors made with the earlier Python application, which is not part of this repository. Comments that name `desktop/…`, `onboarding/…`, `notes/…`, `analysis/…`, `build_dev.ps1` or `launch_acceptance_test.ps1` refer to it, to private notes and to private tools; nothing of it is needed. All identifiers in tests are made up, and so are times and time zones. A few frames recorded from one charger are kept because they prove the layout; they contain no time, address or account.
`x783-app/src/sim.rs` is the simulator; release builds contain it only with the feature `simulator`.
