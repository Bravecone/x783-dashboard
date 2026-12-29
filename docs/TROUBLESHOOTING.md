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
| Setup not finished (under *Devices*) | A setup stopped after the charger was entered in your account, for example because of a wrong Wi-Fi password. *Remove* the entry, then set the charger up again |
| Signed in, but no X783 found | The charger is not registered to this account, or the region is wrong |
| The e-mail address or the password is wrong | Also possible: the wrong region |
| UGREEN Cloud could not be reached, or did not answer in time | Your internet connection, or UGREEN's servers. The app keeps trying by itself |
| Signed in elsewhere | A phone or another program uses the same account. Sign in again |

## Display and night
| | |
|---|---|
| The schedule does nothing | It has to be switched on, and the app has to be running and connected. New entries need *Save schedule* |
| The screen lights up at night | Every reading lights the dark screen for about a minute (seen). Choose *Keep screen dark* |
| The night settings are still there in the morning | The app was closed or offline when the night ended. They are put back as soon as it is connected |
| The clock of the charger is wrong | It drifts when the charger has no Internet (seen). *Sync clock now* sets it |
| *Clock only* does not dim | Dimming has its own switch: *Dim the screen at night* |

## A change does not work
| The app says | Meaning |
|---|---|
| Refused by the charger | The charger answered and did not accept the change |
| No answer, not confirmed, or unable to verify | The change was sent, but nothing confirmed it. It is not sent again; the next reading shows whether it was applied |
| Not sent | Nothing reached the charger, for example because there is no connection. Make the change again once it is connected |
| Not available now | The function cannot be used at the moment, and the page says why |

## Notices at the top of the window
| The app says | What to do |
|---|---|
| Settings could not be saved | The reason stands behind it, for example a full disk. *Try again* when it is solved. Until then changes are lost when the app is closed |
| The settings could not be read and were set back | A copy lies in the settings folder. **Do not reset the charger:** it is still registered. *Connect a charger you already use* |
| The settings could not be read, nothing is saved now | Another program is using the file. Close it, for example a backup, and start the app again |
| CSV recording stopped | The folder cannot be written. Recording goes on by itself when that is over, and the app says which time is missing |
| The app ended unexpectedly or could not start last time | *Open folder* shows a short report, `previous-failure.txt` |

## Reporting a problem
*System* has a copy of the diagnostics without known personal data. **Read it before you share it**, and remove addresses, names and identifiers that are left. Version: `x783-app.exe --version`.
