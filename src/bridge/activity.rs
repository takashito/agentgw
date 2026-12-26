//! What each thread's agent is doing right now, for `thread_activity`: the agent in the thread that
//! asked reads it instead of asking (which would interrupt) or guessing from "Working…".
//!
//! Kept apart from the progress message: that one is folded and cleared at the end of each turn, and
//! the question "what did it last do" is asked exactly when nothing is running.
//!
//! **Only read by other agents**, so everything that can carry a secret (a command line, a tool's
//! output) is cut short and passed through [`redact`] before it leaves.

use crate::chat::ThreadKey;
use crate::text::truncate_chars;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Shared between the main loop (the only writer) and the link handler that answers the gateway.
pub type ActivityRef = Arc<Mutex<ActivityBook>>;

/// How much of a command line goes out.
const DETAIL_MAX: usize = 200;
/// How much of a tool's output goes out (its last lines: a test run ends with its tally).
const RESULT_MAX: usize = 300;
/// How much output is looked at before cutting — a secret cut in half is not caught by [`redact`].
const SCAN_MAX: usize = 4096;

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct ToolRun {
    id: String,
    name: String,
    detail: String,
    started_ms: u64,
}

#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
struct ToolDone {
    name: String,
    detail: String,
    outcome: String,
    result: Option<String>,
    ended_ms: u64,
}

#[derive(Clone, Debug, Default, serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct ThreadActivity {
    running: Vec<ToolRun>,
    last: Option<ToolDone>,
    in_turn: bool,
    turn_started_ms: Option<u64>,
    turn_ended_ms: Option<u64>,
    turn_failed: Option<String>,
    waiting_for_person: bool,
    last_report_ms: Option<u64>,
    replied_in_turn: bool,
    /// The agent settled something in this turn: a reply, `no_reply`, or passing the work on with
    /// an ask. A turn in an asked thread that ends without any of these is news to the asker.
    answered_in_turn: bool,
    /// The last thing the agent posted in this turn was a progress report (`reply` with `kind:
    /// progress`): it said work is under way, so ending the turn now leaves that work undone
    /// unless something it started is still going (`waits_in_turn`).
    progress_last: bool,
    /// The agent started something in this turn that goes on after the turn ends and wakes it
    /// again: a background command or subagent, a monitor, a wakeup, or an ask of another channel.
    waits_in_turn: bool,
    /// The turn ended with work of its own still running (a command or a subagent in the background),
    /// which wakes the agent again when it is over.
    background: bool,
    last_activity_ms: u64,
    session_ended: bool,
    /// The agent's window went away in the middle of its work (it crashed, or its tmux server did).
    /// Cleared when the next turn starts.
    lost: bool,
    /// The thread that asked has been told a person is needed here, and the agent has not moved
    /// since. A permission whose button expires comes back as the agent's own screen for the same
    /// command: telling the asker again then is the same news twice.
    person_told: bool,
    /// The permission prompt the agent is stopped at, as the gateway was told of it: its
    /// confirmation id and what it runs.
    permission: Option<serde_json::Value>,
}

/// The file the book is kept in across restarts, in the state directory.
pub const FILE: &str = "activity.json";

/// How long a thread with no activity keeps its row in the file.
const KEEP_MS: u64 = 7 * 24 * 3600 * 1000;

/// How long work goes without a sign before it no longer counts as under way: a command left running for
/// good (a server) or an agent that hangs must not hide a question to the person behind "working".
const STILL_MS: u64 = 30 * 60_000;

/// One row per thread this Bridge has seen work in. **Kept in [`FILE`] across restarts**: held in
/// memory only, a restart (every deploy) left an agent that had already stopped reading `idle`
/// ("no activity seen since start") until its next turn, and the asker could not tell it stopped.
#[derive(Debug, Default)]
pub struct ActivityBook {
    threads: HashMap<ThreadKey, ThreadActivity>,
    /// How each thread stands with the person, in a file of its own.
    pub marks: crate::bridge::marks::Marks,
}

impl ActivityBook {
    /// The book saved in `dir`, or an empty one.
    pub fn load(dir: &crate::state_dir::StateDir) -> ActivityBook {
        let threads = std::fs::read_to_string(dir.join(FILE)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        ActivityBook { threads, marks: crate::bridge::marks::Marks::load(dir) }
    }

    /// The book as it is saved, without the threads idle for longer than a week.
    pub fn saved_form(&self, now: u64) -> String {
        let kept: std::collections::BTreeMap<&ThreadKey, &ThreadActivity> =
            self.threads.iter().filter(|(_, r)| now.saturating_sub(r.last_activity_ms) < KEEP_MS).collect();
        serde_json::to_string(&kept).unwrap_or_default()
    }

    fn row(&mut self, key: &ThreadKey, now: u64) -> &mut ThreadActivity {
        let row = self.threads.entry(key.clone()).or_default();
        row.last_activity_ms = now;
        row
    }

    /// The agent took in a message: a turn is under way.
    pub fn turn_start(&mut self, key: &ThreadKey, now: u64) {
        let row = self.row(key, now);
        if !row.in_turn {
            row.turn_started_ms = Some(now);
            row.replied_in_turn = false;
            row.answered_in_turn = false;
            row.progress_last = false;
            row.waits_in_turn = false;
        }
        row.in_turn = true;
        row.background = false;
        row.turn_ended_ms = None;
        row.turn_failed = None;
        row.session_ended = false;
        row.lost = false;
        row.person_told = false;
    }

    /// The turn is over. A tool still marked running was cut off (no PostToolUse comes for it).
    pub fn turn_end(&mut self, key: &ThreadKey, now: u64) {
        let row = self.row(key, now);
        row.in_turn = false;
        row.background = false;
        row.turn_ended_ms = Some(now);
        row.running.clear();
        row.waiting_for_person = false;
        row.person_told = false;
    }

    /// The turn that just ended left work of its own running ([`runs_on`]).
    pub fn left_running(&mut self, key: &ThreadKey, now: u64) {
        self.row(key, now).background = true;
    }

    /// The turn failed (`StopFailure`); `why` is its error type.
    pub fn turn_failed(&mut self, key: &ThreadKey, why: &str, now: u64) {
        self.turn_end(key, now);
        if let Some(row) = self.threads.get_mut(key) {
            row.turn_failed = Some(if why.is_empty() { "unknown".into() } else { why.to_string() });
        }
    }

    pub fn session_end(&mut self, key: &ThreadKey, now: u64) {
        self.turn_end(key, now);
        if let Some(row) = self.threads.get_mut(key) {
            row.session_ended = true;
        }
    }

    /// The agent's window went away while it was at work: nothing will end its turn now.
    pub fn agent_lost(&mut self, key: &ThreadKey, now: u64) {
        self.turn_end(key, now);
        if let Some(row) = self.threads.get_mut(key) {
            row.lost = true;
        }
    }

    /// Whether the book says this thread's agent is at work: in a turn, a tool running, or waiting
    /// on a person. Only then can a missing window mean it died mid-work.
    pub fn busy(&self, key: &ThreadKey) -> bool {
        self.settled(key) == Some(false)
    }

    /// [`Self::snapshot`], but **checking that a busy agent's window is still there** first.
    /// The book only hears hooks, and a dead agent sends none: without this a crashed agent stays
    /// `running_tool` forever. `alive` is asked only when the book says the agent is at work.
    ///
    /// **Reads only.** The book is left as it is, so the cleanup round still sees the agent at work
    /// and tells the thread (`notice_lost_agents`): marking it lost here made a look at the thread
    /// swallow the notice.
    pub fn snapshot_checked(
        &self,
        key: &ThreadKey,
        has_agent: bool,
        alive: impl FnOnce() -> bool,
        now: u64,
    ) -> serde_json::Value {
        if has_agent && self.busy(key) && !alive() {
            let mut seen = ActivityBook::default();
            if let Some(row) = self.threads.get(key) {
                seen.threads.insert(key.clone(), row.clone());
            }
            seen.agent_lost(key, now);
            return seen.snapshot(key, has_agent, now);
        }
        self.snapshot(key, has_agent, now)
    }

    /// A permission prompt or a question is up (`true`), or answered (`false`).
    /// The permission prompt holding this thread (None once it is settled).
    pub fn permission(&mut self, key: &ThreadKey, p: Option<serde_json::Value>, now: u64) {
        self.row(key, now).permission = p;
    }

    pub fn waiting_for_person(&mut self, key: &ThreadKey, on: bool, now: u64) {
        self.row(key, now).waiting_for_person = on;
    }

    /// Marks that the asker was told a person is needed here. False when it already was and the
    /// agent has not started, finished or failed a tool or a turn since — the same stop, not news.
    pub fn tell_person_once(&mut self, key: &ThreadKey) -> bool {
        let row = self.threads.entry(key.clone()).or_default();
        !std::mem::replace(&mut row.person_told, true)
    }

    /// The agent posted to the thread (`reply`, `edit_message`).
    pub fn report(&mut self, key: &ThreadKey, now: u64) {
        let row = self.row(key, now);
        row.last_report_ms = Some(now);
        row.replied_in_turn = true;
        row.answered_in_turn = true;
    }

    /// What kind of post [`Self::report`] was: only the last one in the turn counts.
    pub fn report_kind(&mut self, key: &ThreadKey, progress: bool, now: u64) {
        self.row(key, now).progress_last = progress;
    }

    /// The agent started something that outlives the turn (see `waits_in_turn`).
    pub fn waits(&mut self, key: &ThreadKey, now: u64) {
        self.row(key, now).waits_in_turn = true;
    }

    /// The turn so far ends on a progress report with nothing left running to carry the work on:
    /// the agent said it is doing something and is about to stop doing anything.
    pub fn ends_on_progress(&self, key: &ThreadKey) -> bool {
        self.threads.get(key).is_some_and(|r| r.progress_last && !r.waits_in_turn)
    }

    /// `no_reply`, or the work passed on with an ask: settled without a post here.
    pub fn answered(&mut self, key: &ThreadKey, now: u64) {
        self.row(key, now).answered_in_turn = true;
    }

    /// Whether the last turn (or the one under way) settled anything — see `answered_in_turn`.
    /// `true` for a thread with no record: nothing known is not news.
    pub fn answered_in_turn(&self, key: &ThreadKey) -> bool {
        self.threads.get(key).is_none_or(|r| r.answered_in_turn)
    }

    /// The last tool the agent finished, in one line (`Bash: cargo test`), for a notice.
    pub fn last_tool_line(&self, key: &ThreadKey) -> Option<String> {
        let d = self.threads.get(key)?.last.as_ref()?;
        let detail = first_line(&d.detail);
        Some(if detail.is_empty() { d.name.clone() } else { format!("{}: {detail}", d.name) })
    }

    /// Whether this thread's agent is known to be done for now: a turn was seen ending, and nothing
    /// is running or waiting on a person. `None` = no turn on record, so its state is unknown.
    pub fn settled(&self, key: &ThreadKey) -> Option<bool> {
        let r = self.threads.get(key)?;
        if r.in_turn || !r.running.is_empty() || r.waiting_for_person {
            return Some(false);
        }
        r.turn_ended_ms.is_some().then_some(true)
    }

    /// PreToolUse.
    pub fn tool_start(&mut self, key: &ThreadKey, id: &str, name: &str, detail: &str, now: u64) {
        let row = self.row(key, now);
        // A tool call means a turn is running, even if its start was missed (a restart in between)
        row.in_turn = true;
        row.turn_ended_ms = None;
        // A new tool means the agent got past whatever it was waiting on, even if the answer was
        // given where this Bridge does not hear it (on the agent's own screen)
        row.waiting_for_person = false;
        row.person_told = false;
        row.running.retain(|r| r.id != id);
        row.running.push(ToolRun {
            id: id.to_string(),
            name: name.to_string(),
            detail: detail.to_string(),
            started_ms: now,
        });
    }

    /// PostToolUse / PostToolUseFailure. `outcome` is `ok`, `error` or `denied`.
    pub fn tool_done(
        &mut self,
        key: &ThreadKey,
        id: &str,
        name: &str,
        detail: &str,
        outcome: &'static str,
        result: Option<String>,
        now: u64,
    ) {
        let row = self.row(key, now);
        row.running.retain(|r| r.id != id);
        row.person_told = false;
        row.last = Some(ToolDone {
            name: name.to_string(),
            detail: detail.to_string(),
            outcome: outcome.to_string(),
            result,
            ended_ms: now,
        });
    }

    /// How the thread stands for the person reading the bot's Home, and since when (`None` = not
    /// known here). `alive`: its agent's window is there. `dialog`: a choice waits in the thread.
    pub fn standing(&self, key: &ThreadKey, alive: bool, dialog: bool, now: u64) -> (crate::bridge::gateway::home::State, Option<u64>) {
        use crate::bridge::gateway::home::State;
        let mark = self.marks.get(key);
        let row = self.threads.get(key);
        let started = |r: &ThreadActivity| r.turn_started_ms.or(Some(r.last_activity_ms));
        let at_work = row.is_some_and(|r| alive && !dialog && !r.lost && (r.in_turn || !r.running.is_empty() || r.background) && !r.session_ended && !self.still(key, now));
        if let Some(t) = mark.done {
            return (State::Done, Some(t));
        }
        match row {
            Some(r) if r.waiting_for_person && alive && !r.session_ended => {
                let state = if r.permission.is_some() { State::Permission } else { State::Choice };
                return (state, Some(r.last_activity_ms));
            }
            // Nothing but the person's words settles the question: not another thread's answer, nor the turn it
            // starts. While the agent is at work the thread is shown so, and goes back to waiting after it
            _ if mark.asked.is_some() && mark.ended.is_none() && !at_work => return (State::Question, mark.asked),
            _ if dialog && alive => return (State::Choice, row.map(|r| r.last_activity_ms)),
            Some(r) if (r.in_turn || !r.running.is_empty()) && !r.session_ended => {
                return if alive && !r.lost { (State::Working, started(r)) } else { (State::Failed, Some(r.last_activity_ms.min(now))) };
            }
            Some(r) if at_work => return (State::Working, started(r)),
            _ => {}
        }
        if let Some(t) = mark.ended {
            return (State::Ended, Some(t));
        }
        match row {
            Some(r) if r.turn_failed.is_some() || r.lost => (State::Failed, r.turn_ended_ms.or(Some(r.last_activity_ms))),
            Some(r) => (State::Idle, r.turn_ended_ms.or(Some(r.last_activity_ms))),
            None => (State::Idle, None),
        }
    }

    /// Whether the thread's agent has given no sign for so long that its work may have stopped.
    pub fn still(&self, key: &ThreadKey, now: u64) -> bool {
        self.threads.get(key).is_some_and(|r| now.saturating_sub(r.last_activity_ms) >= STILL_MS)
    }

    /// Another number once any thread stands differently for the person ([`ActivityBook::standing`]). Cheap:
    /// a working agent changes the book many times a second, and hardly ever this.
    pub fn standings(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let one = |(key, _): (&ThreadKey, &ThreadActivity)| {
            let mut h = std::hash::DefaultHasher::new();
            key.hash(&mut h);
            let (state, since) = self.standing(key, true, false, 0);
            (state as u8, since).hash(&mut h);
            h.finish()
        };
        self.threads.iter().map(one).fold(self.marks.changes, u64::wrapping_add)
    }

    /// What the thread's agent is doing, for another agent to read. `has_agent` is whether the
    /// thread still has an agent (threads.json); without one the state is `no_agent` whatever the
    /// book remembers. **Always has a `state` and a `summary`** — "nothing" is an answer too.
    pub fn snapshot(&self, key: &ThreadKey, has_agent: bool, now: u64) -> serde_json::Value {
        let secs = |ms: u64| now.saturating_sub(ms) / 1000;
        let Some(row) = self.threads.get(key) else {
            let (state, summary) = if has_agent {
                ("idle", "No activity on record for this thread; the agent is waiting for a message.".to_string())
            } else {
                ("no_agent", "This thread has no agent running (it ended, or was never started).".to_string())
            };
            return with_clock(serde_json::json!({"state": state, "summary": summary}), now);
        };
        let running: Vec<serde_json::Value> = row
            .running
            .iter()
            .map(|r| serde_json::json!({"tool": r.name, "detail": r.detail, "seconds": secs(r.started_ms)}))
            .collect();
        let last = row.last.as_ref().map(|d| {
            let mut v = serde_json::json!({
                "tool": d.name,
                "detail": d.detail,
                "outcome": d.outcome,
                "ended_seconds_ago": secs(d.ended_ms),
            });
            if let Some(r) = &d.result {
                v["result"] = r.clone().into();
            }
            v
        });
        let last_words = |prefix: &str| match &row.last {
            Some(d) => format!("{prefix} {}s since {} finished", secs(d.ended_ms), d.name),
            None => match row.turn_started_ms {
                Some(t) => format!("{prefix} {}s into the turn, no tool yet", secs(t)),
                None => prefix.to_string(),
            },
        };
        let (state, summary) = if !has_agent {
            ("no_agent", "This thread's agent has ended.".to_string())
        } else if row.session_ended {
            // **The record is kept, so this is a rest, not an end**: the cleanup frees seats this
            // way, and `no_agent` read as "it stopped" to the agent waiting on this thread
            (
                "resting",
                "This thread's agent is resting (stopped to free a seat, or by exit); its conversation is kept, \
                 and a new message to the thread wakes it again where it left off."
                    .to_string(),
            )
        } else if row.lost {
            (
                "agent_gone",
                "This thread's agent stopped unexpectedly in the middle of its work (its window is gone). \
                 It will not answer by itself; a new message to the thread starts it again from the conversation."
                    .to_string(),
            )
        } else if let Some(p) = row.permission.as_ref().filter(|_| row.waiting_for_person) {
            let whose = "the thread it waits on may decide it with answer_permission";
            (
                "waiting_for_permission",
                format!(
                    "Waiting for permission to run: {} — {whose}. confirmation_id {}.",
                    p["command"].as_str().unwrap_or_default(),
                    p["confirmation_id"].as_str().unwrap_or_default()
                ),
            )
        } else if row.waiting_for_person {
            ("waiting_for_person", "Waiting for a person to answer a permission prompt or a question in the thread.".to_string())
        } else if let Some(r) = row.running.iter().min_by_key(|r| r.started_ms) {
            let more = match row.running.len() {
                1 => String::new(),
                n => format!(" (+{} more running)", n - 1),
            };
            let what = if r.detail.is_empty() { String::new() } else { format!(": {}", first_line(&r.detail)) };
            ("running_tool", format!("Running {} for {}s{what}{more}", r.name, secs(r.started_ms)))
        } else if row.in_turn {
            ("thinking", last_words("Thinking:"))
        } else if let Some(why) = &row.turn_failed {
            ("turn_failed", format!("The last turn failed ({why}); waiting for a message."))
        } else {
            let ended = row.turn_ended_ms.map(|t| format!(" {}s ago", secs(t))).unwrap_or_default();
            let replied = if row.replied_in_turn { "replied" } else { "without replying" };
            ("turn_ended", format!("Turn ended{ended}, {replied}; waiting for a message."))
        };
        let mut out = serde_json::json!({
            "state": state,
            "summary": summary,
            "running": running,
            "last_tool": last,
            "last_report": row.last_report_ms.map(|t| serde_json::json!({"at": crate::clock::iso8601_shown(t), "seconds_ago": secs(t)})),
            "last_activity_seconds_ago": secs(row.last_activity_ms),
        });
        if let Some(p) = row.permission.as_ref().filter(|_| row.waiting_for_person) {
            out["permission"] = p.clone();
        }
        if row.in_turn {
            out["turn_started_seconds_ago"] = row.turn_started_ms.map(secs).into();
        } else if let Some(t) = row.turn_ended_ms {
            out["turn_ended_seconds_ago"] = secs(t).into();
            out["replied_in_last_turn"] = row.replied_in_turn.into();
        }
        with_clock(out, now)
    }
}

/// Every snapshot says when it was read and in which zone, so the `…_seconds_ago` fields turn into
/// times the agent can quote to people without converting from UTC.
fn with_clock(mut out: serde_json::Value, now: u64) -> serde_json::Value {
    out["now"] = crate::clock::iso8601_shown(now).into();
    out["time_zone"] = crate::clock::zone_label().into();
    out
}

/// Whether the turn a `Stop` hook ends leaves work of the agent's own running. A monitor or a scheduled
/// wakeup waits for something else to happen, which may be days away.
pub fn runs_on(stop: &serde_json::Value) -> bool {
    let tasks = stop["background_tasks"].as_array();
    tasks.into_iter().flatten().any(|t| t["status"] == "running" && matches!(t["type"].as_str(), Some("shell" | "subagent" | "workflow")))
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or_default()
}

/// A command line or a path as it goes out: secrets masked, then cut to [`DETAIL_MAX`].
pub fn detail(s: &str) -> String {
    truncate_chars(&redact(&truncate_chars(s, SCAN_MAX)), DETAIL_MAX)
}

/// The end of a tool's output as it goes out: secrets masked, then its last lines up to [`RESULT_MAX`].
pub fn result_tail(s: &str) -> Option<String> {
    let s = s.trim();
    if s.is_empty() || s == "null" {
        return None;
    }
    let start = s.len().saturating_sub(SCAN_MAX);
    let start = (start..=s.len()).find(|&i| s.is_char_boundary(i)).unwrap_or(s.len());
    let clean = redact(&s[start..]);
    let chars: Vec<char> = clean.chars().collect();
    if chars.len() <= RESULT_MAX {
        return Some(clean);
    }
    Some(format!("…{}", chars[chars.len() - RESULT_MAX..].iter().collect::<String>()))
}


/// Prefixes of tokens issued by well-known services.
const TOKEN_PREFIXES: [&str; 20] = [
    "xoxb-", "xoxp-", "xoxa-", "xoxe-", "xoxr-", "xoxc-", "xoxd-", "xapp-", "ghp_", "gho_", "ghs_", "ghu_", "ghr_",
    "github_pat_", "glpat-", "sk-", "lin_api_", "AKIA", "AIza", "hf_",
];

/// Words in a variable or field name that say its value is a secret.
const SECRET_NAMES: [&str; 10] = [
    "TOKEN", "SECRET", "PASSWORD", "PASSWD", "API_KEY", "APIKEY", "ACCESS_KEY", "PRIVATE_KEY", "CREDENTIAL",
    "AUTHORIZATION",
];

/// Flags whose next word is a secret.
const SECRET_FLAGS: [&str; 7] = ["--token", "--password", "--passwd", "--api-key", "--secret", "--auth", "--key"];

/// Commands that take a password glued to `-p` (`mysql -pS3cret`). Only these: elsewhere `-p…` is an
/// ordinary flag (`cp -pr`, `mkdir -p`, `cargo test -p name`).
const GLUED_PASSWORD_COMMANDS: [&str; 9] = [
    "mysql", "mysqldump", "mysqladmin", "mysqlimport", "mysqlshow", "mysqlcheck", "mariadb", "mariadb-dump",
    "sshpass",
];

const MASK: &str = "***";

/// The word ends one command in a shell line, so the next word starts another.
fn ends_command(w: &str) -> bool {
    matches!(w, "|" | "||" | "&&" | ";" | "&") || w.ends_with(';')
}

fn is_glued_password_command(w: &str) -> bool {
    let name = w.trim_matches(|c: char| c == '"' || c == '\'' || c == '(');
    let name = name.rsplit('/').next().unwrap_or(name);
    GLUED_PASSWORD_COMMANDS.contains(&name)
}

fn is_secret_name(name: &str) -> bool {
    let n = name
        .trim_matches(|c: char| c == '"' || c == '\'' || c == '-' || c == '$' || c == '{' || c == '}')
        .to_ascii_uppercase()
        .replace('-', "_");
    !n.is_empty() && (SECRET_NAMES.iter().any(|w| n.contains(w)) || n.ends_with("_KEY") || n == "KEY")
}

/// Masks what looks like a secret: tokens with a known prefix, `NAME=value` and `name: value` where
/// the name says secret, the word after `--token`-style flags and after `Bearer`/`Basic`, the password
/// in a URL, and long random-looking strings. Whitespace is kept as it was.
pub fn redact(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut st = RedactState::default();
    let mut word = String::new();
    for c in s.chars() {
        if c.is_whitespace() {
            st.flush(&mut word, &mut out);
            out.push(c);
        } else {
            word.push(c);
        }
    }
    st.flush(&mut word, &mut out);
    out
}

#[derive(Default)]
struct RedactState {
    /// The previous word said the next one is a secret (`--token`, `Bearer`, `password:`).
    mask_next: bool,
    /// Inside a quoted secret that spans words: masked up to this closing quote.
    until_quote: Option<char>,
    /// The current command is one that takes `-p<password>` (`mysql`, `sshpass`).
    password_command: bool,
    /// The current command is `sshpass`, whose `-p` may also take the password as the next word.
    sshpass: bool,
}

impl RedactState {
    fn flush(&mut self, word: &mut String, out: &mut String) {
        if word.is_empty() {
            return;
        }
        let w = std::mem::take(word);
        if let Some(q) = self.until_quote {
            match w.find(q) {
                Some(i) => {
                    self.until_quote = None;
                    out.push_str(MASK);
                    out.push_str(&w[i..]);
                }
                None => out.push_str(MASK),
            }
            return;
        }
        if self.password_command
            && let Some(pw) = w.strip_prefix("-p")
            && !pw.is_empty()
        {
            // mysql -pS3cret / sshpass -pS3cret
            let (open, close) = quote_ends(pw);
            out.push_str("-p");
            out.push_str(open);
            out.push_str(MASK);
            out.push_str(close);
            if let Some(q) = open.chars().next().filter(|_| close.is_empty()) {
                self.until_quote = Some(q);
            }
            if ends_command(&w) {
                self.password_command = false;
                self.sshpass = false;
            }
            return;
        } else if ends_command(&w) {
            self.password_command = false;
            self.sshpass = false;
        } else if is_glued_password_command(&w) {
            self.password_command = true;
            self.sshpass = w.ends_with("sshpass");
        } else if self.sshpass && w == "-p" {
            // sshpass -p S3cret
            self.mask_next = true;
            out.push_str(&w);
            return;
        }
        let bare = w.trim_matches(|c: char| c == '"' || c == '\'');
        let lower = bare.to_ascii_lowercase();
        let scheme = matches!(lower.as_str(), "bearer" | "basic" | "token");
        if self.mask_next && !scheme && w.chars().any(|c| c.is_alphanumeric()) {
            self.mask_next = false;
            let (open, close) = quote_ends(&w);
            out.push_str(open);
            out.push_str(MASK);
            out.push_str(close);
            if let Some(q) = open.chars().next().filter(|_| close.is_empty()) {
                self.until_quote = Some(q);
            }
            return;
        }
        self.mask_next = (self.mask_next && scheme)
            || lower == "bearer"
            || lower == "basic"
            || SECRET_FLAGS.contains(&lower.as_str())
            || (bare.ends_with(':') && is_secret_name(bare.trim_end_matches(':')))
            || (bare.ends_with('=') && is_secret_name(bare.trim_end_matches('=')));
        // NAME="value with spaces": the rest of the quote is the secret too
        if let Some((name, value)) = w.split_once('=')
            && is_secret_name(name)
            && let Some(q) = value.chars().next().filter(|c| *c == '"' || *c == '\'')
            && !value[1..].contains(q)
        {
            self.until_quote = Some(q);
        }
        out.push_str(&redact_word(&w));
    }
}

/// The quotes around a word, kept when the word is masked.
fn quote_ends(w: &str) -> (&str, &str) {
    let open = if w.starts_with('"') || w.starts_with('\'') { &w[..1] } else { "" };
    let close = match w.trim_end_matches([',', ';']) {
        t if t.len() > open.len() && (t.ends_with('"') || t.ends_with('\'')) => &w[t.len() - 1..],
        _ => &w[w.len() - (w.len() - w.trim_end_matches([',', ';']).len())..],
    };
    (open, close)
}

/// One whitespace-free word.
fn redact_word(w: &str) -> String {
    // NAME=value (also --name=value, "name=value")
    if let Some((name, value)) = w.split_once('=')
        && !value.is_empty()
        && is_secret_name(name.rsplit(['&', '?']).next().unwrap_or(name))
    {
        let (_, close) = quote_ends(value);
        return format!("{name}={MASK}{close}");
    }
    let mut w = w.to_string();
    // scheme://user:password@host
    if let Some(at_scheme) = w.find("://") {
        let rest_start = at_scheme + 3;
        let rest = &w[rest_start..];
        let host_end = rest.find('/').unwrap_or(rest.len());
        if let Some(at) = rest[..host_end].rfind('@')
            && let Some(colon) = rest[..at].find(':')
        {
            w.replace_range(rest_start + colon + 1..rest_start + at, MASK);
        }
    }
    let w = mask_jwts(&w);
    let w = mask_prefixed(&w);
    mask_blobs(&w)
}

/// A JWT (`eyJ….eyJ….sig`) is masked whole: its middle part is readable JSON that can name a person.
fn mask_jwts(w: &str) -> String {
    let is_jwt_char = |c: char| is_token_char(c) || c == '.';
    let mut out = String::new();
    let mut i = 0;
    while i < w.len() {
        let at_start = i == 0 || !w[..i].chars().next_back().is_some_and(is_jwt_char);
        if at_start && w[i..].starts_with("eyJ") {
            let len = w[i..].find(|c: char| !is_jwt_char(c)).unwrap_or(w.len() - i);
            let parts: Vec<&str> = w[i..i + len].split('.').collect();
            if parts.len() >= 3 && parts[0].len() >= 10 && !parts[1].is_empty() {
                out.push_str(MASK);
                i += len;
                continue;
            }
        }
        let c = w[i..].chars().next().unwrap_or_default();
        out.push(c);
        i += c.len_utf8();
    }
    out
}

fn is_token_char(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '_' || c == '-'
}

/// `xoxb-…`, `ghp_…` and the like: the prefix stays (it says what kind of secret it was).
fn mask_prefixed(w: &str) -> String {
    let mut out = String::new();
    let mut i = 0;
    'scan: while i < w.len() {
        let at_start = i == 0 || !w[..i].chars().next_back().is_some_and(is_token_char);
        if at_start {
            for p in TOKEN_PREFIXES {
                if w[i..].starts_with(p) {
                    let tail = w[i + p.len()..].find(|c: char| !is_token_char(c)).unwrap_or(w.len() - i - p.len());
                    if tail >= 8 {
                        out.push_str(p);
                        out.push_str(MASK);
                        i += p.len() + tail;
                        continue 'scan;
                    }
                }
            }
        }
        let c = w[i..].chars().next().unwrap_or_default();
        out.push(c);
        i += c.len_utf8();
    }
    out
}

/// A run of 32+ letters and digits mixing upper case, lower case and digits looks like a key, not a
/// word. Plain hex (commit ids, hashes) is left alone: it is what a progress check wants to see.
fn mask_blobs(w: &str) -> String {
    let is_blob_char = |c: char| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '_' | '-' | '=');
    let mut out = String::new();
    let mut run = String::new();
    let take = |run: &mut String, out: &mut String| {
        let r = std::mem::take(run);
        let looks_random = r.len() >= 32
            && r.chars().any(|c| c.is_ascii_uppercase())
            && r.chars().any(|c| c.is_ascii_lowercase())
            && r.chars().any(|c| c.is_ascii_digit())
            && !r.contains('/');
        out.push_str(if looks_random { MASK } else { &r });
    };
    for c in w.chars() {
        if is_blob_char(c) {
            run.push(c);
        } else {
            take(&mut run, &mut out);
            out.push(c);
        }
    }
    take(&mut run, &mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key() -> ThreadKey {
        ThreadKey::new("C1", "1.1")
    }

    #[test]
    fn known_token_prefixes_are_masked_but_the_prefix_stays() {
        assert_eq!(redact("curl -H x xoxb-1234-5678-abcdefgh"), "curl -H x xoxb-***");
        // A Slack web sign-in (token and cookie)
        assert_eq!(redact("curl -d xoxc-1234-5678-abcdefgh"), "curl -d xoxc-***");
        assert_eq!(redact("Cookie: d=xoxd-abcdefgh1234"), "Cookie: d=xoxd-***");
        assert_eq!(redact("push https://ghp_abcdefghijklmnop@github.com"), "push https://ghp_***@github.com");
        assert_eq!(redact("sk-short"), "sk-short", "too short to be a key");
        assert_eq!(redact("task-runner"), "task-runner", "a word that only contains a prefix");
    }

    #[test]
    fn assignments_flags_and_headers_are_masked() {
        assert_eq!(redact("SLACK_BOT_TOKEN=abc123 cargo run"), "SLACK_BOT_TOKEN=*** cargo run");
        assert_eq!(redact("export OPENAI_API_KEY=\"abc def\" ls"), "export OPENAI_API_KEY=*** ***\" ls");
        assert_eq!(redact("gh auth login --token abc123"), "gh auth login --token ***");
        assert_eq!(redact("curl -H 'Authorization: Bearer abc.def'"), "curl -H 'Authorization: Bearer ***'");
        assert_eq!(redact(r#"{"password": "hunter2", "user": "a"}"#), r#"{"password": "***", "user": "a"}"#);
        assert_eq!(redact("PWD=/tmp ls"), "PWD=/tmp ls", "PWD is the folder, not a password");
    }

    #[test]
    fn url_passwords_and_random_blobs_are_masked() {
        assert_eq!(redact("git clone https://me:s3cret@host/repo"), "git clone https://me:***@host/repo");
        assert_eq!(redact("key aB3dE5fG7hJ9kL1mN3pQ5rS7tU9vW1xY3z"), "key ***");
        let sha = "2a002c9f0e1d2c3b4a5968778695a4b3c2d1e0f9";
        assert_eq!(redact(&format!("git show {sha}")), format!("git show {sha}"), "commit ids stay");
        assert_eq!(redact("cargo test --lib bridge::activity"), "cargo test --lib bridge::activity");
    }

    #[test]
    fn passwords_glued_to_dash_p_are_masked() {
        assert_eq!(redact("mysql -uroot -pS3cret db"), "mysql -uroot -p*** db");
        assert_eq!(redact("/usr/bin/mysqldump -p'S3 cret' db"), "/usr/bin/mysqldump -p'*** ***' db");
        assert_eq!(redact("sshpass -pS3cret ssh user@host"), "sshpass -p*** ssh user@host");
        assert_eq!(redact("sshpass -p S3cret ssh user@host"), "sshpass -p *** ssh user@host");
        assert_eq!(redact("cd x && mysql -pS3cret; cp -pr a b"), "cd x && mysql -p***; cp -pr a b");
        assert_eq!(redact("mysql -p db"), "mysql -p db", "a bare -p asks for the password");
        assert_eq!(redact("cp -pr a b && mkdir -p c"), "cp -pr a b && mkdir -p c");
        assert_eq!(redact("cargo test -p agentgw"), "cargo test -p agentgw");
    }

    #[test]
    fn jwts_are_masked_whole() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiJhbGljZSIsImVtYWlsIjoiYUBiLmMifQ.SflKxwRJSMeKKF2QT4fwpM";
        assert_eq!(redact(&format!("curl -d token={jwt}")), "curl -d token=***");
        assert_eq!(redact(&format!("echo {jwt} | jq")), "echo *** | jq");
        assert_eq!(redact(&format!("\"id_token\":\"{jwt}\",")), "\"id_token\":\"***\",");
        assert_eq!(redact("eyJhbGciOiJub25lIn0.eyJzdWIiOiJhIn0."), "***", "unsigned JWT");
        assert_eq!(redact("eyJust.a.word"), "eyJust.a.word", "too short to be a JWT header");
    }

    #[test]
    fn details_and_results_are_cut() {
        assert_eq!(detail(&"a".repeat(500)).chars().count(), DETAIL_MAX + 1);
        let long = format!("{}\ntest result: ok. 3 passed", "x ".repeat(1000));
        let tail = result_tail(&long).unwrap();
        assert!(tail.starts_with('…') && tail.ends_with("3 passed"), "{tail}");
        assert_eq!(result_tail("null"), None);
    }

    #[test]
    fn every_answer_has_a_state() {
        let b = ActivityBook::default();
        assert_eq!(b.snapshot(&key(), true, 0)["state"], "idle");
        assert_eq!(b.snapshot(&key(), false, 0)["state"], "no_agent");
    }

    #[test]
    fn a_running_tool_says_what_and_for_how_long() {
        let mut b = ActivityBook::default();
        b.turn_start(&key(), 1_000);
        b.tool_start(&key(), "t1", "Bash", "cargo test", 2_000);
        let s = b.snapshot(&key(), true, 44_000);
        assert_eq!(s["state"], "running_tool");
        assert_eq!(s["summary"], "Running Bash for 42s: cargo test");
        assert_eq!(s["running"][0]["seconds"], 42);
        assert_eq!(s["turn_started_seconds_ago"], 43);
    }

    #[test]
    fn between_tools_it_is_thinking_and_says_since_when() {
        let mut b = ActivityBook::default();
        b.turn_start(&key(), 0);
        b.tool_start(&key(), "t1", "Read", "/a", 1_000);
        b.tool_done(&key(), "t1", "Read", "/a", "ok", None, 2_000);
        let s = b.snapshot(&key(), true, 12_000);
        assert_eq!(s["state"], "thinking");
        assert_eq!(s["summary"], "Thinking: 10s since Read finished");
        assert_eq!(s["last_tool"]["tool"], "Read");
        assert_eq!(s["last_tool"]["outcome"], "ok");
    }

    #[test]
    fn a_finished_turn_says_whether_it_replied() {
        let mut b = ActivityBook::default();
        b.turn_start(&key(), 0);
        b.tool_start(&key(), "t1", "Bash", "sleep 99", 1_000);
        b.report(&key(), 3_000);
        b.turn_end(&key(), 4_000);
        let s = b.snapshot(&key(), true, 9_000);
        assert_eq!(s["state"], "turn_ended");
        assert_eq!(s["replied_in_last_turn"], true);
        assert_eq!(s["running"].as_array().unwrap().len(), 0, "a tool cut off by the end is not running");
        assert_eq!(s["last_report"]["seconds_ago"], 6);
        // The next turn starts unreplied
        b.turn_start(&key(), 10_000);
        b.turn_end(&key(), 11_000);
        assert_eq!(b.snapshot(&key(), true, 12_000)["replied_in_last_turn"], false);
    }

    #[test]
    fn waiting_for_a_person_and_an_ended_agent_win() {
        let mut b = ActivityBook::default();
        b.turn_start(&key(), 0);
        b.tool_start(&key(), "t1", "Bash", "rm -rf x", 0);
        b.waiting_for_person(&key(), true, 0);
        assert_eq!(b.snapshot(&key(), true, 1_000)["state"], "waiting_for_person");
        b.session_end(&key(), 2_000);
        // Its record is kept: resting, and a message wakes it
        let s = b.snapshot(&key(), true, 3_000);
        assert_eq!(s["state"], "resting");
        assert!(s["summary"].as_str().unwrap().contains("wakes it again"), "{s}");
        assert_eq!(b.snapshot(&key(), false, 3_000)["state"], "no_agent");
        // Woken by a message: at work again
        b.turn_start(&key(), 4_000);
        assert_eq!(b.snapshot(&key(), true, 5_000)["state"], "thinking");
    }

    /// A new tool means the agent is past the prompt, even when the answer never reached this
    /// Bridge (it was given on the agent's own screen).
    #[test]
    fn a_new_tool_ends_the_wait_for_a_person() {
        let mut b = ActivityBook::default();
        b.turn_start(&key(), 0);
        b.tool_start(&key(), "t1", "Bash", "rm -rf x", 0);
        b.waiting_for_person(&key(), true, 0);
        b.tool_done(&key(), "t1", "Bash", "rm -rf x", "ok", None, 1_000);
        b.tool_start(&key(), "t2", "Write", "notes.md", 2_000);
        assert_eq!(b.snapshot(&key(), true, 3_000)["state"], "running_tool");
        b.tool_done(&key(), "t2", "Write", "notes.md", "ok", None, 4_000);
        assert_eq!(b.snapshot(&key(), true, 5_000)["state"], "thinking");
    }

    /// A crashed agent sends no more hooks: the book alone would say `running_tool` forever.
    #[test]
    fn a_busy_agent_whose_window_is_gone_is_reported_gone() {
        let mut b = ActivityBook::default();
        b.turn_start(&key(), 0);
        b.tool_start(&key(), "t1", "Bash", "sleep 5", 1_000);
        assert_eq!(b.snapshot_checked(&key(), true, || true, 2_000)["state"], "running_tool");
        let s = b.snapshot_checked(&key(), true, || false, 3_000);
        assert_eq!(s["state"], "agent_gone");
        assert_eq!(s["running"].as_array().unwrap().len(), 0);
        assert!(b.busy(&key()), "a look does not change the book: the cleanup round still tells the thread");
        b.agent_lost(&key(), 3_500);
        assert!(!b.busy(&key()), "once told, no longer counted as at work");
        // The next turn (the agent started again) clears it
        b.turn_start(&key(), 4_000);
        assert_eq!(b.snapshot(&key(), true, 5_000)["state"], "thinking");
    }

    /// An idle agent's window is not looked at: a torn-down cold agent is normal, not a crash.
    #[test]
    fn an_idle_agent_is_not_checked() {
        let mut b = ActivityBook::default();
        b.turn_start(&key(), 0);
        b.turn_end(&key(), 1_000);
        let s = b.snapshot_checked(&key(), true, || panic!("must not look at an idle agent's window"), 2_000);
        assert_eq!(s["state"], "turn_ended");
    }

    #[test]
    fn a_failed_turn_says_so() {
        let mut b = ActivityBook::default();
        b.turn_start(&key(), 0);
        b.turn_failed(&key(), "rate_limit", 1_000);
        let s = b.snapshot(&key(), true, 2_000);
        assert_eq!(s["state"], "turn_failed");
        assert!(s["summary"].as_str().unwrap().contains("rate_limit"));
    }

    /// The book survives a restart through its file; a thread idle for over a week is dropped.
    #[test]
    fn the_book_is_read_back_from_its_saved_form() {
        let dir = std::env::temp_dir().join(format!("agentgw-activity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = crate::state_dir::StateDir::at(dir);
        let old = ThreadKey::new("C1", "0.1");
        let week = 7 * 24 * 3600 * 1000;
        let mut b = ActivityBook::default();
        b.turn_start(&old, 1_000);
        b.turn_end(&old, 1_000);
        b.turn_start(&key(), week);
        b.tool_done(&key(), "t1", "Bash", "cargo test", "error", None, week);
        b.turn_end(&key(), week);
        dir.write_atomic(FILE, &b.saved_form(week + 2_000)).unwrap();
        let b = ActivityBook::load(&dir);
        let s = b.snapshot(&key(), true, week + 5_000);
        assert_eq!(s["state"], "turn_ended");
        assert_eq!((s["last_tool"]["tool"].as_str(), s["last_tool"]["outcome"].as_str()), (Some("Bash"), Some("error")));
        assert_eq!(b.snapshot(&old, true, week + 5_000)["state"], "idle", "idle for over a week: not kept");
        let _ = std::fs::remove_dir_all(dir.path());
    }

    /// A question stays the person's to answer, and is shown so once nothing is at work any more.
    #[test]
    fn a_question_is_behind_the_work_and_comes_back_after_it() {
        use crate::bridge::gateway::home::State;
        let mut b = ActivityBook::default();
        let at = |b: &ActivityBook, now: u64| b.standing(&key(), true, false, now);
        b.turn_start(&key(), 1_000);
        b.marks.asked(&key(), 2_000);
        assert_eq!(at(&b, 3_000), (State::Working, Some(1_000)));
        assert_eq!(b.standing(&key(), true, true, 3_000).0, State::Question, "stopped at a choice");
        assert_eq!(b.standing(&key(), false, false, 3_000).0, State::Question, "its agent went away");
        let working = b.standings();
        b.turn_end(&key(), 4_000);
        assert_eq!(at(&b, 5_000), (State::Question, Some(2_000)));
        assert_ne!(b.standings(), working, "the page is told");

        // Another thread's answer sets it to work, up to a permission prompt
        b.turn_start(&key(), 10_000);
        assert_eq!(at(&b, 11_000).0, State::Working);
        b.waiting_for_person(&key(), true, 12_000);
        assert_eq!(at(&b, 13_000).0, State::Choice);
        b.permission(&key(), Some(serde_json::json!({})), 14_000);
        assert_eq!(at(&b, 15_000).0, State::Permission);
        b.permission(&key(), None, 16_000);
        b.waiting_for_person(&key(), false, 16_000);
        assert_eq!(at(&b, 17_000).0, State::Working);

        // It hangs: the question is not hidden for good
        assert_eq!(at(&b, 16_000 + STILL_MS).0, State::Question);
        b.turn_failed(&key(), "overloaded", 20_000);
        assert_eq!(at(&b, 21_000).0, State::Question);
    }

    /// The turn is over and a build it started is not: that is work too, with a question open or not.
    #[test]
    fn what_a_turn_left_running_is_work() {
        use crate::bridge::gateway::home::State;
        let left = |kind: &str, status: &str| runs_on(&serde_json::json!({"background_tasks": [{"id": "b1", "type": kind, "status": status}]}));
        assert!(left("shell", "running") && left("subagent", "running"));
        assert!(!left("monitor", "running") && !left("shell", "completed") && !runs_on(&serde_json::json!({})));

        let mut b = ActivityBook::default();
        b.turn_start(&key(), 1_000);
        b.turn_end(&key(), 2_000);
        b.left_running(&key(), 2_000);
        assert_eq!(b.standing(&key(), true, false, 3_000), (State::Working, Some(1_000)));
        assert_eq!(b.standing(&key(), false, false, 3_000).0, State::Idle);
        assert_eq!(b.standing(&key(), true, false, 2_000 + STILL_MS).0, State::Idle, "a server left running");
        b.marks.asked(&key(), 1_500);
        assert_eq!(b.standing(&key(), true, false, 3_000).0, State::Working);
        assert_eq!(b.standing(&key(), true, false, 2_000 + STILL_MS).0, State::Question);
        // It ends, and wakes the agent
        b.turn_start(&key(), 5_000);
        b.turn_end(&key(), 6_000);
        assert_eq!(b.standing(&key(), true, false, 7_000).0, State::Question);
    }
}
