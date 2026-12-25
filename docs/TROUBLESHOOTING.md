# Troubleshooting

"Seen" means observed on the one charger used for development. Yours can behave differently.

## The charger is not found over Bluetooth
1. Close the UGREEN app on every phone. The charger accepts one Bluetooth connection at a time and is invisible while it has one.
2. Go near the charger and check that Bluetooth is on in Windows. Do not pair the charger in Windows.
3. **A charger that is connected to the UGREEN Cloud is only rarely visible over Bluetooth** (seen). Opening its Wi-Fi settings in the UGREEN app made it visible; then close the app and search again. Or use the Cloud connection.
4. Last resort: unplug the charger for half a minute. This interrupts charging.

## The Cloud
| The app says | Meaning |
|---|---|
| Charger offline | UGREEN's servers have no connection to the charger. Look at its Wi-Fi. After a Bluetooth session it sometimes stayed offline (seen); reconnecting its Wi-Fi in the router, or unplugging it for half a minute, brought it back |
| Signed in, but no X783 found | The charger is not registered to this account, or the region is wrong |
| Sign-in refused | E-mail, password or region is wrong |
| Signed in elsewhere | A phone or another program uses the same account. Sign in again |

## Display and night
| | |
|---|---|
| The schedule does nothing | It has to be switched on, and the app has to be running and connected. New entries need *Save schedule* |
| The screen lights up at night | Every reading lights the dark screen for about a minute (seen). Choose *Keep screen dark* |
| The night settings are still there in the morning | The app was closed or offline when the night ended. They are put back as soon as it is connected |
| The clock of the charger is wrong | It drifts when the charger has no Internet (seen). *Sync clock now* sets it |
| *Clock only* does not dim | Dimming has its own switch: *Dim the screen at night* |

## Reporting a problem
*System* has a copy of the diagnostics without known personal data. **Read it before you share it**, and remove addresses, names and identifiers that are left. Version: `x783-app.exe --version`.
