# Install agentgw on Windows as a machine: install psmux and Claude Code if they are missing ->
# fetch the binary -> connect to the gateway -> register the scheduled task and start it.
#
#   irm https://raw.githubusercontent.com/takashito/agentgw/main/scripts/install.ps1 | iex
#
# Or from a file, which also takes options:
#   powershell -ExecutionPolicy Bypass -File install.ps1 [-From <agentgw.exe>] [-Name <name>] [-ConnectionFile <file>]
#
# Windows joins as a **machine** only; the gateway stays elsewhere. On the gateway, make the
# connection string first:
#   agentgw add-machine --print <name>
# and paste it when this script asks.
#
# **This is for the first install.** Later versions arrive with `update`, like every other machine.
#
# Run it in an **administrator** PowerShell (Windows PowerShell 5.1 or PowerShell 7). The task starts
# at boot, and Windows lets only an administrator register a boot trigger (measured 2026-11-14: the
# same task with no trigger registered from a normal shell; with the boot trigger, "Access is denied").
# The task then runs as you whether or not you are logged in, so Windows asks for your password once
# (Get-Credential hands it to Task Scheduler; agentgw never sees it). Left empty, for an account
# that has none, the task is registered without one.
#
# Environment:
#   AGENTGW_STATE_DIR  state directory (default: %LOCALAPPDATA%\agentgw)
#   AGENTGW_REPO       repository to fetch releases from (default: takashito/agentgw)
#   AGENTGW_TAG        release tag to fetch (default: the latest release)
param(
    [string]$From,
    [string]$Name,
    # A file holding the connection string, instead of pasting it (deleted once it is used)
    [string]$ConnectionFile
)
# **Through `iex` this runs inside the user's own session.** The script block keeps its settings and
# functions out of it, and stopping is a throw: `exit` would close the window, the reason with it
$stop = 'agentgw install stopped'
$stateBefore = $env:AGENTGW_STATE_DIR
try { & {
$ErrorActionPreference = 'Stop'
# Runs in the Windows PowerShell 5.1 every Windows has, as well as in PowerShell 7. Hence: ASCII only
# (5.1 reads a script without a BOM as the ANSI code page), TLS 1.2 by hand, -UseBasicParsing
$ProgressPreference = 'SilentlyContinue'
[Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12

function Say([string]$s) { Write-Host $s }
function Ok([string]$s) { Write-Host "  ok $s" }
function Fail([string]$s) { Write-Host "  x $s" -ForegroundColor Red; throw $stop }

$repo = if ($env:AGENTGW_REPO) { $env:AGENTGW_REPO } else { 'takashito/agentgw' }
$stateDir = if ($env:AGENTGW_STATE_DIR) { $env:AGENTGW_STATE_DIR } else { Join-Path $env:LOCALAPPDATA 'agentgw' }
$bin = Join-Path $HOME '.local\bin'
$exe = Join-Path $bin 'agentgw.exe'
# The machine's CPU, not this shell's (an emulated x64 shell sees AMD64 in PROCESSOR_ARCHITECTURE)
$cpu = if ($env:PROCESSOR_ARCHITEW6432) { $env:PROCESSOR_ARCHITEW6432 } else { $env:PROCESSOR_ARCHITECTURE }
$arch = if ($cpu -eq 'ARM64') { 'aarch64' } else { 'x86_64' }
$triple = "$arch-pc-windows-gnullvm"


$admin = ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
if (-not $admin) {
    Fail 'Open PowerShell with "Run as administrator" and run this again (Windows lets only an administrator register a task that starts at boot).'
}

$stateEnv = Join-Path $stateDir '.env'
Say "`nagentgw install - Windows ($triple)`n"
if (-not ((Test-Path $stateEnv) -and (Select-String -Path $stateEnv -Pattern '^AGENTGW_BRIDGE_ROLE=machine' -Quiet))) {
    Say '  This PC joins agentgw as an extra machine. The gateway, which talks to Slack, runs on a Mac or Linux'
    Say '  machine and must be set up first: https://github.com/takashito/agentgw#quick-start'
    Say '  You will need its terminal in a moment, to make a connection string for this PC.'
    Say ''
}

# A program on the PATH new processes get, which is also the one the scheduled task gets. This
# window's own PATH may be older. Without the Store's alias folder: agentgw leaves it out as well
function Find-OnPath([string]$name) {
    foreach ($scope in 'Machine', 'User') {
        foreach ($dir in ([Environment]::GetEnvironmentVariable('Path', $scope) -split ';')) {
            $dir = $dir.Trim().Trim('"')
            if (-not $dir -or $dir -like '*\WindowsApps*') { continue }
            $at = $dir.TrimEnd('\') + '\' + $name
            if (Test-Path -LiteralPath $at -PathType Leaf) { return $at }
        }
    }
}

# 1. psmux (tmux for Windows) - agentgw keeps its agents in it
#
# **Installed with psmux's own setup program, not winget**: winget is missing on some PCs, and is not
# ready yet on others that have it. The version is the one agentgw is tested with, so its checksum can
# stand here. The setup adds its folder to the user's PATH, which is how agentgw finds it. A psmux that is
# already there is used as it is: where winget puts it (tmux_bin in src/agent/tmux.rs looks in the
# same places), or anywhere on the PATH
function Find-Psmux {
    foreach ($root in (Join-Path $env:LOCALAPPDATA 'Microsoft\WinGet'), (Join-Path $env:ProgramFiles 'WinGet')) {
        foreach ($at in 'Links\tmux.exe', 'Packages\marlocarlo.psmux_*\tmux.exe') {
            $found = Get-Item (Join-Path $root $at) -ErrorAction SilentlyContinue | Select-Object -First 1
            if ($found) { return $found.FullName }
        }
    }
    # psmux.exe beside it tells psmux from another tmux.exe
    $psmux = Find-OnPath 'psmux.exe'
    if ($psmux) {
        $found = Join-Path (Split-Path $psmux) 'tmux.exe'
        if (Test-Path -LiteralPath $found) { return $found }
    }
}
$psmuxVersion = '3.4.0'
$psmuxCpu, $psmuxSum = if ($arch -eq 'aarch64') { 'arm64', '7674d78e26e6e24e3f8ab9a924582f0782bcfe257764451df85092cd31f06a4b' } else { 'x64', '2336dab42099e5ecfe62f0cbdeb0f295d4bee47583ba1e8b96728febd3e4b1bb' }
$tmux = Find-Psmux
if (-not $tmux) {
    Say "  - installing psmux $psmuxVersion, which keeps Claude running in the background"
    $setup = Join-Path ([IO.Path]::GetTempPath()) "psmux-v$psmuxVersion-$psmuxCpu-setup.exe"
    $why = ''
    try {
        Invoke-WebRequest "https://github.com/psmux/psmux/releases/download/v$psmuxVersion/psmux-v$psmuxVersion-$psmuxCpu-setup.exe" -OutFile $setup -UseBasicParsing
        $got = (Get-FileHash $setup -Algorithm SHA256).Hash.ToLower()
        if ($got -ne $psmuxSum) { throw "the downloaded file is not the expected one (checksum $got)" }
        $code = (Start-Process $setup -ArgumentList '/S' -Wait -PassThru).ExitCode
        $tmux = Find-Psmux
        if (-not $tmux) { $why = "its setup program ended without installing it (exit code $code)" }
    } catch {
        $why = $_.Exception.Message
    }
    Remove-Item $setup -Force -ErrorAction SilentlyContinue
    if (-not $tmux) {
        Fail "psmux was not installed: $why`n`n    1. Check that this PC can open https://github.com, and that antivirus software did not block psmux`n    2. Run this installer again`n`n    Or install psmux yourself from https://github.com/psmux/psmux/releases, then run this installer again."
    }
}
Ok "psmux: $((& $tmux -V | Select-Object -First 1))"

# 2. Claude Code, the standalone CLI (not the one inside the desktop app)
#
# Anthropic's own installer, in a PowerShell of its own: it stops with `exit`, which would close this window
function Find-Claude {
    $own = Join-Path $bin 'claude.exe'
    if (Test-Path $own) { return $own }
    Find-OnPath 'claude.exe'
}
$claude = Find-Claude
if (-not $claude) {
    Say '  - installing Claude Code with its official installer, https://claude.ai/install.ps1 (this can take a few minutes)'
    powershell.exe -NoProfile -ExecutionPolicy Bypass -Command "`$ErrorActionPreference = 'Stop'; [Net.ServicePointManager]::SecurityProtocol = [Net.ServicePointManager]::SecurityProtocol -bor [Net.SecurityProtocolType]::Tls12; Invoke-RestMethod https://claude.ai/install.ps1 | Invoke-Expression"
    $code = $LASTEXITCODE
    $claude = Find-Claude
    if (-not $claude) {
        Fail "Claude Code was not installed. The reason is above (exit code $code).`n`n    1. Fix what it says. If it could not download, check that this PC can open https://claude.ai`n    2. Run this installer again"
    }
}
Ok "Claude Code: $((& $claude --version 2>&1 | Out-String).Trim())"

# 3. The agentgw binary
New-Item -ItemType Directory -Force $bin | Out-Null
$new = Join-Path $bin 'agentgw.new.exe'
if ($From) {
    Copy-Item $From $new -Force
    Ok "using $From"
} else {
    $tag = $env:AGENTGW_TAG
    if (-not $tag) { $tag = (Invoke-RestMethod "https://api.github.com/repos/$repo/releases/latest").tag_name }
    $url = "https://github.com/$repo/releases/download/$tag/agentgw-$triple"
    Say "  - downloading agentgw $tag"
    Invoke-WebRequest $url -OutFile $new -UseBasicParsing
    $want = (((New-Object Net.WebClient).DownloadString("$url.sha256")) -split '\s+')[0].Trim().ToLower()
    $got = (Get-FileHash $new -Algorithm SHA256).Hash.ToLower()
    if ($want -ne $got) { Remove-Item $new; Fail "checksum mismatch (expected $want, got $got)" }
    Ok "agentgw $tag (checksum matches)"
}
# A running agentgw.exe cannot be overwritten, but it can be renamed
if (Test-Path $exe) {
    Remove-Item (Join-Path $bin 'agentgw.prev.exe') -Force -ErrorAction SilentlyContinue
    Move-Item $exe (Join-Path $bin 'agentgw.prev.exe') -Force
}
Move-Item $new $exe -Force
Ok "installed $exe - $((& $exe --build | Out-String).Trim())"

# 4. Connect to the gateway (once)
$env:AGENTGW_STATE_DIR = $stateDir
$envFile = Join-Path $stateDir '.env'
$linked = (Test-Path $envFile) -and (Select-String -Path $envFile -Pattern '^AGENTGW_BRIDGE_ROLE=machine' -Quiet)
if ($linked) {
    Ok 'already connected to a gateway (leaving .env as it is)'
} else {
    if (-not $Name) {
        $default = $env:COMPUTERNAME.ToLower()
        $Name = Read-Host "  Name of this machine as the gateway will know it [$default]"
        if (-not $Name) { $Name = $default }
    }
    Say "  Now run this on the gateway, and copy the long line it prints:"
    Say "      ~/.local/bin/agentgw add-machine --print $Name"
    Say '  It works like a password: do not send it through Slack.'
    if ($ConnectionFile) {
        $conn = (Get-Content -Raw $ConnectionFile).Trim()
    } else {
        $secure = Read-Host '  Paste it here (it is not shown)' -AsSecureString
        $conn = [Runtime.InteropServices.Marshal]::PtrToStringBSTR([Runtime.InteropServices.Marshal]::SecureStringToBSTR($secure))
    }
    if (-not $conn) { Fail 'no connection string given' }
    # Without this, Windows PowerShell 5.1 pipes with a byte-order mark in front
    $OutputEncoding = New-Object Text.UTF8Encoding $false
    $conn | & $exe link --name $Name -
    if ($LASTEXITCODE -ne 0) { Fail 'This is not a connection string agentgw can use (the reason is above). Copy the whole line from the gateway and run this again.' }
    Ok "connected as $Name"
    if ($ConnectionFile) { Remove-Item $ConnectionFile -Force }
}

# 5. The scheduled task (asks for your Windows password) - then started
& $exe install
if ($LASTEXITCODE -ne 0) {
    Fail 'agentgw install failed (see above)'
}
Start-Sleep 5
& $exe status
# Claude Code answers with exit code 0 when it is signed in (or has an API key)
& $claude auth status | Out-Null
$signedIn = $LASTEXITCODE -eq 0
if (-not $Name) {
    $Name = (Select-String -Path $stateEnv -Pattern '^AGENTGW_BRIDGE_ID=(.+)$' | Select-Object -Last 1).Matches[0].Groups[1].Value.Trim()
}
Say "`nDone. agentgw runs on this PC. On the gateway, ``~/.local/bin/agentgw status`` lists it once it has connected."
Say "`nNext, in a Slack channel the bot is in:"
Say "  1. Choose the folder Claude works in on this PC:  @<bot> route ${Name}:C:\path\to\project"
if ($signedIn) {
    Say '  2. Ask for something:  @<bot> what is in this folder?'
} else {
    Say '  2. Sign in to Claude on this PC (not done yet):   @<bot> login'
    Say '     The bot answers with a link. Open it, sign in, and paste the code you get into the same thread.'
    Say '  3. Ask for something:  @<bot> what is in this folder?'
}
} } catch {
    # Fail has already said why
    if ($_.Exception.Message -ne $stop) { Write-Host "  x $($_.Exception.Message)" -ForegroundColor Red }
    if ($PSCommandPath) { exit 1 }
} finally {
    $env:AGENTGW_STATE_DIR = $stateBefore
}
