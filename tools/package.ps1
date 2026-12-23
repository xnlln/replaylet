# Builds the release exe and packs it into dist with its licences.
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot
Push-Location $root
try {
    cargo build --release --locked
    if ($LASTEXITCODE) { throw 'The build failed.' }

    $meta = cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json
    $version = $meta.packages[0].version
    $exe = Join-Path $meta.target_directory 'release/replaylet.exe'

    New-Item -ItemType Directory -Force dist | Out-Null
    $zip = "dist/replaylet-v$version-windows-x64.zip"
    Compress-Archive -Force -DestinationPath $zip -Path $exe, README.md, LICENSE, THIRD-PARTY-LICENSES.txt

    $hash = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLower()
    "$hash  $(Split-Path $zip -Leaf)`n" | Set-Content -Encoding ascii -NoNewline "$zip.sha256"
    Write-Host "Packed $zip"
} finally {
    Pop-Location
}
