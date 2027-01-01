//! The Windows stand-in for launchd / systemd: a scheduled task that starts at boot and runs as the
//! user **whether or not anyone is logged in**, and `agentgw supervise` inside it, which keeps one
//! `agentgw serve` running.
//!
//! Why this shape (measured on a Windows 11 ARM64 machine, 2026-11-14):
//! - A task set to "run whether the user is logged on or not" runs in session 0 as the user. The
//!   user's profile, `~/.claude/.credentials.json` and psmux all work there — **as long as psmux
//!   does not reach the Store build of `pwsh`**, which cannot start outside a desktop. agentgw's
//!   psmux uses Windows PowerShell 5.1 and does not see the Store aliases (see `agent::tmux`).
//!   Registering it needs an administrator shell, for the boot trigger alone (measured: without
//!   a trigger a normal shell registers it; with `-AtStartup`, "Access is denied").
//! - Task Scheduler restarts a failed task after a minute at the soonest, too slow for a
//!   maintenance restart. So the task runs `supervise`, which starts `serve` again within a second.
//! - Windows has no SIGUSR1 / SIGHUP / SIGTERM to send to a background process. `restart`,
//!   `shutdown` and rereading access.json are asked for with **request files** in the state
//!   directory (`control/<what>`), which `serve` looks for every second.
//!
//! The task's password is asked for and handed over by PowerShell's own `Get-Credential`; agentgw
//! never sees it.

use crate::state_dir::StateDir;
use std::path::{Path, PathBuf};

/// What can be asked of a running `serve` / `supervise`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    /// Maintenance restart (agents keep running) — SIGUSR1 elsewhere
    Restart,
    /// Reread access.json / threads.json — SIGHUP elsewhere
    Reload,
    /// Graceful shutdown — SIGTERM elsewhere
    Shutdown,
    /// `supervise` stops instead of starting `serve` again
    StopSupervising,
}

impl Request {
    fn file(self) -> &'static str {
        match self {
            Request::Restart => "restart",
            Request::Reload => "reload",
            Request::Shutdown => "shutdown",
            Request::StopSupervising => "stop-supervising",
        }
    }
}

/// Where the request files live.
fn control_dir(dir: &StateDir) -> PathBuf {
    dir.join("control")
}

/// Leaves a request for the running process.
pub fn ask(dir: &StateDir, what: Request) -> std::io::Result<()> {
    let control = control_dir(dir);
    std::fs::create_dir_all(&control)?;
    std::fs::write(control.join(what.file()), b"")
}

/// Takes a request if one is waiting (removing it, so it is acted on once).
pub fn take(dir: &StateDir, what: Request) -> bool {
    std::fs::remove_file(control_dir(dir).join(what.file())).is_ok()
}

/// Clears a request that is no longer wanted (a restart asked for before the process that would
/// have acted on it went away).
pub fn clear(dir: &StateDir, what: Request) {
    let _ = std::fs::remove_file(control_dir(dir).join(what.file()));
}

/// The file `supervise` keeps the running `serve`'s pid in.
fn pid_file(dir: &StateDir) -> PathBuf {
    dir.join("serve.pid")
}

/// The pid of the `serve` that `supervise` started last, if it is still there.
pub fn serve_pid(dir: &StateDir) -> Option<u32> {
    let pid: u32 = std::fs::read_to_string(pid_file(dir)).ok()?.trim().parse().ok()?;
    alive(pid).then_some(pid)
}

/// Asks `tasklist` whether a pid is there.
pub fn alive(pid: u32) -> bool {
    std::process::Command::new("tasklist")
        .args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains(&format!("\"{pid}\"")))
}

/// How long `supervise` waits before starting `serve` again: a second normally, longer while it
/// keeps dying young (a broken `.env` would otherwise spin through a start every second).
pub fn backoff(quick_exits_in_a_row: u32) -> std::time::Duration {
    std::time::Duration::from_secs(match quick_exits_in_a_row {
        0 | 1 => 1,
        2 => 5,
        3 => 15,
        _ => 60,
    })
}

/// `agentgw supervise` — what the scheduled task runs. Starts `serve` and starts it again
/// whenever it exits, until `shutdown` asks it to stop.
///
/// **The binary it starts is the one it was started as, by path** — `update` renames the running
/// file aside and puts the new one at that path, so the next `serve` is the new build while this
/// small loop goes on running from the old file.
pub fn supervise(dir: &StateDir) -> i32 {
    // A stop asked for while nothing was supervising is stale: drop it, or this would quit at once
    clear(dir, Request::StopSupervising);
    supervise_loop(dir, false)
}

/// Set, with [`SUPERVISOR_GENERATION`], by a supervisor that watches `alive.json` for the `serve`
/// it starts. A `serve` started without it is under an older supervisor (see [`under_old_supervisor`]).
const SUPERVISOR_ENV: &str = "AGENTGW_SUPERVISOR";
/// Raise it when the supervisor learns something an older one must not be left without.
const SUPERVISOR_GENERATION: &str = "2";

/// Whether this `serve` was started by a supervisor from an older build.
///
/// **A supervisor never replaces itself** — it goes on running the build it started as, for weeks,
/// while `update` changes the `serve` it starts (one machine's was three weeks old). So a `serve`
/// under an older one does not serve: it runs the new supervisor's loop in its place
/// ([`supervise_in_place`]), and the old supervisor goes on waiting on a process that does not hang.
/// No process leaves the task's own tree, so Task Scheduler sees nothing change.
pub fn under_old_supervisor(dir: &StateDir) -> bool {
    if !cfg!(windows) || std::env::var(SUPERVISOR_ENV).as_deref() == Ok(SUPERVISOR_GENERATION) {
        return false;
    }
    // Under a supervisor at all: it wrote this process's pid down when it started it
    let named: Option<u32> = std::fs::read_to_string(pid_file(dir)).ok().and_then(|s| s.trim().parse().ok());
    named == Some(std::process::id())
}

/// The supervisor's loop, run by a `serve` that an older supervisor started (see
/// [`under_old_supervisor`]). It steps down when a newer build is put in place, so that the old
/// supervisor starts that one, which takes its place the same way.
pub fn supervise_in_place(dir: &StateDir) -> i32 {
    crate::log::LogCtx::default().info("bridge", "started by a supervisor from an older build — supervising in its place");
    supervise_loop(dir, true)
}

fn supervise_loop(dir: &StateDir, in_place: bool) -> i32 {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("supervise: cannot find my own path: {e}");
            return 1;
        }
    };
    let logs = dir.join("logs");
    let _ = std::fs::create_dir_all(&logs);
    let note = |line: &str| {
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(logs.join("supervise.log")) {
            let _ = writeln!(f, "{} pid={} {line}", chrono::Local::now().to_rfc3339(), std::process::id());
        }
    };
    // Stopping in place: the older supervisor above must stop too, so the request is left for it
    let stop = |note: &dyn Fn(&str)| -> i32 {
        note("asked to stop — not starting serve again");
        if in_place {
            let _ = ask(dir, Request::StopSupervising);
        }
        0
    };
    note(&format!("supervising {}{}", exe.display(), if in_place { " (in place of an older supervisor)" } else { "" }));
    let built_at = modified(&exe);
    let mut quick = 0u32;
    loop {
        // In place: a newer build is there, so step down and let the older supervisor start it
        if in_place && modified(&exe) != built_at {
            note("a new build is in place — stepping down so it takes over");
            return 0;
        }
        let out = std::fs::OpenOptions::new().create(true).append(true).open(logs.join("agentgw.out.log"));
        let mut cmd = std::process::Command::new(&exe);
        cmd.arg("serve").env("AGENTGW_STATE_DIR", dir.path()).env(SUPERVISOR_ENV, SUPERVISOR_GENERATION);
        if let Ok(f) = out {
            if let Ok(f2) = f.try_clone() {
                cmd.stdout(f).stderr(f2);
            }
        }
        let started = std::time::Instant::now();
        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                note(&format!("could not start serve: {e}"));
                quick += 1;
                std::thread::sleep(backoff(quick));
                continue;
            }
        };
        let pid = child.id();
        let _ = std::fs::write(pid_file(dir), pid.to_string());
        note(&format!("serve started (pid {pid})"));
        match watch_serve(dir, &mut child) {
            Watched::Exited(status) => {
                note(&format!("serve exited ({status:?}) after {}s", started.elapsed().as_secs()));
                quick = if started.elapsed() < std::time::Duration::from_secs(30) { quick + 1 } else { 0 };
            }
            Watched::Silent => {
                let secs = u64::from(crate::alive::SILENT_CHECKS) * crate::alive::WRITE_EVERY.as_secs();
                note(&format!("serve (pid {pid}) showed no sign of work for {secs}s — ending it"));
                match end_serve(&mut child) {
                    Ok(status) => note(&format!("serve (pid {pid}) ended ({status:?})")),
                    // A process stuck on its way out cannot be killed ("Access is denied") and never
                    // signals its end: waiting on it here is what kept a machine down for four hours.
                    // Let go of it and start a new one; a port it still holds is retried below
                    Err(why) => note(&format!("serve (pid {pid}) did not go ({why}) — leaving it and starting a new one")),
                }
                // Not counted as dying young: it ran, then stopped working
                quick = 0;
            }
        }
        drop(child);
        let _ = std::fs::remove_file(pid_file(dir));
        if take(dir, Request::StopSupervising) {
            return stop(&note);
        }
        std::thread::sleep(backoff(quick));
    }
}

fn modified(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).and_then(|m| m.modified()).ok()
}

/// How watching one `serve` ended.
enum Watched {
    Exited(std::io::Result<std::process::ExitStatus>),
    /// It is there, but its `alive.json` stopped changing (see [`crate::alive`]).
    Silent,
}

/// Waits for `serve` to exit, **looking at its work, not only at its pid**: every few seconds it
/// reads `alive.json`, and a file that stops changing for [`crate::alive::SILENT_CHECKS`] checks
/// means no thread of that process is running any more.
fn watch_serve(dir: &StateDir, child: &mut std::process::Child) -> Watched {
    let pid = child.id();
    let mut file = crate::alive::FileWatch::default();
    let step = std::time::Duration::from_millis(250);
    let mut since_check = std::time::Duration::ZERO;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Watched::Exited(Ok(status)),
            Ok(None) => {}
            Err(e) => return Watched::Exited(Err(e)),
        }
        std::thread::sleep(step);
        since_check += step;
        if since_check >= crate::alive::WRITE_EVERY {
            since_check = std::time::Duration::ZERO;
            let at = crate::alive::Report::read(dir).filter(|r| r.pid == pid).map(|r| r.at);
            if file.check(at) {
                return Watched::Silent;
            }
        }
    }
}

/// Ends a `serve` that stopped working, and waits a little for it to go. Err = still there.
fn end_serve(child: &mut std::process::Child) -> Result<std::process::ExitStatus, String> {
    let killed = child.kill().map_err(|e| e.to_string());
    for _ in 0..40 {
        if let Ok(Some(status)) = child.try_wait() {
            return Ok(status);
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    Err(match killed {
        Ok(()) => "still there 10s after it was killed".to_string(),
        Err(e) => format!("could not kill it: {e}"),
    })
}

/// The PowerShell that registers the task. `Get-Credential` asks for the password in the console
/// and hands it straight to Task Scheduler. A password Windows does not take is asked for again.
///
/// **An empty password registers the task without one (S4U)**: an account may have none, and
/// `-Password` refuses an empty string. Such a task also runs at boot with nobody logged in. The
/// password is still asked for first, because Windows gives a task without one no access to the
/// credentials it keeps for the user.
///
/// **The account is the one this runs as, never the name in the password window.** That name can be
/// edited there (to an email address, say), and `USERDOMAIN`/`USERNAME` need not name an account
/// Windows knows. Where Windows cannot look up the account's own name either (error 1332), its
/// security ID is used. Only a refused password (1326) is asked for again.
pub fn register_script(task: &str, exe: &Path, state_dir: &Path, home: &Path) -> String {
    let q = |s: &str| format!("'{}'", s.replace('\'', "''"));
    let args = format!("supervise --state-dir \"{}\"", state_dir.display());
    format!(
        "$ErrorActionPreference = 'Stop'\n\
         $a = New-ScheduledTaskAction -Execute {exe} -Argument {args} -WorkingDirectory {home}\n\
         $t = New-ScheduledTaskTrigger -AtStartup\n\
         $s = New-ScheduledTaskSettingsSet -ExecutionTimeLimit ([TimeSpan]::Zero) -RestartCount 999 \
         -RestartInterval (New-TimeSpan -Minutes 1) -AllowStartIfOnBatteries -DontStopIfGoingOnBatteries \
         -StartWhenAvailable -MultipleInstances IgnoreNew\n\
         $account = [Security.Principal.WindowsIdentity]::GetCurrent()\n\
         $me = $account.Name\n\
         function Register($who, $password) {{\n\
         if ($password) {{\n\
         Register-ScheduledTask -TaskName {task} -Action $a -Trigger $t -Settings $s -User $who \
         -Password $password -RunLevel Limited -Force | Out-Null\n\
         }} else {{\n\
         $p = New-ScheduledTaskPrincipal -UserId $who -LogonType S4U -RunLevel Limited\n\
         Register-ScheduledTask -TaskName {task} -Action $a -Trigger $t -Settings $s -Principal $p -Force | Out-Null\n\
         }}\n\
         }}\n\
         foreach ($try in 1..3) {{\n\
         $cred = Get-Credential -UserName $me -Message {ask}\n\
         if (-not $cred) {{ Write-Host {cancelled}; exit 1 }}\n\
         $password = $cred.GetNetworkCredential().Password\n\
         try {{\n\
         try {{ Register $me $password }} catch {{\n\
         if ($_.FullyQualifiedErrorId -notmatch '80070534') {{ throw }}\n\
         Register $account.User.Value $password\n\
         }}\n\
         if (-not $password) {{ Write-Host {without} }}\n\
         exit 0\n\
         }} catch {{\n\
         Write-Host \"  x $($_.Exception.Message.Trim())\"\n\
         if ($_.FullyQualifiedErrorId -notmatch '8007052E') {{ Write-Host ({other} -f $me); exit 1 }}\n\
         Write-Host {refused}\n\
         }}\n\
         }}\n\
         exit 1\n",
        ask = q(&crate::t!(
            "Your Windows password (not the PIN), so agentgw can run while you are not logged in. Leave it empty if your account has no password.",
            "Windows のパスワード(PIN ではありません)。ログインしていない間も agentgw を動かすために使います。パスワードの無いアカウントなら、空のまま OK を押してください。"
        )),
        cancelled = q(&crate::t!(
            "  The password window was closed, so nothing was registered. Run this again to continue.",
            "  パスワードの画面が閉じられたので、登録していません。続けるには、もう一度実行してください。"
        )),
        without = q(&crate::t!("  Registered without a password.", "  パスワード無しで登録しました。")),
        refused = q(&crate::t!(
            "  Type the password of this Windows account, not its PIN. If the account has no password, leave it empty.",
            "  この Windows アカウントのパスワードを入れてください(PIN ではありません)。パスワードが無ければ、空のままにします。"
        )),
        other = q(&crate::t!(
            "  Windows did not register the task for the account {{0}}. The reason is above; it is not the password.",
            "  Windows が、アカウント {{0}} のタスクを登録しませんでした。理由は上の行です(パスワードの間違いではありません)。"
        )),
        exe = q(&exe.to_string_lossy()),
        args = q(&args),
        home = q(&home.to_string_lossy()),
        task = q(task),
    )
}

/// Runs a PowerShell script in this console (so `Get-Credential` can ask). Windows PowerShell 5.1
/// is used: it is always there, and it is not the Store build.
fn powershell(script: &str) -> i32 {
    std::process::Command::new("powershell.exe")
        .args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", script])
        .status()
        .map(|s| s.code().unwrap_or(1))
        .unwrap_or(1)
}

fn schtasks(args: &[&str]) -> std::io::Result<std::process::Output> {
    std::process::Command::new("schtasks").args(args).output()
}

/// `agentgw install` on Windows: registers the task (asking for the password) and starts it.
pub fn install(task: &str, dir: &StateDir) -> i32 {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("install: cannot find my own path: {e}");
            return 1;
        }
    };
    let home = crate::service::Service::home();
    println!(
        "{}",
        crate::t!(
            "Registering the scheduled task {task} (starts at boot, runs as you, logged in or not).",
            "タスク {task} を登録します(PC の起動時に、いまの Windows のユーザーとして、ログインしていなくても動きます)。"
        )
    );
    if powershell(&register_script(task, &exe, dir.path(), &home)) != 0 {
        eprintln!("{}", crate::t!("install: the task was not registered", "install: タスクを登録できませんでした"));
        return 1;
    }
    println!("{}", crate::t!("Registered. Starting it.", "登録しました。起動します。"));
    start(task)
}

pub fn start(task: &str) -> i32 {
    match schtasks(&["/Run", "/TN", task]) {
        Ok(o) if o.status.success() => 0,
        Ok(o) => {
            eprintln!("{}", String::from_utf8_lossy(&o.stderr).trim());
            1
        }
        Err(e) => {
            eprintln!("schtasks: {e}");
            1
        }
    }
}

/// Waits up to `ms` for `cond`.
fn wait_for(ms: u64, cond: impl Fn() -> bool) -> bool {
    let mut waited = 0;
    while waited < ms {
        if cond() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
        waited += 250;
    }
    cond()
}

/// Stops `serve` gracefully and `supervise` with it. If `serve` does not go in time it is ended.
pub fn shutdown(task: &str, dir: &StateDir) -> i32 {
    let _ = ask(dir, Request::StopSupervising);
    match serve_pid(dir) {
        Some(pid) => {
            let _ = ask(dir, Request::Shutdown);
            if !wait_for(60_000, || !alive(pid)) {
                let _ = std::process::Command::new("taskkill").args(["/PID", &pid.to_string(), "/F"]).output();
            }
        }
        None => clear(dir, Request::StopSupervising),
    }
    let _ = schtasks(&["/End", "/TN", task]);
    println!("{}", crate::t!("Stopped.", "止めました。"));
    0
}

/// Maintenance restart: `serve` exits on request and `supervise` starts it again. Agents keep running.
///
/// **Done when a new `serve` reports itself working**, not when a new pid shows up. When that does
/// not happen the old `serve` is ended, then the task itself is started again (a new `supervise`
/// with it — the one thing that brought back a machine whose `serve` would not go), and when even
/// that does not help it says what to do next.
pub fn restart(task: &str, dir: &StateDir) -> i32 {
    let Some(pid) = serve_pid(dir) else {
        println!("{}", crate::t!("agentgw isn't running — starting it.", "agentgw が動いていないので起動します。"));
        return start(task);
    };
    println!("{}", crate::t!("  Restarting agentgw. Running agents keep going.", "  agentgw を再起動します。動いているエージェントはそのまま続きます。"));
    let _ = ask(dir, Request::Restart);
    if !wait_for(60_000, || !alive(pid)) {
        clear(dir, Request::Restart);
        println!("{}", crate::t!(
            "  agentgw did not stop when asked, so it is being ended.",
            "  agentgw が頼んでも止まらないので、強制的に終わらせます。"
        ));
        let _ = std::process::Command::new("taskkill").args(["/PID", &pid.to_string(), "/F"]).output();
    }
    if crate::alive::wait_for_new(dir, Some(pid), 45_000).is_some() {
        println!("{}", crate::t!("  Restarted.", "  再起動しました。"));
        return 0;
    }
    // The supervisor did not bring a working `serve` up: start the task again, supervisor and all
    println!("{}", crate::t!(
        "  agentgw did not come back, so its scheduled task is being started again.",
        "  agentgw が戻ってこないので、タスクを起動し直します。"
    ));
    let _ = ask(dir, Request::StopSupervising);
    let _ = schtasks(&["/End", "/TN", task]);
    std::thread::sleep(std::time::Duration::from_secs(2));
    clear(dir, Request::StopSupervising);
    let _ = start(task);
    if crate::alive::wait_for_new(dir, Some(pid), 60_000).is_some() {
        println!("{}", crate::t!("  Restarted.", "  再起動しました。"));
        return 0;
    }
    let log = dir.join("logs").join("supervise.log");
    let log = log.display();
    eprintln!("{}", crate::t!(
        "  agentgw still did not come back. Next:\n    1. See why in the last few lines of {log}\n    2. If the old process (pid {pid}) is still listed by: tasklist /FI \"PID eq {pid}\"\n       it cannot be ended from here — restart the PC.",
        "  それでも agentgw が戻ってきません。次の順に見てください:\n    1. 理由は {log} の最後の数行にあります\n    2. 古いプロセス(pid {pid})がまだ次に出るなら: tasklist /FI \"PID eq {pid}\"\n       ここからは終わらせられないので、PC を再起動してください。"
    ));
    1
}

pub fn status(task: &str, dir: &StateDir) -> i32 {
    let registered = schtasks(&["/Query", "/TN", task]).is_ok_and(|o| o.status.success());
    match (registered, serve_pid(dir)) {
        (false, _) => println!("{}", crate::t!("✗ not installed (no task {task})", "✗ 入っていません(タスク {task} がありません)")),
        (true, Some(pid)) => {
            let text = crate::alive::status_for(dir, pid);
            match text.instead {
                Some(line) => println!("{line}"),
                None => println!("{}", crate::t!("● running (pid {pid})", "● 動いています(pid {pid})")),
            }
            for line in text.lines {
                println!("{line}");
            }
        }
        (true, None) => println!("{}", crate::t!("○ installed, not running", "○ 入っていますが動いていません")),
    }
    // What `serve` found starts in its own session (written at its start-up)
    if let Ok(shells) = std::fs::read_to_string(dir.join("shells.txt")) {
        println!("{}", crate::t!("Shells: {}", "シェル: {}", shells.trim()));
    }
    0
}

pub fn uninstall(task: &str, dir: &StateDir) -> i32 {
    shutdown(task, dir);
    match schtasks(&["/Delete", "/TN", task, "/F"]) {
        Ok(o) if o.status.success() => println!("{}", crate::t!("Removed the task {task}", "タスク {task} を消しました")),
        _ => println!("{}", crate::t!("No task {task} to remove", "消すタスク {task} がありません")),
    }
    println!("{}", crate::t!("Your tokens and the state directory are left in place.", "トークンと状態ディレクトリはそのままです。"));
    0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_is_taken_once() {
        let dir = StateDir::at(std::env::temp_dir().join(format!("agentgw-control-{}", std::process::id())));
        assert!(!take(&dir, Request::Restart));
        ask(&dir, Request::Restart).unwrap();
        assert!(!take(&dir, Request::Reload), "requests do not cross");
        assert!(take(&dir, Request::Restart));
        assert!(!take(&dir, Request::Restart), "taken once");
        let _ = std::fs::remove_dir_all(dir.path());
    }

    #[test]
    fn a_serve_that_keeps_dying_young_is_restarted_more_slowly() {
        assert_eq!(backoff(0).as_secs(), 1);
        assert_eq!(backoff(1).as_secs(), 1);
        assert!(backoff(3) > backoff(2));
        assert_eq!(backoff(50).as_secs(), 60);
    }

    #[test]
    fn the_task_runs_supervise_at_boot_with_the_state_dir() {
        let s = register_script(
            "com.agentgw.bridge",
            Path::new(r"C:\Users\o'neil\.local\bin\agentgw.exe"),
            Path::new(r"C:\Users\o'neil\AppData\Local\agentgw"),
            Path::new(r"C:\Users\o'neil"),
        );
        assert!(s.contains(r"-Execute 'C:\Users\o''neil\.local\bin\agentgw.exe'"), "{s}");
        assert!(s.contains(r#"-Argument 'supervise --state-dir "C:\Users\o''neil\AppData\Local\agentgw"'"#), "{s}");
        assert!(s.contains("New-ScheduledTaskTrigger -AtStartup"));
        assert!(s.contains("-ExecutionTimeLimit ([TimeSpan]::Zero)"), "no time limit: it runs for good");
        assert!(s.contains("Get-Credential"));
        assert!(s.contains("-TaskName 'com.agentgw.bridge'"));
        assert!(s.contains("-LogonType S4U"), "an account with no password: {s}");
        assert!(s.contains("WindowsIdentity]::GetCurrent()"), "the account it runs as: {s}");
        assert!(!s.contains("$cred.UserName") && !s.contains("$env:USER"), "not a typed or guessed name: {s}");
        assert!(s.contains("account {0}."), "left for PowerShell to fill in: {s}");
    }
}
