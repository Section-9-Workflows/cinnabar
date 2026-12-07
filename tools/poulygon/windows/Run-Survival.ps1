param([string]$Root = (Split-Path -Parent $MyInvocation.MyCommand.Path))
$ErrorActionPreference = 'Stop'
$enabled = Join-Path $Root 'survival.enabled'
$history = Join-Path $Root 'survival-logs'
$journal = Join-Path $Root 'survival-supervisor.log'
$lease = $null
$game = $null

function Record([string]$Message) {
    if ((Test-Path $journal) -and (Get-Item $journal).Length -gt 5242880) {
        Move-Item $journal ($journal + '.previous') -Force
    }
    Add-Content -LiteralPath $journal -Value ((Get-Date -Format o) + ' ' + $Message)
}

function Close-Game {
    if ($game.HasExited) { return }
    $children = @(Get-WmiObject Win32_Process -Filter ("ParentProcessId=" + $game.Id + " AND Name='poulygon-realms.exe'"))
    foreach ($child in $children) {
        $client = Get-Process -Id $child.ProcessId -ErrorAction SilentlyContinue
        if ($client) { [void]$client.CloseMainWindow() }
    }
    if (!$game.WaitForExit(10000)) {
        foreach ($child in $children) {
            $client = Get-Process -Id $child.ProcessId -ErrorAction SilentlyContinue
            if ($client -and !$client.HasExited) { $client.Kill(); $client.WaitForExit() }
        }
        if (!$game.WaitForExit(2000)) { $game.Kill(); $game.WaitForExit() }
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
    Record 'Survival started; disconnects and failures will retry. A normal game exit stops the run.'
    while (Test-Path $enabled) {
        if (Get-Process poulygon-realms -ErrorAction SilentlyContinue) {
            throw 'Another game is running; refusing to launch a duplicate.'
        }
        $stamp = Get-Date -Format 'yyyyMMdd-HHmmss-fff'
        foreach ($name in @('game-launch.stdout.log', 'game-launch.stderr.log')) {
            $path = Join-Path $Root $name
            if (Test-Path $path) { Move-Item $path (Join-Path $history ($stamp + '-' + $name)) }
        }
        Get-ChildItem $history -Filter '*.log' | Sort-Object LastWriteTime -Descending |
            Select-Object -Skip 40 | Remove-Item -Force
        $started = Get-Date
        # Direct file handles avoid PowerShell 2's asynchronous output redirection.
        $arguments = '/d /s /c ""' + $exe + '" observe 1>"' + (Join-Path $Root 'game-launch.stdout.log') + '" 2>"' + (Join-Path $Root 'game-launch.stderr.log') + '""'
        $game = Start-Process -FilePath $env:ComSpec -ArgumentList $arguments -WorkingDirectory $Root -WindowStyle Hidden -PassThru
        # Keep the process handle so Windows PowerShell retains the exit code after exit.
        $handle = $game.Handle
        Record ('Game started; process ' + $game.Id)
        while (!$game.WaitForExit(2000)) {
            if (!(Test-Path $enabled)) {
                Record 'Stop requested; closing the game.'
                Close-Game
                break
            }
        }
        $code = $game.ExitCode
        $seconds = [int]((Get-Date) - $started).TotalSeconds
        $game.Dispose()
        $game = $null
        Record ('Game exited; code ' + $code + ', running seconds ' + $seconds)
        if (!(Test-Path $enabled) -or $code -eq 0) { break }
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
