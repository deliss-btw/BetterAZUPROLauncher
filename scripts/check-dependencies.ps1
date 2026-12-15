param([switch]$Check)

$ErrorActionPreference = 'Stop'
$repository = Split-Path $PSScriptRoot -Parent
Push-Location $repository
try {
    $localTools = Join-Path $repository 'target/tools/bin'
    $audit = Join-Path $localTools 'cargo-audit.exe'
    $about = Join-Path $localTools 'cargo-about.exe'
    if (!(Test-Path -LiteralPath $audit)) { $audit = 'cargo-audit' }
    if (!(Test-Path -LiteralPath $about)) { $about = 'cargo-about' }

    & $audit audit
    if ($LASTEXITCODE -ne 0) { throw 'dependency audit failed' }

    New-Item -ItemType Directory -Path target -Force | Out-Null
    $output = Join-Path $repository 'target/THIRD-PARTY-NOTICES.txt'
    & $about generate --locked --fail --config scripts/about.toml scripts/licenses.hbs --output-file $output
    if ($LASTEXITCODE -ne 0) { throw 'could not collect dependency licenses' }

    $metadataJson = cargo metadata --locked --format-version 1 --filter-platform x86_64-pc-windows-msvc
    if ($LASTEXITCODE -ne 0) { throw 'could not read dependency metadata' }
    $metadata = $metadataJson | ConvertFrom-Json
    $encoding = [Text.UTF8Encoding]::new($false)
    $text = [IO.File]::ReadAllText($output).Replace("`r`n", "`n")
    $upstream = @{
        ecolor = 'emilk/egui'; eframe = 'emilk/egui'; egui = 'emilk/egui'
        'egui-winit' = 'emilk/egui'; egui_glow = 'emilk/egui'; emath = 'emilk/egui'
        epaint = 'emilk/egui'; epaint_default_fonts = 'emilk/egui'
        profiling = 'aclysma/profiling'
    }
    $fetched = @{}
    foreach ($package in ($metadata.packages | Where-Object source | Sort-Object name, version)) {
        $source = Split-Path $package.manifest_path -Parent
        $files = Get-ChildItem -LiteralPath $source -File | Where-Object Name -Match '^(licen[cs]e|copying|copyright|notice)([._-]|$)' | Sort-Object Name
        foreach ($file in $files) {
            $original = [IO.File]::ReadAllText($file.FullName).Replace("`r`n", "`n").Trim()
            if ($original -and !$text.Contains($original)) {
                $text += "`n================================================================================`n$($package.name) $($package.version) / $($file.Name)`n`n$original`n"
            }
        }
        if ($upstream.ContainsKey($package.name)) {
            $vcs = Get-Content -LiteralPath (Join-Path $source '.cargo_vcs_info.json') -Raw | ConvertFrom-Json
            $url = "https://raw.githubusercontent.com/$($upstream[$package.name])/$($vcs.git.sha1)/LICENSE-MIT"
            if (!$fetched.ContainsKey($url)) {
                $original = (Invoke-WebRequest -Uri $url -TimeoutSec 30).Content.Replace("`r`n", "`n").Trim()
                if (!$original.Contains('Permission is hereby granted')) { throw "unexpected license text at $url" }
                if (!$text.Contains($original)) {
                    $text += "`n================================================================================`nsource license / $url`n`n$original`n"
                }
                $fetched[$url] = $true
            }
        }
    }
    $fonts = $metadata.packages | Where-Object name -eq 'epaint_default_fonts'
    if (@($fonts).Count -ne 1) { throw 'review the embedded font licenses for the current GUI dependencies' }
    $fontFolder = Join-Path (Split-Path $fonts.manifest_path -Parent) 'fonts'
    foreach ($license in (Get-ChildItem -LiteralPath $fontFolder -Filter '*.txt' | Sort-Object Name)) {
        $original = [IO.File]::ReadAllText($license.FullName).Replace("`r`n", "`n").Trim()
        $text += "`n================================================================================`nembedded fonts / $($license.Name)`n`n$original`n"
    }
    [IO.File]::WriteAllText($output, $text, $encoding)

    $notices = Join-Path $repository 'THIRD-PARTY-NOTICES.txt'
    if ($Check) {
        if (!(Test-Path -LiteralPath $notices) -or
            [IO.File]::ReadAllText($output) -cne [IO.File]::ReadAllText($notices)) {
            throw 'dependency notices changed; run scripts/check-dependencies.ps1 locally and commit the result'
        }
    } else {
        Copy-Item -LiteralPath $output -Destination $notices
    }
} finally {
    Pop-Location
}
