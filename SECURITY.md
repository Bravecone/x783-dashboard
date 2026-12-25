# Security

## Reporting a problem
Please do not open a public issue. Use *Security > Report a vulnerability* of this repository on GitHub if it is offered. If it is not, open an issue that only asks for a private contact and contains no details.

Only the latest version is maintained.

## What belongs here
Problems in this code or its build: commands sent without consent, handling of accounts, tokens, settings and logs, the control pipe, the check of the UGREEN app package.
Problems of the charger, the UGREEN app or the UGREEN Cloud belong to UGREEN.

## How the app protects you
* Bluetooth mode needs no account and contacts no server.
* **Passwords are never stored.** Account and Cloud sessions are stored encrypted for the current Windows user (DPAPI).
* Logs and the diagnostic copy leave out addresses, names, tokens and identifiers as far as they are known to the app. Read them before you share them all the same.
* Only checked commands are sent, only to a charger that identifies itself as an X783. A remote factory reset is always refused in release builds.
* The control pipe accepts only the current Windows user. No administrator rights and no service are needed.

## Known advisory
`rsa` 0.9 is affected by [RUSTSEC-2023-0071](https://rustsec.org/advisories/RUSTSEC-2023-0071) (*Marvin attack*), which leaks a **private** key through timing. The app only encrypts the sign-in with
the **public** key of the server and holds no private RSA key, so the attack does not apply. A stable version with the correction will be used once there is one.
