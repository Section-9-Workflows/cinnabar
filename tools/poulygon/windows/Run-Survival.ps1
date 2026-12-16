param([string]$Root = (Split-Path -Parent $MyInvocation.MyCommand.Path))
$ErrorActionPreference = 'Stop'
$enabled = Join-Path $Root 'survival.enabled'
$history = Join-Path $Root 'survival-logs'
$journal = Join-Path $Root 'survival-supervisor.log'
$stateRoot = Join-Path $env:LOCALAPPDATA 'Poulygon\realms'
$lease = $null
$game = $null

# Storage safety backstop matching launcher thresholds (PowerShell 2.0 compatible).
$HOLD_EXIT_CODE = 75
$MIN_FREE_STOP_BYTES = [int64]10737418240 + [int64]268435456   # 10 GiB + 256 MiB
$BOT_CAP_STOP_BYTES = [int64]2899102925                         # 90% of 3 GiB cap

function Record([string]$Message) {
    if ((Test-Path $journal) -and (Get-Item $journal).Length -gt 5242880) {
        # S6: archive rotated supervisor log into survival-logs/ instead of overwriting .previous.
        [void][IO.Directory]::CreateDirectory($history)
        $rstamp = Get-Date -Format 'yyyyMMdd-HHmmss-fff'
        Move-Item $journal (Join-Path $history ($rstamp + '-survival-supervisor.log')) -Force
    }
    Add-Content -LiteralPath $journal -Value ((Get-Date -Format o) + ' ' + $Message)
}

function Get-DriveFreeBytes([string]$PathToCheck) {
    try {
        $driveLetter = $PathToCheck.Substring(0, 1)
        $di = New-Object System.IO.DriveInfo($driveLetter)
        return [int64]$di.AvailableFreeSpace
    } catch {
        return [int64]0
    }
}

function Get-TreeBytes([string]$DirPath) {
    if (!(Test-Path $DirPath)) { return [int64]0 }
    $sum = [int64]0
    $item = Get-Item -LiteralPath $DirPath -ErrorAction SilentlyContinue
    if ($null -eq $item) { return [int64]0 }
    if (-not $item.PSIsContainer) { return [int64]$item.Length }
    Get-ChildItem -LiteralPath $DirPath -Recurse -Force -ErrorAction SilentlyContinue |
        Where-Object { -not $_.PSIsContainer } |
        ForEach-Object { $sum += [int64]$_.Length }
    return $sum
}

function Get-BotUsageBytes {
    $total = [int64]0
    foreach ($p in @(
        (Join-Path $stateRoot 'spool'),
        (Join-Path $stateRoot 'progress'),
        (Join-Path $stateRoot 'game.log'),
        (Join-Path $stateRoot 'game.log.prev'),
        (Join-Path $stateRoot 'core.log'),
        (Join-Path $Root 'manders-link.log'),
        (Join-Path $Root 'survival-supervisor.log'),
        (Join-Path $Root 'survival-supervisor.log.previous'),
        (Join-Path $Root 'game-launch.stdout.log'),
        (Join-Path $Root 'game-launch.stderr.log'),
        (Join-Path $Root 'upload-spool.last.log'),
        $history
    )) {
        $total += (Get-TreeBytes $p)
    }
    if (Test-Path $stateRoot) {
        Get-ChildItem -LiteralPath $stateRoot -Filter 'poulygon-*' -Force -ErrorAction SilentlyContinue |
            ForEach-Object { $total += (Get-TreeBytes $_.FullName) }
    }
    return $total
}

function Close-Game {
    if ($game.HasExited) { return }
    $children = @(Get-WmiObject Win32_Process -Filter ("ParentProcessId=" + $game.Id + " AND Name='poulygon-realms.exe'"))
    foreach ($child in $children) {
        $client = Get-Process -Id $child.ProcessId -ErrorAction SilentlyContinue
        if ($client) { [void]$client.CloseMainWindow() }
    }
    # Allow 20 seconds for graceful shutdown, state save, and segment sealing.
    if (!$game.WaitForExit(20000)) {
        foreach ($child in $children) {
            $client = Get-Process -Id $child.ProcessId -ErrorAction SilentlyContinue
            if ($client -and !$client.HasExited) { $client.Kill(); $client.WaitForExit() }
        }
        if (!$game.WaitForExit(2000)) { $game.Kill(); $game.WaitForExit() }
    }
}

function Run-StorageHold([string]$ExePath) {
    Record 'Entering storage hold: draining spool via upload-spool before resuming play.'
    $holdStarted = Get-Date
    $holdLog = Join-Path $Root 'upload-spool.last.log'
    while (Test-Path $enabled) {
        # S6: capture short hold output to bounded upload-spool.last.log so reason is logged.
        $cmdArgs = '/d /s /c ""' + $ExePath + '" upload-spool >"' + $holdLog + '" 2>&1"'
        $proc = Start-Process -FilePath $env:ComSpec -ArgumentList $cmdArgs -WorkingDirectory $Root -WindowStyle Hidden -PassThru
        $h = $proc.Handle
        $proc.WaitForExit()
        $rc = $proc.ExitCode
        $proc.Dispose()
        $summary = ''
        if (Test-Path $holdLog) {
            try {
                $lines = @(Get-Content -LiteralPath $holdLog -ErrorAction SilentlyContinue)
                if ($lines.Count -gt 0) { $summary = $lines[$lines.Count - 1] }
            } catch {}
        }
        if ($rc -eq 0) {
            # C7: enforce a minimum 15-second cooldown even when hold cleared immediately
            # (e.g. non-space stop such as a transient full log queue).
            $elapsed = [int]((Get-Date) - $holdStarted).TotalSeconds
            if ($elapsed -lt 15) {
                $wait = 15 - $elapsed
                for ($i = 0; $i -lt $wait -and (Test-Path $enabled); $i++) {
                    Start-Sleep -Seconds 1
                }
            }
            Record ('Storage hold cleared: ' + $summary)
            return
        }
        Record ('Storage hold active (upload-spool exit ' + $rc + ', ' + $summary + '); retrying in 60 seconds.')
        for ($i = 0; $i -lt 60 -and (Test-Path $enabled); $i++) {
            Start-Sleep -Seconds 1
        }
    }
}

try {
    $lease = [IO.File]::Open((Join-Path $Root 'survival.lock'), 'OpenOrCreate', 'ReadWrite', 'None')
} catch {
    throw 'Another survival launcher is already running.'
}
try {
    if (Get-Process poulygon-realms -ErrorAction SilentlyContinue) {
        throw 'Close the existing game before starting unattended survival.'
    }
    $exe = Join-Path $Root 'poulygon-realms.exe'
    if (!(Test-Path $exe)) { throw 'The installed client is missing.' }
    [void][IO.Directory]::CreateDirectory($history)
    Add-Type @'
using System.Runtime.InteropServices;
public static class SurvivalPower {
    [DllImport("kernel32.dll")]
    public static extern uint SetThreadExecutionState(uint flags);
}
'@
    [void][SurvivalPower]::SetThreadExecutionState([uint32]2147483649)
    $env:POULYGON_SURVIVAL = '1'
    Remove-Item Env:POULYGON_MANUAL -ErrorAction SilentlyContinue
    [IO.File]::WriteAllText($enabled, 'Stop-Survival.ps1 removes this file to stop the run.')
    $delay = 15
    Record 'Survival started; disconnects and failures will retry. Storage hold drains before resume.'
    while (Test-Path $enabled) {
        if (Get-Process poulygon-realms -ErrorAction SilentlyContinue) {
            throw 'Another game is running; refusing to launch a duplicate.'
        }
        $stamp = Get-Date -Format 'yyyyMMdd-HHmmss-fff'
        foreach ($name in @('game-launch.stdout.log', 'game-launch.stderr.log')) {
            $path = Join-Path $Root $name
            if (Test-Path $path) { Move-Item $path (Join-Path $history ($stamp + '-' + $name)) }
        }
        # Never delete historical survival-logs without durable archive acknowledgement.
        $freeNow = Get-DriveFreeBytes $stateRoot
        $usedNow = Get-BotUsageBytes
        if ($freeNow -le $MIN_FREE_STOP_BYTES -or $usedNow -ge $BOT_CAP_STOP_BYTES) {
            Record ('Pre-launch storage watchdog triggered: free=' + $freeNow + ' used=' + $usedNow)
            Run-StorageHold $exe
            continue
        }

        $started = Get-Date
        # Direct file handles avoid PowerShell 2's asynchronous output redirection.
        $arguments = '/d /s /c ""' + $exe + '" observe 1>"' + (Join-Path $Root 'game-launch.stdout.log') + '" 2>"' + (Join-Path $Root 'game-launch.stderr.log') + '""'
        $game = Start-Process -FilePath $env:ComSpec -ArgumentList $arguments -WorkingDirectory $Root -WindowStyle Hidden -PassThru
        # Keep the process handle so Windows PowerShell retains the exit code after exit.
        $handle = $game.Handle
        Record ('Game started; process ' + $game.Id)
        $watchdogTicks = 0
        $watchdogStopped = $false
        while (!$game.WaitForExit(2000)) {
            if (!(Test-Path $enabled)) {
                Record 'Stop requested; closing the game.'
                Close-Game
                break
            }
            $watchdogTicks++
            if (($watchdogTicks % 5) -eq 0) {
                $freeLive = Get-DriveFreeBytes $stateRoot
                $usedLive = Get-BotUsageBytes
                if ($freeLive -le $MIN_FREE_STOP_BYTES -or $usedLive -ge $BOT_CAP_STOP_BYTES) {
                    Record ('Live storage watchdog triggered: free=' + $freeLive + ' used=' + $usedLive + '; closing game for hold.')
                    $watchdogStopped = $true
                    Close-Game
                    break
                }
            }
        }
        $code = $game.ExitCode
        $seconds = [int]((Get-Date) - $started).TotalSeconds
        $game.Dispose()
        $game = $null
        Record ('Game exited; code ' + $code + ', running seconds ' + $seconds)
        if (!(Test-Path $enabled)) { break }
        if ($watchdogStopped -or $code -eq $HOLD_EXIT_CODE) {
            Run-StorageHold $exe
            $delay = 15
            continue
        }
        if ($code -eq 0) { break }
        if ($null -eq $code) { throw 'No exit code is available; stopping to avoid an unknown restart.' }
        if ($seconds -ge 120) { $delay = 15 }
        Record ('Retrying in ' + $delay + ' seconds.')
        for ($remaining = $delay; $remaining -gt 0 -and (Test-Path $enabled); $remaining--) {
            Start-Sleep -Seconds 1
        }
        $delay = [Math]::Min(300, $delay * 2)
    }
    Record 'Survival stopped.'
} catch {
    Record ('Supervisor stopped: ' + $_.Exception.Message)
    throw
} finally {
    if ($game -ne $null) {
        Close-Game
        $game.Dispose()
    }
    Remove-Item -LiteralPath $enabled -Force -ErrorAction SilentlyContinue
    if ('SurvivalPower' -as [type]) {
        [void][SurvivalPower]::SetThreadExecutionState([uint32]2147483648)
    }
    $lease.Dispose()
}
