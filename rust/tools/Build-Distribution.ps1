#Requires -Version 7
<#
.SYNOPSIS
    Builds x783-app.exe for use on other PCs, without the folders and names of the PC that builds it.
.DESCRIPTION
    A plain "cargo build" writes source paths such as C:\Users\<name>\.cargo\... into the program. This build replaces them,
    then searches the finished file. If a private path or name is still inside, the file is deleted and the build fails.
    Output: rust\target\distribution\release\x783-app.exe. Nothing is started, installed or uploaded.
#>
param([string[]]$Forbidden = @(), [int]$Jobs = 0)
$ErrorActionPreference = 'Stop'
$rust = Split-Path $PSScriptRoot; $repo = Split-Path $rust
$cargoHome = $env:CARGO_HOME ? $env:CARGO_HOME : "$env:USERPROFILE\.cargo"
Push-Location $rust
try {
    $sysroot = rustc --print sysroot; if ($LASTEXITCODE) { throw 'rustc was not found' }
    # The last match wins, so the most general folder comes first
    $map = @("$env:USERPROFILE=home", "$sysroot=rust", "$cargoHome=cargo", "$repo=x783-dashboard")
    $env:CARGO_ENCODED_RUSTFLAGS = ($map | ForEach-Object { "--remap-path-prefix=$_" }) -join [char]0x1f
    $more = $Jobs ? @('-j', "$Jobs") : @()
    cargo build --release --locked -p x783-app --target-dir target\distribution @more; if ($LASTEXITCODE) { throw 'The build failed' }
} finally { Remove-Item Env:CARGO_ENCODED_RUSTFLAGS -ErrorAction SilentlyContinue; Pop-Location }

$exe = "$rust\target\distribution\release\x783-app.exe"
$bytes = [IO.File]::ReadAllBytes($exe)
$text = [Text.Encoding]::Latin1.GetString($bytes)
$texts = @($text, $text.Replace("`0", ''))   # the second one finds UTF-16
$private = @($env:USERPROFILE, $repo, $cargoHome, $env:COMPUTERNAME) + $Forbidden | Where-Object { $_ -and $_.Length -ge 4 }
$hits = 0
foreach ($t in $texts) {
    foreach ($p in $private) { foreach ($form in $p, $p.Replace('\', '/'), $p.Replace('\', '\\')) { if ($t.Contains($form, 'OrdinalIgnoreCase')) { $hits++ } } }
    $hits += [regex]::Matches($t, '(?i)[a-z]:[\\/]+users[\\/]+(?!test[\\/])[^\\/\s]').Count
}
if ($hits) { Remove-Item $exe; throw "The program still contains $hits private path(s) or name(s). It was deleted." }
"No private path or name inside.`n$exe`nSHA-256 $((Get-FileHash $exe).Hash)"
