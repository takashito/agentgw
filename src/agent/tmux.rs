//! Tools for keeping processes in tmux. **The word claude does not appear here** —
//! every agent implementation creates and feeds its windows the same way.

use super::{Pid, Window, WindowRow};

pub mod gate;

/// The tmux session the agents live in. **tmux resolves names by prefix**, so type the
/// full name by hand too (`-t agentgw` hits `agentgw-workers`).
pub const TMUX_SESSION: &str = "agentgw-workers";

/// The size of every agent window (columns, rows). The session is never attached, so without
/// this tmux keeps it at `default-size` (80x24) and the agent's text wraps at about 60 columns.
/// 150 columns keeps most tables on one line and still reads in a preview pane; 50 rows is fine
/// because previews scroll.
const WINDOW_SIZE: (&str, &str) = ("150", "50");

/// The pause between typing the text and sending Enter. **Do not shorten it**.
///
/// Sent right away, Enter (CR) lands in the same read as the tail of the text, and the TUI
/// treats it as "more of the paste" and swallows it as a newline. The text plus a trailing
/// newline stays in the input box unsent, UserPromptSubmit never fires, and the thread goes
/// silent (2026-07-30 on a real machine: happened with a 1.3KB envelope).
///
/// Measured (1253B, 5 runs each, with the reader's per-read backlog pinned at 60ms / 250ms):
/// - no pause    → CR mixed into the same read as the text 5/5 (both conditions)
/// - 200ms pause → arrives in its own read 5/5 (both conditions)
///
/// When the reader is idle, CR arrives on its own even without a pause — the race only
/// happens while the TUI is busy drawing a text larger than the pty buffer (1022B), so short
/// envelopes don't reproduce it.
/// A raw window (`@N` or a window name) as `-t` wants it. `@N` (window_id) is used as is —
/// unlike a window name it doesn't move on rename. Window names get qualified with the
/// session (a bare name makes tmux pick "the current session").
pub(crate) fn target(window: &str) -> String {
    if window.starts_with('@') {
        window.to_string()
    } else {
        format!("{TMUX_SESSION}:{window}")
    }
}

/// The tmux to run: `AGENTGW_TMUX_BIN` if set, else `tmux`. On Windows that is psmux's `tmux.exe`,
/// looked for directly where winget puts it ([`psmux_in`]), since a service's PATH need not carry
/// that folder. `install.ps1` puts psmux in `%LOCALAPPDATA%\psmux` and adds that to the user's PATH:
/// there the bare `tmux` finds it.
fn tmux_bin() -> String {
    if let Ok(bin) = std::env::var("AGENTGW_TMUX_BIN")
        && !bin.is_empty()
    {
        return bin;
    }
    #[cfg(windows)]
    {
        let user = std::env::var_os("LOCALAPPDATA").map(|d| std::path::Path::new(&d).join("Microsoft").join("WinGet"));
        let machine = std::env::var_os("ProgramFiles").map(|d| std::path::Path::new(&d).join("WinGet"));
        if let Some(bin) = [user, machine].into_iter().flatten().find_map(|root| psmux_in(&root)) {
            return bin.to_string_lossy().into_owned();
        }
    }
    "tmux".to_string()
}

/// psmux's `tmux.exe` under one of winget's folders: this user's (`%LOCALAPPDATA%\Microsoft\WinGet`)
/// or everyone's (`%ProgramFiles%\WinGet`, where `install.ps1` installed it up to 0.89.0). `Links` holds a link to
/// it; without the right to make links (no administrator, no Developer Mode) winget leaves it only in
/// the package's own folder.
#[cfg(any(windows, test))]
fn psmux_in(winget: &std::path::Path) -> Option<std::path::PathBuf> {
    let link = winget.join("Links").join("tmux.exe");
    if link.is_file() {
        return Some(link);
    }
    std::fs::read_dir(winget.join("Packages"))
        .ok()?
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with("marlocarlo.psmux_"))
        .map(|e| e.path().join("tmux.exe"))
        .find(|p| p.is_file())
}

/// A captured pane, with Claude Code's plain marker read as its usual one (Windows only).
fn as_drawn(pane: String) -> String {
    if cfg!(windows) { with_usual_marker(pane) } else { pane }
}

/// Claude Code marks the input box and the selected row of a question with `❯`, and everything that
/// reads its screen looks for that. In a terminal it takes for one with few characters it draws `>`
/// instead (2.1.358 on a Windows 10 PC, 2026-12-27). **Only when the pane has no `❯` at all**: next to
/// one, a line starting with `>` is just text.
#[cfg_attr(not(windows), allow(dead_code))]
fn with_usual_marker(pane: String) -> String {
    if pane.contains('\u{276f}') {
        return pane;
    }
    let marked = |line: &str| {
        let text = line.trim_start();
        let after = text.strip_prefix('>')?;
        (after.is_empty() || after.starts_with([' ', '\u{a0}', '\r', '\n']))
            .then(|| format!("{}\u{276f}{after}", &line[..line.len() - text.len()]))
    };
    pane.split_inclusive('\n').map(|l| marked(l).unwrap_or_else(|| l.to_string())).collect()
}

/// What to type for a named key on Windows 10, where the key by its name never arrives.
///
/// psmux 3.4.0 sends arrows, shift+tab and Ctrl keys to a program like Claude Code as records that the
/// console of Windows 10 drops, and an Escape after one of those is lost too. Typed as text these do
/// arrive, each as the one key (19045, 2026-12-27). **The `1` matters**: psmux turns `ESC [ B` back into
/// a record, and leaves `ESC [ 1 B`, the same key, alone.
#[cfg_attr(not(windows), allow(dead_code))]
fn typed_key(key: &str) -> Option<&'static str> {
    Some(match key {
        "Up" => "\u{1b}[1A",
        "Down" => "\u{1b}[1B",
        "Right" => "\u{1b}[1C",
        "Left" => "\u{1b}[1D",
        "BTab" => "\u{1b}[1Z",
        "C-c" => "\u{3}",
        _ => return None,
    })
}

/// Windows 11 starts at build 22000, and its console takes the keys as psmux sends them.
#[cfg(windows)]
pub(crate) fn on_windows_10() -> bool {
    static OLD: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *OLD.get_or_init(|| {
        std::process::Command::new("cmd")
            .args(["/c", "ver"])
            .output()
            .ok()
            .and_then(|o| windows_build(&String::from_utf8_lossy(&o.stdout)))
            .is_some_and(|build| build < 20000)
    })
}

/// The build in what `ver` prints: `Microsoft Windows [Version 10.0.19045.2006]`, its words translated.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_build(ver: &str) -> Option<u32> {
    ver.split("10.0.").nth(1)?.split(|c: char| !c.is_ascii_digit()).next()?.parse().ok()
}

/// The name of agentgw's psmux server on Windows (`-L`), so its windows never mix with a psmux
/// the user has open.
#[cfg(windows)]
const WINDOWS_SERVER: &str = "agentgw";

/// The spare window the session starts with on Windows (see [`Tmux::spawn`]).
pub const ANCHOR_WINDOW: &str = "_anchor";

/// agentgw's psmux settings on Windows, used instead of the user's `~/.psmux.conf`: **Windows
/// PowerShell 5.1 as the shell**. The user's own psmux may well use `pwsh`, and on a machine with
/// only the Store build of PowerShell 7 that cannot start outside a desktop ("Access is denied" in
/// session 0, where the scheduled task runs). 5.1 is on every Windows and starts there (measured
/// 2026-11-14: Claude started and answered under the task).
#[cfg(windows)]
fn psmux_conf() -> Option<String> {
    static CONF: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    CONF.get_or_init(|| {
        let path = std::env::temp_dir().join("agentgw-psmux.conf");
        std::fs::write(&path, "set -g default-shell powershell\n").ok()?;
        Some(path.to_string_lossy().into_owned())
    })
    .clone()
}

/// The PATH agentgw's psmux and the agents in it get: **the `pwsh.exe` to use first** — PowerShell
/// 7 when it starts, else agentgw's own one that is 5.1 (`agent::shells::agents_pwsh_dir`) — and
/// the Store's app-alias folders (`...\WindowsApps`) left out.
///
/// psmux runs each window's command through the first `pwsh` it finds, and Claude Code's
/// PowerShell tool and `powershell` hooks take a `pwsh.exe` on PATH before anything else — both
/// reach the Store build otherwise, which does not start outside a desktop.
#[cfg(windows)]
pub(crate) fn agents_path() -> Option<std::ffi::OsString> {
    let path = std::env::var_os("PATH")?;
    let first = crate::agent::shells::agents_pwsh_dir();
    let kept = std::env::split_paths(&path)
        .filter(|p| !p.file_name().is_some_and(|n| n.eq_ignore_ascii_case("WindowsApps")))
        .filter(|p| Some(p.as_path()) != first);
    std::env::join_paths(first.map(std::path::Path::to_path_buf).into_iter().chain(kept)).ok()
}

/// How `set-option -w` must point at a window. psmux 3.4.0 answers "can't find window" when it
/// (and `paste-buffer`, no longer used there) is given a window id (`@4`), while `send-keys`,
/// `capture-pane` and `kill-window` take the id fine; `session:name` works for all (measured
/// 2026-11-14). Real tmux keeps the id — it does not move when a window is renamed.
fn by_name_on_windows(id: &str, name: Option<&str>) -> String {
    match name {
        Some(name) if cfg!(windows) => format!("{TMUX_SESSION}:{name}"),
        _ => id.to_string(),
    }
}

const SETTLE_BEFORE_ENTER: std::time::Duration = std::time::Duration::from_millis(200);
/// Tells one delivery's paste buffer from another's. Only uniqueness matters, so it never resets.
static DELIVERY_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The longest one tmux command may run before it is killed. Every one of them answers in well
/// under a second. **Its caller is not held this long**: the [`gate`] lets it go after its hold, and
/// this limit only ends the stuck process (and lets the gate's probe ask again).
pub const TMUX_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(20);

/// `Command::output`, but a child that has not finished within `limit` is killed (its whole tree
/// on Windows) and the call returns an error instead of waiting for ever.
pub fn output_within(cmd: &mut std::process::Command, limit: std::time::Duration) -> std::io::Result<std::process::Output> {
    use std::process::Stdio;
    let child = cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    let pid = child.id();
    let (tx, rx) = std::sync::mpsc::channel();
    // The pipes are read to the end by `wait_with_output` on its own thread, so a child that writes
    // a lot cannot block on a full pipe while this one waits
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(limit) {
        Ok(out) => out,
        Err(_) => {
            kill_tree(pid);
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("no answer within {}s — killed it (pid {pid})", limit.as_secs()),
            ))
        }
    }
}

/// Kills a process and, on Windows, the processes it started.
fn kill_tree(pid: u32) {
    let mut kill = if cfg!(windows) {
        let mut c = std::process::Command::new("taskkill");
        c.args(["/PID", &pid.to_string(), "/T", "/F"]);
        c
    } else {
        let mut c = std::process::Command::new("kill");
        c.args(["-9", &pid.to_string()]);
        c
    };
    let _ = kill.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null()).status();
}

/// The gate for this process's tmux server (see [`gate`]).
static GATE: std::sync::LazyLock<std::sync::Arc<gate::Gate>> = std::sync::LazyLock::new(|| gate::Gate::new(TMUX_SESSION));

/// Whether this process's tmux server answers. While it does not, an empty window list means
/// "unknown", not "no windows".
pub fn server_answering() -> bool {
    GATE.server_answering()
}

/// Injection point for running tmux. Tests use a fake, real runs the real thing.
pub struct Tmux {
    #[allow(clippy::type_complexity)]
    pub run: Box<dyn Fn(&[&str]) -> Result<String, String> + Send + Sync>,
}

impl Tmux {
    /// The real tmux.
    pub fn real() -> Tmux {
        let raw: gate::Raw = std::sync::Arc::new(|args: &[&str]| {
            let mut cmd = std::process::Command::new(tmux_bin());
            // psmux puts these in its panes, and a psmux client that sees them acts on **the
            // session it is in**, whatever `-t` says (measured 2026-11-14: a test run from
            // inside a psmux pane typed into that pane's Claude). agentgw's own windows are
            // reached by name only, so never let it inherit them
            #[cfg(windows)]
            {
                for var in ["TMUX", "TMUX_PANE", "PSMUX_CLAUDE_TEAMMATE_MODE"] {
                    cmd.env_remove(var);
                }
                // agentgw's own psmux server and settings, apart from the ones the user works with
                cmd.args(["-L", WINDOWS_SERVER]);
                if let Some(conf) = psmux_conf() {
                    cmd.args(["-f", &conf]);
                }
                if let Some(path) = agents_path() {
                    cmd.env("PATH", path);
                }
            }
            let out = output_within(cmd.args(args), TMUX_TIMEOUT).map_err(|e| format!("tmux {args:?}: {e}"))?;
            if !out.status.success() {
                return Err(format!(
                    "tmux {args:?} failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ));
            }
            Ok(String::from_utf8_lossy(&out.stdout).to_string())
        });
        // Every caller goes through the process's one gate: a server that stops answering holds a
        // caller for the gate's hold at most, never the main loop for as long as it stays silent
        Self::gated(GATE.clone(), raw)
    }

    /// Runs every command through `gate`.
    pub fn gated(gate: std::sync::Arc<gate::Gate>, raw: gate::Raw) -> Tmux {
        Tmux { run: Box::new(move |args| gate.call(&raw, args)) }
    }

    /// Push-in: a bracketed paste → a beat → Enter.
    ///
    /// **Pasted, not typed.** Typed keys reach the TUI one by one, and on a busy machine a long body
    /// was still being taken in when every Enter retry had run out — it sat in the box, unsent. A
    /// bracketed paste arrives as one piece (the box shows `[Pasted text #1 +N lines]`), and an Enter
    /// right after it submits (measured 2026-09-27: 11KB, macOS and Linux, every time).
    ///
    /// The paste goes through a tmux buffer of its own, never the OS clipboard, and `-d` deletes it
    /// once pasted. **A buffer per delivery, not per window**: deliveries run off the main loop, so
    /// two can overlap on the same window (a retry while the first is still in flight), and with one
    /// shared name the first paste's `-d` deleted the buffer the second was about to paste — the
    /// second then failed outright with `no buffer …` and the message was never handed over
    /// (seen on a real machine 2026-10-08).
    ///
    /// **Windows pastes too.** From 2026-11-14 to 2026-12-01 the text was typed there instead
    /// (`send-keys -l`, line by line), because psmux 3.4.0 then listed a named buffer and answered
    /// `no buffer` when asked to paste it. On 2026-12-01 the same psmux version pasted named buffers
    /// into the right window — five in a row, 4000 characters, names with `@` and `:` too — and a
    /// 3-line body with Japanese reached Claude Code as one message. Typing, one key at a time, had
    /// been slow enough that the Enter after it landed as a line break, and the body sat unsent.
    ///
    /// The buffer is named by process id and count, letters, digits and `-` only — nothing in it
    /// depends on how a window is named.
    pub fn deliver(&self, w: &Window, text: &str) -> Result<(), String> {
        let t = w.as_str();
        let n = DELIVERY_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let buffer = format!("agentgw-deliver-{}-{n}", std::process::id());
        // `--` guards against text starting with `-`
        (self.run)(&["set-buffer", "-b", &buffer, "--", text])?;
        (self.run)(&["paste-buffer", "-p", "-d", "-b", &buffer, "-t", t])?;
        std::thread::sleep(SETTLE_BEFORE_ENTER);
        (self.run)(&["send-keys", "-t", t, "Enter"])?;
        Ok(())
    }

    /// The visible text of the window. TUI state (/compact progress, model name) is read from here.
    pub fn capture(&self, w: &Window) -> Result<String, String> {
        (self.run)(&["capture-pane", "-p", "-t", w.as_str()]).map(as_drawn)
    }

    /// Reads including scrollback. `claude auth login` returns to the shell right after printing
    /// "Login successful.", and the marker scrolls off screen before the next poll.
    pub fn capture_history(&self, w: &Window, lines: u32) -> Result<String, String> {
        (self.run)(&[
            "capture-pane",
            "-p",
            "-S",
            &format!("-{lines}"),
            "-t",
            w.as_str(),
        ])
        .map(as_drawn)
    }

    /// One tmux key name (`Escape` / `Enter` / `BTab` = shift+tab).
    pub fn send_key(&self, w: &Window, key: &str) -> Result<(), String> {
        #[cfg(windows)]
        if let Some(typed) = on_windows_10().then(|| typed_key(key)).flatten() {
            return self.send_literal(w, typed);
        }
        (self.run)(&["send-keys", "-t", w.as_str(), key]).map(|_| ())
    }

    /// Types `text` as it is, with no Enter after it.
    pub fn send_literal(&self, w: &Window, text: &str) -> Result<(), String> {
        (self.run)(&["send-keys", "-t", w.as_str(), "-l", "--", text]).map(|_| ())
    }

    /// One Escape (cancels the TUI prompt).
    pub fn send_escape(&self, w: &Window) -> Result<(), String> {
        self.send_key(w, "Escape")
    }

    /// One Enter.
    pub fn send_enter(&self, w: &Window) -> Result<(), String> {
        self.send_key(w, "Enter")
    }

    /// Types one line into the TUI (slash commands like `/compact`). Same literal + Enter as `deliver`.
    pub fn send_command(&self, w: &Window, cmd: &str) -> Result<(), String> {
        (self.run)(&["send-keys", "-t", w.as_str(), "-l", "--", cmd])?;
        self.send_enter(w)
    }

    /// Drops `keys` from the tmux server's global environment, which every new window starts from.
    ///
    /// **The server outlives the Bridge** (it is kept across restarts so the agents live on), so
    /// it still holds whatever environment the Bridge that first started it had — from older builds,
    /// the Slack tokens. Keeping them out of the Bridge's own environment is not enough while that
    /// server runs. No server yet, or a tmux that refuses: nothing to drop, so failures are ignored.
    pub fn forget_env(&self, keys: &[&str]) {
        for key in keys {
            let _ = (self.run)(&["set-environment", "-g", "-u", key]);
        }
    }

    /// Kills the whole window. **By window_id (`@N`)** — names move on rename.
    pub fn kill_window(&self, w: &Window) -> Result<(), String> {
        (self.run)(&["kill-window", "-t", w.as_str()]).map(|_| ())
    }

    /// Creates a window and runs `line` in it. Returns the window_id (`@N`).
    /// The window name gets renamed to the screen title of the program inside, so don't rely on it.
    pub fn spawn(&self, window: &str, cwd: &str, line: &str) -> Result<Window, String> {
        // Create the session first if missing (has-session returns non-zero for "missing", so ignore the Err)
        let (x, y) = WINDOW_SIZE;
        // Windows: the agents' PATH goes with every window. The psmux server keeps the environment
        // it started with, which may be from an older agentgw — across restarts it is not restarted
        #[cfg(windows)]
        let window_env: Vec<String> = agents_path()
            .map(|p| vec!["-e".to_string(), format!("PATH={}", p.to_string_lossy())])
            .unwrap_or_default();
        // Elsewhere: the zone times are shown in (the Owner's — see `clock`), so the agent's Claude Code
        // writes reset times in it too. The tmux server keeps the environment it started with, so each
        // window gets it. Not on Windows: there `TZ` holding a zone name (`Asia/Tokyo`) is misread as
        // UTC by programs built on the C runtime, which the agent's shell commands would inherit
        #[cfg(not(windows))]
        let window_env: Vec<String> = crate::clock::tz_env()
            .map(|tz| vec!["-e".to_string(), format!("TZ={tz}")])
            .unwrap_or_default();
        let missing = (self.run)(&["has-session", "-t", TMUX_SESSION]).is_err();
        let id = if cfg!(windows) && missing {
            // Windows: the session starts with a spare window that runs nothing, so the psmux server
            // **does not end when the last agent does** (it ends with its last window). An agent dying
            // used to take the server down with it, and every other agent on the machine too.
            // Not an agent window (`_anchor` has no session id), so nothing counts or reaps it
            let args = vec!["new-session", "-d", "-s", TMUX_SESSION, "-x", x, "-y", y, "-n", ANCHOR_WINDOW, "-c", cwd];
            (self.run)(&args)?;
            self.pin_session_size(&[("window-size", "manual")]);
            let mut args = vec!["new-window", "-d", "-t", TMUX_SESSION];
            args.extend(window_env.iter().map(String::as_str));
            args.extend(["-n", window, "-c", cwd, "-P", "-F", "#{window_id}", line]);
            (self.run)(&args)?
        } else if missing {
            let mut args = vec!["new-session", "-d", "-s", TMUX_SESSION, "-x", x, "-y", y];
            args.extend(window_env.iter().map(String::as_str));
            args.extend(["-n", window, "-c", cwd, "-P", "-F", "#{window_id}", line]);
            let id = (self.run)(&args)?;
            self.pin_session_size(&[("window-size", "manual")]);
            id
        } else {
            // A session made before the size was set stays 80x24. Setting these never resizes the
            // windows already there (no reflow under a working agent) — only new windows get the size.
            let size = format!("{x}x{y}");
            self.pin_session_size(&[("window-size", "manual"), ("default-size", &size)]);
            let mut args = vec!["new-window", "-d", "-t", TMUX_SESSION];
            args.extend(window_env.iter().map(String::as_str));
            args.extend(["-n", window, "-c", cwd, "-P", "-F", "#{window_id}", line]);
            (self.run)(&args)?
        };
        let id = id.trim().to_string();
        // Lock out renaming so the name fallback keeps working (spawn succeeds even if this fails)
        let named = by_name_on_windows(&id, Some(window));
        for opt in ["automatic-rename", "allow-rename"] {
            if let Err(e) = (self.run)(&["set-option", "-w", "-t", &named, opt, "off"]) {
                crate::log::LogCtx::default()
                    .error("worker", &format!("could not turn off {opt} on {id}: {e}"));
            }
        }
        Ok(Window::of(&id))
    }

    /// Session options that hold the window size. `window-size manual` stops an attached
    /// terminal from shrinking the windows to its own width (and leaving them that way).
    /// A failure is logged and the spawn goes on — a small window still works.
    fn pin_session_size(&self, opts: &[(&str, &str)]) {
        for (opt, value) in opts {
            if let Err(e) = (self.run)(&["set-option", "-t", TMUX_SESSION, opt, value]) {
                crate::log::LogCtx::default()
                    .error("worker", &format!("could not set {opt} on {TMUX_SESSION}: {e}"));
            }
        }
    }

    /// Inventory of windows. **tmux is the only authority** — the Bridge's memory is lost on restart, windows stay.
    ///
    /// **The window name goes last** — it can be renamed to a screen title containing spaces,
    /// so everything after the first three fields is read as the name.
    pub fn rows(&self) -> Vec<WindowRow> {
        let Ok(out) = (self.run)(&[
            "list-windows",
            "-t",
            TMUX_SESSION,
            "-F",
            "#{window_id} #{pane_pid} #{pane_current_command} #{window_name}",
        ]) else {
            return Vec::new();
        };
        out.lines()
            .filter_map(|line| {
                let mut f = line.splitn(4, ' ');
                Some(WindowRow {
                    id: f.next()?.to_string(),
                    pid: Pid(f.next()?.trim().parse().ok()?),
                    command: f.next()?.to_string(),
                    name: f.next()?.to_string(),
                })
            })
            .collect()
    }

    /// The pid of the process running in the window. **Looked up from the list-windows listing** —
    /// display-message answers for a nonexistent window with another window's answer and exit 0 (a known trap).
    ///
    /// window_id is the primary key. Name matching is the fallback — if a window can't be
    /// rediscovered after a Bridge restart forgot its id, every attempt respawns and old agents leak.
    pub fn pid_of(&self, window_id: Option<&str>, name: &str) -> Option<Pid> {
        let rows = self.rows();
        rows.iter()
            .find(|r| window_id.is_some_and(|id| id == r.id))
            .or_else(|| rows.iter().find(|r| r.name == name))
            .map(|r| r.pid)
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    /// The home folder's trust question as 2.1.358 draws it with few characters (2026-12-27).
    #[test]
    fn the_plain_marker_is_read_as_the_usual_one() {
        let plain = " Trust this folder?\n > No, exit\n   Yes, I trust this folder\n";
        let read = with_usual_marker(plain.into());
        assert_eq!(read, " Trust this folder?\n \u{276f} No, exit\n   Yes, I trust this folder\n");
        assert_eq!(crate::agent::screen::Pane::new(&read).trust_selected_is_yes(), Some(false));
        assert_eq!(with_usual_marker("---\n> \u{a0}\n---".into()), "---\n\u{276f} \u{a0}\n---", "the input box");
        for same in ["> quoted\n\u{276f} \n", ">> x\n>x\n"] {
            assert_eq!(with_usual_marker(same.into()), same);
        }
    }

    #[test]
    fn the_windows_build_is_read_in_any_language() {
        assert_eq!(windows_build("\r\nMicrosoft Windows [Version 10.0.19045.2006]\r\n"), Some(19045));
        assert_eq!(windows_build("Microsoft Windows [\u{fffd}\u{fffd} 10.0.26200.1]"), Some(26200));
        assert_eq!(windows_build(""), None);
    }

    /// Every key agentgw presses by name, apart from the ones that do arrive on Windows 10.
    #[test]
    fn the_keys_windows_10_drops_are_typed() {
        for key in ["Up", "Down", "Right", "BTab", "C-c"] {
            assert!(typed_key(key).is_some(), "{key}");
        }
        for key in ["Enter", "Escape"] {
            assert_eq!(typed_key(key), None, "{key}");
        }
    }

    #[test]
    fn psmux_is_found_with_winget_links_and_without() {
        let root = std::env::temp_dir().join(format!("agentgw-psmux-{}", std::process::id()));
        let put = |at: &str| {
            let file = root.join(at);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(&file, "").unwrap();
            file
        };
        assert_eq!(psmux_in(&root), None, "no winget folder at all");
        put("Packages/someone.else_x/tmux.exe");
        assert_eq!(psmux_in(&root), None, "another package's tmux.exe is not psmux");
        let own = put("Packages/marlocarlo.psmux_Microsoft.Winget.Source_8wekyb3d8bbwe/tmux.exe");
        assert_eq!(psmux_in(&root), Some(own), "winget could not make the link");
        let link = put("Links/tmux.exe");
        assert_eq!(psmux_in(&root), Some(link), "the link comes first");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[cfg(unix)]
    #[test]
    fn a_command_that_hangs_is_killed_at_the_limit() {
        let started = std::time::Instant::now();
        let err = output_within(std::process::Command::new("sleep").arg("30"), std::time::Duration::from_millis(300))
            .expect_err("a 30-second sleep must not finish within 300ms");
        assert_eq!(err.kind(), std::io::ErrorKind::TimedOut);
        assert!(started.elapsed() < std::time::Duration::from_secs(5), "{:?}", started.elapsed());
    }

    #[cfg(unix)]
    #[test]
    fn a_command_that_answers_gives_its_output() {
        let out = output_within(std::process::Command::new("echo").arg("hi"), std::time::Duration::from_secs(10)).unwrap();
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout), "hi\n");
    }

    fn recording() -> (std::sync::Arc<std::sync::Mutex<Vec<Vec<String>>>>, Tmux) {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Vec<String>>::new()));
        let sink = calls.clone();
        let tmux = Tmux {
            run: Box::new(move |args| {
                sink.lock()
                    .unwrap()
                    .push(args.iter().map(|s| s.to_string()).collect());
                Ok(String::new())
            }),
        };
        (calls, tmux)
    }

    /// Records each call as one string. `has-session` answers as if the session `exists`;
    /// `new-session` / `new-window` hand back window `@7`.
    fn spawning(exists: bool) -> (std::sync::Arc<std::sync::Mutex<Vec<String>>>, Tmux) {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let sink = calls.clone();
        let tmux = Tmux {
            run: Box::new(move |args| {
                sink.lock().unwrap().push(args.join(" "));
                match args[0] {
                    "has-session" if !exists => Err("can't find session".to_string()),
                    "new-session" | "new-window" => Ok("@7\n".to_string()),
                    _ => Ok(String::new()),
                }
            }),
        };
        (calls, tmux)
    }

    /// The secrets are dropped from the server's global environment — the one new windows start from.
    #[test]
    fn forget_env_unsets_each_key_globally() {
        let (calls, tmux) = recording();
        tmux.forget_env(&["SLACK_APP_TOKEN", "SLACK_BOT_TOKEN"]);
        assert_eq!(
            calls.lock().unwrap().clone(),
            [
                vec!["set-environment", "-g", "-u", "SLACK_APP_TOKEN"],
                vec!["set-environment", "-g", "-u", "SLACK_BOT_TOKEN"],
            ]
        );
    }

    /// No server running yet: tmux fails, and that is fine — there is nothing to drop.
    #[test]
    fn forget_env_ignores_a_missing_server() {
        let tmux = Tmux {
            run: Box::new(|_| Err("no server running".to_string())),
        };
        tmux.forget_env(&["SLACK_APP_TOKEN"]);
    }

    /// A detached session stays at tmux's default 80x24 unless told otherwise, and the agent's
    /// text wraps at about 60 columns. The first window sets the size and pins it.
    #[test]
    fn spawn_creates_the_session_at_a_fixed_size() {
        let (calls, tmux) = spawning(false);
        let w = tmux.spawn("w1", "/repo", "claude").unwrap();
        assert_eq!(w.as_str(), "@7");
        assert_eq!(
            calls.lock().unwrap().clone(),
            [
                "has-session -t agentgw-workers",
                "new-session -d -s agentgw-workers -x 150 -y 50 -n w1 -c /repo -P -F #{window_id} claude",
                "set-option -t agentgw-workers window-size manual",
                "set-option -w -t @7 automatic-rename off",
                "set-option -w -t @7 allow-rename off",
            ]
        );
    }

    /// A session made before the size existed: set the size for new windows only — never
    /// resize the ones already there (that would reflow a working agent's screen).
    #[test]
    fn spawn_sizes_new_windows_in_an_existing_session() {
        let (calls, tmux) = spawning(true);
        tmux.spawn("w2", "/repo", "claude").unwrap();
        let calls = calls.lock().unwrap().clone();
        assert_eq!(
            calls,
            [
                "has-session -t agentgw-workers",
                "set-option -t agentgw-workers window-size manual",
                "set-option -t agentgw-workers default-size 150x50",
                "new-window -d -t agentgw-workers -n w2 -c /repo -P -F #{window_id} claude",
                "set-option -w -t @7 automatic-rename off",
                "set-option -w -t @7 allow-rename off",
            ]
        );
        assert!(!calls.iter().any(|c| c.starts_with("resize-window")));
    }

    #[test]
    fn deliver_pastes_then_sends_enter() {
        let (calls, tmux) = recording();
        tmux.deliver(&Window::of("1-1"), "-hello").unwrap();
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 3, "buffer, paste, Enter: {calls:?}");
        let prefix = format!("agentgw-deliver-{}-", std::process::id());
        let buffer = calls[0][2].clone();
        assert!(buffer.starts_with(&prefix), "buffer name {buffer}");
        assert!(buffer.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'), "a plain name, not the window's: {buffer}");
        // `--` so text starting with `-` still passes as an argument
        assert_eq!(calls[0], ["set-buffer", "-b", &buffer, "--", "-hello"]);
        // `-p` bracketed, `-d` the buffer is gone once pasted
        assert_eq!(
            calls[1],
            ["paste-buffer", "-p", "-d", "-b", &buffer, "-t", "agentgw-workers:1-1"]
        );
        assert_eq!(
            calls[2],
            ["send-keys", "-t", "agentgw-workers:1-1", "Enter"]
        );
    }

    #[test]
    fn deliver_targets_a_window_id_directly() {
        let (calls, tmux) = recording();
        tmux.deliver(&Window::of("@42"), "hello").unwrap();
        assert_eq!(
            calls.lock().unwrap()[1][6],
            "@42",
            "window id needs no session prefix"
        );
    }

    /// A fake that just returns list-windows output.
    fn listing_tmux(out: &'static str) -> Tmux {
        Tmux {
            run: Box::new(move |_| Ok(out.to_string())),
        }
    }

    #[test]
    fn finds_the_worker_by_window_id_after_tmux_renames_the_window() {
        // The window name was renamed to claude's screen title (with spaces). Name matching no longer hits.
        let tmux = listing_tmux(
            "@22 3493 claude ✳ building the thing\n@23 5773 claude 1785161156-915759\n",
        );
        assert_eq!(tmux.pid_of(Some("@22"), "2-1-220"), Some(Pid(3493)));
    }

    /// The inventory must read "everything to the end is the name, even with spaces". If this
    /// drifts, a renamed window's session_id gets mixed up and a **live window may be cleaned up**.
    #[test]
    fn the_window_listing_keeps_a_renamed_name_whole() {
        let tmux = listing_tmux(
            "@22 3493 claude w-abc-123\n\
             @23 5773 zsh w-dead-9\n\
             @24 91 claude ✳ building the thing\n\
             @25 92 -bash _anchor\n",
        );
        let rows = tmux.rows();
        assert_eq!(rows.len(), 4);

        // Agent windows = only names starting with `w-`
        let ids: Vec<Option<&str>> = rows.iter().map(|r| r.session_id()).collect();
        assert_eq!(ids, [Some("abc-123"), Some("dead-9"), None, None]);

        // Is claude there, or is it a shell-only husk
        let shells: Vec<bool> = rows.iter().map(|r| r.is_empty_shell()).collect();
        assert_eq!(
            shells,
            [false, true, false, true],
            "ログインシェルの `-bash` も殻"
        );

        assert_eq!(rows[2].name, "✳ building the thing", "空白ごと名前");
        assert_eq!(rows[0].pid, Pid(3493));
    }

    #[test]
    fn falls_back_to_the_window_name_when_the_id_is_unknown() {
        // After a Bridge restart: if the window can't be found without its id, respawn leaks
        let tmux = listing_tmux("@22 3493 claude 2-1-220\n@23 5773 claude other\n");
        assert_eq!(tmux.pid_of(None, "2-1-220"), Some(Pid(3493)));
        assert_eq!(tmux.pid_of(Some("@99"), "nope"), None);
    }

    #[test]
    fn spawn_returns_the_window_id_and_forbids_renaming() {
        let calls = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Vec<String>>::new()));
        let sink = calls.clone();
        let tmux = Tmux {
            run: Box::new(move |args| {
                sink.lock()
                    .unwrap()
                    .push(args.iter().map(|s| s.to_string()).collect());
                Ok(if args[0] == "new-window" {
                    "@42\n".to_string()
                } else {
                    String::new()
                })
            }),
        };
        let w = tmux.spawn("1-1", "/repo", "the launch line").unwrap();
        assert_eq!(w.as_str(), "@42");
        let calls = calls.lock().unwrap();
        assert!(
            calls
                .iter()
                .any(|c| c == &["set-option", "-w", "-t", "@42", "automatic-rename", "off"]),
            "{calls:?}"
        );
        assert!(
            calls
                .iter()
                .any(|c| c == &["set-option", "-w", "-t", "@42", "allow-rename", "off"]),
            "{calls:?}"
        );
    }

    #[tokio::test]
    async fn kill_pid_graceful_returns_false_for_dead_pid() {
        // A pid that was never there is not "taken down"
        assert!(!Pid(4_000_000).kill_graceful(100).await);
    }

    /// With a real tmux server that stops answering (paused with SIGSTOP), a caller is let go at
    /// the hold, later callers at once, and commands run again once it is resumed. Before the gate,
    /// the same call sat until the kill limit. Uses a server of its own (its own socket folder, and
    /// without the `TMUX` of a pane it may run in), never the one agentgw runs on.
    /// Run with `cargo test -- --ignored a_paused_tmux_server`.
    #[cfg(unix)]
    #[test]
    #[ignore = "starts and pauses a tmux server of its own"]
    fn a_paused_tmux_server_holds_a_caller_once() {
        use std::time::{Duration, Instant};
        let dir = std::env::temp_dir().join(format!("agentgw-paused-tmux-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket_dir = dir.clone();
        let raw: gate::Raw = std::sync::Arc::new(move |args: &[&str]| {
            let mut cmd = std::process::Command::new("tmux");
            cmd.env("TMUX_TMPDIR", &socket_dir).env_remove("TMUX").env_remove("TMUX_PANE").args(args);
            let out = output_within(&mut cmd, Duration::from_secs(4)).map_err(|e| format!("tmux {args:?}: {e}"))?;
            if !out.status.success() {
                return Err(String::from_utf8_lossy(&out.stderr).trim().to_string());
            }
            Ok(String::from_utf8_lossy(&out.stdout).to_string())
        });
        raw(&["new-session", "-d", "-s", TMUX_SESSION]).unwrap();
        let pid = raw(&["display-message", "-p", "-t", TMUX_SESSION, "#{pid}"]).unwrap().trim().to_string();
        let signal = |sig: &str| {
            std::process::Command::new("kill").args([sig, &pid]).status().unwrap();
        };
        signal("-STOP");

        // Before: the caller waits until the runner's kill limit
        let started = Instant::now();
        let e = raw(&["list-windows", "-t", TMUX_SESSION]).unwrap_err();
        let ungated = started.elapsed();

        // After
        let g = gate::Gate::timed(TMUX_SESSION, Duration::from_secs(1), Duration::from_millis(200));
        let started = Instant::now();
        let first = g.call(&raw, &["list-windows", "-t", TMUX_SESSION]);
        let held = started.elapsed();
        let started = Instant::now();
        let second = g.call(&raw, &["capture-pane", "-p", "-t", TMUX_SESSION]);
        let refused = started.elapsed();
        let answering_while_paused = g.server_answering();

        signal("-CONT");
        let deadline = Instant::now() + Duration::from_secs(15);
        while !g.server_answering() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        let after = g.call(&raw, &["list-windows", "-t", TMUX_SESSION]);
        let _ = raw(&["kill-server"]);
        let _ = std::fs::remove_dir_all(&dir);

        eprintln!("ungated: {ungated:?} ({e}); gated: first {held:?}, next {refused:?}");
        assert!(e.contains("no answer within") && ungated >= Duration::from_secs(4), "{ungated:?} {e}");
        assert!(first.is_err() && held < Duration::from_millis(1500), "{held:?} {first:?}");
        assert!(second.unwrap_err().contains("not answering") && refused < Duration::from_millis(100), "{refused:?}");
        assert!(!answering_while_paused);
        assert!(after.is_ok(), "{after:?}");
    }
}
