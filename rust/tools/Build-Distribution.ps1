#Requires -Version 7
<#
.SYNOPSIS
    Builds x783-app.exe for use on other PCs, without the folders and names of the PC that builds it.
.DESCRIPTION
    A plain "cargo build" writes source paths such as C:\Users\<name>\.cargo\... into the program. This build replaces them,
    then searches the finished file. If a private path or name or the telemetry simulator is inside, the file is deleted and
    the build fails. The C runtime is linked in, because a new Windows does not have VCRUNTIME140.dll; that, the version data
    and the refusal of the options for development are checked as well.
    Output: rust\target\distribution\x86_64-pc-windows-msvc\release\x783-app.exe. It is started only to see it refuse the options for development. Nothing is installed or uploaded.
#>
param([string[]]$Forbidden = @(), [int]$Jobs = 0)
$ErrorActionPreference = 'Stop'
$rust = Split-Path $PSScriptRoot; $repo = Split-Path $rust
$cargoHome = $env:CARGO_HOME ? $env:CARGO_HOME : "$env:USERPROFILE\.cargo"
# Not part of the export: only the development repository has it, and its programs carry an app id with a personal name
if (Test-Path "$repo\publication\export.py") { throw 'Build programs for other people from the export: publication/export.py --dest <folder>, then this script in that folder.' }
Push-Location $rust
try {
    $sysroot = rustc --print sysroot; if ($LASTEXITCODE) { throw 'rustc was not found' }
    # The last match wins, so the most general folder comes first
    $map = @("$env:USERPROFILE=home", "$sysroot=rust", "$cargoHome=cargo", "$repo=x783-dashboard")
    $env:CARGO_ENCODED_RUSTFLAGS = (@('-Ctarget-feature=+crt-static') + @($map | ForEach-Object { "--remap-path-prefix=$_" })) -join [char]0x1f
    $more = $Jobs ? @('-j', "$Jobs") : @()
    cargo build --release --locked -p x783-app --target x86_64-pc-windows-msvc --target-dir target\distribution @more; if ($LASTEXITCODE) { throw 'The build failed' }
} finally { Remove-Item Env:CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue; Pop-Location }

$exe = "$rust\target\distribution\x86_64-pc-windows-msvc\release\x783-app.exe"
$bytes = [IO.File]::ReadAllBytes($exe)
$text = [Text.Encoding]::Latin1.GetString($bytes)
$texts = @($text, $text.Replace("`0", ''))   # the second one finds UTF-16
# Only the simulator contains these; the texts of the interface are the same in every build
if ($texts | Where-Object { $_.Contains('Simulated charger') -or $_.Contains('02:00:00:00:07:83') }) { Remove-Item $exe; throw 'The program contains the telemetry simulator. It was deleted.' }
$private = @($env:USERPROFILE, $repo, $cargoHome, $env:COMPUTERNAME) + $Forbidden | Where-Object { $_ -and $_.Length -ge 4 }
$hits = 0
foreach ($t in $texts) {
    foreach ($p in $private) { foreach ($form in $p, $p.Replace('\', '/'), $p.Replace('\', '\\')) { if ($t.Contains($form, 'OrdinalIgnoreCase')) { $hits++ } } }
    $hits += [regex]::Matches($t, '(?i)[a-z]:[\\/]+users[\\/]+(?!test[\\/])[^\\/\s]').Count
}
if ($hits) { Remove-Item $exe; throw "The program still contains $hits private path(s) or name(s). It was deleted." }
if ($texts | Where-Object { $_ -match '(?i)vcruntime\d+\.dll|msvcp\d+\.dll' }) { Remove-Item $exe; throw 'The program needs the Visual C++ runtime, which many PCs do not have. It was deleted.' }
$info = (Get-Item $exe).VersionInfo
if ($info.CompanyName -ne 'X783 Dashboard Project' -or -not $info.ProductVersion -or $info.LegalCopyright -notmatch 'Bravecone') { Remove-Item $exe; throw 'The program has no version data. It was deleted.' }
foreach ($option in '--demo', '--sim-speed', '--bench-live', '--production-settings', '--quit-after') {
    $p = Start-Process $exe -ArgumentList $option, '1' -PassThru -WindowStyle Hidden
    if (-not $p.WaitForExit(10000)) { $p.Kill(); Remove-Item $exe; throw "The program started with $option. It was stopped and deleted." }
    if ($p.ExitCode -ne 1) { Remove-Item $exe; throw "The program did not refuse $option. It was deleted." }
}
"Version $($info.ProductVersion), $($info.CompanyName). No private path or name, no simulator, no option for development, no Visual C++ runtime needed.`n$exe`nSHA-256 $((Get-FileHash $exe).Hash)"
