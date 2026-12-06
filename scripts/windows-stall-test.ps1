# Makes a running agentgw serve stop working, on purpose, and records what agentgw does about it.
# For testing the stall watch on a Windows machine (Windows PowerShell 5.1 or 7). Nothing is killed
# here: the serve is only suspended, by pid, and agentgw itself must notice and start a new one.
#
#   .\windows-stall-test.ps1 show       # what runs now
#   .\windows-stall-test.ps1 loop       # suspend serve's main thread: serve should end itself (~120 s)
#   .\windows-stall-test.ps1 process    # suspend the whole serve: the supervisor should end it (~180 s)
#   .\windows-stall-test.ps1 restart    # suspend the whole serve, then run `agentgw restart`
#
# Every line it prints is also appended to stall-test.log next to this script.
param([Parameter(Mandatory = $true)][ValidateSet('show', 'loop', 'process', 'restart')][string]$What)

$ErrorActionPreference = 'Stop'
$state = Join-Path $env:LOCALAPPDATA 'agentgw'
$exe = Join-Path $HOME '.local\bin\agentgw.exe'
$log = Join-Path $PSScriptRoot 'stall-test.log'

Add-Type -TypeDefinition @'
using System;
using System.Runtime.InteropServices;
public static class StallTest {
    [DllImport("ntdll.dll")] public static extern int NtSuspendProcess(IntPtr process);
    [DllImport("kernel32.dll")] public static extern IntPtr OpenProcess(int access, bool inherit, int pid);
    [DllImport("kernel32.dll")] public static extern IntPtr OpenThread(int access, bool inherit, int tid);
    [DllImport("kernel32.dll")] public static extern int SuspendThread(IntPtr thread);
    [DllImport("kernel32.dll")] public static extern bool CloseHandle(IntPtr handle);
}
'@

function Say([string]$line) {
    $l = "{0} {1}" -f (Get-Date -Format 'HH:mm:ss'), $line
    Write-Output $l
    Add-Content -Path $log -Value $l
}

function ServePid { [int](Get-Content (Join-Path $state 'serve.pid') -ErrorAction SilentlyContinue) }

function Snap([string]$tag) {
    $sp = ServePid
    $a = Get-Content (Join-Path $state 'alive.json') -Raw -ErrorAction SilentlyContinue | ConvertFrom-Json
    $at = if ($a) { [DateTimeOffset]::FromUnixTimeMilliseconds([int64]$a.at).LocalDateTime.ToString('HH:mm:ss') } else { '-' }
    Say ("{0}: serve.pid={1} alive.json: pid={2} written={3} phase={4} link={5}" -f $tag, $sp, $a.pid, $at, $a.phase, $a.link)
}

function Show {
    Say ("build: " + (& $exe --build))
    Get-CimInstance Win32_Process -Filter "Name='agentgw.exe'" |
        ForEach-Object { Say ("process {0} (parent {1}) started {2}: {3}" -f $_.ProcessId, $_.ParentProcessId, $_.CreationDate.ToString('MM-dd HH:mm:ss'), $_.CommandLine) }
    Snap 'now'
    Get-Content (Join-Path $state 'logs\supervise.log') -Tail 6 | ForEach-Object { Say "supervise.log: $_" }
}

function SuspendWhole([int]$sp) {
    $h = [StallTest]::OpenProcess(0x0800, $false, $sp)   # PROCESS_SUSPEND_RESUME
    if ($h -eq [IntPtr]::Zero) { throw "cannot open serve $sp" }
    [void][StallTest]::NtSuspendProcess($h)
    [void][StallTest]::CloseHandle($h)
    Say "suspended the whole serve (pid $sp)"
}

function SuspendMain([int]$sp) {
    # The first thread of the process is its main thread, which runs agentgw's main loop
    $t = (Get-Process -Id $sp).Threads | Sort-Object { $_.StartTime } | Select-Object -First 1
    $h = [StallTest]::OpenThread(0x0002, $false, $t.Id)   # THREAD_SUSPEND_RESUME
    if ($h -eq [IntPtr]::Zero) { throw "cannot open thread $($t.Id)" }
    [void][StallTest]::SuspendThread($h)
    [void][StallTest]::CloseHandle($h)
    Say "suspended serve's main thread (pid $sp, thread $($t.Id))"
}

# Watch until a new serve reports itself working, or the time runs out. Runs `agentgw status` at the given seconds.
function WatchFor([int]$old, [int]$seconds, [int[]]$statusAt) {
    $start = Get-Date
    while (((Get-Date) - $start).TotalSeconds -lt $seconds) {
        Start-Sleep -Seconds 10
        $s = [int]((Get-Date) - $start).TotalSeconds
        Snap "+${s}s"
        if ($statusAt | Where-Object { $s -ge $_ -and $s -lt $_ + 10 }) {
            & $exe status 2>&1 | Select-Object -First 4 | ForEach-Object { Say "status: $_" }
        }
        $a = Get-Content (Join-Path $state 'alive.json') -Raw -ErrorAction SilentlyContinue | ConvertFrom-Json
        $fresh = $a -and ([DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds() - [int64]$a.at) -lt 20000
        if ($fresh -and $a.pid -ne $old -and $a.phase -eq 'running') {
            Say "a new serve (pid $($a.pid)) is working, $s s after the stall began"
            break
        }
    }
    Get-Content (Join-Path $state 'logs\supervise.log') -Tail 4 | ForEach-Object { Say "supervise.log: $_" }
    Select-String -Path (Join-Path $state 'plugin-debug.log') -Pattern 'main loop has not moved|supervisor|supervising' |
        Select-Object -Last 3 | ForEach-Object { Say ("plugin-debug.log: " + $_.Line) }
}

switch ($What) {
    'show' { Show }
    'loop' {
        Say '--- test: the main loop stops (serve should end itself after 120 s)'
        $sp = ServePid; Snap 'before'
        SuspendMain $sp
        WatchFor $sp 240 @(30)
    }
    'process' {
        Say '--- test: the whole serve stops (the supervisor should end it after 180 s)'
        $sp = ServePid; Snap 'before'
        SuspendWhole $sp
        WatchFor $sp 300 @(30)
    }
    'restart' {
        Say '--- test: agentgw restart while serve is stopped'
        $sp = ServePid; Snap 'before'
        SuspendWhole $sp
        Start-Sleep -Seconds 25
        & $exe status 2>&1 | Select-Object -First 4 | ForEach-Object { Say "status: $_" }
        $t = Get-Date
        & $exe restart 2>&1 | ForEach-Object { Say "restart: $_" }
        Say ("restart took {0:N0} s" -f ((Get-Date) - $t).TotalSeconds)
        Snap 'after'
        & $exe status 2>&1 | Select-Object -First 4 | ForEach-Object { Say "status: $_" }
    }
}
