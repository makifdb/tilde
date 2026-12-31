# Installs a released tcode binary from GitHub Releases on Windows.
#
# Usage:
#   irm https://raw.githubusercontent.com/makifdb/tcode/main/scripts/install.ps1 | iex
#
# Environment:
#   TCODE_VERSION  release tag without leading v (default: latest)
#   TCODE_REPO     GitHub owner/repo (default: makifdb/tcode)
#   TCODE_BIN_DIR  install directory (default: $HOME\.local\bin)
$ErrorActionPreference = "Stop"

$Repo = if ($env:TCODE_REPO) { $env:TCODE_REPO } else { "makifdb/tcode" }
$Version = if ($env:TCODE_VERSION) { $env:TCODE_VERSION } else { "latest" }
$BinDir = if ($env:TCODE_BIN_DIR) { $env:TCODE_BIN_DIR } else { Join-Path $HOME ".local\bin" }
$Target = "x86_64-pc-windows-msvc"

if ($Version -eq "latest") {
    $Release = Invoke-RestMethod -Uri "https://api.github.com/repos/$Repo/releases/latest" `
        -Headers @{ "User-Agent" = "tcode-install" }
    $Version = "$($Release.tag_name)".TrimStart("v")
    if (-not $Version) { throw "install.ps1: could not resolve the latest release for $Repo" }
}

$Name = "tcode-$Version-$Target"
$Base = "https://github.com/$Repo/releases/download/v$Version"
$Tmp = Join-Path ([System.IO.Path]::GetTempPath()) ("tcode-install-" + [guid]::NewGuid())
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
    Copy-Item (Join-Path $Tmp "$Name\tcode.exe") (Join-Path $BinDir "tcode.exe") -Force
} finally {
    Remove-Item -Recurse -Force $Tmp -ErrorAction SilentlyContinue
}

Write-Host "installed $BinDir\tcode.exe (v$Version, $Target)"
Write-Host "next: tcode auth login deepseek"
if (($env:PATH -split ";") -notcontains $BinDir) {
    Write-Host "add $BinDir to PATH to run tcode from any directory"
}
