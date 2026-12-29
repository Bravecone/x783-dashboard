# Contributing

Bug reports and code contributions are welcome. By submitting a code contribution, you agree to license it under the project’s [MIT License](LICENSE.txt). Submit only work you have the right to contribute. Third-party material remains subject to its original licence.

## Rules
* **Never send unverified commands to a charger.** A new command needs evidence of the exact bytes, an acknowledgement and a read-back, on hardware you own. Firmware updates and commands that change port power directly are out of scope.
* A command is sent once. It is never repeated blindly, and an unknown result is shown as unknown.
* **A failure is told to the user:** what happened, why if it is known, and what to do. Never fail silently and never guess a reason.
* The app never uses Bluetooth in Cloud mode and never switches the connection on its own.
* **No personal data:** no Bluetooth addresses, account data, Cloud identifiers, Wi-Fi names, logs or recordings. Tests use made-up addresses such as `C0:FF:EE:12:34:56`.
* **Do not identify anybody:** no real names, places, time zones or times of use in source, tests and pictures. Pictures show the simulator, in UTC.
* **Nothing that belongs to UGREEN:** no app packages, firmware, extracted files, keys, pictures or wallpapers.
* Say what a statement is based on: seen on the charger, confirmed by read-back, simulated, or assumed.

## Before you propose a change
Run the checks in [Building from source](docs/BUILDING.md#verification-and-tests). Add a test for every change of behaviour. For the interface, look at 100 % and 150 % scaling and the smallest window (920 x 620);
`rust/tools/Capture-UIReview.ps1` makes pictures of all states without a charger.

Security problems: [SECURITY.md](SECURITY.md), not a public issue.
