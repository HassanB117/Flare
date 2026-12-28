# Embedded in flare.exe. Also usable as a standalone installer for standard OBS.
$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'
$plugins = Join-Path $env:ProgramData 'obs-studio\plugins'
$destination = Join-Path $plugins 'win-capture-audio'
$stage = Join-Path $plugins ('.flare-' + [guid]::NewGuid().ToString('N'))
$zip = Join-Path $stage 'audio-plugin.zip'
try {
    if (Test-Path -LiteralPath $destination) { exit 0 }
    try {
        New-Item -ItemType Directory -Path $stage -Force | Out-Null
    } catch [System.UnauthorizedAccessException] {
        exit 5
    }
    Invoke-WebRequest -UseBasicParsing -TimeoutSec 60 -Uri 'https://github.com/Ayrton09/win-capture-audio/releases/download/2.4.0/win-capture-audio-2.4.0.zip' -OutFile $zip
    if ((Get-FileHash -LiteralPath $zip -Algorithm SHA256).Hash -ne '08F3B38206046CB010DDAA25662FCC35FF6FCB1970FBADD19E7C434E8D276C7E') {
        throw 'The audio plugin download failed checksum verification.'
    }
    Expand-Archive -LiteralPath $zip -DestinationPath $stage
    $verifiedPlugin = Join-Path $stage 'win-capture-audio'
    if (!(Test-Path -LiteralPath (Join-Path $verifiedPlugin 'bin\64bit\win-capture-audio.dll') -PathType Leaf)) {
        throw 'The audio plugin archive did not contain the OBS module.'
    }
    # Directory.Move fails when another setup already owns the destination.
    try {
        [IO.Directory]::Move($verifiedPlugin, $destination)
    } catch [System.IO.IOException] {
        if (!(Test-Path -LiteralPath $destination)) { throw }
    }
} catch {
    Write-Output $_.Exception.Message
    exit 1
} finally {
    if (Test-Path -LiteralPath $stage) {
        Remove-Item -LiteralPath $stage -Recurse -Force -ErrorAction SilentlyContinue
    }
}
