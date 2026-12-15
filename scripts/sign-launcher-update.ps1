param(
    [string]$Tag = $env:GITHUB_REF_NAME,
    [string]$Exe = 'target/release/better-azupro-launcher.exe',
    [string]$Output = 'target/release/launcher-update.json'
)

$ErrorActionPreference = 'Stop'
if ($Tag -cnotmatch '^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$') {
    throw 'use a stable version tag such as v0.1.1'
}
$metadata = cargo metadata --no-deps --locked --format-version 1 | ConvertFrom-Json
if ($LASTEXITCODE -ne 0) { throw 'could not read the launcher version' }
$version = $Tag.Substring(1)
if ($metadata.packages[0].version -cne $version) { throw 'the tag must match the version in Cargo.toml' }
if (!$env:LAUNCHER_UPDATE_KEY) { throw 'set the LAUNCHER_UPDATE_KEY actions secret before publishing an update' }

$key = [Security.Cryptography.ECDsa]::Create()
try {
    $read = 0
    $key.ImportPkcs8PrivateKey([Convert]::FromBase64String($env:LAUNCHER_UPDATE_KEY), [ref]$read)
    $parameters = $key.ExportParameters($false)
    $point = [Convert]::ToHexString([byte[]]($parameters.Q.X + $parameters.Q.Y)).ToLowerInvariant()
    if ($point -cne [IO.File]::ReadAllText('assets/update-key.pub').Trim()) { throw 'the signing key does not match the public key embedded in the launcher' }
    $manifest = [ordered]@{
        version = $version
        target = 'x86_64-pc-windows-msvc'
        size = (Get-Item -LiteralPath $Exe).Length
        sha256 = (Get-FileHash -LiteralPath $Exe -Algorithm SHA256).Hash.ToLowerInvariant()
        url = "https://github.com/deliss-btw/BetterAZUPROLauncher/releases/download/$Tag/better-azupro-launcher.exe"
    } | ConvertTo-Json -Compress
    $bytes = [Text.Encoding]::UTF8.GetBytes($manifest)
    $signature = $key.SignData($bytes, [Security.Cryptography.HashAlgorithmName]::SHA256, [Security.Cryptography.DSASignatureFormat]::IeeeP1363FixedFieldConcatenation)
    $envelope = @{ manifest = $manifest; signature = [Convert]::ToHexString($signature).ToLowerInvariant() } | ConvertTo-Json -Compress
    [IO.File]::WriteAllText((Join-Path (Get-Location) $Output), $envelope, [Text.UTF8Encoding]::new($false))
} finally {
    $key.Dispose()
}
