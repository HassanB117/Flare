$ErrorActionPreference = 'Stop'
$previousFlags = $env:RUSTFLAGS
Push-Location "$PSScriptRoot/.."
try {
    # libaom-sys builds with the static MSVC runtime.
    if ($env:CARGO_ENCODED_RUSTFLAGS) { throw 'Unset CARGO_ENCODED_RUSTFLAGS so release flags take effect.' }
    $env:RUSTFLAGS = "$previousFlags -C target-feature=+crt-static".Trim()
    $target = 'x86_64-pc-windows-msvc'
    $metadata = cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0) { throw 'Cannot read Cargo metadata' }
    $version = ($metadata.packages | Where-Object name -eq 'flare').version
    cargo test --target $target --release --locked --features native-aom
    if ($LASTEXITCODE -ne 0) { throw 'Release tests failed' }
    $messages = cargo build --target $target --release --locked --features native-aom --message-format=json-render-diagnostics
    if ($LASTEXITCODE -ne 0) { throw 'Release build failed' }
    $artifacts = $messages | ForEach-Object { $_ | ConvertFrom-Json }
    $exe = ($artifacts | Where-Object { $_.target.name -eq 'flare' -and $_.executable }).executable
    # The PE machine field follows the four-byte signature at e_lfanew.
    $bytes = [IO.File]::ReadAllBytes($exe)
    $pe = [BitConverter]::ToInt32($bytes, 0x3c)
    if ([BitConverter]::ToUInt32($bytes, $pe) -ne 0x4550 -or
        [BitConverter]::ToUInt16($bytes, $pe + 4) -ne 0x8664) {
        throw 'Expected a Windows x64 executable'
    }
    $dist = Join-Path $metadata.target_directory 'dist'
    New-Item -ItemType Directory -Force -Path $dist | Out-Null
    $name = "Flare-v$version-windows-x64.zip"
    $zip = Join-Path $dist $name
    Compress-Archive -LiteralPath $exe,'LICENSE','CHANGELOG.md','licenses' -DestinationPath $zip -Force
    $hash = (Get-FileHash $zip -Algorithm SHA256).Hash.ToLowerInvariant()
    "$hash  $name" | Set-Content "$zip.sha256" -Encoding ascii
    Write-Output "$zip  $hash"
} finally {
    $env:RUSTFLAGS = $previousFlags
    Pop-Location
}
