# The Windows installer end to end on stand-in release files, on a real
# Windows: per user (install, upgrade with the logon start, a file in use,
# uninstall) and per machine with the renderer service. Run by installer.yml
# after make-standins.sh, from an elevated session (the per-machine half
# creates a service):
#
#   pwsh packaging/installer/windows/test.ps1 -Out <dir of make-standins.sh>
param([Parameter(Mandatory)][string]$Out)
$ErrorActionPreference = 'Stop'

$v1 = Join-Path $Out 'omniphony-v1.0-windows-x86_64-setup.exe'
$v2 = Join-Path $Out 'omniphony-v2.0-windows-x86_64-setup.exe'
$uninstKey = 'Software\Microsoft\Windows\CurrentVersion\Uninstall\Omniphony'
$renderArgs = 'render \\.\pipe\orender.input --continuous --enable-vbap --osc --osc-host 127.0.0.1 --osc-port 9000 --osc-rx-port 9000 --osc-yield'

function Fail($message) { throw "FAIL: $message" }
function Has($path) { if (-not (Test-Path -LiteralPath $path)) { Fail "missing $path" } }
function HasNot($path) { if (Test-Path -LiteralPath $path) { Fail "still there: $path" } }
function Setup($exe, [string[]]$switches) {
    (Start-Process -FilePath $exe -ArgumentList $switches -Wait -PassThru).ExitCode
}
# The uninstaller hands over to a copy of itself and returns at once: wait
# for that copy to have removed the uninstaller.
function Uninstall($dir) {
    $code = Setup (Join-Path $dir 'uninstall.exe') @('/S')
    if ($code -ne 0) { Fail "uninstall.exe returned $code" }
    foreach ($i in 1..60) {
        if (-not (Test-Path -LiteralPath (Join-Path $dir 'uninstall.exe'))) { return }
        Start-Sleep -Milliseconds 500
    }
    Fail "the uninstaller did not finish in $dir"
}
function UninstallValue($hive, $name) {
    $base = [Microsoft.Win32.RegistryKey]::OpenBaseKey($hive, [Microsoft.Win32.RegistryView]::Registry64)
    $key = $base.OpenSubKey($uninstKey)
    if ($null -eq $key) { return $null }
    $key.GetValue($name)
}

$dir = Join-Path $env:LOCALAPPDATA 'Programs\Omniphony'
$lib = Join-Path $env:LOCALAPPDATA 'omniphony\lib'
$config = Join-Path $env:ProgramData 'omniphony'
$menu = Join-Path $env:APPDATA 'Microsoft\Windows\Start Menu\Programs'
$startup = Join-Path $menu 'Startup\Omniphony Renderer.lnk'

Write-Host '== per user: install 1.0'
if ((Setup $v1 @('/S')) -ne 0) { Fail 'install 1.0' }
Has "$dir\player\mpv.exe"; Has "$dir\studio\orender.exe"; Has "$dir\studio\only-in-1.0.txt"
Has "$dir\studio\layouts\legacy\5.1.yaml"; Has "$dir\uninstall.exe"
if ((Get-Content "$lib\orender.dll") -ne 'engine-v1.0') { Fail 'engine not in the per-user folder' }
if ((Get-Content "$dir\player\orender.dll") -ne 'fallback') { Fail "the player's own engine was replaced in a per-user install" }
Has $config
HasNot "$config\config.yaml"
Has "$menu\Omniphony\Omniphony Studio.lnk"; Has "$menu\Omniphony\mpv-omniphony.lnk"
Has "$menu\Omniphony\Omniphony - pair a device.lnk"
$pairLink = (New-Object -ComObject WScript.Shell).CreateShortcut("$menu\Omniphony\Omniphony - pair a device.lnk")
if ($pairLink.Arguments -ne '--pair-device') { Fail "pair-a-device shortcut arguments: $($pairLink.Arguments)" }
if ($pairLink.WorkingDirectory -ne "$dir\studio") { Fail "pair-a-device shortcut folder: $($pairLink.WorkingDirectory)" }
HasNot $startup
if ((UninstallValue CurrentUser 'DisplayVersion') -ne 'v1.0') { Fail 'uninstall entry' }

Write-Host '== a bridge next to the engine and next to orender, a config'
Set-Content "$lib\test_bridge.dll" 'bridge'
Set-Content "$dir\studio\test_bridge.dll" 'bridge'
Set-Content "$config\config.yaml" 'render: {}'

Write-Host '== a file in use refuses the upgrade'
$held = [System.IO.File]::Open("$dir\studio\orender.exe", 'Open', 'Read', 'Read')
try {
    $code = Setup $v2 @('/S')
    if ($code -eq 0) { Fail 'the installer wrote over a file in use' }
} finally { $held.Close() }
Has "$dir\studio\only-in-1.0.txt"

Write-Host '== upgrade to 2.0 with the logon start'
if ((Setup $v2 @('/S', '/STARTUP')) -ne 0) { Fail 'install 2.0' }
if ((Get-Content "$lib\orender.dll") -ne 'engine-v2.0') { Fail 'engine not upgraded' }
HasNot "$dir\studio\only-in-1.0.txt"
Has "$dir\studio\test_bridge.dll"; Has "$lib\test_bridge.dll"
Has $startup
$link = (New-Object -ComObject WScript.Shell).CreateShortcut($startup)
if ($link.TargetPath -ne "$dir\studio\orender.exe") { Fail "logon start target: $($link.TargetPath)" }
if ($link.Arguments -ne $renderArgs) { Fail "logon start arguments: $($link.Arguments)" }
if ($link.WorkingDirectory -ne "$dir\studio") { Fail "logon start folder: $($link.WorkingDirectory)" }
$studioLink = (New-Object -ComObject WScript.Shell).CreateShortcut("$menu\Omniphony\Omniphony Studio.lnk")
if ($studioLink.WorkingDirectory -ne "$dir\studio") { Fail "Studio shortcut folder: $($studioLink.WorkingDirectory)" }
if ((UninstallValue CurrentUser 'DisplayVersion') -ne 'v2.0') { Fail 'uninstall entry not upgraded' }

Write-Host '== an upgrade without the switch keeps the logon start'
if ((Setup $v2 @('/S')) -ne 0) { Fail 'second install of 2.0' }
Has $startup

Write-Host '== a program still running refuses the uninstall, and nothing is removed'
$held = [System.IO.File]::Open("$dir\studio\orender.exe", 'Open', 'Read', 'Read')
try {
    # In place (_?=), so the exit code is the uninstaller's own.
    $code = Setup "$dir\uninstall.exe" @('/S', "_?=$dir")
    if ($code -eq 0) { Fail 'the uninstaller ran with a file in use' }
} finally { $held.Close() }
Has "$dir\player\mpv.exe"; Has "$lib\orender.dll"; Has $startup; Has "$dir\uninstall.exe"
if ((UninstallValue CurrentUser 'DisplayVersion') -ne 'v2.0') { Fail 'uninstall entry removed by a refused uninstall' }

Write-Host '== per user: uninstall'
Uninstall $dir
HasNot "$dir\player"; HasNot "$dir\studio\orender.exe"; HasNot "$lib\orender.dll"
HasNot $startup; HasNot "$menu\Omniphony"
Has "$dir\studio\test_bridge.dll"; Has "$lib\test_bridge.dll"; Has "$config\config.yaml"
if ($null -ne (UninstallValue CurrentUser 'DisplayVersion')) { Fail 'uninstall entry left' }
Remove-Item -Recurse -Force $dir, $lib

Write-Host '== /SERVICE needs /ALLUSERS'
if ((Setup $v2 @('/S', '/SERVICE')) -eq 0) { Fail '/SERVICE was accepted for a per-user install' }
HasNot $dir

Write-Host '== per machine, with the renderer service'
$machine = Join-Path $env:ProgramFiles 'Omniphony'
# What the stand-in orender was asked to hand over, one call a line.
$handed = Join-Path $config 'standin-hand-remote-files.log'
Remove-Item -LiteralPath $handed -Force -ErrorAction SilentlyContinue
if ((Setup $v2 @('/S', '/ALLUSERS', '/SERVICE')) -ne 0) { Fail 'per-machine install' }
# Remote control is the service's: the files are handed to it.
$calls = @(Get-Content -LiteralPath $handed -ErrorAction SilentlyContinue)
if ($calls -notcontains "--to service --dir $config") { Fail "the remote-control files were not handed to the service: $($calls -join ' | ')" }
Has "$machine\studio\orender.exe"
if ((Get-Content "$machine\player\orender.dll") -ne 'engine-v2.0') { Fail 'engine not next to the player' }
if ((UninstallValue LocalMachine 'InstallLocation') -ne $machine) { Fail 'per-machine uninstall entry' }
$service = Get-CimInstance Win32_Service -Filter "Name='omniphony-renderer'"
if ($null -eq $service) { Fail 'no renderer service' }
$expected = "`"$machine\studio\orender.exe`" $renderArgs"
if ($service.PathName -ne $expected) { Fail "service command line: $($service.PathName)" }
if ($service.StartMode -ne 'Manual') { Fail "service start mode: $($service.StartMode)" }
if ($service.DisplayName -ne 'Omniphony Renderer') { Fail "service display name: $($service.DisplayName)" }
# Its own virtual account, never LocalSystem, and no privilege to climb with.
$account = 'NT SERVICE\omniphony-renderer'
if ($service.StartName -ne $account) { Fail "service account: $($service.StartName)" }
$privs = (& sc.exe qprivs omniphony-renderer) -join "`n"
if ($privs -match 'SeImpersonatePrivilege' -or $privs -notmatch 'SeChangeNotifyPrivilege') { Fail "service privileges: $privs" }

Write-Host '== installed again with /SERVICE=auto: the same service, reconfigured'
if ((Setup $v2 @('/S', '/ALLUSERS', '/SERVICE=auto')) -ne 0) { Fail 'per-machine reinstall' }
$service = Get-CimInstance Win32_Service -Filter "Name='omniphony-renderer'"
if ($service.StartMode -ne 'Auto') { Fail "service start mode after =auto: $($service.StartMode)" }
if ($service.PathName -ne $expected) { Fail "service command line after =auto: $($service.PathName)" }
if ($service.StartName -ne $account) { Fail "service account after =auto: $($service.StartName)" }

Write-Host '== an earlier release left the service on LocalSystem: /ALLUSERS alone moves it'
# What 0.7.x installed. The upgrade names neither /SERVICE nor a start type:
# the service keeps its start type and its command line, and changes account.
& sc.exe config omniphony-renderer obj= LocalSystem | Out-Null
if ($LASTEXITCODE -ne 0) { Fail "could not put the service back on LocalSystem ($LASTEXITCODE)" }
& sc.exe privs omniphony-renderer 'SeChangeNotifyPrivilege/SeImpersonatePrivilege' | Out-Null
$service = Get-CimInstance Win32_Service -Filter "Name='omniphony-renderer'"
if ($service.StartName -ne 'LocalSystem') { Fail "the stand-in for an old service: $($service.StartName)" }
# A per-user install cannot move it, and could replace a binary it runs:
# refused, the service left as it was.
if ((Setup $v2 @('/S')) -eq 0) { Fail 'a per-user install went ahead over a LocalSystem service' }
$service = Get-CimInstance Win32_Service -Filter "Name='omniphony-renderer'"
if ($service.StartName -ne 'LocalSystem') { Fail "the refused per-user install changed the service: $($service.StartName)" }
if ((Setup $v2 @('/S', '/ALLUSERS')) -ne 0) { Fail 'per-machine upgrade without /SERVICE' }
$service = Get-CimInstance Win32_Service -Filter "Name='omniphony-renderer'"
if ($null -eq $service) { Fail 'the upgrade removed the service' }
if ($service.StartName -ne $account) { Fail "service account after an upgrade without /SERVICE: $($service.StartName)" }
if ($service.StartMode -ne 'Auto') { Fail "service start mode after an upgrade without /SERVICE: $($service.StartMode)" }
if ($service.PathName -ne $expected) { Fail "service command line after an upgrade without /SERVICE: $($service.PathName)" }
$privs = (& sc.exe qprivs omniphony-renderer) -join "`n"
if ($privs -match 'SeImpersonatePrivilege' -or $privs -notmatch 'SeChangeNotifyPrivilege') { Fail "service privileges after an upgrade without /SERVICE: $privs" }

Write-Host '== an upgrade over a running LocalSystem service: it runs again, on its own account'
# An earlier release in use: the upgrade stops the service, and must not
# report success before it is running again.
& sc.exe config omniphony-renderer obj= LocalSystem | Out-Null
if ($LASTEXITCODE -ne 0) { Fail "could not put the service back on LocalSystem ($LASTEXITCODE)" }
Start-Service omniphony-renderer
if ((Get-Service omniphony-renderer).Status -ne 'Running') { Fail 'the stand-in service did not start' }
if ((Setup $v2 @('/S', '/ALLUSERS')) -ne 0) { Fail 'per-machine upgrade over a running service' }
$service = Get-CimInstance Win32_Service -Filter "Name='omniphony-renderer'"
if ($service.StartName -ne $account) { Fail "service account after an upgrade over a running service: $($service.StartName)" }
if ($service.State -ne 'Running') { Fail "the service the upgrade stopped is not running again: $($service.State)" }

Write-Host '== a service that takes 35 s to start is waited for'
# The real renderer loads its tables before it reports running, and says so
# with a wait hint of 120 s: a start slower than the installer's own 30 s is
# not a failure.
Stop-Service omniphony-renderer
& sc.exe config omniphony-renderer binPath= "$expected --standin-start-delay 35" | Out-Null
if ($LASTEXITCODE -ne 0) { Fail "could not slow the stand-in service down ($LASTEXITCODE)" }
Start-Service omniphony-renderer
if ((Get-Service omniphony-renderer).Status -ne 'Running') { Fail 'the slow stand-in service did not start' }
$clock = [System.Diagnostics.Stopwatch]::StartNew()
if ((Setup $v2 @('/S', '/ALLUSERS')) -ne 0) { Fail 'the upgrade gave up on a service that was still starting' }
if ($clock.Elapsed.TotalSeconds -lt 35) { Fail "the upgrade did not wait for the service ($($clock.Elapsed.TotalSeconds) s)" }
if ((Get-Service omniphony-renderer).Status -ne 'Running') { Fail 'the slow service is not running after the upgrade' }
Stop-Service omniphony-renderer
& sc.exe config omniphony-renderer binPath= $expected | Out-Null

Write-Host '== a service registered on another folder: the upgrade points it at this install'
# Studio's "Install service" registers whichever orender.exe it ran, which
# may be an earlier release's in a folder this installer does not update.
# Kept as it was, that release would run on. The account cannot even read
# this one: started from there, it would fail.
$denied = Join-Path $env:ProgramData 'omniphony-test-denied'
New-Item -ItemType Directory -Force $denied | Out-Null
Copy-Item "$machine\studio\orender.exe" "$denied\orender.exe"
& icacls.exe $denied /inheritance:r /grant '*S-1-5-32-544:(OI)(CI)F' | Out-Null
Stop-Service omniphony-renderer
& sc.exe config omniphony-renderer obj= LocalSystem binPath= "`"$denied\orender.exe`" $renderArgs --osc-metering" | Out-Null
if ($LASTEXITCODE -ne 0) { Fail "could not point the service at another folder ($LASTEXITCODE)" }
Start-Service omniphony-renderer
if ((Setup $v2 @('/S', '/ALLUSERS')) -ne 0) { Fail 'per-machine upgrade over a service registered on another folder' }
$service = Get-CimInstance Win32_Service -Filter "Name='omniphony-renderer'"
if ($service.PathName -ne "$expected --osc-metering") { Fail "service command line after an upgrade from another folder: $($service.PathName)" }
if ($service.StartName -ne $account) { Fail "service account after an upgrade from another folder: $($service.StartName)" }
if ($service.State -ne 'Running') { Fail "the service is not running from this install: $($service.State)" }
Stop-Service omniphony-renderer
Remove-Item -Recurse -Force $denied
& sc.exe config omniphony-renderer binPath= $expected | Out-Null

Write-Host '== a service that cannot start again fails the upgrade'
# The renderer it was stopped for gives up as it starts: the installer must
# say so with its exit code.
& sc.exe config omniphony-renderer obj= LocalSystem | Out-Null
Start-Service omniphony-renderer
& sc.exe config omniphony-renderer binPath= "$expected --standin-fail-start" | Out-Null
if ($LASTEXITCODE -ne 0) { Fail "could not make the stand-in service fail ($LASTEXITCODE)" }
$code = Setup $v2 @('/S', '/ALLUSERS')
if ($code -eq 0) { Fail 'the upgrade reported success with its service left stopped' }
if ((Get-Service omniphony-renderer).Status -eq 'Running') { Fail 'the stand-in that fails to start is running' }
& sc.exe config omniphony-renderer binPath= $expected | Out-Null

Write-Host '== a config folder whose permissions cannot be changed fails the install'
# Owned by SYSTEM and granted to SYSTEM alone: the installer, elevated,
# cannot grant it to the users. It must not report success, nor replace the
# release in place, nor set the service to start on its own (review remark
# 70). The service account's own grant cannot be refused apart from this
# one here: both need the same right over the folder.
& sc.exe config omniphony-renderer start= demand | Out-Null
$acl = Join-Path $env:TEMP 'omniphony-config-acl.txt'
& icacls.exe $config /save $acl /T /C | Out-Null
if ($LASTEXITCODE -ne 0) { Fail "could not save the config folder's permissions ($LASTEXITCODE)" }
try {
  & icacls.exe $config /setowner '*S-1-5-18' /C | Out-Null
  if ($LASTEXITCODE -ne 0) { Fail "could not give the config folder to SYSTEM ($LASTEXITCODE)" }
  & icacls.exe $config /inheritance:r /grant:r '*S-1-5-18:(OI)(CI)F' /C | Out-Null
  if ($LASTEXITCODE -ne 0) { Fail "could not lock the config folder ($LASTEXITCODE)" }
  $before = (Get-Item "$machine\uninstall.exe").LastWriteTimeUtc
  $code = Setup $v2 @('/S', '/ALLUSERS', '/SERVICE=auto')
} finally {
  # Back as it was, whatever the outcome: taken back, then its saved ACL.
  & takeown.exe /F $config /A /R /D Y | Out-Null
  & icacls.exe $config /grant '*S-1-5-32-544:(OI)(CI)F' /T /C | Out-Null
  & icacls.exe (Split-Path $config) /restore $acl /C | Out-Null
  Remove-Item -Force $acl
}
if ($code -eq 0) { Fail 'the install reported success with a config folder it could not grant' }
if ((Get-Item "$machine\uninstall.exe").LastWriteTimeUtc -ne $before) { Fail 'the failed install replaced the release in place' }
$service = Get-CimInstance Win32_Service -Filter "Name='omniphony-renderer'"
if ($service.StartMode -ne 'Manual') { Fail "the failed install set the service to start on its own: $($service.StartMode)" }

Write-Host '== per machine: uninstall'
Remove-Item -LiteralPath $handed -Force -ErrorAction SilentlyContinue
Uninstall $machine
# Handed back to the account removing the service, before it goes.
$calls = @(Get-Content -LiteralPath $handed -ErrorAction SilentlyContinue)
if ($calls -notcontains "--to me --dir $config") { Fail "the remote-control files were not handed back: $($calls -join ' | ')" }
HasNot $machine
if ($null -ne (Get-CimInstance Win32_Service -Filter "Name='omniphony-renderer'")) { Fail 'the service is still there' }
if ($null -ne (UninstallValue LocalMachine 'InstallLocation')) { Fail 'per-machine uninstall entry left' }
Has "$config\config.yaml"

Write-Host 'OK'
