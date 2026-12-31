# Installs a released tilde binary from GitHub Releases on Windows.
#
# Usage:
#   irm https://raw.githubusercontent.com/makifdb/tilde/main/scripts/install.ps1 | iex
#
# Environment:
#   TILDE_VERSION  release tag without leading v (default: latest)
#   TILDE_REPO     GitHub owner/repo (default: makifdb/tilde)
#   TILDE_BIN_DIR  install directory (default: $HOME\.local\bin)
$ErrorActionPreference = "Stop"

$Repo = if ($env:TILDE_REPO) { $env:TILDE_REPO } else { "makifdb/tilde" }
$Version = if ($env:TILDE_VERSION) { $env:TILDE_VERSION } else { "latest" }
$BinDir = if ($env:TILDE_BIN_DIR) { $env:TILDE_BIN_DIR } else { Join-Path $HOME ".local\bin" }
$Target = "x86_64-pc-windows-msvc"

if ($Version -eq "latest") {
    $Release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" `
        -Headers @{ "User-Agent" = "tilde-install" }
    $Version = "$($Release.tag_name)".TrimStart("v")
    if (-not $Version) { throw "install.ps1: could not resolve the latest release for $Repo" }
}

$Name = "tilde-$Version-$Target"
$Base = "https://github.com/$Repo/releases/download/v$Version"
$Tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("tilde-install-" + [guid]::NewGuid())
New-Item -ItemType Directory -Path $Tmp | Out-Null
try {
    $Archive = "$Name.zip"
    Invoke-WebRequest -Uri "$Base/$Archive" -OutFile (Join-Path $Tmp $Archive)
    Invoke-WebRequest -Uri "$Base/$Archive.sha256" -OutFile (Join-Path $Tmp "$Archive.sha256")
    $Expected = (Get-Content (Join-Path $Tmp "$Archive.sha256") -Raw).Split()[0].ToLowerInvariant()
    $Actual = (Get-FileHash (Join-Path $Tmp $Archive) -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($Expected -ne $Actual) { throw "install.ps1: checksum mismatch" }
    Expand-Archive -Path (Join-Path $Tmp $Archive) -DestinationPath $Tmp
    New-Item -ItemType Directory -Force -Path $BinDir | Out-Null
    Copy-Item (Join-Path $Tmp "$Name\tilde.exe") (Join-Path $BinDir "tilde.exe") -Force
} finally {
    Remove-Item -Recurse -Force $Tmp -ErrorAction SilentlyContinue
}

Write-Host "installed $BinDir\tilde.exe (v$Version, $Target)"
Write-Host "next: tilde auth login deepseek"
if (($env:PATH -split ";") -notcontains $BinDir) {
    Write-Host "add $BinDir to PATH to run tilde from any directory"
}
