<#
.SYNOPSIS
  Install the released upstream Freefall MSI, start it from its Start menu
  entry, check what a user sees, then stop it and remove it.

.DESCRIPTION
  For a throwaway Windows machine (the upstream-msi CI job), run as
  administrator. It downloads the upstream release (walidboulanouar/freefall
  v0.3.1) MSI and its SHA256SUMS to RUNNER_TEMP, checks the pinned SHA-256 and
  the size, then:
  - installs the MSI silently and checks Apps and features, the Start menu
    entry and the installed files;
  - opens the Start menu entry (Freefall.lnk) as a user would, and waits up
    to 90 s for the visible "Freefall" console window and for the brain to
    listen on 127.0.0.1:8765;
  - stops the launcher and the brain, removes the MSI and checks that the
    Apps and features entry, the Start menu entry, the folder and the PATH
    entry are gone.
  Both msiexec logs are written next to the MSI.

.EXAMPLE
  pwsh scripts/ci/check_upstream_msi.ps1
#>

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$Release = "v0.3.1"
$Version = "0.3.1"
$Base = "https://github.com/walidboulanouar/freefall/releases/download/$Release"
$MsiName = "Freefall-windows-x64.msi"
# From the upstream release's SHA256SUMS (v0.3.1; the asset is 31,043,871 bytes).
$Sha256 = "b77bcde14680b6ed3bdc911cbbb604e88d149e8f4d581507bfbb9a40cf45cddc"
$Size = 31043871

$Work = Join-Path $env:RUNNER_TEMP "upstream-msi"
if (Test-Path -LiteralPath $Work) { Remove-Item -LiteralPath $Work -Recurse -Force }
New-Item -ItemType Directory -Path $Work | Out-Null
$Msi = Join-Path $Work $MsiName
$Sums = Join-Path $Work "SHA256SUMS"
$InstallDir = Join-Path $env:ProgramFiles "Freefall"
$Shortcut = Join-Path $env:ProgramData "Microsoft\Windows\Start Menu\Programs\Freefall.lnk"
$BrainPort = 8765
$UninstallKeys = @(
  "HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Uninstall\*",
  "HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall\*"
)

function Get-AppsEntry {
  @(Get-ItemProperty -Path $UninstallKeys -ErrorAction SilentlyContinue |
    Where-Object { $_.PSObject.Properties["DisplayName"] -and $_.DisplayName -ceq "Freefall" })
}

function Invoke-Msiexec([string[]] $Arguments) {
  $p = Start-Process -FilePath "msiexec.exe" -ArgumentList $Arguments -Wait -PassThru
  # 3010: done, a restart is needed to finish; 1641: done, a restart was started.
  if ($p.ExitCode -notin @(0, 3010, 1641)) { throw "msiexec $($Arguments -join ' ') exited with $($p.ExitCode)" }
}

function Get-MachinePathEntries {
  @(([Environment]::GetEnvironmentVariable("Path", "Machine") + "") -split ";" |
    Where-Object { $_ } | ForEach-Object { $_.TrimEnd("\") })
}

Add-Type -TypeDefinition @"
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
public static class UpstreamWindows {
  delegate bool EnumWindowsProc(IntPtr hWnd, IntPtr lParam);
  [DllImport("user32.dll")] static extern bool EnumWindows(EnumWindowsProc cb, IntPtr lParam);
  [DllImport("user32.dll", CharSet = CharSet.Unicode)] static extern int GetWindowTextW(IntPtr hWnd, StringBuilder text, int count);
  [DllImport("user32.dll")] static extern bool IsWindowVisible(IntPtr hWnd);
  public static List<string> VisibleTitles() {
    var titles = new List<string>();
    EnumWindows((h, l) => {
      if (!IsWindowVisible(h)) return true;
      var sb = new StringBuilder(256);
      GetWindowTextW(h, sb, sb.Capacity);
      if (sb.Length > 0) titles.Add(sb.ToString());
      return true;
    }, IntPtr.Zero);
    return titles;
  }
}
"@

function Test-Listening([int] $Port) {
  $client = [System.Net.Sockets.TcpClient]::new()
  try {
    $task = $client.ConnectAsync("127.0.0.1", $Port)
    return $task.Wait(500) -and $client.Connected
  } catch {
    return $false
  } finally {
    $client.Dispose()
  }
}

# The launcher and the brain it starts (cmd.exe and python.exe under the
# install folder), with anything they started.
function Stop-UpstreamProcesses {
  $running = @(Get-CimInstance Win32_Process |
    Where-Object { $_.Name -in @("cmd.exe", "python.exe", "freefall-windows.exe") -and $_.CommandLine -like "*$InstallDir*" })
  foreach ($p in $running) {
    Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue
  }
  Start-Sleep -Milliseconds 500
}

if (-not [Environment]::Is64BitProcess) { throw "run with 64-bit PowerShell (Program Files, not Program Files (x86))" }
if (Get-AppsEntry) { throw "Freefall is already installed on this machine; this check needs a clean one" }
if (Test-Path -LiteralPath $InstallDir) { throw "$InstallDir already exists" }
if (Test-Listening $BrainPort) { throw "something already listens on 127.0.0.1:$BrainPort" }

Write-Host "download: $Base/$MsiName"
$ProgressPreference = "SilentlyContinue"
Invoke-WebRequest -Uri "$Base/$MsiName" -OutFile $Msi
Invoke-WebRequest -Uri "$Base/SHA256SUMS" -OutFile $Sums
$GotSize = (Get-Item -LiteralPath $Msi).Length
if ($GotSize -ne $Size) { throw "$MsiName is $GotSize bytes, expected $Size" }
$GotHash = (Get-FileHash -LiteralPath $Msi -Algorithm SHA256).Hash.ToLowerInvariant()
if ($GotHash -ne $Sha256) { throw "$MsiName SHA-256 is $GotHash, expected $Sha256" }
$SumsLine = @(Get-Content -LiteralPath $Sums | Where-Object { $_ -match "\s+$([regex]::Escape($MsiName))$" })
if ($SumsLine.Count -ne 1 -or (($SumsLine[0] -split "\s+")[0]).ToLowerInvariant() -ne $Sha256) {
  throw "SHA256SUMS does not list $Sha256 for $MsiName"
}
Write-Host "download: $MsiName $GotSize bytes, SHA-256 matches the pinned hash and SHA256SUMS"

$Failure = $null
try {
  Write-Host "install: upstream $Release"
  Invoke-Msiexec @("/i", "`"$Msi`"", "/qn", "/norestart", "/l*v", "`"$(Join-Path $Work 'install.log')`"")

  $Entry = @(Get-AppsEntry)
  if ($Entry.Count -ne 1) { throw "Apps and features: expected one Freefall entry, found $($Entry.Count)" }
  $Entry = $Entry[0]
  if ($Entry.DisplayVersion -ne $Version) { throw "Apps and features: version $($Entry.DisplayVersion), expected $Version" }
  if ($Entry.Publisher -ne "Freefall") { throw "Apps and features: publisher '$($Entry.Publisher)'" }
  Write-Host "Apps and features: $($Entry.DisplayName) $($Entry.DisplayVersion)"
  foreach ($f in @("freefall.cmd", "freefall-brain.cmd", "bin\freefall-brain.cmd", "bin\freefall-windows.exe", "brain\python\python.exe", "LICENSE.txt")) {
    if (-not (Test-Path -LiteralPath (Join-Path $InstallDir $f))) { throw "missing after install: $f" }
  }
  if (-not (Test-Path -LiteralPath $Shortcut)) { throw "no Start menu entry at $Shortcut" }
  $Link = (New-Object -ComObject WScript.Shell).CreateShortcut($Shortcut)
  if ($Link.TargetPath -ne (Join-Path $InstallDir "freefall.cmd")) {
    throw "the Start menu entry points at '$($Link.TargetPath)'"
  }

  Write-Host "start: $Shortcut"
  $Clock = [System.Diagnostics.Stopwatch]::StartNew()
  Invoke-Item -LiteralPath $Shortcut
  # The launcher's console window is titled "Freefall" ("Administrator:  Freefall"
  # when the runner's shell is elevated); the brain's console is "Freefall brain".
  $LauncherTitle = '^(?:Administrator:\s*)?Freefall$'
  $WindowAt = $null
  $ListenAt = $null
  while ($Clock.Elapsed.TotalSeconds -lt 90) {
    $Visible = @([UpstreamWindows]::VisibleTitles())
    if (-not $WindowAt -and @($Visible | Where-Object { $_ -cmatch $LauncherTitle }).Count -gt 0) { $WindowAt = $Clock.Elapsed.TotalSeconds }
    if (-not $ListenAt -and (Test-Listening $BrainPort)) { $ListenAt = $Clock.Elapsed.TotalSeconds }
    if ($WindowAt -and $ListenAt) { break }
    Start-Sleep -Milliseconds 500
  }
  $Titles = @([UpstreamWindows]::VisibleTitles() | Where-Object { $_ -like "*Freefall*" })
  Write-Host ("visible Freefall windows: {0}" -f ($Titles -join ", "))
  $WindowText = if ($null -ne $WindowAt) { "{0:N1} s" -f $WindowAt } else { "never (90 s)" }
  $ListenText = if ($null -ne $ListenAt) { "{0:N1} s" -f $ListenAt } else { "never (90 s)" }
  Write-Host "window 'Freefall' visible: $WindowText; brain listening on 127.0.0.1:${BrainPort}: $ListenText"
  if ($null -eq $WindowAt) { throw "no visible 'Freefall' window within 90 s of opening the Start menu entry" }
  if ($null -eq $ListenAt) { throw "the brain did not listen on 127.0.0.1:$BrainPort within 90 s" }

  # The installed client itself runs and talks to the launcher's brain: a
  # second client has no owner token, so the brain answers ANOTHER_FREEFALL
  # and the client exits 3.
  $ProbeLog = Join-Path $Work "probe.log"
  & (Join-Path $InstallDir "bin\freefall-windows.exe") --fake *> $ProbeLog
  $Code = $LASTEXITCODE
  if ($Code -ne 3) {
    throw "installed freefall-windows.exe --fake exited with $Code, expected 3: $(Get-Content -Raw -LiteralPath $ProbeLog)"
  }
  Write-Host "installed client: freefall-windows.exe --fake exits 3 (the launcher's brain answers; another Freefall's token is needed)"
} catch {
  $Failure = $_
} finally {
  Stop-UpstreamProcesses
}

# Always remove the upstream package, also when a check above failed.
try {
  if (Get-AppsEntry) {
    Write-Host "uninstall: upstream $Release"
    Invoke-Msiexec @("/x", "`"$Msi`"", "/qn", "/norestart", "/l*v", "`"$(Join-Path $Work 'uninstall.log')`"")
  }
  if (Get-AppsEntry) { throw "Apps and features still lists Freefall after uninstall" }
  if (Test-Path -LiteralPath $Shortcut) { throw "the Start menu entry is still there after uninstall" }
  if (Test-Path -LiteralPath $InstallDir) { throw "$InstallDir is still there after uninstall" }
  if ((Get-MachinePathEntries) -contains (Join-Path $InstallDir "bin")) { throw "machine PATH still has bin after uninstall" }
  Write-Host "uninstall: Apps and features, Start menu, folder and PATH entry are gone"
} catch {
  if ($Failure) {
    Write-Host "uninstall failed too: $($_.Exception.Message)"
  } else {
    $Failure = $_
  }
}
if ($Failure) { throw $Failure }
Write-Host "upstream MSI check: PASS"
# The client probe above exited 3 (expected); do not let that code end the step.
exit 0
