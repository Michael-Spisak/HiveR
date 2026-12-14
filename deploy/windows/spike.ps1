<#
.SYNOPSIS
  Test whether this Windows 11 machine can run a HiveR node that starts with nobody logged in.
  Run in "Windows PowerShell (Administrator)":

    powershell -ExecutionPolicy Bypass -File .\spike.ps1            # set up (run again if it asks you to restart)
    powershell -ExecutionPolicy Bypass -File .\spike.ps1 -Report    # after a restart: wait 3 minutes, THEN log in, run this
    powershell -ExecutionPolicy Bypass -File .\spike.ps1 -Cleanup   # remove everything the test created
#>
param([switch]$Report, [switch]$Cleanup)

$ErrorActionPreference = 'Stop'
$Dir = 'C:\ProgramData\hiver'
$User = 'hiver-node'
$Distro = 'hiver'
$Task = 'HiveR node'
$Image = 'https://releases.ubuntu.com/24.04/ubuntu-24.04.5-wsl-amd64.wsl'
$ImageSha = 'bb415d824822c4b878125729af451a5d18fb13d1cf5cbed9a7393ad64ac6039e'
$env:WSL_UTF8 = '1'

function Say($t) { Write-Host "`n$t" -ForegroundColor Yellow }
function Fail($t) { Write-Host "STOP: $t" -ForegroundColor Red; exit 1 }

$me = [Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()
if (-not $me.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { Fail 'start PowerShell with "Run as administrator"' }

# WSL distributions belong to one Windows user, so everything with wsl.exe runs as that user.
function New-Password {
    $b = New-Object byte[] 24
    [Security.Cryptography.RandomNumberGenerator]::Create().GetBytes($b)
    'Hv1!' + [Convert]::ToBase64String($b)
}

function Invoke-AsNode([string]$Password, [string]$Command) {
    $a = New-ScheduledTaskAction -Execute 'cmd.exe' -Argument "/c set WSL_UTF8=1&& $Command >> $Dir\setup.log 2>&1"
    Register-ScheduledTask -TaskName 'HiveR setup' -Action $a -User $User -Password $Password -Force | Out-Null
    Start-ScheduledTask -TaskName 'HiveR setup'
    do { Start-Sleep 3 } while ((Get-ScheduledTask -TaskName 'HiveR setup').State -eq 'Running')
    $code = (Get-ScheduledTaskInfo -TaskName 'HiveR setup').LastTaskResult
    Unregister-ScheduledTask -TaskName 'HiveR setup' -Confirm:$false
    if ($code -ne 0) { Get-Content "$Dir\setup.log" -Tail 20; Fail "a step failed (code $code): $Command" }
}

if ($Cleanup) {
    Unregister-ScheduledTask -TaskName $Task -Confirm:$false -ErrorAction SilentlyContinue
    if (Get-LocalUser -Name $User -ErrorAction SilentlyContinue) {
        $pw = New-Password
        Set-LocalUser -Name $User -Password (ConvertTo-SecureString $pw -AsPlainText -Force)
        try { Invoke-AsNode $pw "wsl.exe --unregister $Distro" } catch { Write-Host 'no distribution to remove' }
        Remove-LocalUser -Name $User
    }
    Remove-Item -Recurse -Force $Dir -ErrorAction SilentlyContinue
    Say 'Removed the task, the account, the Linux system and the folder. WSL itself stays installed.'
    exit 0
}

if ($Report) {
    if (-not (Test-Path "$Dir\spike.log")) { Fail 'no log: run the setup first, then restart' }
    $boot = (Get-CimInstance Win32_OperatingSystem).LastBootUpTime
    $logon = (Get-Process explorer -ErrorAction SilentlyContinue | Sort-Object StartTime | Select-Object -First 1).StartTime
    $after = Get-Content "$Dir\spike.log" | Where-Object { $_ -match '^(\S+) alive' -and ([datetime]$Matches[1]).ToLocalTime() -gt $boot }
    Say "Windows started $boot, you logged in $logon"
    if (-not $after) { Fail 'the Linux system did not start after the restart' }
    $first = ([datetime](($after[0] -split ' ')[0])).ToLocalTime()
    Write-Host "first sign of life: $first"
    Write-Host ($after | Select-Object -Last 1)
    if ($logon -and $first -lt $logon) { Say 'PASS: it ran before anyone logged in.' }
    else { Say 'NOT PROVEN: it only ran after the login. Restart, wait 3 minutes before logging in, and report again.' }
    Write-Host 'Copy all of the lines above back into the chat.'
    exit 0
}

Say '1/5 This machine'
$os = Get-CimInstance Win32_OperatingSystem
$gpu = Get-Command nvidia-smi -ErrorAction SilentlyContinue
Write-Host "$($os.Caption) $($os.Version), $([math]::Round($os.TotalVisibleMemorySize/1MB)) GB RAM"
if ($gpu) { & nvidia-smi --query-gpu=name,memory.total,driver_version --format=csv,noheader }
else { Write-Host 'No nvidia-smi: install the current NVIDIA driver from nvidia.com (GPU is tested later).' }
if ((Get-CimInstance Win32_ComputerSystem).HypervisorPresent -eq $false -and
    (Get-CimInstance Win32_Processor).VirtualizationFirmwareEnabled -eq $false) {
    Fail 'virtualization is off. Turn on "Intel VT-x" or "AMD SVM" in the BIOS/UEFI settings.'
}

Say '2/5 Windows Subsystem for Linux'
& wsl.exe --status *> $null
if ($LASTEXITCODE -ne 0) {
    & wsl.exe --install --no-distribution
    Fail 'WSL was just installed. Restart Windows, then run this script again.'
}
& wsl.exe --update

Say "3/5 Account $User (no one needs to know its password)"
New-Item -ItemType Directory -Force $Dir | Out-Null
$pw = New-Password
$secure = ConvertTo-SecureString $pw -AsPlainText -Force
if (Get-LocalUser -Name $User -ErrorAction SilentlyContinue) { Set-LocalUser -Name $User -Password $secure }
else { New-LocalUser -Name $User -Password $secure -PasswordNeverExpires -Description 'Runs the HiveR node' | Out-Null }
# By SID, because group names are translated. 545 = Users, 559 = may run tasks without being logged on.
foreach ($sid in 'S-1-5-32-545', 'S-1-5-32-559') {
    Add-LocalGroupMember -SID $sid -Member $User -ErrorAction SilentlyContinue
}
# Only administrators, the system and the node account may write here.
& icacls.exe $Dir /inheritance:r /grant '*S-1-5-32-544:(OI)(CI)F' '*S-1-5-18:(OI)(CI)F' "${User}:(OI)(CI)M" | Out-Null

Say '4/5 Linux (Ubuntu 24.04, 390 MB download) and Docker'
$file = "$Dir\ubuntu.wsl"
if (-not (Test-Path $file) -or (Get-FileHash $file).Hash -ne $ImageSha) {
    & curl.exe -fL -o $file $Image
    if ((Get-FileHash $file).Hash -ne $ImageSha) { Fail 'the download does not match its checksum; run again' }
}
if (-not (Test-Path "$Dir\distro\ext4.vhdx")) { Invoke-AsNode $pw "wsl.exe --import $Distro $Dir\distro $file --version 2" }
Invoke-AsNode $pw "wsl.exe -d $Distro -u root -- sh -c ""printf '[boot]\nsystemd=true\n' > /etc/wsl.conf"""
Invoke-AsNode $pw "wsl.exe --terminate $Distro"
Invoke-AsNode $pw "wsl.exe -d $Distro -u root -- sh -c ""apt-get update && DEBIAN_FRONTEND=noninteractive apt-get install -y docker.io && systemctl enable --now docker"""

Say '5/5 Start at boot'
$script = @'
#!/bin/sh
while :; do
  gpu=$(/usr/lib/wsl/lib/nvidia-smi --query-gpu=name,memory.total --format=csv,noheader 2>&1 | head -n 1)
  docker=$(docker info --format ok 2>&1 | head -n 1)
  echo "$(date -u +%Y-%m-%dT%H:%M:%SZ) alive docker=[$docker] gpu=[$gpu]" >> /mnt/c/ProgramData/hiver/spike.log
  sleep 30
done
'@
[IO.File]::WriteAllText("$Dir\heartbeat.sh", $script.Replace("`r`n", "`n"))
$action = New-ScheduledTaskAction -Execute 'wsl.exe' -Argument "-d $Distro -u root -- sh /mnt/c/ProgramData/hiver/heartbeat.sh"
$trigger = New-ScheduledTaskTrigger -AtStartup
$settings = New-ScheduledTaskSettingsSet -ExecutionTimeLimit 0 -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries `
    -RestartCount 10 -RestartInterval (New-TimeSpan -Minutes 1)
Register-ScheduledTask -TaskName $Task -Action $action -Trigger $trigger -Settings $settings -User $User -Password $pw -Force | Out-Null
Start-ScheduledTask -TaskName $Task
Start-Sleep 45
if (-not (Test-Path "$Dir\spike.log")) { Fail "the task did not write a log (result $((Get-ScheduledTaskInfo -TaskName $Task).LastTaskResult))" }
Get-Content "$Dir\spike.log" -Tail 1

Say 'Set up. Now restart Windows, wait 3 minutes at the login screen, log in, and run:'
Write-Host '  powershell -ExecutionPolicy Bypass -File .\spike.ps1 -Report'
