#Requires -Version 7
<#
.SYNOPSIS
    Puts the program of Build-Distribution.ps1 into a portable ZIP, with README.txt and the licence texts of all components.
.DESCRIPTION
    Run Build-Distribution.ps1 first. LICENSES.txt is made from the packages in rust\Cargo.lock that can be part of the program.
    The build fails if a component has neither a licence text of its own nor one of the common texts below it.
    While the project has no LICENSE file, the ZIP is named "not-for-distribution".
    Output: rust\target\package\. The same input gives the same ZIP. Nothing is installed, started or uploaded.
#>
param([string]$Exe, [string[]]$Forbidden = @())
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
$rust = Split-Path $PSScriptRoot; $repo = Split-Path $rust
$target = 'x86_64-pc-windows-msvc'
if (-not $Exe) { $Exe = "$rust\target\distribution\$target\release\x783-app.exe" }
if (-not (Test-Path $Exe)) { throw 'There is no program. Run Build-Distribution.ps1 first.' }
$version = (Get-Item $Exe).VersionInfo.ProductVersion
$source = [regex]::Match((Get-Content "$rust\crates\x783-app\src\buildinfo.rs" -Raw), 'APP_VERSION: &str = "([^"]+)"').Groups[1].Value
if ($version -ne $source) { throw "The program is $version, the source is $source. Build it again." }

# ---------------------------------------------------------------- the packages that can be part of the program
Push-Location $rust
try {
    $meta = cargo metadata --locked --offline --format-version 1 --filter-platform $target | ConvertFrom-Json -AsHashtable
    if ($LASTEXITCODE) { throw 'cargo metadata failed' }
    $sysroot = rustc --print sysroot; $rustc = rustc --version
} finally { Pop-Location }
$nodes = @{}; foreach ($n in $meta.resolve.nodes) { $nodes[$n.id] = $n }
$packages = @{}; foreach ($p in $meta.packages) { $packages[$p.id] = $p }
$own = [Collections.Generic.HashSet[string]]::new([string[]]$meta.workspace_members)
$linked = [Collections.Generic.HashSet[string]]::new(); $todo = [Collections.Generic.Queue[string]]::new([string[]]$meta.workspace_members)
while ($todo.Count) {
    foreach ($d in $nodes[$todo.Dequeue()].deps) {
        if (($d.dep_kinds | Where-Object { $null -eq $_.kind }) -and $linked.Add($d.pkg)) { $todo.Enqueue($d.pkg) }
    }
}
$components = @($linked | Where-Object { -not $own.Contains($_) } | ForEach-Object { $packages[$_] } | Sort-Object { $_.name }, { $_.version })

# ---------------------------------------------------------------- their licence texts, each one once
$texts = [ordered]@{}   # text without differences in white space -> text and components
$without = @()
foreach ($c in $components) {
    $folder = Split-Path $c.manifest_path
    $files = @(Get-ChildItem $folder -File | Where-Object Name -match '^(LICEN[CS]E|COPYING|COPYRIGHT|NOTICE|UNLICENSE)') + @(Get-ChildItem "$folder\LICENSES" -File -ErrorAction Ignore)
    if (-not $files) { $without += $c; continue }
    foreach ($f in $files | Sort-Object Name) {
        $text = [IO.File]::ReadAllText($f.FullName).Replace("`r`n", "`n").Trim()
        $key = ($text -replace '\s+', ' ')
        if (-not $texts.Contains($key)) { $texts[$key] = @{ text = $text; of = [Collections.Generic.List[string]]::new() } }
        $label = "$($c.name) $($c.version)"
        if (-not $texts[$key].of.Contains($label)) { $texts[$key].of.Add($label) }
    }
}
$every = $texts.Keys -join "`n"
$known = @{
    'MIT' = 'Permission is hereby granted, free of charge'; 'Apache-2.0' = 'Apache License Version 2.0'; 'Zlib' = "This software is provided 'as-is'"
    'BSD-3-Clause' = 'Redistribution and use in source and binary forms'; 'BSD-2-Clause' = 'Redistribution and use in source and binary forms'
    'ISC' = 'Permission to use, copy, modify, and/or distribute this software'; 'Unlicense' = 'This is free and unencumbered software'
    'BSL-1.0' = 'Boost Software License'; 'Unicode-3.0' = 'UNICODE LICENSE V3'; 'CC0-1.0' = 'CC0 1.0 Universal'
}
foreach ($c in $without) {
    $ids = @("$($c.license)" -split '\s+OR\s+|/|\s+AND\s+|\(|\)' | ForEach-Object Trim | Where-Object { $_ })
    if (-not ($ids | Where-Object { $known.ContainsKey($_) -and $every.Contains($known[$_], 'OrdinalIgnoreCase') })) { throw "$($c.name) $($c.version) ($($c.license)) has no licence text, and none of the other texts fits." }
}
$standard = foreach ($n in 'COPYRIGHT', 'LICENSE-MIT', 'LICENSE-APACHE') { Get-ChildItem "$sysroot\share\doc" -Recurse -File -Filter "$n*" -ErrorAction Ignore | Select-Object -First 1 }
$notices = [IO.File]::ReadAllText("$repo\THIRD_PARTY_NOTICES.md").Replace("`r`n", "`n")
$connect = [regex]::Match($notices, '(?s)## ugreen_connect\n(.+?)\n## ').Groups[1].Value.Trim() -replace '(?m)^> ?', '' -replace '\[([^\]]+)\]\(([^)]+)\)', '$1 ($2)'
if ($connect -notmatch 'Permission is hereby granted') { throw 'The notice of ugreen_connect was not found in THIRD_PARTY_NOTICES.md.' }

$line = '=' * 78
$o = [Text.StringBuilder]::new()
$null = $o.Append("LICENCES OF THE COMPONENTS IN X783 DASHBOARD $version`n$line`n`n")
$null = $o.Append("The program contains the components below. Where a component offers a choice of`nlicences, all of its texts are included. Nothing of UGREEN is included.`n`n")
foreach ($c in $components) { $null = $o.Append("  $($c.name) $($c.version)  [$(("$($c.license)" -replace '\s*/\s*', ' OR '))]`n") }
$null = $o.Append("  Rust standard library, $(($rustc -split ' ')[1])  [MIT OR Apache-2.0], Copyright (c) The Rust Project Contributors`n")
$null = $o.Append("`n`n$line`nugreen_connect`n$line`n`n$connect`n")
if ($without) {
    $null = $o.Append("`n`n$line`nComponents whose packages contain no text of their own`n$line`n`nThe text of the named licence stands below, at another component.`n`n")
    foreach ($c in $without) { $null = $o.Append("  $($c.name) $($c.version)  [$($c.license)]  $((@($c.authors) -replace '\s*<[^>]*>') -join ', ')  $($c.repository)`n") }
}
foreach ($f in $standard) { $null = $o.Append("`n`n$line`nRust standard library: $($f.BaseName)`n$line`n`n$([IO.File]::ReadAllText($f.FullName).Replace("`r`n", "`n").Trim())`n") }
foreach ($t in $texts.Values) { $null = $o.Append("`n`n$line`n$($t.of -join ', ')`n$line`n`n$($t.text)`n") }

# ---------------------------------------------------------------- the ZIP
$licence = "$repo\LICENSE"; $chosen = Test-Path $licence
$readme = [IO.File]::ReadAllText("$PSScriptRoot\package\README.txt").Replace("`r`n", "`n").Replace('{VERSION}', $version)
$readme = $readme.Replace('{LICENCE}', ($chosen ? 'The licence of the program is in LICENSE.txt.' : "No licence has been chosen yet: all rights reserved. This copy is a test and must`nnot be passed on."))
if ($readme -match '\{[A-Z0-9]+\}') { throw 'README.txt has a place that was not filled in.' }
$utf8 = [Text.UTF8Encoding]::new($false)
$content = [ordered]@{ 'x783-app.exe' = [IO.File]::ReadAllBytes($Exe); 'README.txt' = $utf8.GetBytes($readme.Replace("`n", "`r`n")); 'LICENSES.txt' = $utf8.GetBytes($o.ToString().Replace("`n", "`r`n")) }
if ($chosen) { $content['LICENSE.txt'] = $utf8.GetBytes([IO.File]::ReadAllText($licence).Replace("`r`n", "`n").Replace("`n", "`r`n")) }
foreach ($n in 'README.txt', 'LICENSES.txt') {
    $text = $utf8.GetString($content[$n])
    foreach ($p in @($env:USERPROFILE, $env:COMPUTERNAME, $repo) + $Forbidden) { if ($p -and $p.Length -ge 4 -and $text.Contains($p, 'OrdinalIgnoreCase')) { throw "$n contains a private path or name." } }
}
$out = "$rust\target\package"; $null = New-Item -ItemType Directory -Force $out
$name = "X783-Dashboard-$version" + ($chosen ? '' : '-not-for-distribution')
$zip = "$out\$name.zip"
$stream = [IO.File]::Create($zip)
try {
    $archive = [IO.Compression.ZipArchive]::new($stream, 'Create', $true)
    foreach ($n in $content.Keys) {
        $e = $archive.CreateEntry("X783 Dashboard/$n", 'Optimal')
        $e.LastWriteTime = [DateTimeOffset]::new(2026, 1, 1, 0, 0, 0, [TimeSpan]::Zero)   # says nothing about when and where it was built
        $s = $e.Open(); $s.Write($content[$n], 0, $content[$n].Length); $s.Dispose()
    }
    $archive.Dispose()
} finally { $stream.Dispose() }

# Read it back: exactly these files, unchanged
$archive = [IO.Compression.ZipFile]::OpenRead($zip)
try {
    if (($archive.Entries.FullName -join '|') -ne (($content.Keys | ForEach-Object { "X783 Dashboard/$_" }) -join '|')) { throw 'The ZIP does not contain the expected files.' }
    foreach ($e in $archive.Entries) {
        $s = $e.Open(); $m = [IO.MemoryStream]::new(); $s.CopyTo($m); $s.Dispose()
        if ([Convert]::ToHexString([Security.Cryptography.SHA256]::HashData($m.ToArray())) -ne [Convert]::ToHexString([Security.Cryptography.SHA256]::HashData([byte[]]$content[$e.Name]))) { throw "$($e.Name) is damaged in the ZIP." }
    }
} finally { $archive.Dispose() }
$zipHash = (Get-FileHash $zip).Hash
[IO.File]::WriteAllText("$zip.sha256", "$($zipHash.ToLower())  $name.zip`n", $utf8)
"$($components.Count) components, $($texts.Count) different licence texts, $($without.Count) without a text of their own: $(($without | ForEach-Object { $_.name }) -join ', ')"
if (-not $standard) { 'Note: this Rust installation has no copy of the texts of the standard library; the same two licences stand in the file at other components.' }
if (-not $chosen) { 'The project has no LICENSE file. This ZIP is for tests only.' }
"$zip`nSHA-256 $zipHash"
