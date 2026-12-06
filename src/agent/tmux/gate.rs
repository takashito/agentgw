//! Keeps a tmux server that stops answering from holding up the rest of the process.
//!
//! **Every tmux command is a process the caller waits on**, and the callers are the main loop
//! (window lists, deliveries, starts), the screen watch after a start, and the threads of the async
//! runtime. When the server — psmux on Windows — stopped answering, each of them waited with it:
//! the main loop stopped taking hooks, Slack events and the gateway link's messages, the hook
//! requests piled up unanswered, and the whole process looked dead for hours (seen on two Windows
//! machines, 2026-12-06). A limit on the command alone (20s, then killed) only turned that into a
//! 20-second stall per command, over and over while the server stayed silent.
//!
//! So a command runs on a thread of its own, and **its caller waits at most [`HOLD`]**. A command
//! that has not answered by then marks what it was aimed at — one window, or the server when it
//! named no window — as not answering, and from then on **a command for that target fails at once,
//! without starting a process**: the caller gets an error it already handles (as for a window that
//! is gone) and carries on with everything else. A probe in the background asks the target again
//! every [`PROBE_EVERY`] and lifts the mark as soon as it answers. The command that hung goes on in
//! its thread until the kill limit of the real runner ends it.
//!
//! Only the process's own tmux server is gated here: one per process, so the marks are shared by
//! every [`super::Tmux::real`].

use std::collections::HashMap;
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use crate::log::LogCtx;

/// Runs one tmux command, with the arguments after the server options.
pub type Raw = Arc<dyn Fn(&[&str]) -> Result<String, String> + Send + Sync>;

/// How long a caller waits for one command. Commands answer in well under a second — the slowest
/// of 2171 under load from four callers at once took 728ms (psmux on Windows, 2026-12-07) — so five
/// seconds without an answer is a server that is not answering, not a slow one.
pub const HOLD: Duration = Duration::from_secs(5);

/// How often a target that did not answer is asked again, in the background.
pub const PROBE_EVERY: Duration = Duration::from_secs(2);

/// The mark for a command that named no window: the server itself.
const SERVER: &str = "";

pub struct Gate {
    stuck: Mutex<HashMap<String, Stuck>>,
    session: String,
    hold: Duration,
    probe_every: Duration,
}

struct Stuck {
    since: Instant,
    command: String,
}

impl Gate {
    pub fn new(session: &str) -> Arc<Gate> {
        Self::timed(session, HOLD, PROBE_EVERY)
    }

    /// A gate with its own waits, for tests that cannot wait seconds.
    pub fn timed(session: &str, hold: Duration, probe_every: Duration) -> Arc<Gate> {
        Arc::new(Gate { stuck: Mutex::new(HashMap::new()), session: session.to_string(), hold, probe_every })
    }

    /// Whether the server answers: false while a command that named no window — the window list,
    /// a start, `has-session` — has gone unanswered. **An empty window list then means "unknown",
    /// not "no windows"**: callers that would act on missing windows (close, forget, start again)
    /// wait for a round in which it answers.
    pub fn server_answering(&self) -> bool {
        !self.stuck.lock().unwrap().contains_key(SERVER)
    }

    /// Runs `args` through `raw`, waiting at most the hold; see the module.
    pub fn call(self: &Arc<Self>, raw: &Raw, args: &[&str]) -> Result<String, String> {
        let target = target_of(args);
        if let Some(refusal) = self.refusal(&target) {
            return Err(refusal);
        }
        let owned: Vec<String> = args.iter().map(|a| a.to_string()).collect();
        let (tx, rx) = mpsc::channel();
        let run = raw.clone();
        std::thread::spawn(move || {
            let args: Vec<&str> = owned.iter().map(String::as_str).collect();
            let _ = tx.send(run(&args));
        });
        match rx.recv_timeout(self.hold) {
            Ok(answer) => answer,
            Err(_) => {
                let command = describe(args);
                self.mark(raw, target.clone(), command.clone());
                Err(format!(
                    "tmux {command}: no answer within {}s — {} counts as not answering until it does",
                    self.hold.as_secs(),
                    name_of(&target)
                ))
            }
        }
    }

    /// Why a command for `target` is not run, while it — or the whole server — is marked.
    fn refusal(&self, target: &str) -> Option<String> {
        let stuck = self.stuck.lock().unwrap();
        let (marked, s) = stuck.get(SERVER).map(|s| (SERVER, s)).or_else(|| stuck.get(target).map(|s| (target, s)))?;
        Some(format!(
            "tmux is not answering for {} (for {}s, since `{}`) — not asked",
            name_of(marked),
            s.since.elapsed().as_secs(),
            s.command
        ))
    }

    fn mark(self: &Arc<Self>, raw: &Raw, target: String, command: String) {
        {
            let mut stuck = self.stuck.lock().unwrap();
            if stuck.contains_key(&target) {
                return;
            }
            stuck.insert(target.clone(), Stuck { since: Instant::now(), command: command.clone() });
        }
        LogCtx::default().error(
            "worker",
            &format!(
                "tmux did not answer `{command}` within {}s: commands for {} fail at once until it answers again",
                self.hold.as_secs(),
                name_of(&target)
            ),
        );
        let gate = self.clone();
        let raw = raw.clone();
        std::thread::spawn(move || gate.probe(&raw, &target));
    }

    /// Asks `target` again until it answers, then lifts its mark. Any answer counts, an error from
    /// tmux too (a window that has gone away answers "can't find window"); only a command that did
    /// not finish — killed at the runner's limit — is no answer.
    fn probe(&self, raw: &Raw, target: &str) {
        let probe: Vec<String> = if target == SERVER {
            vec!["has-session".into(), "-t".into(), self.session.clone()]
        } else {
            vec!["display-message".into(), "-p".into(), "-t".into(), target.to_string(), "#{window_id}".into()]
        };
        let args: Vec<&str> = probe.iter().map(String::as_str).collect();
        loop {
            std::thread::sleep(self.probe_every);
            match raw(&args) {
                Err(e) if e.contains(NO_ANSWER) => continue,
                _ => break,
            }
        }
        let since = self.stuck.lock().unwrap().remove(target).map(|s| s.since.elapsed().as_secs()).unwrap_or(0);
        LogCtx::default().info("worker", &format!("tmux answers again for {} (after {since}s)", name_of(target)));
    }
}

/// What the real runner says of a command it killed for not finishing (see `output_within`).
pub const NO_ANSWER: &str = "no answer within";

/// The window a command is aimed at (its `-t`, when that names a window), or the server.
/// `@N` is a window id; `session:window` names one window (how windows are named on Windows).
/// A bare session name, or no `-t`, is the server.
fn target_of(args: &[&str]) -> String {
    let t = args.windows(2).find(|p| p[0] == "-t").map(|p| p[1]);
    match t {
        Some(t) if t.starts_with('@') || t.contains(':') => t.to_string(),
        _ => SERVER.to_string(),
    }
}

fn name_of(target: &str) -> String {
    if target == SERVER { "the server".to_string() } else { format!("window {target}") }
}

/// A command as the log shows it: each argument cut at 40 bytes and the whole at 160, on character
/// boundaries — a delivery's text rides in `set-buffer`, and it can be long and in any script.
fn describe(args: &[&str]) -> String {
    let short: Vec<String> = args
        .iter()
        .map(|a| if a.len() > 40 { format!("{}…", &a[..a.floor_char_boundary(40)]) } else { a.to_string() })
        .collect();
    let all = short.join(" ");
    if all.len() > 160 { format!("{}…", &all[..all.floor_char_boundary(160)]) } else { all }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    const HOLD_MS: u64 = 300;

    fn gate() -> Arc<Gate> {
        Gate::timed("agentgw-workers", Duration::from_millis(HOLD_MS), Duration::from_millis(50))
    }

    /// A tmux that hangs on every command while `hung` is set — like the psmux server that stopped
    /// answering — and answers at once otherwise. Counts the commands that reached it.
    fn tmux(hung: Arc<AtomicBool>, reached: Arc<AtomicUsize>) -> Raw {
        Arc::new(move |_args| {
            reached.fetch_add(1, Ordering::SeqCst);
            while hung.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok("ok".to_string())
        })
    }

    /// Before: a caller waits for a command for as long as the server stays silent. With the server
    /// hung, the call has not returned after three times the hold.
    #[test]
    fn without_the_gate_a_caller_waits_as_long_as_the_server_is_silent() {
        let hung = Arc::new(AtomicBool::new(true));
        let raw = tmux(hung.clone(), Arc::new(AtomicUsize::new(0)));
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(raw(&["list-windows", "-t", "agentgw-workers"]));
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(3 * HOLD_MS)).is_err(),
            "the ungated call returned although the server never answered"
        );
        hung.store(false, Ordering::SeqCst);
    }

    /// After: the first caller is let go at the hold, every later one at once — without starting a
    /// command — and when the server answers again, commands go through again.
    #[test]
    fn a_silent_server_holds_one_caller_for_the_hold_and_no_one_after() {
        let hung = Arc::new(AtomicBool::new(true));
        let reached = Arc::new(AtomicUsize::new(0));
        let raw = tmux(hung.clone(), reached.clone());
        let g = gate();

        let started = Instant::now();
        let first = g.call(&raw, &["list-windows", "-t", "agentgw-workers"]);
        let held = started.elapsed();
        assert!(first.unwrap_err().contains("no answer within"));
        assert!(held >= Duration::from_millis(HOLD_MS) && held < Duration::from_millis(HOLD_MS + 500), "{held:?}");
        assert!(!g.server_answering());

        // Every command now — for the server or any window — fails at once
        let reached_before = reached.load(Ordering::SeqCst);
        let started = Instant::now();
        for args in [&["list-windows", "-t", "agentgw-workers"][..], &["capture-pane", "-p", "-t", "@3"], &["send-keys", "-t", "@4", "Enter"]] {
            let e = g.call(&raw, args).unwrap_err();
            assert!(e.contains("not answering for the server"), "{e}");
        }
        assert!(started.elapsed() < Duration::from_millis(50), "{:?}", started.elapsed());
        // Only the background probe reaches the server meanwhile, never the refused callers
        std::thread::sleep(Duration::from_millis(30));
        assert!(reached.load(Ordering::SeqCst) <= reached_before + 1);

        // The server answers again: the probe lifts the mark, and commands run
        hung.store(false, Ordering::SeqCst);
        let deadline = Instant::now() + Duration::from_secs(5);
        while !g.server_answering() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(g.server_answering(), "the mark stayed after the server answered");
        assert_eq!(g.call(&raw, &["list-windows", "-t", "agentgw-workers"]).unwrap(), "ok");
    }

    /// A command aimed at one window that does not answer stops only that window: the server and
    /// the other windows go on being asked.
    #[test]
    fn a_silent_window_stops_only_that_window() {
        let raw: Raw = Arc::new(|args: &[&str]| {
            if args.contains(&"@3") && args[0] == "capture-pane" {
                std::thread::sleep(Duration::from_secs(3));
            }
            Ok("ok".to_string())
        });
        let g = gate();
        assert!(g.call(&raw, &["capture-pane", "-p", "-t", "@3"]).is_err());
        let e = g.call(&raw, &["send-keys", "-t", "@3", "Enter"]).unwrap_err();
        assert!(e.contains("not answering for window @3"), "{e}");
        assert!(g.server_answering());
        assert_eq!(g.call(&raw, &["capture-pane", "-p", "-t", "@4"]).unwrap(), "ok");
        assert_eq!(g.call(&raw, &["list-windows", "-t", "agentgw-workers"]).unwrap(), "ok");
        // The probe (display-message) answers, so the window is asked again
        let deadline = Instant::now() + Duration::from_secs(5);
        while g.refusal("@3").is_some() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(g.refusal("@3").is_none());
    }

    /// An error from tmux is an answer: it passes through, and marks nothing.
    #[test]
    fn an_error_from_tmux_is_an_answer() {
        let raw: Raw = Arc::new(|_args: &[&str]| Err("can't find window: @9".to_string()));
        let g = gate();
        assert_eq!(g.call(&raw, &["capture-pane", "-p", "-t", "@9"]).unwrap_err(), "can't find window: @9");
        assert!(g.refusal("@9").is_none() && g.server_answering());
    }

    #[test]
    fn the_target_is_the_window_a_command_names_or_the_server() {
        assert_eq!(target_of(&["capture-pane", "-p", "-t", "@3"]), "@3");
        assert_eq!(target_of(&["send-keys", "-t", "agentgw-workers:w-1", "Enter"]), "agentgw-workers:w-1");
        assert_eq!(target_of(&["list-windows", "-t", "agentgw-workers", "-F", "x"]), SERVER);
        assert_eq!(target_of(&["set-buffer", "-b", "b", "--", "text"]), SERVER);
    }

    #[test]
    fn a_long_command_is_shortened_between_characters() {
        let text = "書".repeat(100);
        let d = describe(&["set-buffer", "-b", "agentgw-deliver-1-2", "--", &text]);
        assert!(d.starts_with("set-buffer -b agentgw-deliver-1-2 -- 書"));
        assert!(d.len() <= 160 + "…".len());
    }
}
