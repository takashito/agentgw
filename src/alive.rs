//! Whether `serve` is still working: proof for the supervisor, for `agentgw status`, and for
//! `serve` itself.
//!
//! A process that is there is not a process that works. A `serve` once sat for four hours with its
//! pid alive, its links closed by the other side and never read, its MCP port taking connections
//! and never answering — and `status` said "running", `restart` waited on it, and the supervisor
//! waited on it. Three layers now look at the work instead of the pid:
//!
//! 1. **The main loop turns.** Every flush tick calls [`loop_turned`]. A watchdog on its own OS
//!    thread ([`spawn_watchdog`]) sees the count stop, and after [`STUCK_CHECKS`] checks in a row
//!    ends the process, so the service manager starts a fresh one. It is an OS thread, not a tokio
//!    task, so a runtime whose workers are all stuck does not stop it.
//! 2. **The runtime writes [`FILE`]** every [`WRITE_EVERY`] ([`spawn_writer`]), with the loop's
//!    phase and the gateway link's state. The Windows supervisor reads it: a file that stops
//!    changing means the whole process stopped (no thread of it runs), which layer 1 cannot see.
//! 3. **`status` reads the same file**, so a `serve` that is there but silent, or cut off from its
//!    gateway, is shown as such.
//!
//! **Silence is counted in checks, not in clock time.** A laptop that sleeps for an hour must not
//! wake to a watchdog that sees an hour without a turn: the checks sleep with the process, so a
//! check only counts time this process was awake for.

use crate::log::LogCtx;
use crate::state_dir::StateDir;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

/// The file `serve` keeps current in the state directory.
pub const FILE: &str = "alive.json";

/// How often the file is written and the watchdog looks.
pub const WRITE_EVERY: Duration = Duration::from_secs(5);

/// Checks in a row without a turn of the main loop before `serve` ends itself (24 × 5 s = 120 s).
/// No step of the loop is meant to take more than a fraction of a second; the slowest are logged
/// from half a second on (`SLOW_STEP_MS`).
pub const STUCK_CHECKS: u32 = 24;

/// Checks in a row without a new [`FILE`] before the supervisor ends `serve` (36 × 5 s = 180 s).
/// Longer than [`STUCK_CHECKS`], so a stuck loop is ended by `serve` itself first, with a line in
/// its own log saying why.
pub const SILENT_CHECKS: u32 = 36;

/// How old the file may be before `status` calls `serve` unresponsive. Three missed writes.
pub const STALE_MS: u64 = 20_000;

static TURNS: AtomicU64 = AtomicU64::new(0);
static RUNNING: AtomicBool = AtomicBool::new(false);

/// One turn of the main loop. Also marks the loop as started, which arms the watchdog.
pub fn loop_turned() {
    TURNS.fetch_add(1, Ordering::Relaxed);
    RUNNING.store(true, Ordering::Relaxed);
}

/// The watchdog's memory: how many checks in a row saw the same count.
#[derive(Default)]
pub struct Stall {
    last: u64,
    same: u32,
}

impl Stall {
    /// One check. `running` is false until the loop has turned once (start-up waits on the
    /// gateway for as long as it takes, and that is not a stall). True = stuck: end the process.
    pub fn check(&mut self, turns: u64, running: bool) -> bool {
        if !running || turns != self.last {
            self.last = turns;
            self.same = 0;
            return false;
        }
        self.same += 1;
        self.same >= STUCK_CHECKS
    }
}

/// Ends this process at once, **without the normal exit path**. On Windows, `ExitProcess` runs the
/// libraries' detach code after killing the other threads, and a lock one of them held can keep the
/// process from ever going (it then cannot be killed either: "Access is denied"). `TerminateProcess`
/// skips all of that. Elsewhere `_exit` is the same idea.
pub fn end_now(code: i32) -> ! {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetCurrentProcess() -> isize;
            fn TerminateProcess(process: isize, code: u32) -> i32;
        }
        // SAFETY: the pseudo-handle of this process and an exit code; nothing is read or kept
        unsafe {
            TerminateProcess(GetCurrentProcess(), code as u32);
        }
    }
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn _exit(code: i32) -> !;
        }
        // SAFETY: ends the process; nothing after it runs
        unsafe { _exit(code) }
    }
    #[allow(unreachable_code)]
    std::process::exit(code)
}

/// Starts the watchdog thread. Logs and ends the process when the main loop stops turning.
pub fn spawn_watchdog() {
    let _ = std::thread::Builder::new().name("watchdog".into()).spawn(|| {
        let mut stall = Stall::default();
        loop {
            std::thread::sleep(WRITE_EVERY);
            if stall.check(TURNS.load(Ordering::Relaxed), RUNNING.load(Ordering::Relaxed)) {
                let secs = u64::from(STUCK_CHECKS) * WRITE_EVERY.as_secs();
                LogCtx::default().error(
                    "bridge",
                    &format!("the main loop has not moved for {secs}s — ending this process so the service manager starts a fresh one"),
                );
                eprintln!("agentgw serve: the main loop has not moved for {secs}s — exiting");
                end_now(3);
            }
        }
    });
}

/// What [`FILE`] says.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Report {
    pub pid: u32,
    /// When it was written (epoch ms).
    pub at: u64,
    /// `starting` until the main loop turns, then `running`.
    pub phase: String,
    /// The link to the gateway, on a machine: `up` or `down`. Absent where there is no gateway to link to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    /// Since when the link has been in that state (epoch ms).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link_since: Option<u64>,
}

impl Report {
    pub fn read(dir: &StateDir) -> Option<Report> {
        serde_json::from_str(&std::fs::read_to_string(dir.join(FILE)).ok()?).ok()
    }
}

/// Starts the task that writes [`FILE`]. `link` is the gateway link's state on a machine.
pub fn spawn_writer(dir: StateDir, link: Option<Arc<AtomicBool>>) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(WRITE_EVERY);
        let mut seen: Option<(bool, u64)> = None;
        loop {
            tick.tick().await;
            let now = crate::clock::now_ms();
            let link_now = link.as_ref().map(|l| l.load(Ordering::SeqCst));
            let since = match (link_now, seen) {
                (Some(up), Some((was, at))) if up == was => Some(at),
                (Some(up), _) => {
                    seen = Some((up, now));
                    Some(now)
                }
                (None, _) => None,
            };
            let report = Report {
                pid: std::process::id(),
                at: now,
                phase: if RUNNING.load(Ordering::Relaxed) { "running" } else { "starting" }.to_string(),
                link: link_now.map(|up| if up { "up" } else { "down" }.to_string()),
                link_since: since,
            };
            if let Ok(v) = serde_json::to_value(&report) {
                let _ = dir.write_json_atomic(FILE, &v);
            }
        }
    });
}

/// The supervisor's memory of [`FILE`] for the `serve` it started.
#[derive(Default)]
pub struct FileWatch {
    last_at: Option<u64>,
    same: u32,
}

impl FileWatch {
    /// One check, with what the file says now (None = missing or another process's).
    /// True = silent for [`SILENT_CHECKS`] checks in a row: end that `serve`.
    pub fn check(&mut self, at: Option<u64>) -> bool {
        if at.is_some() && at != self.last_at {
            self.last_at = at;
            self.same = 0;
            return false;
        }
        self.same += 1;
        self.same >= SILENT_CHECKS
    }
}

/// How `serve` is doing, as far as [`FILE`] tells.
#[derive(Debug, PartialEq, Eq)]
pub enum Health {
    /// Written recently by `pid`.
    Fine { link: Option<(bool, u64)>, starting: bool },
    /// The file is older than [`STALE_MS`]: the process is there and silent.
    Silent { for_ms: u64 },
    /// No file from this process (an old build, or it has only just started).
    Unknown,
}

pub fn health(report: Option<&Report>, pid: u32, now: u64) -> Health {
    let Some(r) = report.filter(|r| r.pid == pid) else {
        return Health::Unknown;
    };
    let age = now.saturating_sub(r.at);
    if age > STALE_MS {
        return Health::Silent { for_ms: age };
    }
    let link = r.link.as_deref().map(|l| (l == "up", r.link_since.unwrap_or(r.at)));
    Health::Fine { link, starting: r.phase != "running" }
}

/// "3 minutes" / "40 seconds" — how long, for the lines below.
fn how_long(ms: u64) -> String {
    let s = ms / 1000;
    match s {
        0..=89 => crate::t!("{s} seconds", "{s} 秒"),
        90..=5399 => crate::t!("{} minutes", "{} 分", (s + 30) / 60),
        _ => crate::t!("{} hours", "{} 時間", (s + 1800) / 3600),
    }
}

/// What `status` says about a `serve` that the service manager reports as running.
pub struct StatusText {
    /// Said **instead of** "running" — the process is there but is not working.
    pub instead: Option<String>,
    /// Lines under it.
    pub lines: Vec<String>,
}

/// [`StatusText`] from [`health`].
pub fn status_text(h: &Health, pid: u32, now: u64) -> StatusText {
    match h {
        Health::Silent { for_ms } => StatusText {
            instead: Some(crate::t!(
                "▲ Not responding: the process (pid {pid}) is there, but has shown no sign of work for {}.",
                "▲ 応答がありません。プロセス(pid {pid})は残っていますが、{}のあいだ動いた形跡がありません。",
                how_long(*for_ms)
            )),
            // Only Windows has a supervisor that watches from outside. On Linux and macOS the watchdog is a
            // thread of the same process, so a process stopped as a whole does not come back by itself
            lines: vec![if cfg!(windows) {
                crate::t!(
                    "  agentgw starts a new one by itself within 3 minutes of the stop. If it does not, run: agentgw restart",
                    "  止まってから 3 分以内に、agentgw が自分で起動し直します。直らなければ次を実行してください: agentgw restart"
                )
            } else {
                crate::t!(
                    "  If it does not start working again within 2 minutes, run: agentgw restart",
                    "  2 分たっても動き出さなければ、次を実行してください: agentgw restart"
                )
            }],
        },
        Health::Fine { link: Some((false, since)), starting } => {
            let first = if *starting {
                crate::t!(
                    "  ▲ Starting: waiting to connect to the gateway ({} so far).",
                    "  ▲ 起動中です。ゲートウェイにつながるのを待っています({}経過)。",
                    how_long(now.saturating_sub(*since))
                )
            } else {
                crate::t!(
                    "  ▲ Not connected to the gateway for {}. Messages from Slack are not reaching this machine.",
                    "  ▲ ゲートウェイにつながっていません({}前から)。Slack からのメッセージがこのマシンに届きません。",
                    how_long(now.saturating_sub(*since))
                )
            };
            StatusText {
                instead: None,
                lines: vec![
                    first,
                    crate::t!(
                        "    It keeps trying to reconnect. Check that the gateway is running and that this machine can reach it.",
                        "    つなぎ直しを続けています。ゲートウェイが動いているか、このマシンから届くかを確かめてください。"
                    ),
                ],
            }
        }
        Health::Fine { link: Some((true, _)), .. } => StatusText {
            instead: None,
            lines: vec![crate::t!("  Connected to the gateway.", "  ゲートウェイにつながっています。")],
        },
        Health::Fine { link: None, starting: true } => StatusText {
            instead: None,
            lines: vec![crate::t!("  ▲ Starting.", "  ▲ 起動中です。")],
        },
        Health::Fine { link: None, starting: false } | Health::Unknown => StatusText { instead: None, lines: vec![] },
    }
}

/// [`StatusText`] for the `serve` with this pid, read from the state directory.
pub fn status_for(dir: &StateDir, pid: u32) -> StatusText {
    let now = crate::clock::now_ms();
    status_text(&health(Report::read(dir).as_ref(), pid, now), pid, now)
}

/// Waits up to `ms` for a `serve` other than `old` to report itself working. The pid it found.
/// For `restart`: a process that exists is not yet a `serve` that came back.
pub fn wait_for_new(dir: &StateDir, old: Option<u32>, ms: u64) -> Option<u32> {
    let mut waited = 0;
    loop {
        let now = crate::clock::now_ms();
        if let Some(r) = Report::read(dir)
            && Some(r.pid) != old
            && now.saturating_sub(r.at) <= STALE_MS
        {
            return Some(r.pid);
        }
        if waited >= ms {
            return None;
        }
        std::thread::sleep(Duration::from_millis(500));
        waited += 500;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every status line as people see it, in both languages (`--nocapture` prints them).
    #[test]
    fn every_status_text_in_both_languages() {
        let now = 10_000_000;
        let cases = [
            Health::Silent { for_ms: 245_000 },
            Health::Fine { link: Some((false, now - 190_000)), starting: false },
            Health::Fine { link: Some((false, now - 40_000)), starting: true },
            Health::Fine { link: Some((true, now - 5_000)), starting: false },
            Health::Fine { link: None, starting: true },
        ];
        for lang in [crate::i18n::Lang::En, crate::i18n::Lang::Ja] {
            crate::i18n::with(lang, || {
                for h in &cases {
                    let t = status_text(h, 27460, now);
                    println!("{}", t.instead.as_deref().unwrap_or("● running (pid 27460)"));
                    for l in &t.lines {
                        assert!(!l.trim().is_empty());
                        println!("{l}");
                    }
                    println!("--");
                }
            });
        }
    }

    #[test]
    fn the_watchdog_waits_for_the_loop_to_start() {
        let mut s = Stall::default();
        // Start-up can wait on the gateway for hours; the count does not move and that is fine
        for _ in 0..100 {
            assert!(!s.check(0, false));
        }
    }

    #[test]
    fn the_watchdog_fires_after_the_loop_stops_turning() {
        let mut s = Stall::default();
        assert!(!s.check(5, true));
        for _ in 1..STUCK_CHECKS {
            assert!(!s.check(5, true));
        }
        assert!(s.check(5, true));
    }

    #[test]
    fn one_turn_starts_the_count_again() {
        let mut s = Stall::default();
        for _ in 1..STUCK_CHECKS {
            s.check(7, true);
        }
        assert!(!s.check(8, true));
        for _ in 1..STUCK_CHECKS {
            assert!(!s.check(8, true));
        }
        assert!(s.check(8, true));
    }

    #[test]
    fn the_supervisor_ends_a_serve_whose_file_stopped_changing() {
        let mut w = FileWatch::default();
        assert!(!w.check(Some(1000)));
        for _ in 1..SILENT_CHECKS {
            assert!(!w.check(Some(1000)));
        }
        assert!(w.check(Some(1000)));
    }

    #[test]
    fn the_supervisor_ends_a_serve_that_never_wrote() {
        // A serve frozen before its first write (or an old build with no file) is caught as well
        let mut w = FileWatch::default();
        for _ in 1..SILENT_CHECKS {
            assert!(!w.check(None));
        }
        assert!(w.check(None));
    }

    #[test]
    fn a_new_write_resets_the_supervisor() {
        let mut w = FileWatch::default();
        for _ in 1..SILENT_CHECKS {
            w.check(Some(1));
        }
        assert!(!w.check(Some(2)));
    }

    fn report(pid: u32, at: u64, phase: &str, link: Option<&str>, since: Option<u64>) -> Report {
        Report { pid, at, phase: phase.into(), link: link.map(Into::into), link_since: since }
    }

    #[test]
    fn health_reads_only_this_pids_file() {
        let r = report(10, 1_000, "running", None, None);
        assert_eq!(health(Some(&r), 11, 1_000), Health::Unknown);
        assert_eq!(health(None, 11, 1_000), Health::Unknown);
    }

    #[test]
    fn an_old_file_is_silence() {
        let r = report(10, 1_000, "running", Some("up"), Some(500));
        assert_eq!(health(Some(&r), 10, 1_000 + STALE_MS + 1), Health::Silent { for_ms: STALE_MS + 1 });
        assert!(matches!(health(Some(&r), 10, 1_000 + STALE_MS), Health::Fine { .. }));
    }

    #[test]
    fn a_dropped_link_is_shown_with_how_long() {
        crate::i18n::with(crate::i18n::Lang::En, || {
            let r = report(10, 600_000, "running", Some("down"), Some(420_000));
            let t = status_text(&health(Some(&r), 10, 600_000), 10, 600_000);
            assert!(t.instead.is_none());
            assert_eq!(t.lines[0], "  ▲ Not connected to the gateway for 3 minutes. Messages from Slack are not reaching this machine.");
        });
    }

    #[test]
    fn a_silent_serve_is_not_called_running() {
        crate::i18n::with(crate::i18n::Lang::En, || {
            let r = report(10, 0, "running", Some("up"), Some(0));
            let t = status_text(&health(Some(&r), 10, 240_000), 10, 240_000);
            assert_eq!(
                t.instead.as_deref(),
                Some("▲ Not responding: the process (pid 10) is there, but has shown no sign of work for 4 minutes.")
            );
        });
    }

    #[test]
    fn the_report_round_trips() {
        let r = report(10, 1, "running", Some("up"), Some(1));
        let s = serde_json::to_string(&r).unwrap();
        assert!(s.contains("\"linkSince\":1"), "{s}");
        assert_eq!(serde_json::from_str::<Report>(&s).unwrap(), r);
    }
}
