# Schedule and night

Applies to `2.0.0-r5.5.0` up to `r5.6.9`. Implemented in `x783-core` (`brightness.rs`, `night.rs`, `app_core/display.rs`), defined by `rust/crates/x783-core/tests/display_night.rs`. The page only shows it.
**The app does the work.** The charger stores neither schedule nor night. The app has to be running (the tray is enough) and connected.

## Which brightness applies
One engine decides, the first row that applies wins:

| | What | How long |
|---|---|---|
| 1 | Change made by hand, or elsewhere, **during** the dimmed night | Until the night ends. Without a daily schedule it stays afterwards |
| 2 | Night level (*Dim clock* only) | Inside the night window |
| 3 | Change made by hand, or elsewhere, **before** the night | Until the next scheduled level; a night only interrupts it. Without a schedule, or with *Keep until I resume*, until replaced or resumed |
| 4 | Daily schedule | While it is on |
| 5 | The owner's own level from before the night | Once, after the night, when nothing above applies |

## Daily schedule
* Steps, no fades. Each entry holds until the next one; the last entry of a day holds past midnight.
* 1 to 12 entries with different times, levels 20/40/60/80/100 %. Switched off, it may be empty.
* **Entries and time zone** are a draft until *Save schedule*. The saved schedule stays in control meanwhile, also when another page is opened. The draft is lost when the app is closed. The **switch** acts at once.
* Only the level for *now* is sent. Changes missed while the app was closed, offline or asleep are never made up for.
* Time zone: that of Windows, followed when Windows changes it, or a fixed one. It applies to schedule and night together, and the page says so if the times differ from those of this PC. The time of a report is always that of this PC.
* Summer time: entries and night follow the local clock. A time that does not exist on that day applies an hour later; one that exists twice applies the first time.

## Night
| Choice | What is sent at the start | At the end |
|---|---|---|
| No changes | Nothing | Nothing |
| Dim clock | Clock on, and the night level (20 % unless changed) | Own clock and timeout; level of the schedule, otherwise the own level |
| Clock only (*Dim the screen at night* off) | Clock on | Own clock and timeout |
| Screen off | Clock off, timeout 1 minute | Own clock and timeout. The daily schedule goes on |

* The window is saved as soon as both times are valid and different. The night belongs to the day on which it begins.
* A change of clock or timeout by hand puts the night on hold until it ends, or until *Resume night schedule*.
* Readings can only be reduced with *Screen off*, because only then can the screen be dark:

| Readings | Effect |
|---|---|
| Keep screen dark | None during the night. Brightness steps inside it are sent when readings resume |
| Periodic sampling | One reading per interval. Each can light the screen for about a minute. The estimate is window ÷ interval, rounded down, one minute each |
| Continuous | As during the day. Gaps are still possible |

## Restoration
* The own level, clock and timeout are saved on the PC, with the charger they belong to, **before** the first write of the night.
* After a restart, sleep or lost connection the next connection restores them. If the night ended in the meantime and the charger reports another level than the night level, that is a newer wish: nothing is sent.
* Refused, unanswered and unconfirmed values never become the level to restore.
* At most three attempts per period, spaced 1, 5 and 15 minutes; a new connection is a new chance.

## What the page claims
| Word | Means |
|---|---|
| Reported, *Now* | Read back from the charger over the current connection |
| Last known | Read earlier; there is no connection |
| Confirmed | Acknowledged and read back |
| Expected dark | Timeout and clock are set. The charger cannot report whether the screen is lit |
| Last night | Recorded while the app ran: samples, pauses, lost connection, confirmed changes. Kept in memory only; nothing is known about times in which it did not run |
