<#
.SYNOPSIS
    Installs Spotlight Pointer (Red Dot & Magnifier for Logitech Spotlight) on Windows.

.PARAMETER AutoStart
    Also start Spotlight Pointer automatically in the system tray when you sign into Windows.

.PARAMETER DisableLogiPresentation
    Stop running Logitech Presentation processes and disable their Windows login auto-start
    so they don't crash or fight over your Spotlight remote.

.PARAMETER Uninstall
    Remove Spotlight Pointer, its Start Menu shortcut, and its auto-start entry.
#>
param(
    [switch]$AutoStart,
    [switch]$DisableLogiPresentation,
    [switch]$SkipBuild,
    [switch]$Uninstall
)

$ErrorActionPreference = "Stop"

$InstallDir = Join-Path $env:LOCALAPPDATA "SpotlightPointer"
$ExeDest = Join-Path $InstallDir "spotlight-pointer.exe"
$StartMenuDir = Join-Path $env:APPDATA "Microsoft\Windows\Start Menu\Programs"
$ShortcutPath = Join-Path $StartMenuDir "Spotlight Pointer.lnk"
$RunKeyPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
$RunValueName = "SpotlightPointer"

if ($Uninstall) {
    Write-Host "Uninstalling Spotlight Pointer..."
    Get-Process -Name "spotlight-pointer" -ErrorAction SilentlyContinue | Stop-Process -Force
    if (Test-Path $ShortcutPath) { Remove-Item $ShortcutPath -Force }
    if (Test-Path $RunKeyPath) { Remove-ItemProperty -Path $RunKeyPath -Name $RunValueName -ErrorAction SilentlyContinue }
    if (Test-Path $InstallDir) { Remove-Item $InstallDir -Recurse -Force }
    Write-Host "Done. Spotlight Pointer has been removed."
    exit 0
}

$ScriptDir = Split-Path -Parent $MyInvocation.MyCommand.Path
$RepoDir = Split-Path -Parent $ScriptDir
$AppDir = Join-Path $RepoDir "app"
$PrebuiltAdjacent = Join-Path $ScriptDir "spotlight-pointer.exe"
$ReleaseExe = Join-Path $AppDir "target\release\spotlight-pointer.exe"

if (Test-Path $PrebuiltAdjacent) {
    $ReleaseExe = $PrebuiltAdjacent
} elseif (-not $SkipBuild -and (Test-Path (Join-Path $AppDir "Cargo.toml"))) {
    Write-Host "==> Building release binary (cargo build --release)..."
    Push-Location $AppDir
    try {
        cargo build --release
        if ($LASTEXITCODE -ne 0) { throw "cargo build --release failed." }
    } finally {
        Pop-Location
    }
}
if (-not (Test-Path $ReleaseExe)) {
    throw "Release binary not found at $ReleaseExe"
}

Write-Host "==> Installing to $InstallDir ..."
$running = Get-Process -Name "spotlight-pointer" -ErrorAction SilentlyContinue
if ($running) {
    $running | Stop-Process -Force -ErrorAction SilentlyContinue
    $running | Wait-Process -Timeout 5 -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 300
}
New-Item -ItemType Directory -Path $InstallDir -Force | Out-Null
Copy-Item $ReleaseExe $ExeDest -Force

Write-Host "==> Creating Start Menu shortcut..."
$WshShell = New-Object -ComObject WScript.Shell
$Shortcut = $WshShell.CreateShortcut($ShortcutPath)
$Shortcut.TargetPath = $ExeDest
$Shortcut.Arguments = "--panel"
$Shortcut.IconLocation = "$ExeDest,0"
$Shortcut.WorkingDirectory = $InstallDir
$Shortcut.Description = "Laser Pointer, Magnifier & Clock overlay for Logitech Spotlight"
$Shortcut.Save()

if ($AutoStart) {
    Write-Host "==> Enabling Windows login auto-start..."
    Set-ItemProperty -Path $RunKeyPath -Name $RunValueName -Value "`"$ExeDest`""
}

if ($DisableLogiPresentation) {
    Write-Host "==> Stopping Logitech Presentation processes & disabling auto-start..."
    foreach ($p in @("LogiPresentation", "LogiPresentationMgr", "LogiPresentationUI")) {
        Get-Process -Name $p -ErrorAction SilentlyContinue | Stop-Process -Force
    }
    foreach ($rk in @("HKCU:\Software\Microsoft\Windows\CurrentVersion\Run", "HKLM:\Software\Microsoft\Windows\CurrentVersion\Run")) {
        if (Test-Path $rk) {
            $props = Get-ItemProperty -Path $rk
            foreach ($prop in $props.PSObject.Properties) {
                if ($prop.Name -match "LogiPresentation" -or ($prop.Value -is [string] -and $prop.Value -match "LogiPresentation")) {
                    try {
                        Remove-ItemProperty -Path $rk -Name $prop.Name -ErrorAction Stop
                        Write-Host "    Removed autostart entry: $rk\$($prop.Name)"
                    } catch {
                        Write-Warning "    Could not remove $rk\$($prop.Name) (may need elevated PowerShell)"
                    }
                }
            }
        }
    }
}

Write-Host ""
Write-Host "Installation complete!"
Write-Host "  Executable: $ExeDest"
Write-Host "  Shortcut:   Start Menu -> Spotlight Pointer"
Write-Host "  Controls:   Hold top button = show/move | Release = hide (position saved) | Double-press = Laser Pointer / Magnifier"
Write-Host "  Settings:   Click red dot in System Tray (right-click for Clock / Quit)"
