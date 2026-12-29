# Screenshot gallery

All current screenshots of the Rust 2.0 application are rendered with the built-in simulator using synthetic telemetry, a synthetic charger address (`02:00:00:00:07:83`), original wallpaper illustrations and a fixed neutral UTC timestamp (`15 June 2026, 08:30 UTC`). Click any image to open the full-resolution original.

## Overview

<p>
  <a href="screenshots/overview.png">
    <img src="screenshots/overview.png" alt="Overview in dark theme" width="100%">
  </a>
</p>
<p align="center"><em>Overview — dark theme (default, 2120 × 1400).</em></p>

<p>
  <a href="screenshots/overview-light.png">
    <img src="screenshots/overview-light.png" alt="Overview in light theme" width="100%">
  </a>
</p>
<p align="center"><em>Overview — light theme (2120 × 1400).</em></p>

## System tray Flyout

The Flyout is shown at its native portrait proportions (440 × 608 logical, 880 × 1216 captured at 2× scale).

<table>
  <tr>
    <td width="50%" align="center" valign="top">
      <a href="screenshots/flyout.png">
        <img src="screenshots/flyout.png" alt="System tray Flyout in dark theme" width="320">
      </a>
      <br>
      <strong>Flyout — dark theme</strong>
    </td>
    <td width="50%" align="center" valign="top">
      <a href="screenshots/flyout-light.png">
        <img src="screenshots/flyout-light.png" alt="System tray Flyout in light theme" width="320">
      </a>
      <br>
      <strong>Flyout — light theme</strong>
    </td>
  </tr>
</table>

## Dashboard workspaces

All workspace windows share the same 1060 × 700 logical aspect ratio (2120 × 1400 at 2× scale) for consistent side-by-side comparison.

<table>
  <tr>
    <td width="50%" valign="top">
      <a href="screenshots/appearance-studio.png">
        <img src="screenshots/appearance-studio.png" alt="Appearance Studio" width="100%">
      </a>
      <br>
      <strong>Appearance Studio</strong> — Visualisation styles, colour themes, port colours and live Flyout preview.
    </td>
    <td width="50%" valign="top">
      <a href="screenshots/display-night-display.png">
        <img src="screenshots/display-night-display.png" alt="Display controls" width="100%">
      </a>
      <br>
      <strong>Display</strong> — Screen brightness, idle timeout, clock screensaver settings and manual clock sync.
    </td>
  </tr>
  <tr>
    <td width="50%" valign="top">
      <a href="screenshots/display-night-schedule.png">
        <img src="screenshots/display-night-schedule.png" alt="Daily brightness schedule" width="100%">
      </a>
      <br>
      <strong>Brightness schedule</strong> — Editable daily brightness steps, visual curve and time-zone control.
    </td>
    <td width="50%" valign="top">
      <a href="screenshots/display-night-night.png">
        <img src="screenshots/display-night-night.png" alt="Night display and overnight readings" width="100%">
      </a>
      <br>
      <strong>Night mode</strong> — Night window, <em>Dim clock</em> / <em>Screen off</em> modes and overnight polling policy.
    </td>
  </tr>
</table>

<p>
  <a href="screenshots/display-night-wallpapers.png">
    <img src="screenshots/display-night-wallpapers.png" alt="Built-in wallpaper illustrations and custom wallpaper upload" width="100%">
  </a>
</p>
<p align="center"><em>Wallpapers — built-in wallpaper selector (using original illustrations) and custom 560 × 170 upload.</em></p>

## Setup wizard

Both setup dialogs share the same 720 × 536 logical aspect ratio (1440 × 1072 at 2× scale).

<table>
  <tr>
    <td width="50%" valign="top">
      <a href="screenshots/setup-start.png">
        <img src="screenshots/setup-start.png" alt="Setup wizard start screen" width="100%">
      </a>
      <br>
      <strong>Setup: connection choice</strong> — Connect an existing Cloud charger, pair a new or reset charger, or connect directly over Bluetooth.
    </td>
    <td width="50%" valign="top">
      <a href="screenshots/setup-progress.png">
        <img src="screenshots/setup-progress.png" alt="Setup wizard registration progress" width="100%">
      </a>
      <br>
      <strong>Setup: registration progress</strong> — Step-by-step progress while registering a charger and connecting it to Wi-Fi.
    </td>
  </tr>
</table>

## Project evolution (Python generation)

Before the December 2026 Rust + Slint rebuild, X783 Dashboard was developed and used daily as a native-looking Python desktop application (PySide6, pyqtgraph and Bleak) from October to November 2026 (`v1.0.0` through `v1.5.13`). The historic captures below preserve that evolution using synthetic telemetry and the synthetic charger address `C0:FF:EE:12:34:56`. *(Python 1.5.13 used a Windows system tray menu rather than a graphical Flyout window; the compact Flyout was introduced in Rust 2.0.)*

### Early vs. mature Python dashboards

Both dashboards share the same 1240 × 900 proportions. The mature `v1.5.13` capture uses the same 188.4 W four-port Cloud scenario and neutral `08:30 UTC` timestamp as the Rust 2.0 Overview above.

<table>
  <tr>
    <td width="50%" valign="top">
      <a href="screenshots/legacy-python-1.2-dashboard.png">
        <img src="screenshots/legacy-python-1.2-dashboard.png" alt="Early Python X783 Dashboard v1.2.0 showing Bluetooth LE telemetry" width="100%">
      </a>
      <br>
      <strong>Early Python (v1.2.0, October 2026)</strong> — Read-only Bluetooth LE telemetry, 8-port cards, charging-mode display and live power history.
    </td>
    <td width="50%" valign="top">
      <a href="screenshots/legacy-python-1.5-dashboard.png">
        <img src="screenshots/legacy-python-1.5-dashboard.png" alt="Mature Python X783 Dashboard v1.5.13 showing 188.4 W Cloud telemetry" width="100%">
      </a>
      <br>
      <strong>Mature Python (v1.5.13, November 2026)</strong> — Dual Bluetooth/Cloud connectivity, verified charging-mode control, display scheduling and overnight quiet monitoring on the equivalent 188.4 W scenario.
    </td>
  </tr>
</table>

### Mature Python 1.5.13 feature views

<table>
  <tr>
    <td width="460" valign="top">
      <a href="screenshots/legacy-python-1.5-port-details.png">
        <img src="screenshots/legacy-python-1.5-port-details.png" alt="Python 1.5.13 per-port details window for USB-C1 at 100.0 W" width="440">
      </a>
    </td>
    <td valign="top">
      <strong>Per-port details (USB-C1, 100.0 W)</strong>
      <p>Clicking any port card in Python 1.5.13 opened a dedicated detail window showing live voltage, current, negotiated charging protocol, derived session statistics (duration, output energy, average and peak) and a per-port power plot with a 30-second rolling average.</p>
    </td>
  </tr>
</table>

<table>
  <tr>
    <td width="50%" valign="top">
      <a href="screenshots/legacy-python-1.5-display-settings.png">
        <img src="screenshots/legacy-python-1.5-display-settings.png" alt="Python 1.5.13 Settings Display tab with brightness schedule in UTC" width="100%">
      </a>
      <br>
      <strong>Settings — Display (v1.5.13)</strong> — Manual brightness levels, schedule sync status and editable daily brightness table (shown in UTC).
    </td>
    <td width="50%" valign="top">
      <a href="screenshots/legacy-python-1.5-appearance.png">
        <img src="screenshots/legacy-python-1.5-appearance.png" alt="Python 1.5.13 Settings Appearance and wallpapers tab with 560x170 preview" width="100%">
      </a>
      <br>
      <strong>Settings — Appearance &amp; wallpapers (v1.5.13)</strong> — Live 560 × 170 screen preview with clock overlay and built-in wallpaper selector (no UGREEN artwork bundled).
    </td>
  </tr>
</table>

[Back to README](../README.md)
