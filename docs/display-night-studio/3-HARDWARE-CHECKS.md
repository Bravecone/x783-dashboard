# Hardware acceptance of r5.5.0

**Not run.** r5.5.0 was accepted for development use on 2026-12-25 without these checks. It was only tested with simulated chargers, and no simulated result counts here. Run with the owner's word; note what the **screen** shows, because the app cannot know it.

**Before:** keep `settings.json`, note brightness, timeout, clock and wallpaper. **After:** put them back.

| # | Check | Expected |
|---|---|---|
| 1 | Connect, open all four workspaces | Reported values are those on the charger; nothing is written |
| 2 | Brightness, timeout, clock on/off, 12/24-hour, position | Each is confirmed in its own card and visible on the screen |
| 3 | *Sync clock now* | Confirmed, the time on the screen is right |
| 4 | Schedule with an entry 2 minutes ahead | Level changes within a few seconds of the time |
| 5 | Change by hand, then *Resume schedule* | Note names the end of the change; the schedule level returns |
| 6 | *Clock only* over the start of a short window | Clock stays on, brightness is not touched |
| 7 | *Dim clock* over a short window, schedule off | 20 % at the start, own level at the end |
| 8 | The same, app closed before the end and started after it | Own level, clock and timeout restored after connecting |
| 9 | The same, brightness changed on the phone during the night | The change stays until the night ends, then the own level or the schedule applies |
| 10 | *Screen off* with *Keep screen dark* | Dark after about a minute, stays dark; readings, clock and timeout return |
| 11 | *Periodic sampling*, 5 minutes | Screen lights about a minute per sample |
| 12 | One whole night, then *Last night* | Summary agrees with what was seen |
| 13 | Built-in wallpaper, and back | *Requested* first, *Active* after the charger's report |
| 14 | Custom upload and replacement (Cloud; replaces the stored picture) | Asked before anything is sent; the page names the picture that is replaced |
| 15 | Bluetooth: 1, 2, 4 and 7 again | As over the Cloud. Upload is not offered |
| 16 | 60 minutes with the page open | No additional queries in the activity log compared with r5.4.2 |
