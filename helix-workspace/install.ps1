<#
.SYNOPSIS
    Installs Helix Workspace and the Helix GUI for the current user.

.DESCRIPTION
    Copies hx-workspace, hxw, hx-pane and hx-gui (with the ConPTY files the
    window loads) into %LOCALAPPDATA%\Programs\Helix Workspace, puts that
    folder on the user PATH, and adds "Helix Workspace" and "Helix GUI" to the
    Start menu, which Windows search finds.

    Build first, or pass -Build:
        helix-workspace> cargo build --release --target x86_64-pc-windows-msvc   (in a VS dev shell)
        repo root>       cargo build --release --bin hx-pane
        repo root>       cargo build --release --features gui --bin hx-gui

    Run it again after a rebuild. Programs still running from the install
    folder are renamed out of the way (*.old*.exe) and removed on a later run.
    Helix finds its runtime through HELIX_RUNTIME or its config folder, as hx does.

.EXAMPLE
    .\helix-workspace\install.ps1
    .\helix-workspace\install.ps1 -Build
    .\helix-workspace\install.ps1 -Uninstall
#>
param(
    [switch]$Build,
    [switch]$Uninstall,
    [string]$Destination = (Join-Path $env:LOCALAPPDATA 'Programs\Helix Workspace')
)

$ErrorActionPreference = 'Stop'
$repo = Split-Path -Parent $PSScriptRoot
$workspaceOut = Join-Path $PSScriptRoot 'target\x86_64-pc-windows-msvc\release'
$rootOut = Join-Path $repo 'target\release'
$startMenu = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs'
$shortcuts = @(
    @{ Name = 'Helix Workspace'; Exe = 'hx-workspace.exe'; Icon = 'helix.ico'; Description = 'Terminals, Helix and agents in one window' },
    @{ Name = 'Helix GUI'; Exe = 'hx-gui.exe'; Icon = 'hx-gui.exe'; Description = 'The Helix editor in its own window' }
)

function Set-UserPath([string]$dir, [bool]$present)
{
    $current = [Environment]::GetEnvironmentVariable('Path', 'User')
    $entries = @($current -split ';' | Where-Object { $_ -and ($_.TrimEnd('\') -ne $dir.TrimEnd('\')) })
    if ($present) { $entries += $dir }
    $updated = $entries -join ';'
    if ($updated -ne $current)
    {
        # Also tells running programs (Explorer) that the environment changed
        [Environment]::SetEnvironmentVariable('Path', $updated, 'User')
        if ($present) { Write-Output "Added $dir to the user PATH (new terminals see it)" }
        else { Write-Output "Removed $dir from the user PATH" }
    }
}

if ($Uninstall)
{
    foreach ($s in $shortcuts) { Remove-Item (Join-Path $startMenu "$($s.Name).lnk") -ErrorAction SilentlyContinue }
    Set-UserPath $Destination $false
    Remove-Item $Destination -Recurse -Force -ErrorAction SilentlyContinue
    if (Test-Path $Destination) { Write-Output "Some files in $Destination are in use; close the programs and delete it" }
    else { Write-Output "Removed $Destination" }
    exit 0
}

if ($Build)
{
    Push-Location $repo
    try
    {
        cargo build --release --bin hx-pane
        if ($LASTEXITCODE -ne 0) { throw 'building hx-pane failed' }
        cargo build --release --features gui --bin hx-gui
        if ($LASTEXITCODE -ne 0) { throw 'building hx-gui failed' }
    }
    finally { Pop-Location }
    # The window needs MSVC's tools on the PATH (a VS developer shell) and
    # Ghostty's prebuilt library.
    $vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
    $vs = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    $script = "& '$vs\Common7\Tools\Launch-VsDevShell.ps1' -Arch amd64 -HostArch amd64 -SkipAutomaticLocation | Out-Null; " +
        "`$env:GHOSTTY_VT_PREBUILT_MSVC = '1'; `$env:CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER = 'rust-lld'; " +
        "Set-Location '$PSScriptRoot'; cargo build --release --target x86_64-pc-windows-msvc; exit `$LASTEXITCODE"
    powershell.exe -NoProfile -ExecutionPolicy Bypass -Command $script
    if ($LASTEXITCODE -ne 0) { throw 'building hx-workspace failed' }
}

$files = @(
    @{ From = Join-Path $workspaceOut 'hx-workspace.exe' },
    @{ From = Join-Path $workspaceOut 'hxw.exe' },
    @{ From = Join-Path $workspaceOut 'conpty.dll'; Optional = $true },
    @{ From = Join-Path $workspaceOut 'OpenConsole.exe'; Optional = $true },
    @{ From = Join-Path $rootOut 'hx-pane.exe' },
    @{ From = Join-Path $rootOut 'hx-gui.exe' },
    @{ From = Join-Path $repo 'contrib\helix-256p.ico'; To = 'helix.ico' }
)
$missing = @($files | Where-Object { -not $_.Optional -and -not (Test-Path $_.From) } | ForEach-Object { $_.From })
if ($missing.Count -gt 0) { throw "Not built yet (run with -Build): $($missing -join ', ')" }

New-Item -ItemType Directory -Force -Path $Destination | Out-Null
# Copies a run left behind because they were in use then
Get-ChildItem $Destination -Filter '*.old*.exe' | ForEach-Object { Remove-Item $_.FullName -ErrorAction SilentlyContinue }

foreach ($f in $files)
{
    if (-not (Test-Path $f.From)) { continue }
    $name = if ($f.To) { $f.To } else { Split-Path $f.From -Leaf }
    $target = Join-Path $Destination $name
    if (Test-Path $target)
    {
        try { Remove-Item $target -ErrorAction Stop }
        catch
        {
            # Running: Windows lets a running exe be renamed, not replaced
            $i = 1
            while (Test-Path (Join-Path $Destination "$([IO.Path]::GetFileNameWithoutExtension($name)).old$i$([IO.Path]::GetExtension($name))")) { $i++ }
            Rename-Item $target "$([IO.Path]::GetFileNameWithoutExtension($name)).old$i$([IO.Path]::GetExtension($name))"
            Write-Output "$name is in use; the new copy applies once the programs using it restart"
        }
    }
    Copy-Item $f.From $target
}
Write-Output "Installed to $Destination"

Set-UserPath $Destination $true

$shell = New-Object -ComObject WScript.Shell
foreach ($s in $shortcuts)
{
    $link = $shell.CreateShortcut((Join-Path $startMenu "$($s.Name).lnk"))
    $link.TargetPath = Join-Path $Destination $s.Exe
    $link.WorkingDirectory = $env:USERPROFILE
    $link.IconLocation = (Join-Path $Destination $s.Icon) + ',0'
    $link.Description = $s.Description
    $link.Save()
}
Write-Output "Start menu: $(($shortcuts | ForEach-Object { $_.Name }) -join ', ')"
