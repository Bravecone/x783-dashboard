#Requires -Version 7
<#
.SYNOPSIS
    Captures the native Dashboard's windows for design review: PNG files, contact sheets, an offline
    HTML gallery and a JSON manifest.

.DESCRIPTION
    Renders the real Slint windows offscreen (rust/crates/x783-app/examples/ui_review) with simulated
    readings, in a temporary profile. No window appears, nothing connects to the charger or the Cloud,
    and a running Dashboard is neither stopped nor read.

    This is for looking at the interface. Behaviour and hardware are checked by build_dev.ps1's
    self-test, cargo test and launch_acceptance_test.ps1.

    Output: rust\artifacts\ui-review\<version>-<time>-<profile>\ (ignored by Git).

.EXAMPLE
    pwsh -File .\rust\tools\Capture-UIReview.ps1 -Profile Quick -Open
    One representative capture of every workspace, flyout style and dialog.

.EXAMPLE
    pwsh -File .\rust\tools\Capture-UIReview.ps1 -Profile Full
    All states, themes and window sizes. Includes everything in Quick.

.EXAMPLE
    pwsh -Command ".\rust\tools\Capture-UIReview.ps1 -Profile Custom -Workspace overview -Scenario dynamic,near-capacity -Size minimum,standard,1400x800 -Theme dark,light -Style line,bars"
    Every combination of the selection. With -File, pass a list as one quoted value: 'dark,light'.

.EXAMPLE
    pwsh -File .\rust\tools\Capture-UIReview.ps1 -Profile Full -Only appearance/
    Only the Full captures whose name contains the text.

.EXAMPLE
    pwsh -File .\rust\tools\Capture-UIReview.ps1 -OpenLatest
    Opens the newest gallery without capturing.
#>
[CmdletBinding(DefaultParameterSetName = 'Capture')]
param(
    [Parameter(ParameterSetName = 'Capture', Position = 0)]
    [Alias('Profile')][ValidateSet('Quick', 'Full', 'Custom')][string]$CaptureProfile = 'Quick',
    # overview, appearance, display-night, devices, system, flyout, tray (Custom)
    [Parameter(ParameterSetName = 'Capture')][string[]]$Workspace,
    # Simulator scenarios; "connection-loss+185" plays 185 s on (Custom)
    [Parameter(ParameterSetName = 'Capture')][string[]]$Scenario,
    # minimum, standard, wide, maximised or a logical size such as 1400x800 (Custom)
    [Parameter(ParameterSetName = 'Capture')][string[]]$Size,
    [Parameter(ParameterSetName = 'Capture')][string[]]$Theme,
    # line, pixel, bars; for the flyout precision, pixel, oscilloscope, radial, minimal (Custom)
    [Parameter(ParameterSetName = 'Capture')][string[]]$Style,
    [Parameter(ParameterSetName = 'Capture')][string]$Only,
    # 1.0 to 2.5. Default: the primary display's scaling
    [Parameter(ParameterSetName = 'Capture')][double]$Scale,
    # Logical size used for "maximised". Default: the primary display's work area
    [Parameter(ParameterSetName = 'Capture')][string]$MaximisedSize,
    [Parameter(ParameterSetName = 'Capture')][ValidateRange(1, 5000)][int]$Limit = 250,
    [Parameter(ParameterSetName = 'Capture')][switch]$NoBuild,
    # Print the names of the selected captures and stop
    [Parameter(ParameterSetName = 'Capture')][switch]$List,
    [Parameter(ParameterSetName = 'Capture')][switch]$Open,
    [Parameter(ParameterSetName = 'OpenLatest', Mandatory)][switch]$OpenLatest,
    # Rebuild the sheets, gallery and summary of an existing run, e.g. after editing its observations.json
    [Parameter(ParameterSetName = 'Rebuild', Mandatory)][string]$Rebuild
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

$rust = Split-Path $PSScriptRoot -Parent
$repo = Split-Path $rust -Parent
$root = Join-Path $rust 'artifacts\ui-review'
$template = Join-Path $PSScriptRoot 'ui-review\gallery.html'

function Get-PrimaryDisplay {
    if (-not ('UiReviewDisplay' -as [type])) {
        Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class UiReviewDisplay {
    [StructLayout(LayoutKind.Sequential)] public struct Rect { public int L, T, R, B; }
    [StructLayout(LayoutKind.Sequential)] public struct Info { public int Size; public Rect Monitor, Work; public uint Flags; }
    [DllImport("user32.dll")] static extern IntPtr SetThreadDpiAwarenessContext(IntPtr c);
    [DllImport("user32.dll")] static extern IntPtr MonitorFromPoint(long p, uint f);
    [DllImport("user32.dll")] static extern bool GetMonitorInfo(IntPtr m, ref Info i);
    [DllImport("shcore.dll")] static extern int GetDpiForMonitor(IntPtr m, int t, out uint x, out uint y);
    public static int[] Read() {
        IntPtr old = SetThreadDpiAwarenessContext(new IntPtr(-4));
        try {
            IntPtr m = MonitorFromPoint(0, 1);
            Info i = new Info(); i.Size = Marshal.SizeOf(i);
            uint x, y;
            if (!GetMonitorInfo(m, ref i) || GetDpiForMonitor(m, 0, out x, out y) != 0) return null;
            return new int[] { i.Monitor.R - i.Monitor.L, i.Monitor.B - i.Monitor.T, i.Work.R - i.Work.L, i.Work.B - i.Work.T, (int)x };
        } finally { SetThreadDpiAwarenessContext(old); }
    }
}
'@
    }
    $d = [UiReviewDisplay]::Read()
    if (-not $d) { return $null }
    [pscustomobject]@{ Width = $d[0]; Height = $d[1]; WorkWidth = $d[2]; WorkHeight = $d[3]; Dpi = $d[4]; Scale = $d[4] / 96 }
}

# Contact sheets and gallery thumbnails, one workspace per thread.
function New-ReviewImages([string]$RunDir, [object[]]$Captures) {
    Add-Type -AssemblyName System.Drawing.Common
    $sheets = Join-Path $RunDir 'contact-sheets'
    $null = New-Item -ItemType Directory -Force $sheets
    Get-ChildItem $sheets -Filter '*.png' | Remove-Item
    # Looked up once: several threads asking at the same moment can get an empty list
    $jpeg = [Drawing.Imaging.ImageCodecInfo]::GetImageEncoders() | Where-Object MimeType -EQ 'image/jpeg'
    if (-not $jpeg) { throw 'Windows reports no JPEG encoder.' }
    $Captures | Where-Object ok | Group-Object workspace | ForEach-Object -ThrottleLimit 4 -Parallel {
        $ErrorActionPreference = 'Stop'
        $items = @($_.Group); $name = $_.Name
        $cols, $rowsMax, $cellW, $imgH = switch ($name) {
            { $_ -in 'flyout', 'tray' } { 5, 3, 470, 620 }
            'dialogs' { 4, 4, 600, 550 }
            default { 3, 4, 800, 540 }
        }
        $perSheet = $cols * $rowsMax
        $capH = 50; $gap = 18; $head = 56
        $bold = [Drawing.Font]::new('Segoe UI', 15, 'Bold', 'Pixel')
        $small = [Drawing.Font]::new('Segoe UI', 13, 'Regular', 'Pixel')
        $big = [Drawing.Font]::new('Segoe UI', 24, 'Bold', 'Pixel')
        $quiet = [Drawing.SolidBrush]::new([Drawing.Color]::FromArgb(90, 98, 110))
        $line = [Drawing.StringFormat]::new([Drawing.StringFormatFlags]::NoWrap); $line.Trimming = 'EllipsisCharacter'
        $jpeg = $using:jpeg
        $quality = [Drawing.Imaging.EncoderParameters]::new(1)
        $quality.Param[0] = [Drawing.Imaging.EncoderParameter]::new([Drawing.Imaging.Encoder]::Quality, [long]82)
        $pages = [math]::Ceiling($items.Count / $perSheet)
        for ($page = 0; $page -lt $pages; $page++) {
            $part = @($items | Select-Object -Skip ($page * $perSheet) -First $perSheet)
            $rows = [math]::Ceiling($part.Count / $cols)
            $sheet = [Drawing.Bitmap]::new($gap + $cols * ($cellW + $gap), $head + $rows * ($imgH + $capH + $gap))
            $g = [Drawing.Graphics]::FromImage($sheet)
            $g.InterpolationMode = 'HighQualityBicubic'; $g.PixelOffsetMode = 'HighQuality'; $g.TextRenderingHint = 'AntiAliasGridFit'
            $g.Clear([Drawing.Color]::FromArgb(222, 225, 230))
            $g.DrawString("$name  $($page + 1)/$pages", $big, [Drawing.Brushes]::Black, $gap, 14)
            for ($i = 0; $i -lt $part.Count; $i++) {
                $c = $part[$i]
                $x = $gap + ($i % $cols) * ($cellW + $gap)
                $y = $head + [math]::Floor($i / $cols) * ($imgH + $capH + $gap)
                $img = [Drawing.Image]::FromFile((Join-Path $using:RunDir $c.file))
                try {
                    # Never enlarge beyond the logical size
                    $k = [math]::Min([math]::Min($cellW / $img.Width, $imgH / $img.Height), 1)
                    $g.DrawImage($img, [Drawing.Rectangle]::new($x, $y + $capH, $img.Width * $k, $img.Height * $k))
                    $tk = [math]::Min([math]::Min(560 / $img.Width, 420 / $img.Height), 1)
                    $thumb = [Drawing.Bitmap]::new([int][math]::Max(1, $img.Width * $tk), [int][math]::Max(1, $img.Height * $tk))
                    $tg = [Drawing.Graphics]::FromImage($thumb)
                    $tg.InterpolationMode = 'HighQualityBicubic'; $tg.PixelOffsetMode = 'HighQuality'
                    $tg.DrawImage($img, 0, 0, $thumb.Width, $thumb.Height)
                    $ms = [IO.MemoryStream]::new()
                    $thumb.Save($ms, $jpeg, $quality)
                    [pscustomobject]@{ Kind = 'thumb'; Id = $c.id; Data = 'data:image/jpeg;base64,' + [Convert]::ToBase64String($ms.ToArray()) }
                    $tg.Dispose(); $thumb.Dispose(); $ms.Dispose()
                } finally { $img.Dispose() }
                $w = $c.window
                $g.DrawString($c.title, $bold, [Drawing.Brushes]::Black, [Drawing.RectangleF]::new($x, $y + 6, $cellW, 20), $line)
                $detail = "$($c.id.Split('/')[1])  |  $($c.scenario)  |  $($w.logical -join 'x') at $([int]($w.scale * 100)) %"
                $g.DrawString($detail, $small, $quiet, [Drawing.RectangleF]::new($x, $y + 27, $cellW, 18), $line)
            }
            $g.Dispose()
            $file = if ($pages -gt 1) { "$name-$($page + 1).png" } else { "$name.png" }
            $sheet.Save((Join-Path $using:sheets $file), [Drawing.Imaging.ImageFormat]::Png)
            $sheet.Dispose()
            [pscustomobject]@{ Kind = 'sheet'; Id = $file; Data = $name }
        }
    }
}

function Write-Review([string]$RunDir) {
    $manifest = Get-Content (Join-Path $RunDir 'manifest.json') -Raw | ConvertFrom-Json
    $captures = @($manifest.captures)
    $obsFile = Join-Path $RunDir 'observations.json'
    $observations = @(if (Test-Path $obsFile) { Get-Content $obsFile -Raw | ConvertFrom-Json })
    foreach ($o in $observations) {
        foreach ($id in $o.captures) {
            if ($id -notin $captures.id) { throw "observations.json names an unknown capture: $id" }
        }
    }
    $images = @(New-ReviewImages $RunDir $captures)
    $thumbs = @{}
    $images | Where-Object Kind -EQ thumb | ForEach-Object { $thumbs[$_.Id] = $_.Data }
    $sheetNames = @($images | Where-Object Kind -EQ sheet | ForEach-Object Id | Sort-Object)

    $data = @{ run = $manifest.run; captures = $captures; observations = $observations; thumbs = $thumbs; sheets = $sheetNames } |
        ConvertTo-Json -Depth 12 -Compress -EscapeHandling EscapeHtml
    $html = (Get-Content $template -Raw).Replace('"@DATA@"', $data)
    Set-Content (Join-Path $RunDir 'index.html') $html -Encoding utf8NoBOM

    $run = $manifest.run
    $failed = @($captures | Where-Object { -not $_.ok })
    $md = [Collections.Generic.List[string]]::new()
    $md.Add("# UI review captures: $($run.app_version), $($run.profile)")
    $md.Add('')
    $md.Add("* Taken $($run.taken_utc) from commit ``$($run.commit)``$($run.uncommitted_changes ? ' with uncommitted changes' : '').")
    $md.Add("* Captures: $($run.succeeded) succeeded, $($run.failed) failed.")
    $md.Add("* Rendered at $([int]($run.scale * 100)) % scaling unless the name ends in another value. Sizes are logical window contents, without the Windows title bar.")
    $md.Add('* All readings, names, addresses and wallpapers are synthetic.')
    $md.Add('')
    $md.Add('| Workspace | Captures | Failed | With automatic findings |')
    $md.Add('|---|---|---|---|')
    foreach ($g in $captures | Group-Object workspace) {
        $flagged = @($g.Group | Where-Object { $_.ok -and @($_.issues).Count }).Count
        $md.Add("| $($g.Name) | $($g.Count) | $(@($g.Group | Where-Object { -not $_.ok }).Count) | $flagged |")
    }
    if ($failed) {
        $md.Add(''); $md.Add('## Failed captures'); $md.Add('')
        $failed | ForEach-Object { $md.Add("* ``$($_.id)``: $($_.error)") }
    }
    if ($observations) {
        $md.Add(''); $md.Add('## Observations from looking at the captures')
        foreach ($g in $observations | Group-Object area) {
            $md.Add(''); $md.Add("### $($g.Name)"); $md.Add('')
            foreach ($o in $g.Group) {
                $names = ($o.captures | ForEach-Object { '`' + $_ + '`' }) -join ', '
                $md.Add("* **$($o.title)** ($($o.kind)). $($o.detail) See $names.")
            }
        }
    }
    $auto = @($captures | Where-Object { $_.ok -and @($_.issues).Count })
    if ($auto) {
        $md.Add(''); $md.Add('## Automatic findings'); $md.Add('')
        $auto | ForEach-Object { $c = $_; $c.issues | ForEach-Object { $md.Add("* ``$($c.id)``: $_") } }
    }
    $md.Add(''); $md.Add('## Limits'); $md.Add('')
    @(
        'The Windows title bar, window shadow, native colour picker and file dialog are drawn by Windows and are not captured.'
        'Tooltips and menus are drawn by the application and are captured. The tray icon is exported from the drawing code, not photographed in the taskbar.'
        'Captures marked "synthetic state" set account, Bluetooth or recovery values directly on the window, because the simulator has no account or radio. They show layout, not logic.'
        'Automatic findings cover overflow, hidden height and resizing. Overlapping or cut-off text inside a card has to be judged by eye.'
    ) | ForEach-Object { $md.Add("* $_") }
    Set-Content (Join-Path $RunDir 'SUMMARY.md') $md -Encoding utf8NoBOM
}

function Open-Gallery([string]$RunDir) {
    Start-Process (Join-Path $RunDir 'index.html')
}

if ($OpenLatest) {
    $latest = Get-ChildItem $root -Directory -ErrorAction Ignore | Where-Object { Test-Path (Join-Path $_ 'index.html') } |
        Sort-Object CreationTime | Select-Object -Last 1
    if (-not $latest) { throw "No finished UI review below $root." }
    Open-Gallery $latest.FullName
    Write-Host "Opened $($latest.FullName)\index.html"
    return
}
if ($Rebuild) {
    $dir = (Resolve-Path $Rebuild).Path
    Write-Review $dir
    Write-Host "Rebuilt $dir\index.html"
    return
}

if ($CaptureProfile -ne 'Custom' -and ($Workspace -or $Scenario -or $Size -or $Theme -or $Style)) {
    throw '-Workspace, -Scenario, -Size, -Theme and -Style need -Profile Custom. Use -Only to narrow Quick or Full.'
}
$display = Get-PrimaryDisplay
if (-not $Scale) { $Scale = $display ? [math]::Clamp($display.Scale, 1, 2.5) : 1 }
if (-not $MaximisedSize) {
    # 32 logical pixels are the title bar
    $MaximisedSize = $display ? "$([int]($display.WorkWidth / $Scale))x$([int]($display.WorkHeight / $Scale) - 32)" : '1920x1000'
}

# cargo has to run inside the repository to find the pinned toolchain
Push-Location $rust
try {
    if (-not $NoBuild) {
        Write-Host 'Building the capture tool (the first build takes several minutes)...'
        cargo build --profile ui-review -p x783-app --features simulator --example ui_review
        if ($LASTEXITCODE) { throw 'The capture tool did not build.' }
    }
    $exe = Join-Path $rust 'target\ui-review\examples\ui_review.exe'
    if (-not (Test-Path $exe)) { throw 'The capture tool is not built. Run again without -NoBuild.' }

    $inv = [cultureinfo]::InvariantCulture
    $argv = @('--profile', $CaptureProfile.ToLower(), '--scale', $Scale.ToString($inv), '--max-size', $MaximisedSize, '--limit', "$Limit")
    @{ '--workspaces' = $Workspace; '--scenarios' = $Scenario; '--sizes' = $Size; '--themes' = $Theme; '--styles' = $Style }.GetEnumerator() |
        Where-Object Value | ForEach-Object { $argv += $_.Key, ($_.Value -join ',') }
    if ($Only) { $argv += '--only', $Only }
    $selected = @(& $exe @argv --list)
    if ($LASTEXITCODE) { throw 'Nothing was captured, see the message above.' }
    if ($List) { $selected; return }

    $version = [regex]::Match((Get-Content 'crates\x783-app\src\buildinfo.rs' -Raw), 'APP_VERSION: &str = "([^"]+)"').Groups[1].Value
    $run = Join-Path $root "$version-$(Get-Date -Format 'yyyyMMdd-HHmmss')-$($CaptureProfile.ToLower())"
    $null = New-Item -ItemType Directory $run
    $clock = [Diagnostics.Stopwatch]::StartNew()
    & $exe @argv --out $run
    $code = $LASTEXITCODE
    $raw = Join-Path $run 'captures.json'
    if (-not (Test-Path $raw)) { throw "The capture tool stopped with exit code $code before it finished. Partial images: $run" }

    $doc = Get-Content $raw -Raw | ConvertFrom-Json
    $ok = @($doc.captures | Where-Object ok).Count
    $manifest = [ordered]@{
        schema   = 1
        run      = [ordered]@{
            app_version         = $doc.app_version
            source_digest       = $doc.source_digest
            commit              = (git -C $repo rev-parse --short=12 HEAD)
            uncommitted_changes = [bool](git -C $repo status --porcelain -- rust)
            taken_utc           = [datetime]::UtcNow.ToString('yyyy-MM-dd HH:mm', $inv)
            profile             = $CaptureProfile
            only                = $Only
            scale               = $Scale
            dpi                 = [int](96 * $Scale)
            maximised_logical   = $MaximisedSize
            display             = $display ? [ordered]@{ physical = @($display.Width, $display.Height); work_area = @($display.WorkWidth, $display.WorkHeight); dpi = $display.Dpi } : $null
            renderer            = $doc.renderer
            succeeded           = $ok
            failed              = @($doc.captures).Count - $ok
        }
        captures = $doc.captures
    }
    $manifest | ConvertTo-Json -Depth 12 | Set-Content (Join-Path $run 'manifest.json') -Encoding utf8NoBOM
    Remove-Item $raw
    Write-Host 'Building contact sheets and gallery...'
    Write-Review $run
    Write-Host ''
    Write-Host "Captures : $ok succeeded, $($manifest.run.failed) failed in $([int]$clock.Elapsed.TotalSeconds) s"
    Write-Host "Folder   : $run"
    Write-Host "Gallery  : pwsh -File .\rust\tools\Capture-UIReview.ps1 -OpenLatest"
    if ($Open) { Open-Gallery $run }
    if ($code) { exit 1 }
} finally {
    Pop-Location
}
