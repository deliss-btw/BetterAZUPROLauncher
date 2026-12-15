$ErrorActionPreference = 'Stop'
$repository = Split-Path $PSScriptRoot -Parent
$public = Join-Path $repository 'assets/update-key.pub'
$private = Join-Path $repository '.local/launcher-signing-key.txt'
if ((Test-Path -LiteralPath $public) -or (Test-Path -LiteralPath $private)) {
    throw 'an update key already exists; keep it for future releases'
}
New-Item -ItemType Directory -Path (Split-Path $private -Parent) -Force | Out-Null
$key = [Security.Cryptography.ECDsa]::Create([Security.Cryptography.ECCurve+NamedCurves]::nistP256)
try {
    $parameters = $key.ExportParameters($false)
    $point = [Convert]::ToHexString([byte[]]($parameters.Q.X + $parameters.Q.Y)).ToLowerInvariant()
    [IO.File]::WriteAllText($private, [Convert]::ToBase64String($key.ExportPkcs8PrivateKey()))
    [IO.File]::WriteAllText($public, "$point`n")
} finally {
    $key.Dispose()
}
Write-Output 'public key saved to assets/update-key.pub'
Write-Output 'private key saved to .local/launcher-signing-key.txt'
