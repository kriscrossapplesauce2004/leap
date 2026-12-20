# leap installer for Windows (10 and 11, x64 and ARM64).
#
#   irm https://raw.githubusercontent.com/kriscrossapplesauce2004/leap/main/install.ps1 | iex
#
# Puts leap.exe (and the phone's leapd) in %LOCALAPPDATA%\leap\bin and adds
# that to your PATH. Windows reaches the phone over Wi-Fi only: the phone's
# hotspot is the easy way (leap tells you how).
#
# The files come from the repository's `binaries` branch. Run it again to
# update. Option: LEAP_ZIP=path\to\leap-x86_64-windows.zip installs from a
# dist zip instead.

$ErrorActionPreference = 'Stop'
$repo = 'kriscrossapplesauce2004/leap'

function Say($text) { Write-Host "leap: $text" }

$arch = switch ($env:PROCESSOR_ARCHITECTURE) {
    'AMD64' { 'x86_64' }
    'ARM64' { 'aarch64' }
    default { throw "leap: no Windows build for $($env:PROCESSOR_ARCHITECTURE) (x64 and ARM64 only)" }
}
# An x64 PowerShell on ARM64 Windows reports AMD64; the native build is better.
if ($env:PROCESSOR_ARCHITEW6432 -eq 'ARM64') { $arch = 'aarch64' }

$raw = "https://raw.githubusercontent.com/$repo/binaries"
$tmp = Join-Path ([IO.Path]::GetTempPath()) ("leap-install-" + [Guid]::NewGuid())
New-Item -ItemType Directory -Path $tmp | Out-Null
try {
    $unpacked = Join-Path $tmp 'x'
    New-Item -ItemType Directory -Path $unpacked | Out-Null
    [Net.ServicePointManager]::SecurityProtocol = [Net.SecurityProtocolType]::Tls12
    if ($env:LEAP_ZIP) {
        Expand-Archive -Path $env:LEAP_ZIP -DestinationPath $unpacked -Force
    } else {
        Say "downloading leap for windows-$arch"
        Invoke-WebRequest -UseBasicParsing -Uri "$raw/windows-$arch/leap.exe" -OutFile (Join-Path $unpacked 'leap.exe')
        Invoke-WebRequest -UseBasicParsing -Uri "$raw/leapd-aarch64" -OutFile (Join-Path $unpacked 'leapd-aarch64')
    }

    $bin = Join-Path $env:LOCALAPPDATA 'leap\bin'
    New-Item -ItemType Directory -Force -Path $bin | Out-Null
    foreach ($file in 'leap.exe', 'leapd-aarch64', 'leap-viewer.exe') {
        $from = Join-Path $unpacked $file
        if (Test-Path $from) { Copy-Item -Force $from (Join-Path $bin $file) }
    }
    Unblock-File -Path (Join-Path $bin 'leap.exe') -ErrorAction SilentlyContinue

    $userPath = [Environment]::GetEnvironmentVariable('Path', 'User')
    if (-not (($userPath -split ';') -contains $bin)) {
        $newPath = if ($userPath) { "$userPath;$bin" } else { $bin }
        [Environment]::SetEnvironmentVariable('Path', $newPath, 'User')
        Say "added $bin to your PATH (new terminals pick it up)"
    }
    $env:Path = "$env:Path;$bin"

    $version = & (Join-Path $bin 'leap.exe') --version
    Say "installed $version in $bin"

    if (-not (Get-Command ssh -ErrorAction SilentlyContinue)) {
        Say "leap needs Windows' OpenSSH client: Settings > System > Optional features > OpenSSH Client"
        Say "(or, as admin: Add-WindowsCapability -Online -Name OpenSSH.Client~~~~0.0.1.0)"
    }

    Write-Host ''
    Write-Host '  Windows has no driver for the phone''s USB network, so go over Wi-Fi:'
    Write-Host '  join the phone''s hotspot (or the same Wi-Fi as the phone), then:'
    Write-Host ''
    Write-Host '    leap setup        pair (gets your SSH key onto the phone, walking you'
    Write-Host '                      through it), then put leapd there (sudo asks once)'
    Write-Host '    leap shell        a shell on the phone'
    Write-Host '    leap hotspot on   (from a computer on USB) the phone makes a hotspot'
    Write-Host ''
    Write-Host '  leap finds the phone by itself when this PC is on its hotspot.'
    if (-not (Test-Path (Join-Path $bin 'leap-viewer.exe'))) {
        Write-Host '  Mirroring needs leap-viewer.exe, built on Windows (see the README).'
    }
    Write-Host ''
} finally {
    Remove-Item -Recurse -Force $tmp -ErrorAction SilentlyContinue
}
