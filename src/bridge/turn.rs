//! One turn of an agent's work as seen from Slack: hooks from the agent, the start and
//! failure of a turn, the usage-limit watch, the silence watch, tool permission prompts,
//! and writing the progress message.

use super::{Bridge, DialogPending, DialogScan, Host, ProbeDone, StickyPosted};
use crate::agent::Window;
use crate::agent::{Dialog, HookEvent, ProbeErr, SessionId};
use crate::bridge::state as bridge;
use crate::bridge::state::{DispoBody, Disposition, ToolAnswer};
use super::command::CmdFx;
use crate::log::LogCtx;
use crate::chat::{Chat, FetchedMsg, ThreadKey};
use std::collections::{HashMap, HashSet};
use crate::clock::WallClock;
use crate::chat::slack;

const NARRATION_CAP: usize = 600;

/// The tool that asks a person to pick from a list. Its hook payload carries the whole
/// question, so the thread can be shown the question itself rather than "may this tool run?".
const QUESTION_TOOL: &str = "AskUserQuestion";

/// How often the quiet threads' screens are looked at, and how long a thread must have been
/// quiet to be one of them. Long enough that an ordinary turn never brings it on: a working
/// agent sends hooks, and each of those re-arms the clock this reads.
const DIALOG_WATCH_EVERY_MS: u64 = 10_000;
const DIALOG_WATCH_QUIET_MS: u64 = 10_000;
/// How long after a row of a screen dialog was pressed the same thread's screen is not offered
/// again: a read from before the press, or a screen not redrawn yet, still shows the old dialog.
const DIALOG_PRESS_SETTLE_MS: u64 = 5_000;
/// How long a screen dialog may wait for a person before the agent is closed
/// ([`Bridge::give_up_dialog`]). Long enough to come back from a meeting, short of "hours".
const DIALOG_GIVE_UP_MS: u64 = 30 * 60_000;
/// How many times one window's account screen is answered without asking before giving up on it
/// (a screen that does not move on is left to the prompt).
const COPY_PRESS_CAP: u32 = 3;

/// A Slack ts (`"1794749149.290569"`) as epoch milliseconds.
fn slack_ts_ms(ts: &str) -> Option<u64> {
    let secs: f64 = ts.parse().ok()?;
    (secs > 0.0).then(|| (secs * 1000.0) as u64)
}

/// Is the screen still showing the dialog a prompt was posted for?
///
/// **A question from the hook never reads the same as the screen**, and it is not meant to:
/// the hook carries the rows the agent wrote, and the screen adds rows of its own after them
/// ("Type something.", "Chat about this") and words the heading its own way. Comparing the
/// two as equals retired every question ten seconds after it went up and posted it again from
/// the screen — seen on a real machine as the question vanishing and coming back. For those,
/// the agent's rows at the head of the screen's list are the match.
fn still_asking(posted: &Dialog, screen: &Dialog) -> bool {
    if posted.asked {
        return screen.options.starts_with(&posted.options);
    }
    posted.title == screen.title && posted.options == screen.options
}

/// What a "a person is needed" notice says beyond its link. See [`Bridge::needs_human`].
pub(super) struct HumanNotice {
    /// What the agent is stopped at, one line, secrets masked.
    pub what: String,
    /// What the person has to do.
    pub todo: String,
    /// Sent even if the asker was already told about this stop.
    pub always: bool,
}


/// What a failed turn that hit the usage limit came to (`turn_hit_usage_limit`).
#[derive(Debug, PartialEq)]
enum LimitHit {
    /// Not the limit.
    No,
    /// The limit: the gate is up and the thread was told.
    Told,
    /// The limit of an account the channel switched away from: its requests are kept for the
    /// new account.
    Requeued,
}
impl HumanNotice {
    /// A tool's permission prompt: the command (or the file, or the input) it wants to run.
    pub fn permission(tool: &str, input: &serde_json::Value) -> Self {
        let shown = perm_shown(input);
        Self {
            what: crate::t!(
                "its Claude is waiting for permission to use {tool}: `{shown}`",
                "Claude が {tool} の許可を待っています: `{shown}`"
            ),
            todo: crate::t!(
                "To let it go on, open it and press Allow or Deny.",
                "進めるには、開いて Allow か Deny を押してください。"
            ),
            always: false,
        }
    }

    /// A dialog found holding the agent's screen (Claude Code's own permission screen among them).
    pub fn screen(d: &Dialog) -> Self {
        if let Some(c) = d.form() {
            return Self::confirmation(&c);
        }
        // **The sign-in wait in words**: its title alone ("Sign in to claude.ai Plaud") does not
        // say that Claude is stuck until someone signs in, nor where
        if let Some((name, _)) = d.sign_in() {
            let name = notice_snippet(name);
            return Self {
                what: crate::t!(
                    "its Claude is stopped, waiting for a sign-in to {name}",
                    "Claude が {name} へのサインインを待って止まっています"
                ),
                todo: crate::t!(
                    "To let it go on, open it, sign in with the link there, and press \"I've signed in\" (or \"Don't sign in\").",
                    "進めるには、開いて、そこにあるリンクからサインインし、「サインインした」を押してください(サインインしない時は「サインインしない」)。"
                ),
                always: false,
            };
        }
        // **The account screens in words**: their lines ("Started as another account") said
        // nothing to the person reading the notice (2026-12-11)
        if let Some((screen, _)) = d.account_copy_row() {
            let to = d.copy_target().map(|a| notice_snippet(&a));
            let what = match (screen, to) {
                (crate::agent::AccountScreen::OtherAccount, Some(a)) => crate::t!(
                    "its Claude is stopped at the screen for a conversation started on another account (signed in now: {a})",
                    "Claude が、別のアカウントで始めた会話の画面で止まっています(今のサインイン: {a})"
                ),
                (crate::agent::AccountScreen::OtherAccount, None) => crate::t!(
                    "its Claude is stopped at the screen for a conversation started on another account",
                    "Claude が、別のアカウントで始めた会話の画面で止まっています"
                ),
                (crate::agent::AccountScreen::CopyConfirm, Some(a)) => crate::t!(
                    "its Claude is stopped at the last check before copying its conversation to {a}",
                    "Claude が、会話を {a} に写す前の確認で止まっています"
                ),
                (crate::agent::AccountScreen::CopyConfirm, None) => crate::t!(
                    "its Claude is stopped at the last check before copying its conversation to another account",
                    "Claude が、会話を別のアカウントに写す前の確認で止まっています"
                ),
            };
            return Self {
                what,
                todo: crate::t!("To let it go on, open it and choose how to go on.", "進めるには、開いて、どうするかを選んでください。"),
                always: false,
            };
        }
        let title = notice_snippet(&d.title);
        let rows = notice_snippet(&d.options.join(" / "));
        // The first line may name no folder ("Reads outside the working directories are
        // blocked"): what the screen shows above it says which call, and what for
        let shows = d.context.iter().map(|c| format!("`{}` ", notice_snippet(c))).collect::<Vec<_>>().join("/ ");
        let what = if shows.is_empty() {
            crate::t!(
                "its Claude is stopped at a confirmation on its screen: `{title}`",
                "Claude が画面の確認で止まっています: `{title}`"
            )
        } else {
            crate::t!(
                "its Claude is stopped at a confirmation on its screen: `{title}` \u{2014} what it wants to do: {shows}",
                "Claude が画面の確認で止まっています: `{title}` \u{2014} しようとしていること: {shows}"
            )
        };
        Self {
            what,
            todo: crate::t!(
                "To let it go on, open it and press one of its buttons ({rows}).",
                "進めるには、開いて、ボタンのどれかを押してください({rows})。"
            ),
            always: false,
        }
    }

    /// The agent asked a person a question with the question tool.
    pub fn question(title: &str) -> Self {
        let title = notice_snippet(title);
        Self {
            what: crate::t!("its Claude asked a question: {title}", "Claude が質問しています: {title}"),
            todo: crate::t!(
                "To let it go on, open it and answer the form.",
                "進めるには、開いて、フォームに答えてください。"
            ),
            always: false,
        }
    }
}

/// How long a thread the Owner started may sit mid-turn or waiting on a person before the Owner is
/// told in it (`owner_thread_waits`), and how often those threads are read.
const OWNER_WAIT_MS: u64 = 60 * 60_000;
const OWNER_WAIT_EVERY_MS: u64 = 60_000;

/// The line `owner_thread_waits` posts: to the Owner, how long and since when, and what to do.
/// `tool` = the tool still running, if one is.
fn owner_wait_text(owner: &str, minutes: u64, since: String, waiting: bool, tool: &str) -> String {
    let to = if owner.is_empty() { String::new() } else { format!("<@{owner}> ") };
    if waiting {
        return crate::t!(
            "{to}Claude has been waiting for an answer in this thread for {minutes} minutes, since {since}. Answer the confirmation above and it goes on.",
            "{to}Claude が {since} から {minutes}分、このスレッドの答えを待っています。上の確認に答えると続きます。"
        );
    }
    let doing = match tool_in_words(tool) {
        Some(what) => crate::t!(" It is still in the middle of {what}.", "{what}の途中のままです。"),
        None => String::new(),
    };
    crate::t!(
        "{to}Claude has shown no activity for {minutes} minutes, since {since}.{doing} To stop it, write `stop` in this thread.",
        "{to}Claude が {since} から {minutes}分、動いていません。{doing}止めるなら、このスレッドに `stop` と書いてください。"
    )
}

/// A tool's name as the Owner would say what it does — **not the name itself**
/// (`mcp__claude_ai_Plaud__authenticate` means nothing to someone reading the thread). `None` for a
/// tool there are no plain words for: the notice then leaves it out.
fn tool_in_words(tool: &str) -> Option<String> {
    match tool {
        "" => None,
        "Bash" | "PowerShell" | "Monitor" => Some(crate::t!("running a command", "コマンドの実行")),
        "Read" | "Grep" | "Glob" => Some(crate::t!("reading files", "ファイルの読み取り")),
        "Edit" | "Write" | "NotebookEdit" => Some(crate::t!("editing a file", "ファイルの書き換え")),
        "WebFetch" => Some(crate::t!("reading a web page", "Web のページの読み込み")),
        "WebSearch" => Some(crate::t!("a web search", "Web の検索")),
        "Agent" | "Task" => Some(crate::t!("work handed to a helper Claude", "補助の Claude に渡した作業")),
        _ => {
            // `mcp__<server>__<call>`: a connector, named as people know it (`claude_ai_Plaud` → Plaud)
            let mut parts = tool.strip_prefix("mcp__")?.splitn(2, "__");
            let server = parts.next()?;
            let call = parts.next().unwrap_or_default();
            let name = server.strip_prefix("claude_ai_").unwrap_or(server).replace('_', " ");
            if name.is_empty() || name == "agentgw" {
                return None;
            }
            Some(if call == "authenticate" {
                crate::t!("signing in to {name}", "{name} へのサインイン")
            } else {
                crate::t!("an action through the {name} connection", "{name} の接続を使った操作")
            })
        }
    }
}

/// A command or a screen line as it goes into a notice in another channel: secrets masked, on one
/// line, cut short, and without backticks (they would close the code span around it).
pub(super) fn notice_snippet(s: &str) -> String {
    let one_line = s.split_whitespace().collect::<Vec<_>>().join(" ");
    crate::bridge::activity::detail(&one_line).replace('`', "'")
}

/// The part of a tool call a person needs to judge it: the command, the file, or the input.
fn perm_shown(input: &serde_json::Value) -> String {
    let field = ["command", "file_path", "path", "url", "pattern"]
        .iter()
        .find_map(|k| input.get(*k).and_then(|v| v.as_str()).map(str::to_string));
    notice_snippet(&field.unwrap_or_else(|| input.to_string()))
}

/// A permission prompt in an asked thread that the gateway was told about (`LinkFrame::PermAsk`):
/// what to press when the gateway hands back an answer.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub(crate) struct LeadConf {
    /// The id the gateway knows it by.
    pub id: String,
    pub channel: String,
    /// The tool the prompt asks about; empty for a confirmation found on the screen.
    #[serde(default)]
    pub tool: String,
    /// The tool call it is about, when the hook says (the permission hook may not): its end
    /// closes the prompt.
    pub tool_use_id: String,
    /// What the call runs, as the notice showed it: a screen that shows the same is the same stop.
    pub shown: String,
    /// What the call runs, whole: a screen showing any line of it is the same stop (once the hook's
    /// wait runs out, Claude Code asks the same on its screen, and the line it shows first may be
    /// from the middle of a long command).
    #[serde(default)]
    pub full: String,
}

/// The part of a tool call [`perm_shown`] shows, whole and unmasked: only compared, never posted.
fn perm_full(input: &serde_json::Value) -> String {
    ["command", "file_path", "path", "url", "pattern"]
        .iter()
        .find_map(|k| input.get(*k).and_then(|v| v.as_str()).map(str::to_string))
        .unwrap_or_default()
}

/// Where the prompts the gateway holds are kept, so an answer still finds them after a restart
/// (the screen confirmation behind a prompt outlives the Bridge; the gateway keeps its side too).
const LEAD_CONFS_FILE: &str = "lead-confs.json";

impl LeadConf {
    /// A screen whose first line is `title` asks about this prompt's call.
    fn on_screen(&self, title: &str) -> bool {
        (!self.shown.is_empty() && notice_snippet(title).contains(&self.shown))
            || (!self.full.is_empty() && crate::bridge::perm_screen::screen_shows_command(title, &self.full))
    }

    pub(crate) fn load(dir: &crate::state_dir::StateDir) -> HashMap<String, LeadConf> {
        std::fs::read_to_string(dir.path().join(LEAD_CONFS_FILE))
            .ok()
            .and_then(|t| serde_json::from_str(&t).ok())
            .unwrap_or_default()
    }

    fn save(dir: &crate::state_dir::StateDir, all: &HashMap<String, LeadConf>) {
        let text = serde_json::to_string_pretty(all).unwrap_or_default();
        if let Err(e) = dir.write_atomic(LEAD_CONFS_FILE, &text) {
            LogCtx::default().error("bridge", &format!("{LEAD_CONFS_FILE} save failed: {e}"));
        }
    }
}

/// Reads the question tool's questions out of its hook payload: `questions[]`, each with its
/// `question`, `header`, `multiSelect` and `options[]` of `label` / `description`. **Every
/// shape** — one question or several, one choice or many — because the form in the thread can
/// show each of them; the screen only has to take the keys.
fn questions_from(input: &serde_json::Value) -> Option<Vec<crate::agent::Question>> {
    let text = |v: &serde_json::Value, k: &str| {
        v.get(k).and_then(|x| x.as_str()).unwrap_or_default().to_string()
    };
    let questions: Vec<crate::agent::Question> = input
        .get("questions")?
        .as_array()?
        .iter()
        .map(|q| {
            let options = q.get("options").and_then(|o| o.as_array())?;
            let labels: Vec<String> = options.iter().map(|o| text(o, "label")).collect();
            if labels.is_empty() || labels.iter().any(|l| l.is_empty()) {
                return None;
            }
            Some(crate::agent::Question {
                title: text(q, "question"),
                header: text(q, "header"),
                details: options.iter().map(|o| text(o, "description")).collect(),
                options: labels,
                multi: q.get("multiSelect").and_then(|m| m.as_bool()) == Some(true),
            })
        })
        .collect::<Option<_>>()?;
    (!questions.is_empty()).then_some(questions)
}

/// The answers a person gave in the form, read from the state Slack sends with the Submit
/// click. `Err(i)` names the first question left unanswered.
///
/// Written text wins over a pick: filling the box is the more deliberate act. A multi-choice
/// question needs at least one tick.
fn answers_from_state(
    questions: &[crate::agent::Question],
    state: &serde_json::Value,
) -> Result<Vec<crate::agent::Answer>, usize> {
    use crate::agent::Answer;
    let values = &state["values"];
    let index = |o: &serde_json::Value| o["value"].as_str().and_then(|v| v.parse::<usize>().ok());
    questions
        .iter()
        .enumerate()
        .map(|(i, q)| {
            let written = values[format!("t{i}")][format!("ta{i}")]["value"]
                .as_str()
                .map(str::trim)
                .unwrap_or_default();
            if !written.is_empty() {
                return Ok(Answer::Text(written.to_string()));
            }
            let chosen = &values[format!("q{i}")][format!("qa{i}")];
            if q.multi {
                let mut picks: Vec<usize> = chosen["selected_options"]
                    .as_array()
                    .map(|a| a.iter().filter_map(index).collect())
                    .unwrap_or_default();
                picks.sort_unstable();
                return if picks.is_empty() { Err(i) } else { Ok(Answer::Picks(picks)) };
            }
            index(&chosen["selected_option"]).map(Answer::Pick).ok_or(i)
        })
        .collect()
}

/// How many times one message may be re-sent after turn failures (`TURN_FAILURE_RETRY_CAP`).
/// **Once is deliberate** — failures a re-send fixes (congestion, an API blip, a one-off without a type) clear on the next try.
/// The same failure twice is real, so tell a person rather than show a loop.
pub(super) const TURN_FAILURE_RETRY_CAP: u32 = 1;

/// What the agent is told when its machine slept mid-response and woke again. It goes to Claude,
/// not to Slack, so it stays in English.
pub(super) const CARRY_ON_AFTER_SLEEP: &str = "The machine went to sleep while you were working, so your last response was cut off (API error: computer_slept). It is awake again. Carry on with the task from where you stopped. If you had not yet replied in the thread, reply there now.";

/// The thread's notice when its machine went offline mid-response (the ⚠️ is added by
/// `post_error_frame`). Only for a thread a person started: in an asked thread the asking agent is
/// told instead ([`CUT_OFF_RESUMED`] / [`CUT_OFF_STOPPED`]). `carried_on`: agentgw asked the agent to carry on.
pub(super) fn slept_notice(machine: &str, carried_on: bool) -> String {
    if carried_on {
        crate::t!(
            "The machine {machine} went offline and the reply stopped. It has resumed.",
            "マシン {machine} がオフラインになり、返事が止まっていました。再開しました。"
        )
    } else {
        crate::t!(
            "The machine {machine} went offline and the reply stopped. Send your last message again.",
            "マシン {machine} がオフラインになり、返事が止まっていました。最後の依頼をもう一度送ってください。"
        )
    }
}

/// What an asked thread reports up when its reply was cut off by its machine going offline and
/// agentgw asked the agent to carry on. The gateway tells the asking agent; nothing is posted.
pub const CUT_OFF_RESUMED: &str = "cut_off_resumed";
/// Like [`CUT_OFF_RESUMED`], when agentgw could not ask the agent to carry on.
pub const CUT_OFF_STOPPED: &str = "cut_off_stopped";

/// Grace period before the usage-limit watch starts (don't hit start-up with a probe).
const USAGE_MONITOR_STARTUP_DELAY_MS: u64 = 60_000;

/// The "last polled" mark that makes the first `/usage` probe due [`USAGE_MONITOR_STARTUP_DELAY_MS`]
/// after start-up. The next probe is due a whole interval after the mark, so marking the start-up
/// plus the delay put the first probe an hour out: for that hour after every restart no limit was
/// known (the gate is in memory) and none was measured (2026-12-11).
fn first_usage_poll_mark(started_at_ms: u64) -> u64 {
    (started_at_ms + USAGE_MONITOR_STARTUP_DELAY_MS)
        .saturating_sub(crate::bridge::command::UsageWatch::POLL_MS)
        .max(1)
}

/// How long to wait for a person. Wrapped up inside the hook's declared timeout (125s) and the Bridge's wait (120s).
const PERM_WAIT_MS: u64 = 115_000;

/// One tool permission waiting for a person's click.
///
/// **The agent's hook stays open holding this `respond`** — it doesn't return until clicked or expired.
pub(super) struct PermPending {
    /// The way back to the hook. The answer goes here when clicked / given up.
    respond: tokio::sync::oneshot::Sender<serde_json::Value>,
    pub(super) channel: String,
    pub(super) thread_ts: String,
    tool_name: String,
    /// Key for turning **that tool's line** into 🚫 on Deny.
    tool_use_id: String,
    /// ts of the posted prompt. Kept only to **delete** it on expiry.
    pub(super) prompt_ts: String,
    /// What the prompt said under its heading (what for, and the command or the place), in the
    /// thread's language. Kept under the answer, so the thread can still tell what was allowed.
    detail: String,
    /// Expiry (epoch ms). Cut a little inside the hook's own wait.
    deadline_ms: u64,
}

/// The silence watch for one thread.
///
/// Dropping the entry makes `slack::Thinking`'s Drop send a final clear — **it queues at the tail**,
/// so it never overtakes the set sent just before it.
/// Why a thread counts as busy right now.
///
/// **Reasons, not a status.** Each holder adds its own and takes only its own away, so a command
/// that finishes while the agent is still working cannot clear the thread (it used to: the command
/// owned a status sender of its own, and its drop wrote `idle` over a live turn).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(super) enum Reason {
    /// A turn is in flight — there are undisposed messages on the ledger.
    Turn,
    /// A command is being handled. Named, so the log says what is holding the thread.
    Command(&'static str),
    /// A person has been asked something: a tool approval or a question.
    Perm,
    /// The agent's last reply asks the person something in words, with no buttons.
    Question,
}

/// Holds one reason for as long as it lives, and gives it back on the way out.
///
/// **Commands need this.** They run in a spawned task, so "add here, remove there" would have to
/// survive every early return inside it; dropping a value cannot be forgotten. What it removes is
/// **its own reason only**, so a command ending under a running turn leaves the thread busy.
pub struct PresenceHold {
    book: std::sync::Arc<std::sync::Mutex<PresenceBook>>,
    tx: tokio::sync::mpsc::UnboundedSender<(ThreadKey, crate::chat::Presence)>,
    key: ThreadKey,
    why: Reason,
}

impl Drop for PresenceHold {
    fn drop(&mut self) {
        let change = self
            .book
            .lock()
            .ok()
            .and_then(|mut b| b.remove(&self.key, &self.why));
        if let Some(presence) = change {
            let _ = self.tx.send((self.key.clone(), presence));
        }
    }
}

/// What each thread is doing, and what Slack was last told about it.
///
/// The status is **derived**, never written: `add` / `remove` move reasons, and whatever they add
/// up to is what goes out. One writer means the ordering the old per-guard senders could not keep.
#[derive(Default)]
pub(super) struct PresenceBook {
    reasons: HashMap<ThreadKey, HashSet<Reason>>,
    /// **Absent means "not known"**, which is what a fresh process knows about a thread the
    /// previous one was talking about. Starting it at `Idle` instead is what left a turn that
    /// crossed a restart showing "Claude is working…" with nobody left to take it down.
    last_sent: HashMap<ThreadKey, crate::chat::Presence>,
}

impl PresenceBook {
    /// Adds a reason. Returns what Slack should be told, or None when nothing changed.
    pub(super) fn add(&mut self, key: &ThreadKey, why: Reason) -> Option<crate::chat::Presence> {
        self.reasons.entry(key.clone()).or_default().insert(why);
        self.changed(key)
    }

    /// Takes one reason away. Returns what Slack should be told, or None when nothing changed.
    pub(super) fn remove(&mut self, key: &ThreadKey, why: &Reason) -> Option<crate::chat::Presence> {
        if let Some(set) = self.reasons.get_mut(key) {
            set.remove(why);
            if set.is_empty() {
                self.reasons.remove(key);
            }
        }
        self.changed(key)
    }

    /// Drops everything a thread was holding (it is gone, or the turn was abandoned).
    pub(super) fn clear(&mut self, key: &ThreadKey) -> Option<crate::chat::Presence> {
        self.reasons.remove(key);
        self.changed(key)
    }

    /// The agent ended: nothing holds the thread and Slack shows it closed. A later reason (the
    /// next agent's turn) differs from `Closed`, so it goes out as usual.
    pub(super) fn close(&mut self, key: &ThreadKey) -> crate::chat::Presence {
        self.reasons.remove(key);
        self.last_sent.insert(key.clone(), crate::chat::Presence::Closed);
        crate::chat::Presence::Closed
    }

    /// What the reasons add up to.
    fn presence_of(&self, key: &ThreadKey) -> crate::chat::Presence {
        use crate::chat::Presence;
        match self.reasons.get(key) {
            None => Presence::Idle,
            // **Waiting wins.** A turn is always in flight when the agent stops to ask, and what
            // the thread needs to show is that it is the person's move, not that work goes on.
            Some(s) if s.contains(&Reason::Perm) => Presence::Waiting,
            Some(s) if s.is_empty() => Presence::Idle,
            // Work still going on (a turn, a command) shows as such; what is left is the question
            Some(s) if s.iter().all(|r| *r == Reason::Question) => Presence::Waiting,
            Some(_) => Presence::Working,
        }
    }

    /// The value to send, if it differs from the last one sent (or none was).
    fn changed(&mut self, key: &ThreadKey) -> Option<crate::chat::Presence> {
        let now = self.presence_of(key);
        if self.last_sent.get(key) == Some(&now) {
            return None;
        }
        self.last_sent.insert(key.clone(), now);
        Some(now)
    }

    /// Names of what is holding the thread, for the log.
    #[allow(dead_code)]
    pub(super) fn holders(&self, key: &ThreadKey) -> String {
        let Some(set) = self.reasons.get(key) else {
            return "-".to_string();
        };
        let mut out: Vec<String> = set
            .iter()
            .map(|r| match r {
                Reason::Turn => "turn".to_string(),
                Reason::Command(name) => format!("command {name}"),
                Reason::Perm => "perm".to_string(),
                Reason::Question => "question".to_string(),
            })
            .collect();
        out.sort();
        out.join(", ")
    }
}

pub(super) struct Stall {
    /// When the last activity happened (epoch ms).
    pub(super) last_activity_ms: u64,
    /// Whether the watch is showing `is thinking…` (`Entry.stalled`).
    pub(super) shown: bool,
    /// A permission prompt is up and the agent is silent **on purpose**.
    /// Stops the watch (the "Permission requested" prompt itself shows that it's waiting).
    pub(super) awaiting_perm: bool,
}

impl Bridge {
    /// `end_session`: the agent asked to end itself. What it answered is settled first, so the
    /// ending waits only for a reply still on its way, then goes the way `exit` / `done` go.
    async fn on_end_session(&mut self, d: Disposition) {
        let found = self.threads.find_by_session(&d.session_id).map(|(ts, e)| (ts.clone(), e.channel_id.clone()));
        let ctx = LogCtx { session_id: Some(d.session_id.clone()), thread_key: None };
        let Some((root, Some(channel))) = found else {
            ctx.info("bridge", "end_session: no thread for this session — nothing ended");
            return;
        };
        let key = ThreadKey::new(&channel, &root);
        let ctx = LogCtx { session_id: Some(d.session_id.clone()), thread_key: Some(key.clone()) };
        if !d.message_ids.is_empty() {
            self.ledger.disposed(&key, &d.message_ids);
        }
        self.stall.remove(&key);
        self.agent_exit(&channel, &key, &root, d.kind == "end_done", &ctx).await;
    }

    /// The agent posted `ts` marked `owner_todo`: put it into the Owner's To-do list (off the loop).
    /// `answer` hears how it went: `added`, or why it is not there.
    ///
    /// **Only the thread at the top adds one.** A thread another channel's agent asked for (`from`, the
    /// thread the post comes from) does not: its request reaches the Owner through the thread that
    /// asked, and would be in the list twice.
    pub(super) fn owner_todo_add(&self, channel: &str, root: &str, ts: &str, from: &str, answer: ToolAnswer, ctx: &LogCtx) {
        if self.threads.get(from).is_some_and(|e| e.asked_from.is_some()) {
            ctx.info("bridge", "owner_todo ignored: another channel's agent asked for this thread, and only the asking thread adds To-dos");
            answer.send(TODO_ASKED_THREAD.into());
            return;
        }
        let Some(todos) = self.owner_todos.clone() else {
            ctx.info("bridge", "owner_todo ignored: Owner To-dos are off on this Bridge");
            answer.send("Owner To-dos are not on for this channel".into());
            return;
        };
        let item = crate::bridge::owner_todos::Item::new(channel, root, ts);
        let now = self.deps.clock.now_ms();
        tokio::spawn(async move {
            answer.send(match todos.add(item, now).await {
                Ok(()) => TODO_ADDED.into(),
                Err(why) => why,
            });
        });
    }

    /// Whether a post in this thread can go into the Owner's To-do list: they are on for the channel, and
    /// no other channel's agent asked for the thread.
    pub(super) fn owner_todo_thread(&self, channel: &str, root: &str) -> bool {
        self.owner_todos.as_ref().is_some_and(|t| t.on_in(channel))
            && self.threads.get(root).is_none_or(|e| e.asked_from.is_none())
    }

    /// A question or a sign-in posted for the Owner was answered with its buttons: everything put into
    /// their To-dos from this thread up to now is done.
    fn owner_todo_answered(&self, p: &DialogPending) {
        let now = self.deps.clock.now_ms();
        let now_ts = format!("{}.{:06}", now / 1000, (now % 1000) * 1000);
        self.owner_todo_owner_wrote(&p.channel, &p.thread_ts, &now_ts);
    }

    /// The Owner wrote `ts` in a thread: the To-dos this put there before it are done.
    pub(super) fn owner_todo_owner_wrote(&self, channel: &str, root: &str, ts: &str) {
        let Some(todos) = self.owner_todos.clone() else { return };
        if !todos.on_in(channel) {
            return;
        }
        let (channel, root, ts) = (channel.to_string(), root.to_string(), ts.to_string());
        tokio::spawn(async move { todos.owner_wrote(&channel, &root, &ts).await });
    }

    /// The thread ended: the To-dos this put there are done.
    pub(super) fn owner_todo_thread_ended(&self, channel: &str, root: &str) {
        let Some(todos) = self.owner_todos.clone() else { return };
        if !todos.on_in(channel) {
            return;
        }
        let (channel, root) = (channel.to_string(), root.to_string());
        tokio::spawn(async move { todos.thread_ended(&channel, &root).await });
    }

    /// Adds a reason and tells Slack, if that changed what the thread is doing.
    pub(super) fn presence_add(&self, key: &ThreadKey, why: Reason) {
        if why == Reason::Perm {
            self.note_activity(|b, now| b.waiting_for_person(key, true, now));
        }
        let change = self.presence.lock().ok().and_then(|mut b| b.add(key, why));
        self.presence_send(key, change);
    }

    /// Takes a reason away and tells Slack, if that changed what the thread is doing.
    /// **A holder only ever removes its own**, so a command ending under a running turn is silent.
    pub(super) fn presence_remove(&self, key: &ThreadKey, why: &Reason) {
        if *why == Reason::Perm {
            self.note_activity(|b, now| b.waiting_for_person(key, false, now));
        }
        let change = self
            .presence
            .lock()
            .ok()
            .and_then(|mut b| b.remove(key, why));
        self.presence_send(key, change);
    }

    /// The agent ended on purpose: drop every reason and show the session closed.
    pub(super) fn presence_close(&self, key: &ThreadKey) {
        let change = self.presence.lock().ok().map(|mut b| b.close(key));
        self.presence_send(key, change);
    }

    /// Drops every reason a thread holds (the turn was abandoned, or the thread is gone).
    pub(super) fn presence_clear(&self, key: &ThreadKey) {
        let change = self.presence.lock().ok().and_then(|mut b| b.clear(key));
        self.presence_send(key, change);
    }

    /// A reason held for as long as the returned value lives. For a command, which runs in a
    /// spawned task and has many ways out.
    pub(super) fn presence_hold(&self, key: &ThreadKey, why: Reason) -> PresenceHold {
        self.presence_add(key, why.clone());
        PresenceHold {
            book: self.presence.clone(),
            tx: self.presence_tx.clone(),
            key: key.clone(),
            why,
        }
    }

    fn presence_send(&self, key: &ThreadKey, change: Option<crate::chat::Presence>) {
        let Some(presence) = change else {
            return;
        };
        let _ = self.presence_tx.send((key.clone(), presence));
    }

    /// No milestone until the thread can be looked up.
    pub(super) fn milestone(&mut self, key: Option<&ThreadKey>, event: &str, ctx: &LogCtx) {
        let Some(key) = key else {
            ctx.debug("bridge", &format!("{event} before its thread is known"));
            return;
        };
        let m = self.lifecycle.record(key, event, self.deps.clock.now_ms());
        ctx.info("lifecycle", &m.message(key, event));
    }

    pub(super) async fn on_hook(&mut self, mut ev: HookEvent) {
        // Hooks only carry the session ID — look the thread back up from threads.json
        let owning = self
            .threads
            .find_by_session(&ev.session_id)
            .map(|(ts, _)| ts.clone());
        let key = self.key_of_session(&ev.session_id);
        let ctx = LogCtx {
            session_id: Some(ev.session_id.clone()),
            thread_key: key.clone(),
        };
        // A hook arrived = the agent is alive and working. Re-arm the silence watch (turn start
        // and progress re-arm it — all hooks are a superset of those, and each is "evidence of activity")
        if let Some(k) = key.clone() {
            self.touch_thread(&k, false); // activity, but no new turn: only re-arm the silence watch
        }
        // Every hook carries the transcript location — the first one sets up the receipt-check tail
        if let Some(path) = ev.payload["transcript_path"].as_str() {
            let h = self.workers.warm_mut(&ev.session_id);
            if h.transcript_path.as_deref() != Some(path) {
                h.transcript_path = Some(path.to_string());
                h.transcript_offset = 0; // a different file (resume etc.) means read from the start
            }
        }
        // **Claude Code's own id for the conversation**, when it differs from the one the agent
        // answers to: a conversation copied to another account goes on as a new conversation. Kept
        // so the next waking continues the copy instead of asking about the account again
        // (Not from session_end: a window being closed reports the conversation it is leaving)
        if let (Some(ts), Some(claude_id)) = (owning.as_ref(), ev.payload["session_id"].as_str())
            && ev.kind != "session_end"
            && !claude_id.is_empty()
            && let Some(e) = self.threads.get(ts)
        {
            let wanted = (claude_id != ev.session_id).then(|| claude_id.to_string());
            if e.claude_session != wanted {
                let mut e = e.clone();
                ctx.info(
                    "bridge",
                    &format!("claude session for {ts}: {} (agent {})", wanted.as_deref().unwrap_or("the same"), ev.session_id),
                );
                e.claude_session = wanted;
                self.threads.upsert(ts, e);
                if let Err(err) = self.threads.save() {
                    ctx.error("bridge", &format!("threads.json save failed: {err}"));
                }
            }
        }
        match ev.kind.as_str() {
            "session_start" => {
                // **Don't touch the latch.** This signal fires not only on start-up but also on compact / clear,
                // so going back to "starting" here jams deliveries to a running agent in the queue
                // (2026-08-01 on a real machine. Details in `Workers::starting`)
                self.workers.warm_mut(&ev.session_id).ended = false;
                self.milestone(key.as_ref(), "session_start", &ctx);
            }
            "session_end" => {
                self.workers.warm_mut(&ev.session_id).ended = true;
                // A pooled agent died = it's no longer in the pool (clearForSession).
                // Left in, it stays ready:true, gets taken by the next new thread, and the delivery is lost
                self.drop_pool_worker(&ev.session_id, "ended", &ctx);
                self.milestone(key.as_ref(), "session_end", &ctx);
                if let Some(k) = key.as_ref() {
                    self.note_activity(|b, now| b.session_end(k, now));
                }
            }
            // A tool call worked = it holds MCP (an inherited agent never gets another chance to
            // show initialize — mcp.rs's call_tool sends the only evidence). No milestone
            "mcp_ready" => self.workers.warm_mut(&ev.session_id).mcp_ready = true,
            // Holding MCP = the disposition tools can be called (the only evidence that forcing Stop is fine)
            "mcp_initialized" => {
                // It's also the only moment a pooled agent becomes "usable" (`Workers::pool_ready` reads this)
                self.workers.warm_mut(&ev.session_id).mcp_ready = true;
                self.milestone(key.as_ref(), "mcp_initialized", &ctx);
            }
            "user_prompt" => {
                // The first turn went through = the TUI takes keys. Release the latch and flush the queue
                self.workers.clear_starting(&ev.session_id);
                self.milestone(key.as_ref(), "user_prompt", &ctx);
                self.on_turn_start(key.as_ref(), &ctx);
                self.flush_queued(&ev.session_id, owning, key.as_ref(), &ctx);
            }
            "perm" => self.on_perm(&mut ev, key.as_ref(), &ctx).await,
            "confirm" => self.on_confirm(&mut ev, key.as_ref(), &ctx).await,
            "error" => {
                self.on_turn_failure(&ev, key.as_ref(), &ctx);
                // A scheduled run with no Slack thread is not sent again: it has failed, and its agent goes
                if let Some(key) = key.as_ref().filter(|k| crate::chat::is_quiet(&k.split().0)) {
                    self.end_quiet_run(&key.clone(), None, &ctx).await;
                }
            }
            "progress" => self.on_progress(key.as_ref(), &ev.payload),
            "narration" => self.on_narration(key.as_ref(), &ev.payload, &ctx),
            "stop" => {
                let out = self.stop_decision(key.as_ref(), &ev, &ctx);
                // If blocked, the turn **continues** (re-prompt), so it's not over yet
                if let Some(key) = key.as_ref().filter(|_| out.get("decision").is_none()) {
                    self.mcp_calls.remove(key);
                    if let slack::StickyAction::Delete(ts) = self.sticky.on_turn_end(key) {
                        self.delete_sticky(key, ts);
                    }
                    let runs_on = crate::bridge::activity::runs_on(&ev.payload);
                    self.note_activity(|b, now| {
                        b.turn_end(key, now);
                        if runs_on {
                            b.left_running(key, now);
                        }
                    });
                    self.report_plan(key);
                    self.report_quiet_end(key);
                    // A scheduled run with no Slack thread ends with its turn: a result was sent up by
                    // `reply`; a turn that wrote none is a failed run
                    if crate::chat::is_quiet(&key.split().0) {
                        let why = (!self.ledger.pending(key).is_empty()).then_some(crate::chat::SCHEDULED_NO_RESULT);
                        self.end_quiet_run(&key.clone(), why, &ctx).await;
                    }
                    if let (_, Some(thread)) = key.split() {
                        self.close_lead_conf_for_tool(&thread, None);
                    }
                    // Whatever the thread was waiting for, the turn is over and it is not
                    // waiting for it any more -- including a question answered on the machine,
                    // which sends nothing back through the thread
                    self.resume_stall_after_perm(key, false);
                    // A prompt left over from the finished turn holds nothing any more
                    self.presence_remove(key, &Reason::Perm);
                }
                if let Some(respond) = ev.respond.take() {
                    let _ = respond.send(out);
                }
            }
            other => ctx.debug("bridge", &format!("unhandled hook {other}")),
        }
    }

    /// A turn failed (`StopFailure`). Classify the reason and tell the person waiting in the thread
    /// in plain words. Failing silently looks to a person like
    /// "the bot ignored me".
    ///
    /// **Log unconditionally, before the thread is looked up** — a turn failure is never a silent path.
    /// Keep the raw payload too: `error_type` has arrived **empty** on a real machine, and without
    /// the record we can't tell "Claude sent no type" from "we dropped it".
    ///
    /// Keep the order: log → thread gate → **limit gate** → **re-delivery** → wording.
    fn on_turn_failure(&mut self, ev: &HookEvent, key: Option<&ThreadKey>, ctx: &LogCtx) {
        let sent = ev.payload["error_type"].as_str().unwrap_or("");
        if let Some(k) = key {
            self.note_activity(|b, now| b.turn_failed(k, sent, now));
        }
        // An empty type means asking the agent's own record. On a real machine (2026-09-18) an expired sign-in
        // arrived empty, was read as retry, and told people to "send it again" — re-sending doesn't help
        let recorded = if sent.is_empty() && !ev.session_id.is_empty() {
            let remembered = self
                .workers
                .warm(&ev.session_id)
                .and_then(|h| h.transcript_path.clone());
            self.deps.agent.failure_type(remembered.as_deref(), &ev.session_id)
        } else {
            None
        };
        let reason = recorded.as_ref().map_or(sent, |r| r.kind.as_str());
        let (klass, mut text) = TurnFailureClass::of(reason);
        // An expired sign-in is about **this machine**. Say where to send it — this thread's messages reach
        // this machine, so `login` typed here signs this machine back in
        if reason.to_ascii_lowercase().contains("authentication_failed") {
            let machine = &self.machine_name;
            // `login` is claude.ai's sign-in. When the agent's record says something else, the
            // credentials that failed are a model provider's (Microsoft Foundry, Bedrock, an API
            // key) and `login` would not touch them: pass on what the agent was told instead
            let said = recorded
                .as_ref()
                .map(|r| r.said.trim())
                .filter(|s| !s.is_empty() && !s.contains("/login"));
            text = match said {
                Some(said) => crate::t!(
                    "Claude Code on *{machine}* was refused by its model provider's sign-in, so no reply was written. Sending it again won't help until those credentials are fixed. It said: `{said}`",
                    "*{machine}* の Claude Code がモデルの提供元の認証で断られ、返信を書けませんでした。その認証情報を直すまで、送り直しても通りません。エラーの文面: `{said}`"
                ),
                None => crate::t!(
                    "Claude Code on *{machine}* is signed out, so no reply was written. Send `login` here to sign in again.",
                    "*{machine}* の Claude Code のサインインが切れていて、返信を書けませんでした。ここで `login` と送ると、サインインし直せます。"
                ),
            };
        }
        let raw = serde_json::json!({
            "hook_event_name": ev.payload["hook_event_name"],
            "error_type": ev.payload["error_type"],
            "session_id": ev.session_id,
        });
        ctx.info(
            "bridge",
            &format!(
                "slack-events: disposition=turn_failure thread={} reason={} class={klass} raw={raw}",
                key.map_or("?", ThreadKey::as_str),
                match (sent.is_empty(), &recorded) {
                    (false, _) => sent.to_string(),
                    (true, Some(r)) => format!("{} (none sent; read from the agent's record)", r.kind),
                    (true, None) => "(none sent)".to_string(),
                },
            ),
        );
        // Stop here if the thread can't be looked up. No copy goes to the home channel:
        // the failure belongs to one thread, and the person waiting there is told below
        let Some((channel, Some(thread_ts))) = key.map(ThreadKey::split) else {
            return;
        };
        let key = key.expect("thread split above implies a key");
        // Before anything else: "is this the limit?". `error_type` can't answer (it arrived empty on a real machine,
        // and `rate_limit` is also used for congestion), so ask the agent's own history. Re-sending into the limit
        // is **the one answer that never works**, and it replaces the one sentence the person needs with silence
        match if ev.session_id.is_empty() { LimitHit::No } else { self.turn_hit_usage_limit(&ev.session_id, key, ctx) } {
            LimitHit::Told => {
                self.tell_asker(key, "failed", "usage limit".into());
                self.settle_told(key);
                return;
            }
            // Its requests are kept for the channel's new account: nothing failed for the asker
            LimitHit::Requeued => {
                self.stall.remove(key);
                self.presence_remove(key, &Reason::Turn);
                return;
            }
            LimitHit::No => {}
        }
        // A scheduled run with no Slack thread: nobody to tell here and nothing to send again. It
        // fails with the reason (the caller closes its agent)
        if crate::chat::is_quiet(&channel) {
            self.tell_asker(key, "failed", reason.to_string());
            self.settle_told(key);
            return;
        }
        // The machine slept mid-response. By the time Claude Code reports it the machine is awake
        // again, so ask the same agent to carry on — and **always say so**: read as a server fault,
        // a laptop's sleep sent people looking for a broken Claude (2026-12-03)
        if reason == crate::agent::COMPUTER_SLEPT {
            let carried_on = if self.ledger.undisposed(key).is_empty() {
                self.carry_on_after_sleep(key, ctx)
            } else {
                self.retry_turn_failure(key, reason, ctx)
            };
            // **Told to whoever sent the request**: the agent that asked for it (it is not watching
            // this thread, and a person there would only read past a notice), or the person who
            // started the thread — only they can send their message again
            if self.asked_and_open(&thread_ts) {
                let outcome = if carried_on { CUT_OFF_RESUMED } else { CUT_OFF_STOPPED };
                ctx.info("bridge", &format!("the reply was cut off by the machine going offline; the gateway is told ({outcome})"));
                self.send_agent_reply(key, &thread_ts, outcome, String::new(), String::new(), false, false);
            } else {
                self.post_error_frame(channel, thread_ts, slept_notice(&self.machine_name, carried_on));
            }
            return;
        }
        // Retry-class failures clear with "deliver once more". If that delivery works, post nothing —
        // what the person should see is how the re-sent turn ends
        if klass == TurnFailureClass::Retry
            && self.retry_turn_failure(key, reason, ctx)
        {
            return;
        }
        // A retry-class message the worker couldn't take yet still belongs to the recovery paths
        if klass != TurnFailureClass::Retry {
            self.tell_asker(key, "failed", reason.to_string());
            self.settle_told(key);
        }
        self.post_error_frame(channel, thread_ts, text);
    }

    /// If this disposition answers a request from an agent in another channel, send the answer
    /// back through the gateway. Decided by what the ledger is about to clear: a reply to a person
    /// alone clears no request, so it does not go back.
    /// A reply posted in `d.channel_id`/`root` by an agent whose own thread was asked from exactly
    /// there: that thread's channel and root. None for any other post, a reply in its own thread included.
    fn asker_thread_of(&self, d: &Disposition, root: &str) -> Option<(String, String)> {
        if d.kind != "reply" || d.body.as_ref().is_none_or(|b| b.ts.is_empty()) {
            return None;
        }
        let (own_root, e) = self.threads.find_by_session(&d.session_id)?;
        let from = e.asked_from.as_ref()?;
        let own_channel = e.channel_id.clone()?;
        let is_asker = from.channel == d.channel_id && from.thread_ts == root;
        (is_asker && (own_channel.as_str(), own_root.as_str()) != (d.channel_id.as_str(), root)).then(|| (own_channel, own_root.clone()))
    }

    fn answer_asker(&mut self, key: &ThreadKey, root: &str, d: &Disposition, posted_in_asker: bool) {
        let cover = |list: Vec<String>| -> Vec<String> {
            if d.message_ids.is_empty() {
                list
            } else {
                list.into_iter().filter(|id| d.message_ids.contains(id)).collect()
            }
        };
        let asks = cover(self.ledger.from_agent_ids(key));
        let returns = cover(self.ledger.agent_return_ids(key));
        let owed = self.threads.get(root).map(|e| e.ask_owed.clone()).unwrap_or_default();
        match d.kind {
            // Passing the request on, or acknowledging it, is not answering it: the answer is owed
            "ask" | "react" => {
                if !asks.is_empty() {
                    self.set_owed(root, [owed, asks].concat());
                }
            }
            "reply" | "edit" | "no_reply" => {
                // An answer to the request itself, or — while one is owed — the answer to what came
                // back from below (or a reply that names no message). A reply to a person alone is not it
                // A reply naming the owed request itself pays it too — the usual shape after an
                // acknowledgement (the ledger no longer holds it, so `asks` is empty). Left owed, a later
                // machine reboot would wake the thread for a request it had already answered
                let names_owed = d.message_ids.iter().any(|id| owed.contains(id));
                // A `no_reply` to what came back from an ask of its own only says that result needs no
                // word: the request above is still owed, and its asker is not woken for it
                let returns_answer = !returns.is_empty() && d.kind != "no_reply";
                let owed_now = !owed.is_empty()
                    && (d.message_ids.is_empty() || returns_answer || names_owed);
                // In a thread another agent asked for, a posted reply to a person goes back too: the
                // Owner often steers the work here directly after the first answer, and the asker
                // would otherwise never hear how it ended. So does a reply to what came back from an ask
                // of its own after the request was answered: that is often the progress or the final
                // report. Edits and no_reply stay here
                let asked_live = d.kind == "reply"
                    && d.body.is_some()
                    && self
                        .threads
                        .get(root)
                        .and_then(|e| e.asked_from.as_ref())
                        .is_some_and(|a| a.state == crate::bridge::state::AskState::Approved && !a.origin_closed);
                if asks.is_empty() && !owed_now && !asked_live {
                    return;
                }
                let (outcome, text, ts, needs_human, kind) = match (d.kind, &d.body) {
                    ("reply" | "edit", Some(b)) => ("reply", b.text.clone(), b.ts.clone(), b.needs_human, b.kind.clone()),
                    // A reply that was not posted because the thread's root is gone
                    ("reply", None) => ("deleted", String::new(), String::new(), false, String::new()),
                    ("no_reply", b) => ("no_reply", b.as_ref().map(|b| b.text.clone()).unwrap_or_default(), String::new(), false, String::new()),
                    _ => return,
                };
                let files = d.body.as_ref().map(|b| b.files.clone()).unwrap_or_default();
                // The asking thread's copy of this thread's progress follows the reply: a progress
                // report goes into it, an answer marks it done (a question leaves it as it is)
                if outcome == "reply" {
                    match kind.as_str() {
                        "progress" => self.mirror_progress(key, root, &text),
                        "question" => {}
                        _ => {
                            self.restore_mirrors();
                            self.mirror.lock().map(|mut m| m.on_done(key)).unwrap_or(())
                        }
                    }
                }
                self.send_agent_reply_as(key, root, outcome, text, ts, needs_human, posted_in_asker, &kind, d.message_ids.clone(), files);
                // A progress report goes back but answers nothing: what was asked stays owed (as after
                // an acknowledgement), so a reboot still wakes the thread for it and the gateway still
                // counts the request as owed (a stop after it is a stop)
                if outcome == "reply" && kind == "progress" {
                    let mut still = owed.clone();
                    still.extend(asks.into_iter().filter(|id| !owed.contains(id)));
                    if still != owed {
                        self.set_owed(root, still);
                    }
                    return;
                }
                // Only a real answer pays what is owed: a word to a person on the way does not
                if !owed.is_empty() && (!asks.is_empty() || owed_now) {
                    self.set_owed(root, Vec::new());
                }
            }
            _ => {}
        }
    }

    pub(in crate::bridge) fn set_owed(&mut self, root: &str, owed: Vec<String>) {
        let Some(e) = self.threads.entries.get_mut(root) else { return };
        if owed.is_empty() {
            e.owed_resumed.clear();
        }
        e.ask_owed = owed;
        if let Err(err) = self.threads.save() {
            LogCtx::default().error("bridge", &format!("threads.json save failed: {err}"));
        }
    }

    /// A request from another channel's agent ends here without an answer (`outcome` says how).
    /// Tell that agent, and clear the request so the thread is not left owing it.
    pub(super) fn tell_asker(&mut self, key: &ThreadKey, outcome: &str, text: String) {
        let waiting = self.ledger.from_agent_ids(key);
        let Some(root) = key.split().1 else { return };
        let owed = self.threads.get(&root).is_some_and(|e| !e.ask_owed.is_empty());
        if waiting.is_empty() && !owed {
            return;
        }
        self.send_agent_reply(key, &root, outcome, text, String::new(), false, false);
        self.ledger.disposed(key, &waiting);
        if owed {
            self.set_owed(&root, Vec::new());
        }
    }

    /// A turn in a thread another channel's agent asked for (the exchange still open) ended without
    /// a reply, `no_reply`, or an ask of its own. Sent up as a `quiet_end`, carrying the last tool
    /// the agent ran; **the gateway decides** whether the asker hears of it (its stall-notice
    /// setting), so the machine needs no setting of its own.
    pub(super) fn report_quiet_end(&self, key: &ThreadKey) {
        let Some(root) = key.split().1 else { return };
        let open = self
            .threads
            .get(&root)
            .and_then(|e| e.asked_from.as_ref())
            .is_some_and(|a| a.state == crate::bridge::state::AskState::Approved && !a.origin_closed);
        if !open {
            return;
        }
        let (answered, last) = self
            .activity
            .lock()
            .map(|b| (b.answered_in_turn(key), b.last_tool_line(key)))
            .unwrap_or((true, None));
        if answered {
            return;
        }
        LogCtx { session_id: None, thread_key: Some(key.clone()) }
            .info("bridge", "stall: the turn in this asked thread ended without a reply; the gateway is told");
        self.send_agent_reply(key, &root, "quiet_end", last.unwrap_or_default(), String::new(), false, false);
    }

    /// Whether `root` is a thread another channel's agent asked for, with the exchange still open.
    fn asked_and_open(&self, root: &str) -> bool {
        self.threads
            .get(root)
            .and_then(|e| e.asked_from.as_ref())
            .is_some_and(|a| a.state == crate::bridge::state::AskState::Approved && !a.origin_closed)
    }

    /// Follows the asked agent's plan off its task-list tools (`bridge::plan`): a finished call of
    /// one updates the plan and its copy in the asking thread; the agent turning to any other tool
    /// sends the report owed (so a run of task-list calls is one report).
    fn follow_plan(&mut self, key: &ThreadKey, name: &str, p: &serde_json::Value) {
        let Some(root) = key.split().1 else { return };
        if !self.asked_and_open(&root) {
            return;
        }
        let event = p["hook_event_name"].as_str().unwrap_or_default();
        if !crate::bridge::plan::is_task_tool(name) {
            if event == "PreToolUse" {
                self.report_plan(key);
            }
            return;
        }
        if event != "PostToolUse" {
            return;
        }
        // The list Claude Code saved, for a plan the Bridge lost to a restart
        let saved = crate::bridge::plan::saved_for(p["session_id"].as_str().unwrap_or_default(), p["transcript_path"].as_str(), name, &p["tool_input"], &p["tool_response"]);
        if !self.plans.apply_saved(key, name, &p["tool_input"], &p["tool_response"], saved.as_deref()) {
            return;
        }
        if let Some(shown) = self.plans.shown(key) {
            self.restore_mirrors();
            if let Some(to) = self.mirror_target(&root) {
                let now = self.deps.clock.now_ms();
                if let Ok(mut m) = self.mirror.lock() {
                    m.on_plan(key, to, &shown, now);
                }
            }
        }
    }

    /// Sends the thread that asked the step report owed, if an item of the plan finished or the
    /// plan changed since the last one. Sent up as a `plan`; **the gateway decides** whether the
    /// asker is told (its plan-report setting), like `quiet_end`.
    pub(super) fn report_plan(&mut self, key: &ThreadKey) {
        let Some(root) = key.split().1 else { return };
        if !self.asked_and_open(&root) {
            self.plans.forget(key);
            return;
        }
        let Some(r) = self.plans.take_report(key) else { return };
        LogCtx { session_id: None, thread_key: Some(key.clone()) }.info(
            "bridge",
            &format!("plan: {}/{} done, finished {:?}, changed {}; the gateway is told", r.done, r.total, r.finished, r.changed),
        );
        let text = serde_json::json!({"plan": r.plan, "done": r.done, "total": r.total, "finished": r.finished, "changed": r.changed}).to_string();
        self.send_agent_reply(key, &root, "plan", text, String::new(), false, false);
    }

    /// Tell the agent that asked for this thread that its request has **not got through yet** — without
    /// ending anything: the request stays owed and the answer comes as usual once it goes in.
    pub(super) fn warn_asker(&mut self, key: &ThreadKey, text: String) {
        let Some(root) = key.split().1 else { return };
        let owed = self.threads.get(&root).is_some_and(|e| !e.ask_owed.is_empty());
        if self.ledger.from_agent_ids(key).is_empty() && !owed {
            return;
        }
        self.send_agent_reply(key, &root, "delayed", text, String::new(), false, false);
    }

    /// This thread's agent died at work. Tell the agent that asked for the thread — **even when its
    /// request was already answered**: an asker still following the work (the exchange is open)
    /// would otherwise wait for a progress report or a final answer that will never come.
    pub(super) fn tell_asker_agent_lost(&mut self, key: &ThreadKey, text: String) {
        let Some(root) = key.split().1 else { return };
        let owed = self.threads.get(&root).is_some_and(|e| !e.ask_owed.is_empty());
        if owed || !self.ledger.from_agent_ids(key).is_empty() {
            self.tell_asker(key, "failed", text);
            return;
        }
        let following = self
            .threads
            .get(&root)
            .and_then(|e| e.asked_from.as_ref())
            .is_some_and(|a| a.state == crate::bridge::state::AskState::Approved && !a.origin_closed);
        if following {
            self.send_agent_reply(key, &root, "failed", text, String::new(), false, false);
        }
    }

    /// A person deleted one request from another channel's agent (not the thread's root): that request
    /// is cancelled, and the agent that asked hears so. The thread itself goes on.
    pub(super) fn cancel_ask(&mut self, key: &ThreadKey, deleted: &str) {
        let Some(root) = key.split().1 else { return };
        let waiting = self.ledger.from_agent_ids(key).iter().any(|id| id == deleted);
        let owed = self.threads.get(&root).map(|e| e.ask_owed.clone()).unwrap_or_default();
        if !waiting && !owed.iter().any(|id| id == deleted) {
            return;
        }
        self.send_agent_reply(key, &root, "cancelled", String::new(), String::new(), false, false);
        // Told now: the interruption that follows must not report it a second time as "stopped".
        // It stays unanswered until then, so that interruption still finds something to stop
        self.ledger.forget_from_agent(key, deleted);
        if owed.iter().any(|id| id == deleted) {
            self.set_owed(&root, owed.into_iter().filter(|id| id != deleted).collect());
        }
    }

    /// A person is needed in this thread (`ts` is the message to point at). If another channel's
    /// agent asked for this thread, the gateway tells the threads up the chain.
    ///
    /// `closed_too`: tell them even if their exchange was closed — for a screen only a person can
    /// answer, which otherwise holds the agent with nobody looking (see `notify_targets_closed_too`).
    ///
    /// The notice carries `what` the agent is stopped at and what the person has to do — a bare
    /// link told the Owner nothing. **Once per stop**: the same stop seen again (a permission button
    /// expiring into the agent's own screen for the same command) is not sent twice, unless the
    /// notice is `always` news (the agent was closed).
    pub(super) fn needs_human(&self, channel: &str, root: &str, ts: &str, closed_too: bool, n: HumanNotice) {
        if self.threads.get(root).is_none_or(|e| e.asked_from.is_none()) {
            return;
        }
        let Some(up) = &self.ask_gateway else { return };
        let key = ThreadKey::new(channel, root);
        let first = self.activity.lock().map(|mut b| b.tell_person_once(&key)).unwrap_or(true);
        if !first && !n.always {
            LogCtx { session_id: None, thread_key: Some(key) }
                .info("bridge", "a person is needed again for the same stop; the asking thread was already told");
            return;
        }
        let _ = up.send(crate::bridge::gateway::link::LinkFrame::NeedsHuman {
            channel: channel.to_string(),
            thread_ts: root.to_string(),
            ts: ts.to_string(),
            closed_too,
            what: n.what,
            todo: n.todo,
        });
    }

    #[allow(clippy::too_many_arguments)]
    fn send_agent_reply(&self, key: &ThreadKey, root: &str, outcome: &str, text: String, ts: String, needs_human: bool, posted_in_asker: bool) {
        self.send_agent_reply_as(key, root, outcome, text, ts, needs_human, posted_in_asker, "", Vec::new(), Vec::new());
    }

    /// [`Self::send_agent_reply`] for a reply the agent gave a `kind` (`progress` / `question` / `done`),
    /// naming the messages it answers (`covers`).
    #[allow(clippy::too_many_arguments)]
    fn send_agent_reply_as(
        &self,
        key: &ThreadKey,
        root: &str,
        outcome: &str,
        text: String,
        ts: String,
        needs_human: bool,
        posted_in_asker: bool,
        kind: &str,
        covers: Vec<String>,
        files: Vec<crate::chat::InboundFile>,
    ) {
        let Some(up) = &self.ask_gateway else { return };
        let (channel, _) = key.split();
        let frame = crate::bridge::gateway::link::LinkFrame::AgentReply {
            channel,
            thread_ts: root.to_string(),
            ts,
            text,
            needs_human,
            outcome: outcome.to_string(),
            posted_in_asker,
            kind: kind.to_string(),
            covers,
            files,
        };
        if up.send(frame).is_err() {
            LogCtx::default().error("bridge", &format!("could not send the answer for {key} to the gateway"));
        }
    }

    /// The person was told why this turn produced no reply — that is the thread's answer.
    /// Settle it: otherwise the unanswered messages keep the silence watchdog armed and
    /// "is thinking…" stays up on a turn that is already over.
    pub(super) fn settle_told(&mut self, key: &ThreadKey) {
        // Callers that know the reason tell the asking agent first; anything still owed here
        // ends without one
        self.tell_asker(key, "failed", "the request could not be handled".into());
        self.stall.remove(key);
        self.presence_remove(key, &Reason::Turn);
        self.ledger.dispose_all(key);
    }

    /// Did this turn die from "hit the usage limit" (`turnHitUsageLimit`)? Asked **before** re-sending —
    /// re-sending is the one thing that never works (the wall doesn't move until the reset).
    ///
    /// The measurement that led to this (2026-07-17): StopFailure arrived one second after hitting the limit.
    /// `error_type` was **empty**, so it was read as `retry` and quietly re-sent to an agent stuck
    /// on a modal. Claude Code had **already written** the answer (with the reset time) into that
    /// agent's history. Nobody read it, and the silence lasted 90 minutes.
    ///
    /// true = raised the gate and told the thread (the caller must not re-send). The gate matters as
    /// much as the wording: while it's up, the **next** message gets the reset time at the door.
    fn turn_hit_usage_limit(&mut self, session_id: &str, key: &ThreadKey, ctx: &LogCtx) -> LimitHit {
        let remembered = self
            .workers
            .warm(session_id)
            .and_then(|h| h.transcript_path.clone());
        let hit =
            match self
                .deps.agent
                .session_limit_error(remembered.as_deref(), session_id, self.deps.clock.now_ms())
            {
                Some(Ok(hit)) => hit,
                // An unreadable or missing history is no proof of "not the limit", but there's nowhere
                // else to ask. Fall back to handling it as an ordinary turn failure
                Some(Err(e)) => {
                    ctx.info(
                        "bridge",
                        &format!("could not read the transcript tail of session={session_id}: {e}"),
                    );
                    return LimitHit::No;
                }
                None => return LimitHit::No,
            };
        let Some(hit) = hit else { return LimitHit::No };
        // The account the conversation **ran** on, not the thread's record: switching the channel
        // rewrites the record while the conversation is still on the old account (seen: the old
        // account's limit recorded, and told to the Owner, as the new one's)
        let (root, channel) = (key.split().1.unwrap_or_default(), key.split().0);
        let account = self.running_account(&root);
        let recorded = self.threads.get(&root).and_then(|e| e.account.clone()).unwrap_or_else(|| crate::accounts::DEFAULT.to_string());
        self.set_limit(&account, hit.reset_ms, Some(&channel));
        ctx.info(
            "bridge",
            &format!(
                "turn failure for {key} is the USAGE LIMIT, by Claude Code's own record \
                 (\"{}\") — not re-sending (the wall does not move); hard-limit gate set \
                 until {}",
                hit.detail, hit.reset_ms
            ),
        );
        // The channel switched away from that account: what this turn could not answer goes to the
        // new account (once this conversation is stopped, next tick) instead of being given up
        let now = self.deps.clock.now_ms();
        if account != recorded && self.accounts.switching.contains(key) && self.limit_of(&recorded) <= now {
            self.requeue_switched(key);
            if self.ledger.pending(key).is_empty() {
                ctx.info("bridge", &format!("usage limit: {key} switched to {recorded} — its requests go there, not given up"));
                return LimitHit::Requeued;
            }
        }
        // Once per thread and reset time: Claude Code retries a turn at the limit about once a
        // minute and every retry fails here again (seen: 45 notices in one thread in 45 minutes)
        let now = self.deps.clock.now_ms();
        self.limit_told.retain(|_, reset| *reset > now);
        if self.limit_told.get(key).is_some_and(|told| same_reset(*told, hit.reset_ms)) {
            ctx.info("bridge", &format!("usage-limit notice for {key} already given for this reset — not posting it again"));
            return LimitHit::Told;
        }
        self.limit_told.insert(key.clone(), hit.reset_ms);
        let (channel, thread_ts) = key.split();
        if let Some(ts) = thread_ts {
            let text = limited_notice(hit.reset_ms);
            self.post(&channel, &ts, text, key);
        }
        LimitHit::Told
    }

    /// A turn failed and the message it couldn't answer is still unanswered — before telling the person
    /// "gave up", **deliver it to the same agent once more** (`retryTurnFailure`).
    ///
    /// Why here and not a timer: the failure is **already known** (Claude Code reports the moment the
    /// turn dies). Until now the only path that re-delivered unanswered messages was the agent's **death**,
    /// so a turn that failed under a live agent stayed in the ledger with nobody answering it.
    ///
    /// Re-send only when the agent can **really hear** (Ready). Otherwise the receipt timer and the
    /// recovery path already own that message, and pushing it in would just be ignored a second time.
    /// Returns true = delivered (the caller posts nothing).
    fn retry_turn_failure(&mut self, key: &ThreadKey, reason: &str, ctx: &LogCtx) -> bool {
        let why = if reason.is_empty() {
            "no type sent"
        } else {
            reason
        };
        let undisposed = self.ledger.undisposed(key);
        if undisposed.is_empty() {
            ctx.info(
                "bridge",
                &format!(
                    "turn failure ({why}) for {key} — nothing undisposed to re-send; \
                     telling the user"
                ),
            );
            return false;
        }
        let (_, root) = key.split();
        let root_ts = root.unwrap_or_default();
        let entry = self.threads.get(&root_ts).cloned();
        let sid = entry.as_ref().and_then(|e| e.agent_id.clone());
        let window = sid
            .as_deref()
            .map(|s| SessionId::from(s.to_string()).window_name())
            .unwrap_or_default();
        let state = self.workers.state_of(entry.as_ref(), &window, self.deps.agent.as_ref());
        if state != crate::agent::WorkerState::Ready {
            ctx.info(
                "bridge",
                &format!(
                    "turn failure ({why}) for {key} — worker is {state:?}, not READY: leaving \
                     the message to the receipt/recovery paths and telling the user"
                ),
            );
            return false;
        }
        let ids: Vec<String> = undisposed.iter().map(|(id, _)| id.clone()).collect();
        if !self.ledger.spend_retry(key, &ids, TURN_FAILURE_RETRY_CAP) {
            ctx.info(
                "bridge",
                &format!(
                    "turn failure ({why}) for {key} message_id=[{}] — the re-send budget \
                     ({TURN_FAILURE_RETRY_CAP}) is spent; telling the user",
                    ids.join(",")
                ),
            );
            self.settle_told(key);
            return false;
        }
        // Prefer window_id for the target (window names can be renamed) — same lookup as Dispatch::Deliver
        let target = sid
            .as_deref()
            .and_then(|s| self.workers.warm(s))
            .and_then(|h| h.window_id.clone())
            .unwrap_or(window);
        // **The one delivery still made on the loop.** Whether the re-send reached the agent decides
        // whether the user is told and the thread is settled (`false` below), and that answer is needed
        // here, not a second later. It runs only after a failed turn, at most a couple of messages.
        // Moving it off the loop means carrying "tell the user" into the report — worth doing, not worth
        // guessing at: the settle rules here were got wrong twice before (0.23.21, 0.23.23)
        for (id, envelope) in &undisposed {
            if let Err(e) = self.deps.agent.deliver(&Window::of(&target), envelope) {
                ctx.error(
                    "bridge",
                    &format!("turn-failure re-send failed for {id}: {e} — telling the user"),
                );
                return false;
            }
            // Same message_id → the ledger has one entry per message, so idempotent. received resets and the
            // receipt check re-arms = this is a **new delivery**, so that's right
            self.ledger.track(key, id);
        }
        ctx.info(
            "bridge",
            &format!(
                "turn failure ({why}) for {key} — the worker is READY, so re-sending ids=[{}] \
                 (attempt 1/{TURN_FAILURE_RETRY_CAP}) instead of telling the user the bot gave up",
                ids.join(",")
            ),
        );
        self.touch_thread(key, true);
        true
    }

    /// The machine slept mid-response and every message here was already answered: ask the same
    /// agent, once, to carry on with the work it was doing. `false` when it can't hear right now
    /// (the person is told to send their last message again).
    fn carry_on_after_sleep(&mut self, key: &ThreadKey, ctx: &LogCtx) -> bool {
        let (_, root) = key.split();
        let entry = self.threads.get(&root.unwrap_or_default()).cloned();
        let sid = entry.as_ref().and_then(|e| e.agent_id.clone());
        let window = sid
            .as_deref()
            .map(|s| SessionId::from(s.to_string()).window_name())
            .unwrap_or_default();
        let state = self.workers.state_of(entry.as_ref(), &window, self.deps.agent.as_ref());
        if state != crate::agent::WorkerState::Ready {
            ctx.info("bridge", &format!("the machine slept mid-response in {key} — worker is {state:?}, not READY: not asking it to carry on"));
            return false;
        }
        let target = sid
            .as_deref()
            .and_then(|s| self.workers.warm(s))
            .and_then(|h| h.window_id.clone())
            .unwrap_or(window);
        if let Err(e) = self.deps.agent.deliver(&Window::of(&target), CARRY_ON_AFTER_SLEEP) {
            ctx.error("bridge", &format!("the machine slept mid-response in {key} — asking the agent to carry on failed: {e}"));
            return false;
        }
        ctx.info("bridge", &format!("the machine slept mid-response in {key} — asked the agent to carry on"));
        self.touch_thread(key, true);
        true
    }

    /// Posts one ⚠️ for the `error` frame. Goes through the same **vanished-thread-root gate** as the perm prompt
    /// (posting with `thread_ts` to a vanished root makes Slack drop it at the channel top level).
    /// The caller doesn't wait — a probe can take seconds, and the main loop must not hang.
    pub(super) fn post_error_frame(&self, channel: String, thread_ts: String, text: String) {
        let api = self.deps.slack.clone();
        tokio::spawn(async move {
            let key = ThreadKey::new(&channel, &thread_ts);
            let ctx = LogCtx {
                session_id: None,
                thread_key: Some(key.clone()),
            };
            if !channel.starts_with('D') && api.thread_root_gone(&channel, &thread_ts).await {
                ctx.info(
                    "bridge",
                    &format!(
                        "error frame suppressed: thread-root {thread_ts} gone in chan {channel} \
                         (no channel spam)"
                    ),
                );
                return;
            }
            api.post_now(&channel, &thread_ts, format!("⚠️ {text}"), &key)
                .await;
        });
    }

    /// The usage-limit watch. **Without it the limit gate never fires on its own**
    /// (the only way to notice would be the turn-failure wording).
    ///
    /// Interval is 60 minutes normally, 15 minutes when the limit is expected. It only runs `/usage` once on Home,
    /// needing no thread or session (same path as `user_usage`).
    ///
    /// It does two things:
    /// - **raise the gate if any window has hit its limit**. All windows are checked, and the latest
    ///   reset time wins (the weekly wall applies even when the session is low)
    /// - on newly crossing 80% / 90%, warn each live thread once
    /// Starts the `/usage` probe **off the loop** and returns at once. It runs a `claude`, which
    /// takes seconds, and the loop holds nothing while it does. The answer comes back as
    /// [`ProbeDone::Usage`] and is read in [`Self::on_usage_probe`].
    pub(super) fn usage_kick(&mut self) {
        let now = self.deps.clock.now_ms();
        let due = self.usage_polled_at_ms
            + if self.usage_at_risk {
                crate::bridge::command::UsageWatch::POLL_AT_RISK_MS
            } else {
                crate::bridge::command::UsageWatch::POLL_MS
            };
        // Wait a bit right after start-up (don't hit start-up with a probe)
        if self.usage_polled_at_ms == 0 {
            self.usage_polled_at_ms = first_usage_poll_mark(self.started_at_ms);
            return;
        }
        if now < due || self.access.owner.is_empty() {
            return;
        }
        self.usage_polled_at_ms = now;
        let (agent, tx) = (self.deps.agent.clone(), self.probe_tx.clone());
        // `default`'s folder once `login` signed it in, else agentgw's own
        let dir = self.account_dir(crate::accounts::DEFAULT).ok().flatten();
        tokio::spawn(async move {
            let argv = agent.usage_argv();
            let out = agent.probe_as(argv, Host::home(), dir).await;
            let _ = tx.send(ProbeDone::Usage(out)).await;
        });
    }

    /// Asks Slack for the Owner's zone **off the loop**: at the first tick after start-up, then every
    /// [`OWNER_ZONE_POLL_MS`] so the shown zone follows the Owner when they travel; a minute later
    /// when Slack did not answer (a machine has no bot token until the gateway hands it over).
    pub(super) fn owner_zone_kick(&mut self) {
        use std::sync::atomic::Ordering;
        let now = self.deps.clock.now_ms();
        if self.access.owner.is_empty() || now < self.owner_zone_due_ms.load(Ordering::Relaxed) {
            return;
        }
        self.owner_zone_due_ms.store(now + OWNER_ZONE_POLL_MS, Ordering::Relaxed);
        let (slack, owner, dir) = (self.deps.slack.clone(), self.access.owner.clone(), self.deps.dir.clone());
        let due = self.owner_zone_due_ms.clone();
        tokio::spawn(async move {
            if !refresh_owner_zone(slack.as_ref(), &owner, &dir).await {
                due.store(now + OWNER_ZONE_RETRY_MS, Ordering::Relaxed);
            }
        });
    }

    #[cfg(test)]
    pub(super) async fn usage_tick(&mut self) {
        let now = self.deps.clock.now_ms();
        let due = self.usage_polled_at_ms
            + if self.usage_at_risk {
                crate::bridge::command::UsageWatch::POLL_AT_RISK_MS
            } else {
                crate::bridge::command::UsageWatch::POLL_MS
            };
        // Wait a bit right after start-up (don't hit start-up with a probe)
        if self.usage_polled_at_ms == 0 {
            self.usage_polled_at_ms = first_usage_poll_mark(self.started_at_ms);
            return;
        }
        if now < due || self.access.owner.is_empty() {
            return;
        }
        self.usage_polled_at_ms = now;
        let ctx = LogCtx::default();
        let raw = match self.deps.agent
            .probe(self.deps.agent.usage_argv(), Host::home())
            .await
        {
            Ok(raw) => raw,
            Err(ProbeErr::Failed(m) | ProbeErr::Errored(m)) => {
                ctx.error(
                    "bridge",
                    &format!("usage-monitor: /usage probe failed: {m}"),
                );
                return;
            }
        };
        self.on_usage_probe(Ok(raw)).await;
    }

    /// What the `/usage` probe came back with. **Reading only** — the probe already ran elsewhere.
    pub(super) async fn on_usage_probe(&mut self, out: Result<String, ProbeErr>) {
        self.on_usage_probe_of(crate::accounts::DEFAULT, out).await
    }

    /// [`Self::on_usage_probe`] for account `name`: its gate, its warnings (to the conversations
    /// on it), and its usage for `account`.
    pub(super) async fn on_usage_probe_of(&mut self, name: &str, out: Result<String, ProbeErr>) {
        let is_default = name == crate::accounts::DEFAULT;
        let ctx = LogCtx::default();
        let now = self.deps.clock.now_ms();
        let raw = match out {
            Ok(raw) => raw,
            Err(ProbeErr::Failed(m) | ProbeErr::Errored(m)) => {
                ctx.error("bridge", &format!("usage-monitor: /usage probe of {name} failed: {m}"));
                return;
            }
        };
        let Some(rows) = self.deps.agent.usage_rows(&raw) else {
            ctx.info(
                "bridge",
                "usage-monitor: /usage had no readable row — holding state",
            );
            return;
        };
        // Projection (how soon the limit will be hit) of each row with a known window. It also sets
        // the interval: a week heading for its limit is checked as often as a session is
        let w = crate::clock::WallClock::now_here();
        let projections: Vec<Option<UsageProjection>> = rows
            .iter()
            .map(|r| {
                let pct = r.pct.parse::<f64>().ok()?;
                let window = crate::agent::UsageRow::window_minutes(&r.label, 300)?;
                let reset = crate::clock::WallClock::parse_reset_here(&r.reset, &w)?;
                Some(UsageProjection::of(pct, &reset, &w, window))
            })
            .collect();
        let at_risk = projections.iter().flatten().any(|p| p.enough_data && p.at_risk);
        if is_default {
            self.usage_at_risk = at_risk;
        }
        self.accounts.usage.insert(name.to_string(), (super::accounts::usage_line(&rows, now), now));
        ctx.info(
            "bridge",
            &format!(
                "usage-monitor: {name}: {}, atRisk={}",
                rows.iter()
                    .map(|r| format!(
                        "{} {}% used, reset={}",
                        r.label,
                        r.pct,
                        if r.reset.is_empty() { "?" } else { &r.reset }
                    ))
                    .collect::<Vec<_>>()
                    .join("; "),
                at_risk
            ),
        );

        // The limit gate — if any window has hit it, block until the latest reset
        if let Some(reset) =
            crate::bridge::command::UsageWatch::binding_limit_reset(&rows, now, 100.0)
            && reset != self.limit_of(name)
        {
            ctx.info(
                "bridge",
                &format!(
                    "usage-monitor: {name} at its hard limit — gating it until epoch={reset}"
                ),
            );
            self.set_limit(name, reset, None);
        }
        // And lift it when no window is at its limit any more — whatever reset time was recorded.
        // Waiting for the clock alone kept a reset read wrong (a year ahead) blocking for good
        let at_limit = rows
            .iter()
            .any(|r| r.pct.parse::<f64>().unwrap_or(0.0) >= 100.0);
        if !at_limit && self.limit_of(name) > now {
            ctx.info(
                "bridge",
                &format!(
                    "usage-monitor: {name}: no window at its limit — lifting the gate (was until epoch={})",
                    self.limit_of(name)
                ),
            );
            self.set_limit(name, 0, None);
        }

        // Warnings, **row by row**: only the session row used to be read, so the week ran into its
        // limit (with the session at 63%) without a single warning (2026-12-04)
        let mut crossed: Vec<UsageWarning> = Vec::new();
        let mut steps: Vec<String> = Vec::new();
        for (r, projection) in rows.iter().zip(projections) {
            if crate::agent::UsageRow::window_minutes(&r.label, 300).is_none() {
                continue;
            }
            let pct = r.pct.parse::<f64>().unwrap_or(0.0) as u32;
            let warned_key = if is_default { r.label.clone() } else { format!("{name}|{}", r.label) };
            let warned = self.usage_warned.entry(warned_key).or_insert(0);
            // Usage went down = this row's window rolled over. Re-arm its warnings (only its own)
            if pct < *warned {
                ctx.info(
                    "bridge",
                    &format!(
                        "usage-monitor: {} dropped {}%→{pct}% (window reset) — re-arming its warnings",
                        r.label, *warned
                    ),
                );
                *warned = 0;
            }
            let new = crate::bridge::command::UsageWatch::newly_crossed(pct, *warned);
            let Some(highest) = new.iter().max().copied() else {
                continue;
            };
            *warned = highest;
            steps.push(format!(
                "{} {}%",
                r.label,
                new.iter().map(u32::to_string).collect::<Vec<_>>().join("/")
            ));
            crossed.push(UsageWarning {
                label: r.label.clone(),
                pct,
                reset: r.reset.clone(),
                projected_hit: projection
                    .filter(|p| p.enough_data && p.at_risk)
                    .and_then(|p| p.projected_hit),
            });
        }
        if crossed.is_empty() {
            return;
        }
        // Once each, only to threads holding a live agent — one post for every row crossed this time
        let targets: Vec<ThreadKey> = self
            .live_thread_keys()
            .into_iter()
            .filter(|k| {
                let root = k.split().1.unwrap_or_default();
                self.threads.get(&root).and_then(|e| e.account.as_deref()).unwrap_or(crate::accounts::DEFAULT) == name
            })
            .collect();
        // Which account, once there is more than one here (T15)
        let named = !is_default || crate::accounts::names(self.deps.dir.path(), &self.access.owner).iter().any(|n| n != crate::accounts::DEFAULT);
        ctx.info(
            "bridge",
            &format!(
                "usage-monitor: crossed {} — warning {} live thread(s)",
                steps.join(", "),
                targets.len()
            ),
        );
        for key in targets {
            let (channel, thread) = key.split();
            if let Some(t) = thread {
                let lang = crate::bridge::thread_lang::of(&channel, &t, None).await;
                let mut text = crate::i18n::with(lang, || usage_warning_notice(&crossed, now));
                if named {
                    text = format!("`{name}`: {text}");
                }
                self.post(&channel, &t, text, &key);
            }
        }
    }

    /// Keys of threads holding a live agent. Where limit warnings go (`liveThreads`).
    fn live_thread_keys(&self) -> Vec<ThreadKey> {
        self.threads
            .entries
            .iter()
            .filter_map(|(root_ts, e)| {
                let sid = e.agent_id.clone()?;
                let channel = e.channel_id.clone()?;
                let name = SessionId::from(sid).window_name();
                self.deps.agent
                    .pid_of(None, &name)
                    .map(|_| ThreadKey::new(&channel, root_ts))
            })
            .collect()
    }

    /// One pass of the silence watch (from the 500ms tick; one setTimeout per thread before).
    /// The decision is [`bridge::stall_action`] — raise / fold / nothing.
    ///
    /// Folded are keys whose unanswered list is empty. `on_disposition` dropping them at once is the main path, but the ledger
    /// also empties on `terminate` (exit / logout / resume) — **every path that emptied the ledger** is caught here in one place,
    /// so the shimmer doesn't linger without each caller adding its own cleanup.
    ///
    /// ponytail: once raised it isn't re-sent (idempotent like `showStall`). If Slack expires it,
    /// the shimmer just quietly goes away, which is less harmful than one that lingers. To refresh it, fire `set`
    /// every tick like compact does
    pub(super) fn stall_tick(&mut self) {
        self.save_ledger();
        self.save_books();
        let now = self.deps.clock.now_ms();
        let acts: Vec<(ThreadKey, bridge::StallAction)> = self
            .stall
            .iter()
            .map(|(key, s)| {
                // Waiting for permission isn't silence — don't fire. But let the settle (Settle) through
                let act = bridge::StallAction::of(
                    !self.ledger.pending(key).is_empty(),
                    s.last_activity_ms,
                    now,
                    s.shown || s.awaiting_perm,
                    slack::SILENCE_MS,
                );
                (key.clone(), act)
            })
            .filter(|(_, act)| *act != bridge::StallAction::Nothing)
            .collect();
        for (key, act) in acts {
            match act {
                bridge::StallAction::Settle => {
                    self.stall.remove(&key);
                    self.presence_remove(&key, &Reason::Turn);
                }
                bridge::StallAction::Fire => {
                    let Some(e) = self.stall.get_mut(&key) else {
                        continue;
                    };
                    e.shown = true;
                    LogCtx {
                        session_id: None,
                        thread_key: Some(key.clone()),
                    }
                    .info(
                        "bridge",
                        "slack-events: stall watchdog fired",
                    );
                }
                bridge::StallAction::Nothing => {}
            }
        }
        self.owner_thread_waits(now);
    }

    /// **A thread the Owner started has no Claude above it to hear that it stopped**: the stall
    /// notices of the gateway go to the thread that asked. So once a minute each such thread is read
    /// the way `thread_activity` reads it, and one that has sat [`OWNER_WAIT_MS`] mid-turn (a tool
    /// running, thinking) or waiting on a person gets one line in the thread, to the Owner.
    ///
    /// Mid-turn counts as well as a known wait, because a wait this does not recognise reads as a
    /// tool running: a sign-in screen held an agent ten hours that way, and nobody was told
    /// (2026-12-20). **Once per stop**: told again only after the thread has moved.
    fn owner_thread_waits(&mut self, now: u64) {
        if now < self.owner_wait_at_ms {
            return;
        }
        self.owner_wait_at_ms = now + OWNER_WAIT_EVERY_MS;
        let threads: Vec<ThreadKey> = self
            .threads
            .entries
            .iter()
            .filter(|(_, e)| e.agent_id.is_some() && e.asked_from.is_none())
            .filter_map(|(ts, e)| e.channel_id.as_ref().map(|c| ThreadKey::new(c, ts)))
            .collect();
        let Ok(book) = self.activity.lock() else { return };
        let mut due = Vec::new();
        for key in threads {
            let snap = book.snapshot(&key, true, now);
            let Some(quiet_s) = snap["last_activity_seconds_ago"].as_u64() else { continue };
            let since = now.saturating_sub(quiet_s * 1000);
            // Moved since it was told: a new stop is news again
            if self.owner_wait_told.get(&key).is_some_and(|t| since > *t + 5_000) {
                self.owner_wait_told.remove(&key);
            }
            let state = snap["state"].as_str().unwrap_or_default().to_string();
            let waiting = matches!(state.as_str(), "waiting_for_permission" | "waiting_for_person");
            let stopped = waiting || matches!(state.as_str(), "running_tool" | "thinking");
            if !stopped || quiet_s * 1000 < OWNER_WAIT_MS || self.owner_wait_told.contains_key(&key) {
                continue;
            }
            let tool = snap["running"][0]["tool"].as_str().unwrap_or_default().to_string();
            due.push((key, since, waiting, tool, quiet_s / 60));
        }
        drop(book);
        for (key, since, waiting, tool, minutes) in due {
            self.owner_wait_told.insert(key.clone(), since);
            let (channel, Some(thread_ts)) = key.split() else { continue };
            LogCtx { session_id: None, thread_key: Some(key.clone()) }
                .info("bridge", &format!("owner wait: no activity for {minutes} min (waiting={waiting} tool={tool:?}); telling the Owner"));
            let lang = crate::bridge::thread_lang::current(&channel, &thread_ts);
            let _speak = crate::i18n::pin(lang);
            let text = owner_wait_text(&self.access.owner, minutes, crate::clock::clock_time(since), waiting, &tool);
            self.post_error_frame(channel, thread_ts, text);
        }
    }

    /// Looks at the screen of every thread that has gone quiet, and offers whatever modal is
    /// holding it to the thread as buttons.
    ///
    /// **A modal fires no hook**, so the screen is the only way to learn about the ones that are
    /// not a tool call — the workspace-trust question, auto mode, the model selector, an
    /// operating system asking for a permission. Before this, one was noticed only when someone
    /// happened to send a message and the delivery was refused; a thread nobody spoke to simply
    /// stopped (18 minutes on a real machine, and again on 2026-09-25).
    ///
    /// It costs one `capture-pane` per quiet thread per round. Threads already waiting on a
    /// prompt are skipped, so a modal is offered once, not every round.
    /// Reads every watched screen and acts on what it finds, in one go. **The loop never calls this**
    /// — it kicks the reading off itself ([`Self::dialog_kick`]) and acts on the answer when it comes
    /// back. Tests drive the whole round through here.
    #[cfg(test)]
    pub(super) async fn dialog_tick(&mut self) {
        let Some(reads) = self.read_dialog_screens() else {
            return;
        };
        let scan = reads.await;
        self.decide_dialogs(scan).await;
    }

    /// Starts the reading **off the loop** and returns at once. The result comes back as a
    /// [`DialogScan`] on the channel, and the loop acts on it in [`Self::decide_dialogs`].
    ///
    /// Reading is the slow half: each screen is a process spawn, measured at 0.17-0.43s on a busy
    /// machine, and while the loop holds it every delivery and hook waits.
    pub(super) fn dialog_kick(&mut self) {
        let tx = self.dialog_tx.clone();
        let Some(reads) = self.read_dialog_screens() else {
            return;
        };
        tokio::spawn(async move {
            let _ = tx.send(reads.await).await;
        });
    }

    /// The watched screens, read side by side. `None` = not due, or nobody to look at.
    /// **The decision of whether to look is made here, on the loop**; only the reading is handed out.
    pub(super) fn read_dialog_screens(
        &mut self,
    ) -> Option<impl std::future::Future<Output = DialogScan> + 'static> {
        let now = self.deps.clock.now_ms();
        if now < self.dialog_watch_at_ms {
            return None;
        }
        self.dialog_watch_at_ms = now + DIALOG_WATCH_EVERY_MS;
        // **Every thread with an agent, not only the ones being watched for silence.** That
        // watch is dropped the moment a thread settles, so keying off it looked at exactly the
        // threads with something in flight and never at an idle worker -- which is the one this
        // is for: nobody is waiting on it, so nobody would notice it stop.
        // **Only the agents that actually have a window.** One tmux call for the list, then one
        // screen read each — the old shape read a screen per *recorded* thread, which on a real
        // machine was 60 tmux spawns at 0.27s for 4 live agents: 16s with the main loop held, so
        // every delivery queued behind it (measured 2026-10-08).
        let live = self.live_windows();
        let candidates: Vec<(ThreadKey, String)> = self
            .threads
            .entries
            .iter()
            .filter_map(|(thread_ts, e)| {
                let session = e.agent_id.clone()?;
                let channel = e.channel_id.clone()?;
                live.contains_key(&session)
                    .then(|| (ThreadKey::new(&channel, thread_ts), session))
            })
            .collect();
        if candidates.is_empty() {
            return None;
        }
        // **Side by side, not one after another** — the cost is then the slowest single read
        let reads: Vec<_> = candidates
            .iter()
            .map(|(_, session)| {
                let agent = self.deps.agent.clone();
                let window = self.workers.window_for(session);
                let session = session.clone();
                tokio::task::spawn_blocking(move || (session, agent.dialog(&Window::of(&window))))
            })
            .collect();
        Some(async move {
            DialogScan {
                now,
                candidates,
                screens: futures_util::future::join_all(reads)
                    .await
                    .into_iter()
                    .flatten()
                    .collect(),
            }
        })
    }

    /// Acts on what the screens held: retire a prompt the screen has moved past, offer a new modal.
    pub(super) async fn decide_dialogs(&mut self, scan: DialogScan) {
        let DialogScan { now, candidates, screens } = scan;
        for (key, session) in candidates {
            let (channel, Some(thread_ts)) = key.split() else {
                continue;
            };
            // Mid-turn is not quiet: an agent at work sends hooks, and each re-arms this clock
            if self
                .stall
                .get(&key)
                .is_some_and(|s| now.saturating_sub(s.last_activity_ms) < DIALOG_WATCH_QUIET_MS)
            {
                continue;
            }
            if self.perm_pending.values().any(|p| p.thread_ts == thread_ts)
                || self.confirm_pending.values().any(|p| p.thread_ts == thread_ts)
            {
                continue;
            }
            let ctx = LogCtx {
                session_id: Some(session.clone()),
                thread_key: Some(key.clone()),
            };
            // **A window still starting belongs to the start-up watch** while it runs: it answers
            // the workspace-trust screen itself, a second or two in. Offering that screen here as
            // well raced it, and told the asking thread a person was needed for a screen that
            // was gone a second later (a real machine, 2026-11-10). If the watch ends with the
            // window still starting, the screen is stuck, and the next round offers it as usual
            if self.workers.is_starting(&session)
                && self.spawn_watching.lock().unwrap().contains(&session)
            {
                continue;
            }
            let window = self.workers.window_for(&session);
            let on_screen = screens.get(&session).cloned().flatten();
            // **The account screens of a resumed conversation are answered here when the setting
            // lets them be** (`account-change`): never asking, or asking once for a channel and account and
            // the Owner has said yes in this one. A prompt already up in the thread is taken down,
            // so a channel's other threads go on the moment the Owner allows one (2026-12-08)
            if let Some(d) = on_screen.as_ref()
                && let Some((screen, row)) = d.account_copy_row()
            {
                let (mode, ok) = self.copy_policy();
                // The Owner chose "copy and continue" on the gateway's notice a moment ago: the
                // confirmation after it is part of the same choice
                let owner_chose = screen == crate::agent::AccountScreen::CopyConfirm
                    && self.accounts.owner_copy.get(&thread_ts).is_some_and(|until| now <= *until);
                if owner_chose {
                    self.accounts.owner_copy.remove(&thread_ts);
                    let d = d.clone();
                    let copy = self.copy_without_asking(&window, &d, screen, row, mode, true, &key, &ctx);
                    crate::bridge::thread_lang::scoped(&channel, &thread_ts, copy).await;
                    continue;
                }
                if mode.copies_without_asking(&channel, d.copy_target().as_deref(), &ok) {
                    let pressed = self.accounts.copy_pressed.entry(window.clone()).or_default();
                    if *pressed < COPY_PRESS_CAP {
                        *pressed += 1;
                        let d = d.clone();
                        let copy = self.copy_without_asking(&window, &d, screen, row, mode, false, &key, &ctx);
                        crate::bridge::thread_lang::scoped(&channel, &thread_ts, copy).await;
                    }
                    continue;
                }
            }
            // A prompt already up for this window holds the place **only while it still matches
            // the screen**. Skipping on its mere existence meant one nobody ever clicked blocked
            // the window for good: the dialog it named was long gone, and the next one -- and
            // every one after -- was never offered (seen on a real machine 2026-09-25).
            let waiting = self
                .dialog_pending
                .iter()
                .find(|(_, p)| p.thread_ts == thread_ts)
                .map(|(req_id, p)| (req_id.clone(), p.dialog.clone()));
            if let Some((req_id, asked)) = waiting {
                let same = on_screen.as_ref().is_some_and(|d| still_asking(&asked, d));
                if same {
                    if self.dialog_abandoned(&req_id, now) {
                        crate::bridge::thread_lang::scoped(&channel, &thread_ts, self.give_up_dialog(&req_id, &key, &session, &ctx)).await;
                    }
                    continue; // the same question, still waiting for a person
                }
                crate::bridge::thread_lang::scoped(&channel, &thread_ts, self.retire_dialog_prompt(&req_id, &ctx)).await;
            }
            let Some(d) = on_screen else {
                continue;
            };
            // Pressed a moment ago: this read may be from before the press, or the screen has not
            // redrawn yet. The next round sees what is really there
            if self.dialog_pressed.get(&thread_ts).is_some_and(|at| at.saturating_add(DIALOG_PRESS_SETTLE_MS) > now) {
                continue;
            }
            let put = self.put_dialog(&window, d, Vec::new(), &channel, &thread_ts, &ctx);
            if crate::bridge::thread_lang::scoped(&channel, &thread_ts, put).await {
                // Waiting for a person on purpose now; the prompt is the thread's answer
                self.suspend_stall_for_perm(&key);
            }
        }
    }

    /// The question form's Submit: read what was chosen and written, type it into the dialog,
    /// and rewrite the post with the questions and their answers.
    ///
    /// **A question left unanswered keeps the form up.** Typing only some of the answers would
    /// leave the dialog half filled on the agent's screen, so nothing is pressed; the thread is
    /// told which one is missing and the same Submit works once it is filled.
    async fn on_questions_submit(&mut self, click: &slack::PermClick, p: DialogPending, ctx: &LogCtx) {
        let answers = match answers_from_state(&p.questions, &click.state) {
            Ok(a) => a,
            Err(i) => {
                let n = i + 1;
                let text = crate::t!(
                    "\u{26a0}\u{fe0f} Question {n} has no answer yet \u{2014} pick or write one and press Submit again.",
                    "\u{26a0}\u{fe0f} {n}問目がまだ未回答です。選ぶか書いてから、もう一度「送信」を押してください。"
                );
                if let Err(e) = self.deps.slack.post_markdown(&p.channel, &text, Some(&p.thread_ts)).await {
                    ctx.debug("bridge", &format!("unanswered notice failed: {e}"));
                }
                self.dialog_pending.insert(click.req_id.clone(), p);
                return;
            }
        };
        let typed = self
            .deps
            .agent
            .answer_questions(&Window::of(&p.window), &p.questions, &answers, ctx)
            .await;
        let done = match &typed {
            Ok(()) => {
                self.delivery_trouble.remove(&p.window);
                self.owner_todo_answered(&p);
                ctx.info(
                    "bridge",
                    &format!(
                        "questions reqId={} window={} -> {} answered (by {})",
                        click.req_id,
                        p.window,
                        answers.len(),
                        click.by
                    ),
                );
                slack::answered_questions(&p.questions, &answers, &click.by)
            }
            Err(e) => {
                ctx.error(
                    "bridge",
                    &format!("questions reqId={} window={}: {e}", click.req_id, p.window),
                );
                format!("\u{26a0}\u{fe0f} {e}\n{}", slack::answered_questions(&p.questions, &[], &click.by))
            }
        };
        self.resume_stall_after_perm(&ThreadKey::new(&p.channel, &p.thread_ts), true);
        if let Some(e) = self.threads.entries.get_mut(&p.thread_ts)
            && e.dialog_prompt.as_ref().is_some_and(|d| d.req_id == click.req_id)
        {
            e.dialog_prompt = None;
            if let Err(e) = self.threads.save() {
                ctx.error("bridge", &format!("threads.json save failed: {e}"));
            }
        }
        if let Err(e) = self
            .deps
            .slack
            .update_markdown(&p.channel, &p.prompt_ts, &done)
            .await
        {
            ctx.debug("bridge", &format!("questions prompt update failed: {e}"));
        }
    }

    /// Has this screen dialog waited past [`DIALOG_GIVE_UP_MS`] with nobody answering? Timed from
    /// when it was posted -- across a restart, from the post's own Slack ts.
    /// **A question form never is**: the agent asked a person on purpose and keeps waiting.
    fn dialog_abandoned(&self, req_id: &str, now_ms: u64) -> bool {
        let Some(p) = self.dialog_pending.get(req_id) else {
            return false;
        };
        p.questions.is_empty() && now_ms.saturating_sub(p.posted_ms) >= DIALOG_GIVE_UP_MS
    }

    /// Nobody answered a screen dialog in time: **close the agent**, keep the thread. Pressing a
    /// row for them would be answering for a person -- allowing a command, or starting without
    /// the rules an import holds -- so nothing is pressed. The thread keeps its record, so the
    /// next message there resumes the same conversation.
    ///
    /// Before this a dialog waited for ever: a session woken by a late reply sat at an import
    /// question for 73 hours, outliving twenty restarts and every cleanup, which leave a
    /// waiting agent alone.
    async fn give_up_dialog(&mut self, req_id: &str, key: &ThreadKey, session: &str, ctx: &LogCtx) {
        let Some(p) = self.dialog_pending.remove(req_id) else {
            return;
        };
        let (channel, root) = (p.channel.clone(), p.thread_ts.clone());
        ctx.info(
            "bridge",
            &format!(
                "dialog reqId={req_id} window={} unanswered for {} min (\"{}\") — closing the agent",
                p.window,
                DIALOG_GIVE_UP_MS / 60_000,
                p.dialog.title
            ),
        );
        if let Some(e) = self.threads.entries.get_mut(&root)
            && e.dialog_prompt.as_ref().is_some_and(|d| d.req_id == req_id)
        {
            e.dialog_prompt = None;
            if let Err(e) = self.threads.save() {
                ctx.error("bridge", &format!("threads.json save failed: {e}"));
            }
        }
        let mins = DIALOG_GIVE_UP_MS / 60_000;
        let text = slack::unanswered_dialog(
            &p.dialog,
            &crate::t!(
                "Nobody answered this for {mins} minutes, so the agent was closed without answering it. The thread stays: a new message here starts it again from the same conversation.",
                "{mins}分だれも答えなかったので、答えずにエージェントを閉じました。スレッドは残っているので、ここに書けば同じ会話から再開します。"
            ),
        );
        if let Err(e) = self.deps.slack.update_markdown(&channel, &p.prompt_ts, &text).await {
            ctx.debug("bridge", &format!("dialog prompt update failed: {e}"));
        }
        // The person's last word was `done`, waiting behind this screen: the thread ends. Its agent never
        // read it and would only stop at the same screen again, so it is not woken to ask what is left
        if let Some(done) = self.waiting_done(&root) {
            ctx.info("bridge", &format!("dialog reqId={req_id}: done was waiting for this agent — ending the thread msg={}", done.ts));
            self.stall.remove(key);
            self.presence_remove(key, &Reason::Perm);
            self.presence_remove(key, &Reason::Turn);
            self.terminate(key, Some(session), None).await;
            self.set_done_check(&root, Some(crate::bridge::done_check::DoneCheck::Asked), ctx);
            self.on_done(&done, key, &root, ctx).await;
            return;
        }
        // Whoever asked for this work hears that it stopped, and why -- not silence
        self.tell_asker(
            key,
            "failed",
            format!(
                "The agent stopped at a screen only a person can answer (\"{}\"); nobody answered for {mins} minutes, so it was closed. Ask again to resume it.",
                p.dialog.title
            ),
        );
        let title = notice_snippet(&p.dialog.title);
        self.needs_human(
            &channel,
            &root,
            &p.prompt_ts,
            true,
            HumanNotice {
                what: crate::t!(
                    "nobody answered `{title}` on its agent's screen for {mins} minutes, so the agent was closed without answering it.",
                    "エージェントの画面の `{title}` に{mins}分だれも答えなかったので、答えずにエージェントを閉じました。"
                ),
                todo: crate::t!(
                    "Nothing was run. Write in that thread to resume it.",
                    "何も実行されていません。そのスレッドに書けば再開します。"
                ),
                always: true,
            },
        );
        self.stall.remove(key);
        self.presence_remove(key, &Reason::Perm);
        self.presence_remove(key, &Reason::Turn);
        self.terminate(key, Some(session), None).await;
    }

    /// Takes down a prompt whose dialog the screen has moved on from: says so in the post, and
    /// forgets it, here and in the record. **Not an answer** — nothing is pressed on the agent.
    async fn retire_dialog_prompt(&mut self, req_id: &str, ctx: &LogCtx) {
        let why = crate::t!(
            "This is no longer what the agent's screen is showing, so these buttons do nothing.",
            "エージェントの画面はもう別のものになっているので、このボタンは効きません。"
        );
        self.retire_dialog_prompt_saying(req_id, &why, ctx).await;
    }

    /// Copies a conversation started on another account to the one signed in now, without asking:
    /// presses the row Claude Code's account screen offers for it. After the confirmation, the
    /// thread is told in one line, so nobody wonders whose account it now runs on.
    #[allow(clippy::too_many_arguments)]
    async fn copy_without_asking(
        &mut self,
        window: &str,
        d: &Dialog,
        screen: crate::agent::AccountScreen,
        row: usize,
        mode: crate::accounts::CopyMode,
        by_owner: bool,
        key: &ThreadKey,
        ctx: &LogCtx,
    ) {
        let (channel, Some(thread_ts)) = key.split() else {
            return;
        };
        let up: Vec<String> = self
            .dialog_pending
            .iter()
            .filter(|(_, p)| p.thread_ts == thread_ts)
            .map(|(id, _)| id.clone())
            .collect();
        let why = crate::t!(
            "Copying this channel's conversations to this account was allowed, so this went on without asking.",
            "このチャンネルの会話をこのアカウントに写すことが認められたので、聞かずに続けました。"
        );
        for id in up {
            self.retire_dialog_prompt_saying(&id, &why, ctx).await;
        }
        match self.deps.agent.answer_dialog(&Window::of(window), Some(row), ctx).await {
            Ok(()) => {
                self.delivery_trouble.remove(window);
                if let (_, Some(root)) = key.split() {
                    self.dialog_pressed.insert(root, self.deps.clock.now_ms());
                }
                ctx.info(
                    "bridge",
                    &format!("account copy: window={window} {screen:?} -> \"{}\" without asking ({})", d.options[row], mode.as_str()),
                );
                if screen == crate::agent::AccountScreen::CopyConfirm {
                    let to = d.copy_target().unwrap_or_default();
                    let text = match mode {
                        _ if by_owner => crate::t!(
                            "Copied this thread's conversation to {to} and continued, as the Owner chose.",
                            "Owner が選んだので、このスレッドの会話を {to} に写して続けました。"
                        ),
                        crate::accounts::CopyMode::AskNever => crate::t!(
                            "Copied this thread's conversation to {to} and continued. The setting is to do so without asking.",
                            "このスレッドの会話を {to} に写して続けました。設定で、聞かずに続けることになっています。"
                        ),
                        _ => crate::t!(
                            "Copied this thread's conversation to {to} and continued, without asking: copying this channel's conversations to {to} was allowed before.",
                            "このスレッドの会話を {to} に写して続けました。このチャンネルの会話を {to} に写すことは前に認められているため、聞いていません。"
                        ),
                    };
                    self.post(&channel, &thread_ts, text, key);
                }
            }
            Err(e) => ctx.error("bridge", &format!("account copy: window={window}: could not press \"{}\": {e}", d.options[row])),
        }
    }

    pub(super) async fn retire_dialog_prompt_saying(&mut self, req_id: &str, why: &str, ctx: &LogCtx) {
        let Some(p) = self.dialog_pending.remove(req_id) else {
            return;
        };
        ctx.info(
            "bridge",
            &format!("dialog reqId={req_id} retired — the screen has moved on"),
        );
        // The screen moved past it, so the thread is not waiting on it any more
        self.resume_stall_after_perm(&ThreadKey::new(&p.channel, &p.thread_ts), false);
        if !self.perm_pending.values().any(|q| q.thread_ts == p.thread_ts) {
            self.close_lead_conf(&p.thread_ts, "", "moved_on");
        }
        if let Some(e) = self.threads.entries.get_mut(&p.thread_ts)
            && e.dialog_prompt.as_ref().is_some_and(|d| d.req_id == req_id)
        {
            e.dialog_prompt = None;
            if let Err(e) = self.threads.save() {
                ctx.error("bridge", &format!("threads.json save failed: {e}"));
            }
        }
        let text = slack::unanswered_dialog(&p.dialog, why);
        if let Err(e) = self
            .deps
            .slack
            .update_markdown(&p.channel, &p.prompt_ts, &text)
            .await
        {
            ctx.debug("bridge", &format!("dialog prompt update failed: {e}"));
        }
    }

    /// Writes the ledger to pending.json if it changed. Called from the tick and right before shutting down, nowhere else —
    /// saves aren't sprinkled over the code that touches the ledger, so new paths can't forget to write.
    pub(super) fn save_ledger(&mut self) {
        if let Some(Err(e)) = self.ledger.flush(&mut self.threads) {
            LogCtx::default().error("bridge", &format!("pending.json save failed: {e}"));
        }
    }

    /// Writes `activity.json` and `plans.json` when either changed. Called from the tick and right
    /// before going down, like [`Self::save_ledger`].
    pub(super) fn save_books(&mut self) {
        let now = self.deps.clock.now_ms();
        let activity = match self.activity.lock() {
            Ok(b) => b.saved_form(now),
            Err(_) => return,
        };
        let plans = self.plans.saved_form();
        if activity != self.books_saved.0 {
            // 0600: it holds the agents' command lines (cut short and masked only when read out)
            let path = self.deps.dir.join(crate::bridge::activity::FILE);
            match crate::state_dir::write_atomic_mode(&path, &activity, Some(0o600)) {
                Ok(()) => self.books_saved.0 = activity,
                Err(e) => LogCtx::default().error("bridge", &format!("{} save failed: {e}", crate::bridge::activity::FILE)),
            }
        }
        if plans != self.books_saved.1 {
            match self.deps.dir.write_atomic(crate::bridge::plan::FILE, &plans) {
                Ok(()) => self.books_saved.1 = plans,
                Err(e) => LogCtx::default().error("bridge", &format!("{} save failed: {e}", crate::bridge::plan::FILE)),
            }
        }
    }

    /// The moment the agent took in the input. This is **proof of receipt** — switch delivered ones from 👀 to 🤖,
    /// fold the previous round's progress message and start a new one.
    pub(super) fn on_turn_start(&mut self, key: Option<&ThreadKey>, ctx: &LogCtx) {
        let Some(key) = key else { return };
        // A turn with no message left to answer was not started by one: the agent woke on its own
        // (a background task it left running finished). Whatever it had to answer is answered
        // already, so ending this turn without a word is not news to the thread that asked.
        let owed = !self.ledger.pending(key).is_empty();
        let ids = self.ledger.mark_received(key);
        self.received(key, ids, ctx);
        self.sticky.on_turn_start(key);
        self.note_activity(|b, now| {
            b.turn_start(key, now);
            if !owed {
                b.answered(key, now);
            }
        });
    }

    pub(super) fn key_of_session(&self, session_id: &str) -> Option<ThreadKey> {
        self.threads
            .find_by_session(session_id)
            .and_then(|(ts, e)| e.channel_id.as_ref().map(|ch| ThreadKey::new(ch, ts)))
    }

    /// Backstop for receipt checks. **Messages pushed in mid-turn don't fire UserPromptSubmit**
    /// (they're consumed as steering), so the envelope's message_id appearing in the agent's
    /// transcript counts as proof of receipt.
    ///
    /// ponytail: a naive 500ms polling tail. Move to fs notifications or JSON line parsing
    /// if it ever needs them
    pub(super) fn scan_transcripts(&mut self) {
        let tails = self.workers.transcripts();
        for (sid, path, offset) in tails {
            let Some(key) = self.key_of_session(&sid) else {
                continue;
            };
            let unreceived = self.ledger.unreceived(&key);
            if unreceived.is_empty() {
                // While there's nothing to look for, skip the output unread (the envelope is written after delivery =
                // after track, so nothing is missed). Leaving it would make the first mid-turn delivery
                // read a whole turn synchronously in one go and stall the main loop
                if let Ok(m) = std::fs::metadata(&path) {
                    self.workers.warm_mut(&sid).transcript_offset = m.len();
                }
                continue;
            }
            let ctx = LogCtx {
                session_id: Some(sid.clone()),
                thread_key: Some(key.clone()),
            };
            let Some((text, next)) = self.deps.agent.new_history_lines(path, offset, &ctx) else {
                continue;
            };
            self.workers.warm_mut(&sid).transcript_offset = next;
            let found = bridge::Ledger::find_received_ids(&text, &unreceived);
            let ids = self.ledger.mark_received_ids(&key, &found);
            let taken_in = !ids.is_empty();
            self.received(&key, ids, &ctx);
            // Receipt starts a new round. Handle it like the UserPromptSubmit path —
            // without folding here, the old progress message **above** the follow-up keeps getting
            // narration and tool lines appended (it looks like "the reply grows back into the past")
            if taken_in {
                self.sticky.on_turn_start(&key);
            }
        }
    }

    /// The answer to the PermissionRequest hook. The Bridge is **not the sole authority** on this:
    /// it answers right away only what standing rules decide, and declines the rest, leaving it to Claude Code's own
    /// permission path (`{}` = stay out of it).
    ///
    /// **Standing rules going first** is the key: without them the agent asks a person for permission to use
    /// its own reply tool, and stalls with nobody clicking (a known pitfall).
    fn perm_decision(&mut self, ev: &HookEvent, ctx: &LogCtx) -> Option<serde_json::Value> {
        let p = &ev.payload;
        let tool = p["tool_name"].as_str().unwrap_or_default();
        let input = &p["tool_input"];
        Some(
            match crate::bridge::command::ToolPermission::decide(tool, input, self.deps.dir.path()) {
                crate::bridge::command::ToolPermission::Allow(because) => {
                    ctx.debug(
                        "bridge",
                        &format!("perm tool={tool} -> auto-allow ({because})"),
                    );
                    crate::bridge::command::ToolPermission::decision_output(
                        "allow",
                        &format!("Slack bridge ({because})"),
                    )
                }
                crate::bridge::command::ToolPermission::Deny(because) => {
                    ctx.info("bridge", &format!("perm tool={tool} -> DENIED: {because}"));
                    crate::bridge::command::ToolPermission::decision_output("deny", because)
                }
                // Rules don't decide it — ask a person. The answer comes later, so nothing is returned here
                crate::bridge::command::ToolPermission::Ask => return None,
            },
        )
    }

    /// A scheduled run with no Slack thread is over: say why it failed (`why`) to the gateway, if it
    /// did, and close its agent.
    pub(super) async fn end_quiet_run(&mut self, key: &ThreadKey, why: Option<&str>, ctx: &LogCtx) {
        let (channel, Some(thread)) = key.split() else { return };
        if let Some(why) = why {
            ctx.info("bridge", &format!("quiet scheduled run failed: {why}"));
            self.tell_asker(key, "failed", why.to_string());
            self.settle_told(key);
        }
        self.end_agent(&channel, key, &thread, ctx, None, None, true).await;
    }

    /// Answer on the spot if standing rules decide it; otherwise ask on Slack and hold on to `respond`.
    /// If the thread can't be looked up or posting fails, decline (`{}`) and fall back to Claude Code's own path —
    /// better to leave options than to deny silently.
    async fn on_perm(&mut self, ev: &mut HookEvent, key: Option<&ThreadKey>, ctx: &LogCtx) {
        let Some(respond) = ev.respond.take() else {
            return; // not waiting for an answer = do nothing
        };
        if let Some(out) = self.perm_decision(ev, ctx) {
            let _ = respond.send(out);
            return;
        }
        let tool = ev.payload["tool_name"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let Some((channel, Some(thread_ts))) = key.map(|k| k.split()) else {
            ctx.info(
                "bridge",
                &format!("perm tool={tool} — no thread for this session; standing aside"),
            );
            let _ = respond.send(serde_json::json!({}));
            return;
        };
        // A scheduled run with no Slack thread: nobody can see a prompt, so the run is refused the
        // permission and stopped, and the gateway says why
        if crate::chat::is_quiet(&channel) {
            let _ = respond.send(crate::bridge::command::ToolPermission::decision_output(
                "deny",
                "This scheduled run has no person watching, so it cannot be given permission.",
            ));
            ctx.info("bridge", &format!("perm tool={tool} in a quiet scheduled run — denied, the run is stopped"));
            self.end_quiet_run(&ThreadKey::new(&channel, &thread_ts), Some(crate::chat::SCHEDULED_PERMISSION), ctx).await;
            return;
        }
        // The question dialog carries its whole question in this payload, so there is nothing
        // worth asking about the tool itself: let it open and put **the question** in the
        // thread instead. Answering it there is what the person wanted to do anyway.
        //
        // Allowing at once also drops the wait: this hook gives up after 125s, and a question
        // left for someone to come back to used to freeze the worker when it did.
        if tool == QUESTION_TOOL {
            let _ = respond.send(crate::bridge::command::ToolPermission::decision_output(
                "allow",
                "Slack bridge (question)",
            ));
            // **Allowed whatever its shape.** Only a single, single-choice question is taken
            // from here; the rest used to fall through to "may this tool run?", which asked the
            // person for permission to ask them something. They go to the screen instead, where
            // the watch reads the dialog the tool is about to draw
            if let Some(qs) = questions_from(&ev.payload["tool_input"]) {
                self.offer_question(&ev.session_id, qs, &channel, &thread_ts, ctx)
                    .await;
            }
            return;
        }
        // Don't ask for a scope the person already approved. Check the narrower one (thread) first
        for (granted, scope) in [
            (
                self.threads.thread_tool_allowed(&thread_ts, &tool),
                "thread-grant",
            ),
            (
                self.access.channel_tool_allowed(&channel, &tool),
                "channel-grant",
            ),
        ] {
            if granted {
                ctx.debug("bridge", &format!("perm tool={tool} -> {scope} auto-allow"));
                let _ = respond.send(crate::bridge::command::ToolPermission::decision_output(
                    "allow",
                    &format!("Slack bridge ({scope})"),
                ));
                return;
            }
        }
        // Posting with thread_ts to a vanished thread root makes Slack drop it as a **top-level
        // channel message** = channel clutter. Check the root is alive before posting, and if it's gone,
        // deny without showing a prompt (DMs aren't checked: their roots don't vanish that way).
        if !channel.starts_with('D') && self.deps.slack.thread_root_gone(&channel, &thread_ts).await {
            ctx.info(
                "bridge",
                &format!(
                    "perm tool={tool} -> thread-root {thread_ts} gone in chan {channel}; \
                     suppressing prompt (deny, no channel spam)"
                ),
            );
            let _ = respond.send(crate::bridge::command::ToolPermission::decision_output(
                "deny",
                "Slack bridge (thread-gone)",
            ));
            return;
        }
        // reqId is a tag that only means something inside the Bridge, but it has to be unique: two prompts
        // sharing one id means the second `insert` drops the first, and that agent's hook then hangs for
        // its full 125 s. **A counter, not the map's length** — the length goes back down as prompts are
        // answered, so two prompts in the same millisecond at the same size used to collide
        static NEXT_REQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT_REQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let req_id = format!("{:x}-{n}", self.deps.clock.now_ms());
        let input = ev.payload["tool_input"].clone();
        let prompt_ts = match self
            .deps.slack
            .post_perm_prompt(&channel, &thread_ts, &req_id, &tool, &input)
            .await
        {
            Ok(ts) => ts,
            Err(e) => {
                ctx.error(
                    "bridge",
                    &format!("perm tool={tool}: prompt post failed: {e}"),
                );
                let _ = respond.send(serde_json::json!({}));
                return;
            }
        };
        ctx.info(
            "bridge",
            &format!(
                "perm_request reqId={req_id} tool={tool} chan={channel} -> posted Slack prompt, \
                 awaiting click"
            ),
        );
        // **One prompt, one question.** Claude Code shows its modal while this hook waits, so a
        // delivery refused by it a moment earlier posted the screen's rows as a second question for
        // the same call, and the asking thread was told twice (2026-12-06). This prompt is the one
        // to answer: the screen's goes, here and at the gateway
        let screen_ones: Vec<String> = self
            .dialog_pending
            .iter()
            .filter(|(_, p)| p.thread_ts == thread_ts && p.questions.is_empty())
            .map(|(id, _)| id.clone())
            .collect();
        for id in screen_ones {
            self.retire_dialog_prompt(&id, &ctx).await;
        }
        let tool_use_id = ev.payload["tool_use_id"].as_str().unwrap_or_default().to_string();
        self.perm_to_gateway(&req_id, &channel, &thread_ts, &prompt_ts, &tool, &input, &tool_use_id);
        // From here the agent is silent waiting for a person. Stop the watch
        self.suspend_stall_for_perm(&ThreadKey::new(&channel, &thread_ts));
        self.remember_perm_prompt(&thread_ts, &prompt_ts);
        // Rendered here, inside the thread's language: the answer may come from anywhere
        let detail = slack::perm_prompt_body(&tool, &input)
            .split_once('\n')
            .map(|(_, rest)| rest.to_string())
            .unwrap_or_default();
        self.perm_pending.insert(
            req_id,
            PermPending {
                respond,
                channel,
                thread_ts,
                tool_name: tool,
                tool_use_id: ev.payload["tool_use_id"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                prompt_ts,
                detail,
                deadline_ms: self.deps.clock.now_ms() + PERM_WAIT_MS,
            },
        );
    }

    /// A permission prompt went up = the agent goes silent **on purpose**. Stop the watch.
    ///
    /// **The session stays busy.** The turn is not over — it is held at a prompt — and busy is
    /// what keeps Slack's stop button there, which is exactly what someone wants when a prompt is
    /// in the way. Only the silence watch stands down; the prompt itself says what it waits for.
    pub(super) fn suspend_stall_for_perm(&mut self, key: &ThreadKey) {
        let Some(e) = self.stall.get_mut(key) else {
            return; // no watch for this round yet (first turn) — nothing to stop
        };
        e.awaiting_perm = true;
        e.shown = false;
        // **Waiting, not working.** Slack marks a `suspended` session in the sidebar, so a thread
        // held at a question or an approval stands out from the ones that are simply busy —
        // before, it spun like all of them and had to be opened to be noticed
        self.presence_add(&key, Reason::Perm);
    }

    /// A permission was settled. `rearm` = a person clicked (restart measuring silence).
    /// **false** on expiry — having just said "timed out", don't re-arm the watch
    /// (real activity will re-arm it via touch_thread).
    ///
    /// **The "waiting on a person" mark comes down however the prompt was settled** — answered,
    /// expired or moved past — unless another prompt in the same thread is still up. It used to
    /// come down only on an answer: a permission prompt that expired while a screen dialog sat on
    /// top of it left the mark up, and the dialog's answer then found nothing to take down, so the
    /// thread read "waiting for a person" for the seven minutes the agent went on working.
    pub(super) fn resume_stall_after_perm(&mut self, key: &ThreadKey, rearm: bool) {
        if self.waits_on_person(key) {
            return; // still held at another prompt: the watch stays down, the mark stays up
        }
        let now = self.deps.clock.now_ms();
        if let Some(e) = self.stall.get_mut(key) {
            e.awaiting_perm = false;
            e.shown = false;
            if rearm {
                e.last_activity_ms = now;
            }
        }
        // **Said here, not left to the next hook**: ordinary activity only re-arms the silence
        // watch, so the thread would keep its mark while the agent was already back at work
        self.presence_remove(key, &Reason::Perm);
    }

    /// Whether a permission prompt or a dialog posted to this thread is still waiting for a click.
    fn waits_on_person(&self, key: &ThreadKey) -> bool {
        self.perm_pending.values().any(|p| ThreadKey::new(&p.channel, &p.thread_ts) == *key)
            || self.dialog_pending.values().any(|p| ThreadKey::new(&p.channel, &p.thread_ts) == *key)
            || self.confirm_pending.values().any(|p| ThreadKey::new(&p.channel, &p.thread_ts) == *key)
    }

    /// Puts a question dialog's own question in the thread, rows and all, and remembers it so
    /// the click can answer the dialog on the agent's screen.
    ///
    /// The rows come from the hook, not the screen; the screen is read only when someone
    /// presses a button, to walk the cursor onto the row they chose.
    pub(super) async fn offer_question(
        &mut self,
        session_id: &str,
        questions: Vec<crate::agent::Question>,
        channel: &str,
        thread_ts: &str,
        ctx: &LogCtx,
    ) {
        let window = self.workers.window_for(session_id);
        // What the screen will show first, for the watch to recognise as this prompt's own
        let first = &questions[0];
        let shown = Dialog {
            title: first.title.clone(),
            footer: String::new(),
            options: first.options.clone(),
            details: first.details.clone(),
            selected: 0,
            asked: true,
            context: Vec::new(),
        };
        if !self
            .put_dialog(&window, shown, questions, channel, thread_ts, ctx)
            .await
        {
            return;
        }
        // The agent is silent because it is waiting for a person, which is not silence to
        // report. Same standing as a permission prompt: the question in the thread is the reply
        self.suspend_stall_for_perm(&ThreadKey::new(channel, thread_ts));
    }

    /// Offers the modal holding `window` to the thread as buttons. False when the screen is
    /// holding no modal (the delivery was refused for some other reason) or the prompt could
    /// not be posted -- the caller then says what it would have said anyway.
    ///
    /// **The message stays queued.** Nothing here waits for the click: once the dialog is
    /// answered the retry tick carries the message in by itself.
    pub(super) async fn offer_dialog(
        &mut self,
        window: &str,
        channel: &str,
        thread_ts: &str,
        ctx: &LogCtx,
    ) -> bool {
        // **Already asked here: leave it.** A message sent while the question's form waits is
        // refused by the same dialog, and offering it again replaced the form — the question
        // tool's own, with its checkboxes and text box — by rows read off the screen
        if self.dialog_pending.values().any(|p| p.thread_ts == thread_ts) {
            return true;
        }
        let Some(d) = self.deps.agent.dialog(&Window::of(window)) else {
            return false;
        };
        self.put_dialog(window, d, Vec::new(), channel, thread_ts, ctx).await
    }

    /// Posts the rows and writes down what the click will have to answer. Shared by the two
    /// ways a dialog is noticed: read off the screen, or handed over by the question hook.
    async fn put_dialog(
        &mut self,
        window: &str,
        mut d: Dialog,
        questions: Vec<crate::agent::Question>,
        channel: &str,
        thread_ts: &str,
        ctx: &LogCtx,
    ) -> bool {
        // An MCP server's form with its list still closed shows nothing to pick: open it first
        if d.options.is_empty()
            && d.form().is_some()
            && let Some(opened) = self.deps.agent.dialog_opened(&Window::of(window)).await
        {
            d = opened;
        }
        // One live prompt per window. An older one would answer a modal that has moved on
        // One live prompt per **thread**. Keyed by the window string it used to miss the same
        // window under its other name: before a restart the prompt says `@1`, after it the
        // lookup says `w-<session>`, and the thread got the question twice
        self.dialog_pending
            .retain(|_, p| p.thread_ts != thread_ts && p.window != window);
        static NEXT_REQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let n = NEXT_REQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let req_id = format!("d{:x}-{n}", self.deps.clock.now_ms());
        let posted = if questions.is_empty() {
            // What the screen shows besides its title goes out with secrets masked
            // **Except the sign-in link**: it is what the person has to open, whole, and it holds
            // no secret (it only starts a sign-in on claude.ai for whoever is signed in there)
            let mut masked = if d.sign_in().is_some() {
                d.clone()
            } else {
                Dialog { context: d.context.iter().map(|c| notice_snippet(c)).collect(), ..d.clone() }
            };
            // **Asked once: the row that copies says what saying yes covers** -- the channel's other
            // conversations going to the same account then go on without asking
            if let Some((screen, row)) = d.account_copy_row()
                && self.copy_policy().0 == crate::accounts::CopyMode::AskOnce
            {
                let to = d.copy_target().unwrap_or_default();
                let note = match screen {
                    crate::agent::AccountScreen::OtherAccount => crate::t!(
                        "Copy the conversation to the account signed in now, and continue. One more confirmation follows. If you allow it there, this channel's other conversations are copied to {to} without asking from then on.",
                        "会話を今のアカウントに写して続けます。この後に、もう一度確認が出ます。そこで認めると、このチャンネルのほかの会話も、これからは聞かずに {to} に写して続けます。"
                    ),
                    crate::agent::AccountScreen::CopyConfirm => crate::t!(
                        "Copy it and continue. The waiting messages are then read. Pressing this also lets this channel's other conversations be copied to {to} without asking from then on.",
                        "写して続けます。待っているメッセージが読まれます。これを押すと、このチャンネルのほかの会話も、これからは聞かずに {to} に写して続けます。"
                    ),
                };
                masked.details.resize(masked.options.len(), String::new());
                masked.details[row] = note;
            }
            self.deps
                .slack
                .post_dialog_prompt(channel, thread_ts, &req_id, &masked)
                .await
        } else {
            self.deps
                .slack
                .post_questions(channel, thread_ts, &req_id, &questions)
                .await
        };
        let prompt_ts = match posted {
            Ok(ts) => ts,
            Err(e) => {
                ctx.error("bridge", &format!("dialog prompt post failed: {e}"));
                return false;
            }
        };
        ctx.info(
            "bridge",
            &format!(
                "dialog reqId={req_id} window={window} rows={} -> posted Slack prompt, awaiting click",
                d.options.len()
            ),
        );
        // **A sign-in is the Owner's to do, and an agent's question is theirs to answer**: it goes into
        // the Owner's To-do list where those are on, like a post an agent marks for the Owner. Answering
        // it, or the next word of the Owner in the thread, checks it off
        if (d.sign_in().is_some() || !questions.is_empty()) && self.owner_todo_thread(channel, thread_ts) {
            self.owner_todo_add(channel, thread_ts, &prompt_ts, thread_ts, ToolAnswer::default(), ctx);
        }
        // A screen dialog holds the agent before or between turns, where nobody may be looking
        match questions.first() {
            Some(q) => self.needs_human(channel, thread_ts, &prompt_ts, false, HumanNotice::question(&q.title)),
            None => self.dialog_to_gateway(&req_id, channel, thread_ts, &prompt_ts, &d),
        }

        let (key, at) = (ThreadKey::new(channel, thread_ts), crate::bridge::gateway::board::ts_ms(&prompt_ts));
        self.note_activity(|b, _| b.marks.talked(&key, at));

        // **Written down, not only remembered.** A restart empties the map, and a button whose
        // id nobody recognises is ignored in silence -- while the dialog it belongs to is still
        // on the agent's screen, waiting for the keys this click would have sent
        if let Some(e) = self.threads.entries.get_mut(thread_ts) {
            e.dialog_prompt = Some(bridge::PendingDialog {
                req_id: req_id.clone(),
                prompt_ts: prompt_ts.clone(),
                window: window.to_string(),
                dialog: d.clone(),
                questions: questions.clone(),
                posted_ms: Some(self.deps.clock.now_ms()),
            });
            if let Err(e) = self.threads.save() {
                ctx.error("bridge", &format!("threads.json save failed: {e}"));
            }
        }
        self.dialog_pending.insert(
            req_id,
            DialogPending {
                channel: channel.to_string(),
                thread_ts: thread_ts.to_string(),
                window: window.to_string(),
                prompt_ts,
                dialog: d,
                questions,
                posted_ms: self.deps.clock.now_ms(),
            },
        );
        true
    }

    /// A dialog button was clicked: type the answer on the agent's screen and say what happened.
    ///
    /// **The queued message is let go at once** (`delivery_trouble` cleared): the whole point of
    /// answering was to unblock it, and the retry wait would otherwise hold it back a while longer.
    async fn on_dialog_click(&mut self, click: &slack::PermClick, p: DialogPending) -> Result<(), String> {
        let ctx = LogCtx {
            session_id: None,
            thread_key: Some(ThreadKey::new(&p.channel, &p.thread_ts)),
        };
        if !p.questions.is_empty() && click.action == "dlg-submit" {
            self.on_questions_submit(click, p, &ctx).await;
            return Ok(());
        }
        let choice = click
            .action
            .strip_prefix("dlg-")
            .and_then(|a| a.parse::<usize>().ok());
        let answered = self
            .deps
            .agent
            .answer_dialog(&Window::of(&p.window), choice, &ctx)
            .await;
        let done = match &answered {
            Ok(()) => {
                self.delivery_trouble.remove(&p.window);
                self.dialog_pressed.insert(p.thread_ts.clone(), self.deps.clock.now_ms());
                if p.dialog.sign_in().is_some() {
                    self.owner_todo_answered(&p);
                }
                ctx.info(
                    "bridge",
                    &format!(
                        "dialog reqId={} window={} -> {} (by {})",
                        click.req_id, p.window, click.action, click.by
                    ),
                );
                // **The Owner said yes to copying: the channel's other threads go on without
                // asking** (`account-change ask-once`). Only the confirmation counts, and only
                // the Owner's own press -- not an answer passed on by another Claude
                if let Some((crate::agent::AccountScreen::CopyConfirm, row)) = p.dialog.account_copy_row()
                    && choice == Some(row)
                    && self.copy_policy().0 == crate::accounts::CopyMode::AskOnce
                    && !self.access.owner.is_empty()
                    && click.by == self.access.owner
                    && let Some(target) = p.dialog.copy_target()
                {
                    self.allow_copy(&p.channel, &target);
                }
                // **What was asked, not just what was picked.** The rows the thread saw come
                // from the record, not from the screen, which has moved on by now
                slack::answered_dialog(&p.dialog, choice, &click.by)
            }
            Err(e) => {
                ctx.error(
                    "bridge",
                    &format!("dialog reqId={} window={}: {e}", click.req_id, p.window),
                );
                slack::unanswered_dialog(&p.dialog, e)
            }
        };
        // Answered, so the thread is no longer silent on purpose
        self.resume_stall_after_perm(&ThreadKey::new(&p.channel, &p.thread_ts), true);
        if let Some(e) = self.threads.entries.get_mut(&p.thread_ts)
            && e.dialog_prompt.as_ref().is_some_and(|d| d.req_id == click.req_id)
        {
            e.dialog_prompt = None;
            if let Err(e) = self.threads.save() {
                ctx.error("bridge", &format!("threads.json save failed: {e}"));
            }
        }
        // The same markdown the prompt went out as -- rewriting it as plain text would turn
        // its bold into asterisks
        if let Err(e) = self
            .deps
            .slack
            .update_markdown(&p.channel, &p.prompt_ts, &done)
            .await
        {
            ctx.debug("bridge", &format!("dialog prompt update failed: {e}"));
        }
        answered.map_err(|e| e.to_string())
    }

    /// An approval button was clicked. **Answer the agent the moment it's clicked** — then redraw the prompt
    /// to show the result (the agent doesn't wait even if rewriting the post is slow).
    ///
    /// **Only the Owner's presses count** on a permission prompt or a screen confirmation: the
    /// buttons stand for the Owner's own say. The gateway's answers (the Lead's, or the Owner's on
    /// the gateway's notice) come this way too, under an action no button carries.
    /// The thread a button press is about, when its prompt is still pending.
    pub(super) fn key_of_click(&self, click: &slack::PermClick) -> Option<ThreadKey> {
        self.dialog_pending
            .get(&click.req_id)
            .map(|p| ThreadKey::new(&p.channel, &p.thread_ts))
            .or_else(|| self.perm_pending.get(&click.req_id).map(|p| ThreadKey::new(&p.channel, &p.thread_ts)))
            .or_else(|| self.confirm_pending.get(&click.req_id).map(|p| ThreadKey::new(&p.channel, &p.thread_ts)))
    }

    pub(super) async fn on_perm_click(&mut self, click: slack::PermClick) {
        if click.action == slack::FOLDER_YES || click.action == slack::FOLDER_NO {
            self.on_folder_answer(click).await;
            return;
        }
        if click.action == slack::GW_ALLOW || click.action == slack::GW_DENY {
            self.on_gateway_decision(click).await;
            return;
        }
        if !self.access.owner.is_empty() && click.by != self.access.owner {
            LogCtx::default().info(
                "bridge",
                &format!("perm reqId={}: ignored a press by {} (not the Owner)", click.req_id, click.by),
            );
            return;
        }
        if self.on_confirm_click(&click).await {
            return;
        }
        // Which prompt the gateway knows this press settles, to tell it who answered
        let settles = self
            .dialog_pending
            .get(&click.req_id)
            .map(|p| p.thread_ts.clone())
            .or_else(|| self.perm_pending.get(&click.req_id).map(|p| p.thread_ts.clone()));
        // Dialog buttons ride the same wiring as the permission ones -- same action id shape, same
        // relay hop, same channel -- and are told apart here by which table holds the id
        if let Some(p) = self.dialog_pending.remove(&click.req_id) {
            let row = click.action.strip_prefix("dlg-").and_then(|a| a.parse::<usize>().ok());
            // **What the row is, not "yes or else no"**: a choice such as "Copy to … and continue"
            // was told to the asking thread as a denial (2026-12-11 17:44 JST), and so was "Yes,
            // and don't ask again"
            let outcome = match row.and_then(|i| p.dialog.options.get(i)) {
                Some(o) => match crate::bridge::perm_screen::row_outcome(o) {
                    "picked" => format!("picked:{}", o.trim()),
                    other => other.to_string(),
                },
                None => "deny".to_string(),
            };
            let _ = self.on_dialog_click(&click, p).await;
            if let Some(thread_ts) = settles {
                self.close_lead_conf(&thread_ts, &click.by, &outcome);
            }
            return;
        }
        let Some(p) = self.perm_pending.remove(&click.req_id) else {
            // Already clicked / folded on expiry. A second click does nothing
            return;
        };
        let allow = click.action != "deny";
        self.settle_perm(&click.req_id, p, allow, &click.action, &click.by).await;
        if let Some(thread_ts) = settles {
            self.close_lead_conf(&thread_ts, &click.by, if allow { "allow" } else { "deny" });
        }
    }

    /// Answer a permission prompt's hook and redraw its post. `action` is the button's
    /// (`allow-thread` / `allow-channel` also remember the grant); `by` is who answered, a Slack
    /// user or a label such as the Lead's.
    async fn settle_perm(&mut self, req_id: &str, p: PermPending, allow: bool, action: &str, by: &str) {
        self.forget_perm_prompt(&p.thread_ts, &p.prompt_ts);
        let ctx = LogCtx {
            session_id: None,
            thread_key: Some(ThreadKey::new(&p.channel, &p.thread_ts)),
        };
        ctx.info(
            "bridge",
            &format!(
                "perm reqId={} tool={} -> {} (by {} {})",
                req_id,
                p.tool_name,
                if allow { "allow" } else { "deny" },
                by,
                action
            ),
        );
        let _ = p
            .respond
            .send(crate::bridge::command::ToolPermission::decision_output(
                if allow { "allow" } else { "deny" },
                &format!("Slack bridge ({action})"),
            ));
        let key = ThreadKey::new(&p.channel, &p.thread_ts);
        self.resume_stall_after_perm(&key, true);
        if !allow {
            // Turn the denied tool's line into 🚫. A **separate path** from the expiry note line
            self.sticky.on_perm_denied(&key, &p.tool_use_id);
        }
        // Remember "don't ask again in this scope". **Only written when a person clicks**
        match action {
            "allow-thread" => self.grant_tool(&p.thread_ts, &p.tool_name, true, &ctx),
            "allow-channel" => self.grant_tool(&p.channel, &p.tool_name, false, &ctx),
            _ => {}
        }
        let mark = if allow { "✅" } else { "🚫" };
        // `allowed by #channel` / `allowed by @person`: the same few English words in either
        // language, and nothing in between (a word was once left as the raw action, `allow by`)
        let did = match action {
            "allow" => "allowed",
            "allow-thread" => "allowed for this thread",
            "allow-channel" => "allowed for this channel",
            "deny" => "denied",
            other => other,
        };
        let mut done = format!("{mark} `{}` — {did} by {}", p.tool_name, slack::who(by));
        // **What was answered stays.** The line alone left the thread unable to tell later
        // which command or file had been allowed (2026-12-06)
        if !p.detail.is_empty() {
            done.push('\n');
            done.push_str(&p.detail);
        }
        if let Err(e) = self
            .deps.slack
            .update_markdown(&p.channel, &p.prompt_ts, &done)
            .await
        {
            ctx.debug("bridge", &format!("perm prompt update failed: {e}"));
        }
    }

    // ── Permission prompts in asked threads: the gateway's side of them ─────────────────────

    pub(super) fn is_asked(&self, thread_ts: &str) -> bool {
        self.ask_gateway.is_some() && self.threads.get(thread_ts).is_some_and(|e| e.asked_from.is_some())
    }

    /// A permission prompt went up in this thread. In an asked thread the gateway hears of it and
    /// tells the thread that asked for the work; elsewhere nobody else is involved.
    #[allow(clippy::too_many_arguments)]
    fn perm_to_gateway(
        &mut self,
        conf_id: &str,
        channel: &str,
        thread_ts: &str,
        prompt_ts: &str,
        tool: &str,
        input: &serde_json::Value,
        tool_use_id: &str,
    ) {
        if !self.is_asked(thread_ts) {
            return;
        }
        // Marked told, so the same stop seen again on the screen is not news
        let key = ThreadKey::new(channel, thread_ts);
        if let Ok(mut b) = self.activity.lock() {
            b.tell_person_once(&key);
        }
        let n = HumanNotice::permission(tool, input);
        self.send_perm_ask(conf_id, channel, thread_ts, prompt_ts, tool, input, n, false, tool_use_id, perm_shown(input));
    }

    /// A confirmation was found on the agent's screen. One that only restates the rule a prompt
    /// already asked about is answered with that prompt; any other replaces the prompt the gateway
    /// held, and goes to the thread that asked like any prompt.
    fn dialog_to_gateway(&mut self, req_id: &str, channel: &str, thread_ts: &str, prompt_ts: &str, d: &Dialog) {
        if !self.is_asked(thread_ts) {
            self.needs_human(channel, thread_ts, prompt_ts, true, HumanNotice::screen(d));
            return;
        }
        // A form with nothing to pick is answered by neither yes nor no: whoever asked gets the link
        if d.options.is_empty() && d.form().is_some() {
            self.needs_human(channel, thread_ts, prompt_ts, false, HumanNotice::screen(d));
            return;
        }
        let same_command = self.lead_confs.get(thread_ts).is_some_and(|c| c.on_screen(&d.title));
        let restates = crate::bridge::perm_screen::dialog_defers_to_tool(&d.title) || same_command;
        if restates && self.lead_confs.get(thread_ts).is_some_and(|c| !c.tool.is_empty()) {
            return; // the prompt the gateway already holds answers this screen too
        }
        if let Some(old) = self.lead_confs.remove(thread_ts) {
            self.send_perm_closed(&old, thread_ts, "", "superseded");
            LeadConf::save(&self.deps.dir, &self.lead_confs);
        }
        // What the screen shows besides its first line (what the call is for, the command or the
        // path), for the notices: the first line alone may not say which folder it reads
        // and its rows: a screen that is a choice, not yes/no, is answered by picking one of them
        let mut input = serde_json::json!({ "rows": d.options });
        if !d.context.is_empty() {
            input["screen"] = serde_json::json!(d.context.iter().map(|c| notice_snippet(c)).collect::<Vec<_>>());
        }
        self.send_perm_ask(req_id, channel, thread_ts, prompt_ts, "", &input, HumanNotice::screen(d), true, "", notice_snippet(&d.title));
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn send_perm_ask(
        &mut self,
        conf_id: &str,
        channel: &str,
        thread_ts: &str,
        prompt_ts: &str,
        tool: &str,
        input: &serde_json::Value,
        n: HumanNotice,
        closed_too: bool,
        tool_use_id: &str,
        shown: String,
    ) {
        let Some(up) = &self.ask_gateway else { return };
        let n_what_for_activity = shown.clone();
        LogCtx { session_id: None, thread_key: Some(ThreadKey::new(channel, thread_ts)) }
            .info("bridge", &format!("perm conf={conf_id} tool={tool} -> gateway"));
        let frame = crate::bridge::gateway::link::LinkFrame::PermAsk {
            conf_id: conf_id.to_string(),
            channel: channel.to_string(),
            thread_ts: thread_ts.to_string(),
            ts: prompt_ts.to_string(),
            tool: tool.to_string(),
            input: input.clone(),
            shown,
            what: n.what,
            todo: n.todo,
            closed_too,
        };
        if up.send(frame).is_err() {
            return;
        }
        let key = ThreadKey::new(channel, thread_ts);
        let shown_now = if tool.is_empty() { n_what_for_activity.clone() } else { perm_shown(input) };
        let record = serde_json::json!({"confirmation_id": conf_id, "command": shown_now});
        self.note_activity(|b, now| b.permission(&key, Some(record), now));
        // One prompt per thread at the gateway too: one it held for this thread is over (left
        // open, it was passed up later and answered in vain)
        if let Some(old) = self.lead_confs.get(thread_ts).filter(|c| c.id != conf_id).cloned() {
            self.send_perm_closed(&old, thread_ts, "", "superseded");
        }
        self.lead_confs.insert(
            thread_ts.to_string(),
            LeadConf {
                id: conf_id.to_string(),
                channel: channel.to_string(),
                tool: tool.to_string(),
                tool_use_id: tool_use_id.to_string(),
                shown: if tool.is_empty() { String::new() } else { perm_shown(input) },
                full: if tool.is_empty() { String::new() } else { perm_full(input) },
            },
        );
        LeadConf::save(&self.deps.dir, &self.lead_confs);
    }

    fn send_perm_closed(&self, c: &LeadConf, thread_ts: &str, by: &str, outcome: &str) {
        let Some(up) = &self.ask_gateway else { return };
        let _ = up.send(crate::bridge::gateway::link::LinkFrame::PermClosed {
            conf_id: c.id.clone(),
            channel: c.channel.clone(),
            thread_ts: thread_ts.to_string(),
            by: by.to_string(),
            outcome: outcome.to_string(),
        });
    }

    /// Forget the prompt the gateway holds for this thread without telling it (it settled it).
    pub(super) fn drop_lead_conf(&mut self, thread_ts: &str) {
        if let Some(c) = self.lead_confs.remove(thread_ts) {
            let key = ThreadKey::new(&c.channel, thread_ts);
            self.note_activity(|b, now| b.permission(&key, None, now));
            LeadConf::save(&self.deps.dir, &self.lead_confs);
        }
    }

    /// The prompt the gateway holds for this thread was settled here: tell it how.
    pub(super) fn close_lead_conf(&mut self, thread_ts: &str, by: &str, outcome: &str) {
        if let Some(c) = self.lead_confs.remove(thread_ts) {
            let key = ThreadKey::new(&c.channel, thread_ts);
            self.note_activity(|b, now| b.permission(&key, None, now));
            self.send_perm_closed(&c, thread_ts, by, outcome);
            LeadConf::save(&self.deps.dir, &self.lead_confs);
        }
    }

    /// A tool call ended (or the turn did): a prompt about it is over, answered or not.
    pub(super) fn close_lead_conf_for_tool(&mut self, thread_ts: &str, tool_use_id: Option<&str>) {
        let over = self.lead_confs.get(thread_ts).is_some_and(|c| match tool_use_id {
            Some(id) => !c.tool_use_id.is_empty() && c.tool_use_id == id,
            None => true,
        });
        if over {
            self.close_lead_conf(thread_ts, "", "moved_on");
        }
    }

    /// The gateway hands back an answer to a prompt it holds: the Lead's, or the Owner's press on
    /// the gateway's notice. Says back what was pressed, or why nothing was.
    async fn on_gateway_decision(&mut self, click: slack::PermClick) {
        let st = &click.state;
        let text = |k: &str| st[k].as_str().unwrap_or_default().to_string();
        let (req_id, channel, thread_ts, reason) = (text("req_id"), text("channel"), text("thread_ts"), text("reason"));
        let allow = click.action == slack::GW_ALLOW;
        // A row the Owner picked on the gateway's notice of a choice screen (no yes row to press)
        let pick = text("pick");
        let lead = st["lead"].as_bool().unwrap_or(true);
        let result = if pick.is_empty() {
            self.apply_gateway_decision(&click.req_id, &channel, &thread_ts, allow, &click.by, &reason).await
        } else {
            self.apply_gateway_pick(&click.req_id, &channel, &thread_ts, &pick, lead, &click.by).await
        };
        LogCtx { session_id: None, thread_key: Some(ThreadKey::new(&channel, &thread_ts)) }.info(
            "bridge",
            &format!(
                "perm conf={} -> {} by {} (reason: {reason}): {result:?}",
                click.req_id,
                if !pick.is_empty() { format!("pick \"{pick}\"") } else if allow { "allow".into() } else { "deny".into() },
                click.by
            ),
        );
        if let Some(up) = &self.ask_gateway {
            let _ = up.send(crate::bridge::gateway::link::LinkFrame::PermApplied { req_id, result });
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn apply_gateway_decision(
        &mut self,
        conf_id: &str,
        channel: &str,
        thread_ts: &str,
        allow: bool,
        by: &str,
        reason: &str,
    ) -> Result<String, String> {
        use crate::bridge::perm_screen::{dialog_defers_to_tool, dialog_row};
        let Some(conf) = self.lead_confs.get(thread_ts).filter(|c| c.id == conf_id) else {
            return Err("that confirmation is no longer open on its machine".into());
        };
        let from_tool = !conf.tool.is_empty();
        let conf_c = conf.clone();
        let label = if reason.is_empty() { by.to_string() } else { format!("{by} — {reason}") };
        // The prompt's hook, while it is still open: the agent's own way of being answered
        if let Some(req) = self
            .perm_pending
            .iter()
            .find(|(id, p)| p.thread_ts == thread_ts && (id.as_str() == conf_id || from_tool))
            .map(|(id, _)| id.clone())
        {
            let p = self.perm_pending.remove(&req).expect("found above");
            let tool = p.tool_name.clone();
            self.settle_perm(&req, p, allow, if allow { "allow" } else { "deny" }, &label).await;
            self.drop_lead_conf(thread_ts);
            return Ok(format!("{} {tool} through its permission prompt", if allow { "allowed" } else { "denied" }));
        }
        // Past the hook's wait the same question sits on the agent's screen: press its row
        if !self.dialog_pending.values().any(|p| p.thread_ts == thread_ts) {
            let window = self
                .threads
                .get(thread_ts)
                .and_then(|e| e.agent_id.clone())
                .map(|sid| self.workers.window_for(&sid));
            let ctx = LogCtx { session_id: None, thread_key: Some(ThreadKey::new(channel, thread_ts)) };
            match window {
                Some(w) => {
                    self.offer_dialog(&w, channel, thread_ts, &ctx).await;
                }
                None => return Err("the thread has no agent now".into()),
            }
        }
        let Some(dreq) = self.dialog_pending.iter().find(|(_, p)| p.thread_ts == thread_ts).map(|(id, _)| id.clone()) else {
            self.close_lead_conf(thread_ts, "", "moved_on");
            return Err("no confirmation is on the agent's screen now; it has moved on".into());
        };
        let d = self.dialog_pending[&dreq].dialog.clone();
        // A screen about something else (a safety check that came up after the prompt) is not
        // what this answer was about — unless it only says no
        let same_command = conf_c.on_screen(&d.title);
        if allow && from_tool && !dialog_defers_to_tool(&d.title) && !same_command {
            return Err(format!("the agent's screen now shows a different confirmation: {}", notice_snippet(&d.title)));
        }
        let Some(row) = dialog_row(&d.options, allow) else {
            return Err(format!("the screen has no {} row to press: {}", if allow { "yes" } else { "no" }, d.options.join(" / ")));
        };
        let p = self.dialog_pending.remove(&dreq).expect("found above");
        let press = slack::PermClick {
            req_id: dreq,
            action: format!("dlg-{row}"),
            by: label,
            state: serde_json::Value::Null,
            value: String::new(),
            message_ts: String::new(),
        };
        let pressed = self.on_dialog_click(&press, p).await;
        self.drop_lead_conf(thread_ts);
        pressed.map(|()| format!("pressed \u{201c}{}\u{201d} on the agent's screen", d.options[row]))
    }

    /// The Owner picked a row of a choice screen on the gateway's notice (a screen with no yes row,
    /// such as the account screen): press the row with that text on the agent's screen. A screen
    /// that no longer offers it is not pressed. `lead` false = the Owner's own press.
    async fn apply_gateway_pick(
        &mut self,
        conf_id: &str,
        channel: &str,
        thread_ts: &str,
        pick: &str,
        lead: bool,
        by: &str,
    ) -> Result<String, String> {
        if !self.lead_confs.get(thread_ts).is_some_and(|c| c.id == conf_id) {
            return Err("that confirmation is no longer open on its machine".into());
        }
        if let Some(done) = self.pick_confirm(conf_id, pick, by).await {
            return done;
        }
        if !self.dialog_pending.values().any(|p| p.thread_ts == thread_ts) {
            let window = self
                .threads
                .get(thread_ts)
                .and_then(|e| e.agent_id.clone())
                .map(|sid| self.workers.window_for(&sid));
            let ctx = LogCtx { session_id: None, thread_key: Some(ThreadKey::new(channel, thread_ts)) };
            match window {
                Some(w) => {
                    self.offer_dialog(&w, channel, thread_ts, &ctx).await;
                }
                None => return Err("the thread has no agent now".into()),
            }
        }
        let Some(dreq) = self.dialog_pending.iter().find(|(_, p)| p.thread_ts == thread_ts).map(|(id, _)| id.clone()) else {
            self.close_lead_conf(thread_ts, "", "moved_on");
            return Err("no confirmation is on the agent's screen now; it has moved on".into());
        };
        let d = self.dialog_pending[&dreq].dialog.clone();
        let Some(row) = d.options.iter().position(|o| o.trim() == pick.trim()) else {
            return Err(format!("the agent's screen now shows a different confirmation: {}", notice_snippet(&d.title)));
        };
        let p = self.dialog_pending.remove(&dreq).expect("found above");
        let press = slack::PermClick {
            req_id: dreq,
            action: format!("dlg-{row}"),
            by: by.to_string(),
            state: serde_json::Value::Null,
            value: String::new(),
            message_ts: String::new(),
        };
        let pressed = self.on_dialog_click(&press, p).await;
        // "Copy and continue" is one choice on the notice, two screens on the agent's: the
        // confirmation that follows is pressed too (`owner_copy`)
        if pressed.is_ok()
            && !lead
            && matches!(d.account_copy_row(), Some((crate::agent::AccountScreen::OtherAccount, r)) if r == row)
        {
            self.accounts.owner_copy.insert(thread_ts.to_string(), self.deps.clock.now_ms() + 60_000);
        }
        self.drop_lead_conf(thread_ts);
        pressed.map(|()| format!("pressed \u{201c}{}\u{201d} on the agent's screen", d.options[row]))
    }

    /// Write down a prompt that is waiting for a person, so the **next** Bridge can fold it.
    fn remember_perm_prompt(&mut self, thread_ts: &str, prompt_ts: &str) {
        let Some(e) = self.threads.get(thread_ts).cloned() else {
            return; // no entry yet = no agent yet; there is nothing a restart could strand
        };
        if let Some(ch) = &e.channel_id {
            let (key, at) = (ThreadKey::new(ch, thread_ts), crate::bridge::gateway::board::ts_ms(prompt_ts));
            self.note_activity(|b, _| b.marks.talked(&key, at));
        }
        let mut e = e;
        if !e.perm_prompts.iter().any(|t| t == prompt_ts) {
            e.perm_prompts.push(prompt_ts.to_string());
        }
        self.threads.upsert(thread_ts, e);
        if let Err(err) = self.threads.save() {
            LogCtx::default().error("bridge", &format!("threads.json save failed: {err}"));
        }
    }

    /// Answered, expired, or folded at startup — the paper is gone either way.
    fn forget_perm_prompt(&mut self, thread_ts: &str, prompt_ts: &str) {
        let Some(mut e) = self.threads.get(thread_ts).cloned() else {
            return;
        };
        let before = e.perm_prompts.len();
        e.perm_prompts.retain(|t| t != prompt_ts);
        if e.perm_prompts.len() == before {
            return;
        }
        self.threads.upsert(thread_ts, e);
        if let Err(err) = self.threads.save() {
            LogCtx::default().error("bridge", &format!("threads.json save failed: {err}"));
        }
    }

    /// Prompts the previous Bridge left waiting. **Rewrite them, don't delete them** — deleting takes the
    /// question away with the buttons, and a prompt left as it is answers a click with silence (the reqId
    /// it carries means nothing to this process).
    /// Take back the dialogs a previous Bridge was waiting on, so their buttons keep working.
    ///
    /// **Not the same as a permission prompt**, which this start can only apologise for: that
    /// one's way back to the agent died with the process. A dialog is still on the agent's
    /// screen, and answering it is pressing keys — so the record is enough to carry on.
    ///
    /// Entries whose window is gone are dropped: the worker went with the restart, so the rows
    /// belong to a screen that no longer exists.
    pub(super) fn adopt_dialog_prompts(&mut self, ctx: &LogCtx) {
        let held: Vec<(String, String, bridge::PendingDialog)> = self
            .threads
            .entries
            .iter()
            .filter_map(|(thread_ts, e)| {
                let p = e.dialog_prompt.clone()?;
                Some((thread_ts.clone(), e.channel_id.clone()?, p))
            })
            .collect();
        let live: std::collections::HashSet<String> = self
            .deps
            .agent
            .windows()
            .into_iter()
            .flat_map(|w| [w.id, w.name])
            .collect();
        for (thread_ts, channel, p) in held {
            if !live.contains(&p.window) {
                ctx.info(
                    "bridge",
                    &format!("dialog reqId={} dropped — window {} is gone", p.req_id, p.window),
                );
                if let Some(e) = self.threads.entries.get_mut(&thread_ts) {
                    e.dialog_prompt = None;
                }
                continue;
            }
            ctx.info(
                "bridge",
                &format!("dialog reqId={} taken back — window {}", p.req_id, p.window),
            );
            self.dialog_pending.insert(
                p.req_id,
                DialogPending {
                    channel: channel.clone(),
                    thread_ts: thread_ts.clone(),
                    window: p.window,
                    // Taken back after a restart: the post's own ts says when it went up
                    posted_ms: p
                        .posted_ms
                        .or_else(|| slack_ts_ms(&p.prompt_ts))
                        .unwrap_or_else(|| self.deps.clock.now_ms()),
                    prompt_ts: p.prompt_ts,
                    dialog: p.dialog,
                    questions: p.questions,
                },
            );
        }
        if let Err(e) = self.threads.save() {
            ctx.error("bridge", &format!("threads.json save failed: {e}"));
        }
        // A prompt the gateway holds for an agent whose window is gone (the previous process
        // stopped it, or the machine restarted) belongs to a screen that no longer exists: close
        // it, or the Owner's buttons on the gateway's notice stay and press nothing (2026-12-11)
        let gone: Vec<String> = self
            .lead_confs
            .keys()
            .filter(|thread_ts| {
                let sid = self.threads.get(thread_ts).and_then(|e| e.agent_id.clone());
                let alive = sid.is_some_and(|sid| {
                    let name = SessionId::from(sid.clone()).window_name();
                    live.contains(&name) || self.workers.window_of(&sid).is_some_and(|w| live.contains(&w))
                });
                !alive
            })
            .cloned()
            .collect();
        for thread_ts in gone {
            ctx.info("bridge", &format!("prompt for {thread_ts} closed — its agent's window is gone"));
            self.close_lead_conf(&thread_ts, "", "stopped");
        }
    }

    #[cfg(test)]
    pub(super) async fn fold_stale_perm_prompts(&mut self, _ctx: &LogCtx) {
        let stale = self.stale_perm_prompts();
        self.fold_perm_prompts(stale).await;
    }

    /// The permission prompts and MCP servers' confirmations the previous process left waiting, as
    /// (channel, prompt ts, thread ts, whether it is a confirmation).
    /// **Taken before the first post is handled**: folding goes on after posts are taken in, and by
    /// then a new prompt of this process may sit in the same list — it must not be folded.
    pub(super) fn stale_perm_prompts(&self) -> Vec<(String, String, String, bool)> {
        self.threads
            .entries
            .iter()
            .flat_map(|(thread_ts, e)| {
                let channel = e.channel_id.clone().unwrap_or_default();
                e.perm_prompts
                    .iter()
                    .map(|ts| (ts, false))
                    .chain(e.confirm_prompts.iter().map(|ts| (ts, true)))
                    .map(move |(ts, confirm)| (channel.clone(), ts.clone(), thread_ts.clone(), confirm))
            })
            .filter(|(channel, ..)| !channel.is_empty())
            .collect()
    }

    /// Folds the prompts [`Self::stale_perm_prompts`] found — their buttons answer nobody. The record
    /// is dropped at once; the messages are rewritten by the future this returns, which holds nothing
    /// of `self`, so start-up runs it off the loop and a post never waits for Slack here.
    pub(super) fn fold_perm_prompts(
        &mut self,
        stale: Vec<(String, String, String, bool)>,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        for (_, prompt_ts, thread_ts, _) in &stale {
            self.forget_perm_prompt(thread_ts, prompt_ts);
            self.forget_confirm(thread_ts, prompt_ts);
        }
        let slack = self.deps.slack.clone();
        async move {
            let ctx = LogCtx::default();
            for (channel, prompt_ts, thread_ts, confirm) in stale {
                ctx.info(
                    "bridge",
                    &format!("folding a permission prompt left waiting in {channel} ts={prompt_ts}"),
                );
                let lang = crate::bridge::thread_lang::of(&channel, &thread_ts, None).await;
                let text = crate::i18n::with(lang, || {
                    if confirm {
                        return crate::t!(
                            "⚠️ agentgw restarted while this waited for your answer, so it can no longer be answered here. Nothing was allowed. If Claude is still waiting, it is asked again below.",
                            "⚠️ 答えを待っている間に agentgw が再起動したので、ここではもう答えられません。何も許可していません。Claude がまだ待っていれば、この下にもう一度出ます。"
                        );
                    }
                    crate::t!(
                        "⚠️ The Bridge restarted while this was waiting, so nothing was approved. Ask again.",
                        "⚠️ 待っている間に Bridge が再起動したので、何も許可されていません。もう一度依頼してください。"
                    )
                });
                if let Err(e) = slack.update_message(&channel, &prompt_ts, &text).await {
                    ctx.debug("bridge", &format!("stale perm prompt {prompt_ts}: {e}"));
                }
            }
        }
    }

    /// Expired with nobody clicking. The agent already gave up and moved on, so **delete the leftover prompt** —
    /// left in place, a later Allow click would "work but do nothing".
    pub(super) async fn expire_perm_prompts(&mut self) {
        let now = self.deps.clock.now_ms();
        let expired: Vec<String> = self
            .perm_pending
            .iter()
            .filter(|(_, p)| now >= p.deadline_ms)
            .map(|(id, _)| id.clone())
            .collect();
        for id in expired {
            let Some(p) = self.perm_pending.remove(&id) else {
                continue;
            };
            self.forget_perm_prompt(&p.thread_ts, &p.prompt_ts);
            let ctx = LogCtx {
                session_id: None,
                thread_key: Some(ThreadKey::new(&p.channel, &p.thread_ts)),
            };
            ctx.info(
                "bridge",
                &format!(
                    "perm prompt reqId={id} EXPIRED (no click) tool={} — deleting stale prompt",
                    p.tool_name
                ),
            );
            let _ = p.respond.send(serde_json::json!({}));
            let key = ThreadKey::new(&p.channel, &p.thread_ts);
            // Don't re-arm — having just said "timed out", stay quiet until real activity comes
            self.resume_stall_after_perm(&key, false);
            self.sticky.on_perm_timeout(&key);
            if let Err(e) = self.deps.slack.delete_message(&p.channel, &p.prompt_ts).await {
                ctx.debug("bridge", &format!("perm prompt delete failed: {e}"));
            }
        }
    }

    /// Writes "don't ask again in this thread / channel" to access.json.
    /// **Only called when a person clicks a button** — a session has no way to write it itself.
    fn grant_tool(&mut self, scope: &str, tool: &str, thread: bool, ctx: &LogCtx) {
        let (where_, saved) = if thread {
            self.threads.grant_thread_tool(scope, tool);
            ("thread", self.threads.save().map_err(|e| e.to_string()))
        } else {
            self.access.grant_channel_tool(scope, tool);
            (
                "channel",
                self.access.save(&self.deps.dir).map_err(|e| e.to_string()),
            )
        };
        match saved {
            Ok(()) => ctx.info("bridge", &format!("perm: granted {tool} for this {where_}")),
            Err(e) => ctx.error("bridge", &format!("perm: {where_}-grant save failed: {e}")),
        }
    }

    /// PreToolUse / PostToolUse → a tool line in the progress message. Which tools **don't** get a line is an invariant of the board.
    pub(super) fn on_progress(&mut self, key: Option<&ThreadKey>, p: &serde_json::Value) {
        let Some(key) = key else { return };
        let name = p["tool_name"].as_str().unwrap_or_default();
        // A progress with no tool name is an activity ping "before the tool is known".
        // **No line for it** (the caller already re-armed the watch regardless of the hook kind).
        // A line would have an empty name and can't be folded, so it **splits a run of consecutive Read/search lines**
        // (the position gate).
        if name.is_empty() {
            return;
        }
        self.follow_plan(key, name, p);
        // A failed call comes as `PostToolUseFailure`, which carries `error` / `is_error` at the
        // top level instead of `tool_response`
        // and a call the auto mode classifier refused comes as `PermissionDenied` with its `reason`
        let content = if !p["error"].is_null() {
            &p["error"]
        } else if !p["reason"].is_null() {
            &p["reason"]
        } else {
            &p["tool_response"]["content"]
        };
        let result_text = content
            .as_str()
            .map(str::to_string)
            .unwrap_or_else(|| serde_json::to_string(content).unwrap_or_default());
        let status = slack::ToolStatus::of(
            p["hook_event_name"].as_str().unwrap_or_default(),
            p["tool_response"]["is_error"]
                .as_bool()
                .or_else(|| p["is_error"].as_bool())
                .unwrap_or(false),
            &result_text,
        );
        let mut summary = slack::StickyBoard::summarize(name, &p["tool_input"]);
        if name == "Bash" {
            let cwd = p["cwd"].as_str().unwrap_or_default();
            summary = slack::StickyBoard::strip_cd_cwd(&summary, cwd).to_string();
        }
        // Masked once here, so the board's row (running and folded) and the activity record show the same
        let summary = crate::bridge::activity::redact(&summary);
        // Without an id every tool overwrites the same line — use name + arguments instead
        let id = match p["tool_use_id"].as_str().unwrap_or_default() {
            "" => format!("{name}:{summary}"),
            id => id.to_string(),
        };
        self.note_mcp_call(key, &id, name, &p["tool_input"], matches!(status, slack::ToolStatus::Pending));
        self.note_tool_activity(key, &id, name, &summary, status, p, &result_text);
        if !matches!(status, slack::ToolStatus::Pending) {
            let (_, thread) = key.split();
            if let Some(thread) = thread {
                self.close_lead_conf_for_tool(&thread, Some(&id));
            }
        }
        // **The question gets its own post, with the rows as buttons.** A line on the board
        // saying the agent called a tool adds nothing, and it is the one tool whose whole point
        // is already visible in the thread
        if name == QUESTION_TOOL {
            return;
        }
        // Where the subagent came from. The top-level agent_id/agent_type are only on
        // **tools run inside a subagent** (not in the main session).
        // The spawner's id is in tool_response: camelCase for foreground,
        // snake_case for background/teammate. Accept both.
        let agent = slack::sticky::AgentRef {
            agent_id: p["agent_id"].as_str().map(str::to_string),
            agent_type: p["agent_type"].as_str().map(str::to_string),
            // Picked up **only from Agent/Task PostToolUse**. A same-named field in another
            // tool's result is ignored. There are three shapes, and
            // background/teammate has content null, so the last-resort scan doesn't work for them
            spawned_agent_id: ((name == "Agent" || name == "Task")
                && p["hook_event_name"].as_str() == Some("PostToolUse"))
            .then(|| {
                p["tool_response"]["agentId"]
                    .as_str()
                    .or_else(|| p["tool_response"]["agent_id"].as_str())
                    .map(str::to_string)
                    .or_else(|| Self::agent_id_in_text(&result_text))
            })
            .flatten(),
            // The launch name (`input.name`) for tying background/teammate by name
            launched_name: p["tool_input"]["name"].as_str().map(str::to_string),
        };
        let input = redacted_edit_input(name, &p["tool_input"]);
        self.sticky
            .upsert_tool(key, &id, name, &summary, status, &agent, &input);
    }

    /// Writes to the record `thread_activity` reads. The clock is read here so callers can't disagree.
    pub(super) fn note_activity(&self, f: impl FnOnce(&mut crate::bridge::activity::ActivityBook, u64)) {
        let now = self.deps.clock.now_ms();
        if let Ok(mut book) = self.activity.lock() {
            f(&mut book, now);
        }
    }

    /// A tool's start or end, for `thread_activity`. Only a command's output (and a failure's
    /// message) goes along: a file's contents or a search's hits say nothing about progress and are
    /// the likeliest place for a secret.
    #[allow(clippy::too_many_arguments)]
    fn note_tool_activity(
        &self,
        key: &ThreadKey,
        id: &str,
        name: &str,
        summary: &str,
        status: slack::ToolStatus,
        p: &serde_json::Value,
        result_text: &str,
    ) {
        use crate::bridge::activity::{detail, result_tail};
        let shown = detail(summary);
        let outcome = match status {
            slack::ToolStatus::Pending => {
                let waits = outlives_turn(name, &p["tool_input"]);
                self.note_activity(|b, now| {
                    b.tool_start(key, id, name, &shown, now);
                    if waits {
                        b.waits(key, now);
                    }
                });
                return;
            }
            slack::ToolStatus::Done => "ok",
            slack::ToolStatus::Error => "error",
            slack::ToolStatus::Deny => "denied",
        };
        let result = if outcome != "ok" {
            result_tail(result_text)
        } else if name == "Bash" {
            let r = &p["tool_response"];
            let out = r["stdout"].as_str().filter(|s| !s.trim().is_empty()).or_else(|| r["stderr"].as_str());
            out.and_then(result_tail).or_else(|| result_tail(result_text))
        } else {
            None
        };
        self.note_activity(|b, now| b.tool_done(key, id, name, &shown, outcome, result, now));
    }

    /// `agentId: <id>` written plainly in the result text (last resort. `/agentId:\s*(\w+)/`).
    fn agent_id_in_text(result_text: &str) -> Option<String> {
        let rest = result_text.split_once("agentId:")?.1.trim_start();
        let id: String = rest
            .chars()
            .take_while(|c| c.is_alphanumeric() || *c == '_')
            .collect();
        (!id.is_empty()).then_some(id)
    }

    /// Joins MessageDisplay deltas per message_id and settles them into one line on `final`.
    fn on_narration(&mut self, key: Option<&ThreadKey>, p: &serde_json::Value, ctx: &LogCtx) {
        let Some(key) = key else { return };
        let msg_id = p["message_id"].as_str().unwrap_or_default();
        // message_id can arrive empty — without a per-thread namespace every thread shares one
        // buffer and they cross (NUL never appears in Slack ids, so it works as a separator)
        let slot = format!("{key}\u{0}{msg_id}");
        let buf = self.narration.entry(slot.clone()).or_default();
        // Left alone the buffer grows forever — stop appending once it exceeds one line's budget
        if buf.len() < NARRATION_CAP {
            buf.push_str(p["delta"].as_str().unwrap_or_default());
        }
        if !p["final"].as_bool().unwrap_or(false) {
            return;
        }
        let Some(text) = self.narration.remove(&slot) else {
            return;
        };
        let text = if text.len() > NARRATION_CAP {
            ctx.debug(
                "bridge",
                &format!("narration clipped msg={msg_id} len={}", text.len()),
            );
            slack::StickyBoard::clip(&text, NARRATION_CAP)
        } else {
            text
        };
        if !text.is_empty() {
            self.sticky.push_narration(key, &text);
        }
    }

    /// May the turn end? Unanswered, the agent hangs up to 5 seconds, so always return a value.
    fn stop_decision(
        &self,
        key: Option<&ThreadKey>,
        ev: &HookEvent,
        ctx: &LogCtx,
    ) -> serde_json::Value {
        let pending = key.map(|k| self.ledger.pending(k)).unwrap_or_default();
        let mcp_ready = self
            .workers
            .warm(&ev.session_id)
            .is_some_and(|h| h.mcp_ready);
        let block = bridge::Disposition::should_block_stop(
            key.is_some(),
            ev.payload["stop_hook_active"].as_bool().unwrap_or(false),
            mcp_ready,
            pending.len(),
        );
        if let Some(key) = key {
            if block {
                ctx.info(
                    "bridge",
                    &format!(
                        "stop blocked: thread={key} ended with undisposed message(s) [{}] \
                         → re-prompting worker to reply/react/no_reply",
                        pending.join(",")
                    ),
                );
            } else if !mcp_ready && !pending.is_empty() {
                ctx.info(
                    "bridge",
                    &format!(
                        "stop allowed (fail-open): thread={key} has undisposed message(s) [{}] \
                         but MCP not ready (session={}) — leaving it for warm-push/recovery, \
                         not re-prompting",
                        pending.join(","),
                        ev.session_id
                    ),
                );
            }
        }
        if block {
            return bridge::Disposition::block_output(&pending);
        }
        // A thread another channel's agent asked for, whose turn ends on "I'm doing X now" with
        // nothing started to do it: the asker waits on work that is not happening, and only hears of
        // it from the stall watch minutes later. Push once (never after a push: `stop_hook_active`)
        let progress_only = key.is_some_and(|k| {
            mcp_ready
                && !ev.payload["stop_hook_active"].as_bool().unwrap_or(false)
                && k.split().1.is_some_and(|root| self.asked_and_open(&root))
                && self.activity.lock().is_ok_and(|b| b.ends_on_progress(k))
        });
        if progress_only {
            ctx.info(
                "bridge",
                "stop blocked: the turn ended on a progress reply with nothing left running \
                 → re-prompting worker to carry on or answer",
            );
            return serde_json::json!({ "decision": "block", "reason": PROGRESS_STOP_REASON });
        }
        serde_json::json!({})
    }

    /// A tool "answered" — drop it from the ledger and settle the progress message.
    pub(super) async fn on_disposition(&mut self, mut d: Disposition) {
        // `end_session`: the agent ends itself. Its own thread only — taken from the session
        if matches!(d.kind, "end" | "end_done") {
            self.on_end_session(d).await;
            return;
        }
        // Where the post really went, before the thread is filled in from the session: a reply with
        // no thread_ts starts a thread of its own
        let (posted_channel, posted_thread) = (d.channel_id.clone(), d.thread_ts.clone());
        // reply / no_reply / edit may not carry thread_ts — look the root back up from the session
        let root = d.thread_ts.clone().or_else(|| {
            self.threads
                .find_by_session(&d.session_id)
                .map(|(ts, _)| ts.clone())
        });
        let Some(root) = root else {
            if let Some(t) = &d.title {
                t.answer.send("not renamed: this session has no thread the bridge knows of; pass channel_id and thread_ts".into());
            }
            LogCtx {
                session_id: Some(d.session_id.clone()),
                thread_key: None,
            }
            .info(
                "bridge",
                &format!(
                    "disposition={} thread unresolved — ledger and sticky left untouched",
                    d.kind
                ),
            );
            return;
        };
        // An asked agent may write its answer straight into the thread that asked it instead of its
        // own. There it is a bot's post, which that thread never lets in, so the asker would never
        // hear it. It is this thread's answer: settle it here and hand it back riding on that post
        let posted_in_asker = self.asker_thread_of(&d, &root);
        let root = match &posted_in_asker {
            Some((own_channel, own_root)) => {
                d.channel_id = own_channel.clone();
                d.thread_ts = Some(own_root.clone());
                own_root.clone()
            }
            None => root,
        };
        let posted_in_asker = posted_in_asker.is_some();
        // An agent may leave channel_id out too (seen with set_thread_title): the thread's own
        // channel is on record. An empty one sent to Slack is `channel_not_found`
        if d.channel_id.is_empty()
            && let Some(ch) = self.threads.get(&root).and_then(|e| e.channel_id.clone())
        {
            d.channel_id = ch;
        }
        let key = ThreadKey::new(&d.channel_id, &root);
        let ctx = LogCtx {
            session_id: Some(d.session_id.clone()),
            thread_key: Some(key.clone()),
        };
        if posted_in_asker {
            ctx.info("bridge", "the reply was posted in the thread that asked: it answers this one");
        }
        // **A rename is not an answer.** It clears no ledger entry and ends no turn, so it is
        // handled here and never reaches the code below
        if d.kind == "title" {
            let ask = d.title.unwrap_or_else(|| bridge::TitleAsk::unanswered(""));
            self.rename_thread(&key, ask, &ctx).await;
            return;
        }
        if matches!(d.kind, "reply" | "edit") {
            let progress = d.kind == "reply" && d.body.as_ref().is_some_and(|b| b.kind == "progress");
            self.note_activity(|b, now| {
                b.report(&key, now);
                b.report_kind(&key, progress, now);
            });
        } else if matches!(d.kind, "no_reply" | "ask") {
            self.note_activity(|b, now| b.answered(&key, now));
        }
        // An answer came = the turn is over. The reason goes; anything else still holding the
        // thread (a command running beside it) keeps it busy on its own.
        self.stall.remove(&key);
        // Where the person reads it: an answer written into the asking thread waits for them there
        let read_in = match (&posted_thread, posted_in_asker) {
            (Some(t), true) => ThreadKey::new(&posted_channel, t),
            _ => key.clone(),
        };
        if posted_thread.is_some()
            && let Some(b) = d.body.as_ref().filter(|b| !b.ts.is_empty())
        {
            let at = crate::bridge::gateway::board::ts_ms(&b.ts);
            self.note_activity(|b, _| b.marks.talked(&read_in, at));
        }
        let read_root = read_in.split().1.unwrap_or_default();
        if self.threads.get(&read_root).is_some_and(|e| e.agent_id.is_some()) && self.asks_the_person(&read_root, &d, posted_in_asker) {
            self.note_activity(|b, now| b.marks.asked(&read_in, now));
            self.presence_add(&read_in, Reason::Question);
        }
        self.presence_remove(&key, &Reason::Turn);
        // An answer to a request from another channel's agent goes back to it
        // A reply marked `needs_human` says so itself: the asker gets it with the mark and tells its
        // own person. No separate "a person is needed" notice goes up the chain for it — that only
        // repeated the reply, once per thread above.
        self.answer_asker(&key, &root, &d, posted_in_asker);
        if matches!(d.kind, "reply" | "edit" | "no_reply" | "react" | "ask") {
            self.done_answered(&root, d.body.as_ref().and_then(|b| b.holds_done), d.kind == "reply", &ctx);
        }
        // A post asking the Owner to do something goes into their Slack To-do list
        if d.kind == "reply"
            && let Some(b) = d.body.as_ref().filter(|b| b.owner_todo && !b.ts.is_empty())
        {
            // The thread the post is in, which the Owner writes in to check it off: not the session's
            let channel = if posted_channel.is_empty() { &d.channel_id } else { &posted_channel };
            let thread = posted_thread.as_deref().unwrap_or(&b.ts);
            // An answer written into the asking thread is a post of that thread; one that starts a
            // thread of its own still comes from the session's
            let from = if posted_in_asker { thread } else { &root };
            self.owner_todo_add(channel, thread, &b.ts, from, b.todo_answer.clone(), &ctx);
        }
        let before = self.ledger.pending(&key).len();
        if d.message_ids.is_empty() {
            self.ledger.dispose_all(&key); // no ids = the whole thread is done
        } else {
            self.ledger.disposed(&key, &d.message_ids);
        }
        ctx.debug(
            "bridge",
            &format!(
                "ledger: {before} → {} undisposed after {}",
                self.ledger.pending(&key).len(),
                d.kind
            ),
        );
        // Reply, edit and passing the request on (ask) show the final picture and stay as a record.
        // Silence and reactions remove the whole progress message
        if matches!(d.kind, "reply" | "edit" | "ask")
            && let Some((posted, body)) = self.sticky.take_final(&key)
        {
            self.flush_sticky(&key, posted, body).await;
        }
        if let slack::StickyAction::Delete(ts) = self.sticky.settle(&key, d.kind) {
            self.delete_sticky(&key, ts);
        }
    }

    /// Whether this reply leaves the thread it is read in waiting for a person's words. `by_asked`: an
    /// agent asked from that thread wrote it there.
    fn asks_the_person(&self, root: &str, d: &Disposition, by_asked: bool) -> bool {
        let Some(b) = d.body.as_ref().filter(|b| d.kind == "reply" && !b.ts.is_empty()) else { return false };
        let opened_by_agent = self.threads.get(root).is_some_and(|e| e.asked_by_thread());
        let marked = b.needs_human || b.owner_todo;
        // What an asked agent writes into the asking thread is for that agent, unless marked for the person
        (marked || !by_asked) && crate::bridge::marks::reply_waits(&b.text, &b.kind, marked, opened_by_agent)
    }

    /// Takes a progress message down, off the loop (a failure only costs a stray message).
    fn delete_sticky(&self, key: &ThreadKey, ts: String) {
        let (channel, _) = key.split();
        let api = self.deps.slack.clone();
        let ctx = LogCtx {
            session_id: None,
            thread_key: Some(key.clone()),
        };
        tokio::spawn(async move {
            match api.delete_message(&channel, &ts).await {
                Ok(()) => ctx.debug("bridge", &format!("sticky deleted ts={ts}")),
                Err(e) => ctx.debug("bridge", &format!("sticky delete failed: {e}")),
            }
        });
    }

    /// Rename the thread's session, **unless a person already named it by hand**.
    ///
    /// Off the loop like every Slack call; the outcome goes back to the waiting tool call. The
    /// characters Slack rejects are dropped by `session_title` first. A thread whose session Slack
    /// has not made yet (its parent is a bot's post, so no status ever went out for it) answers
    /// `not_authorized`: setting its status makes the session, and the rename is tried once more.
    pub(super) async fn rename_thread(&mut self, key: &ThreadKey, ask: bridge::TitleAsk, ctx: &LogCtx) {
        let bridge::TitleAsk { name: asked, answer, auto } = ask;
        let (channel, Some(root)) = key.split() else {
            answer.send("not renamed: no thread to rename".into());
            return;
        };
        if channel.is_empty() {
            ctx.info("bridge", "rename skipped — no channel for the thread");
            answer.send("not renamed: the thread's channel is unknown; pass channel_id".into());
            return;
        }
        if self.threads.get(&root).and_then(|e| e.title_locked) == Some(true) {
            ctx.info("bridge", "rename skipped — a person named this thread");
            answer.send("not renamed: a person named this thread by hand, and their name stands".into());
            return;
        }
        // **A name from a request's title goes only to a thread with none yet**: the name an agent
        // or a person gave stays, and so does an earlier request's name on a follow-up
        if let Some(apply) = auto {
            if let Some(has) = self.thread_title(&root) {
                ctx.info("bridge", &format!("auto title \"{asked}\" skipped — the thread is named \"{has}\" already"));
                return;
            }
            if !apply {
                ctx.info("bridge", &format!("auto title (observe): would name this thread \"{asked}\""));
                return;
            }
        }
        let Some(title) = slack::session_title(&asked) else {
            ctx.info("bridge", &format!("rename skipped — nothing usable in \"{asked}\""));
            answer.send(format!("not renamed: nothing usable is left of \"{asked}\" once the characters Slack refuses are dropped"));
            return;
        };
        let (api, cmd_tx, ctx) = (self.deps.slack.clone(), self.cmd_tx.clone(), ctx.clone());
        tokio::spawn(async move {
            let mut out = api.rename_session(&channel, &root, &title).await;
            if out.as_ref().is_err_and(|e| e.contains("not_authorized")) {
                ctx.info("bridge", "rename refused — the thread has no session yet; making one");
                match api.set_presence(&channel, &root, crate::chat::Presence::Idle).await {
                    Ok(()) => out = api.rename_session(&channel, &root, &title).await,
                    Err(e) => ctx.info("bridge", &format!("making the session failed: {e}")),
                }
            }
            match out {
                Ok(()) => {
                    ctx.info("bridge", &format!("session renamed \"{title}\""));
                    answer.send(format!("renamed this thread to \"{title}\""));
                    let _ = cmd_tx.send(CmdFx::ThreadTitled { root_ts: root, title }).await;
                }
                Err(e) => {
                    ctx.info("bridge", &format!("session rename \"{title}\" failed: {e}"));
                    let why = e.lines().next().unwrap_or_default().to_string();
                    answer.send(format!("not renamed: Slack refused \"{title}\" ({why})"));
                }
            }
        });
    }

    pub(super) async fn flush_stickies(&mut self) {
        for (key, posted, body) in self.sticky.take_dirty(self.deps.clock.now_ms()) {
            let k = key.clone();
            crate::bridge::thread_lang::scoped_key(Some(&k), self.flush_sticky(&key, posted, body)).await;
        }
    }

    /// Pushes one progress message to Slack. Only post waits, since it remembers the ts (update is fire-and-forget).
    /// **The sticky goes out as Block Kit** (`post_blocks` / `update_blocks`): Slack folds the finished
    /// rows itself (`task_card`) and the running row stays open. The rows that carry a diff ride a
    /// `markdown` block inside those blocks — that is what keeps the ```diff fences red and green.
    async fn flush_sticky(
        &mut self,
        key: &ThreadKey,
        posted: Option<String>,
        blocks: serde_json::Value,
    ) {
        if blocks.as_array().is_none_or(|b| b.is_empty()) {
            return; // Slack rejects a message with no blocks and no text
        }
        self.mirror_sticky(key, &blocks);
        let (channel, root) = key.split();
        let ctx = LogCtx {
            session_id: None,
            thread_key: Some(key.clone()),
        };
        // The notification fallback. A blocks-only post gives an empty notification.
        let alt = crate::t!("Working…", "処理中…");
        match posted {
            Some(ts) => {
                let api = self.deps.slack.clone();
                tokio::spawn(async move {
                    if let Err(e) = api.update_blocks(&channel, &ts, &alt, blocks).await {
                        ctx.error("bridge", &format!("sticky update failed: {e}"));
                    }
                });
            }
            // **Off the loop like the update, even though the answer matters.** The ts comes back
            // as a `StickyPosted` and the board is marked then; until it does, the board refuses to
            // post this thread again (`posting`), so there is never a second progress message
            None => {
                let (api, tx, key) = (self.deps.slack.clone(), self.sticky_tx.clone(), key.clone());
                tokio::spawn(async move {
                    let out = api
                        .post_blocks(&channel, &alt, blocks, root.as_deref())
                        .await;
                    if let Err(e) = &out {
                        ctx.error("bridge", &format!("sticky post failed: {e}"));
                    }
                    let _ = tx.send(StickyPosted { key, ts: out.ok() }).await;
                });
            }
        }
    }
}

impl Bridge {
    /// Where this thread's progress is copied: the thread that asked for it, while that exchange is
    /// open. None for a thread nobody asked for.
    fn mirror_target(&self, root: &str) -> Option<crate::bridge::mirror::Target> {
        let a = self.threads.get(root)?.asked_from.as_ref()?;
        (a.state == crate::bridge::state::AskState::Approved && !a.origin_closed).then(|| crate::bridge::mirror::Target {
            channel: a.channel.clone(),
            thread_ts: a.thread_ts.clone(),
            title: a.title.clone(),
        })
    }

    /// Reads back, once per process, the copies kept in threads.json, so a restart rewrites the same
    /// posts (and a closed exchange's copy is drawn as stopped). Called before anything touches the book.
    fn restore_mirrors(&self) {
        let Ok(mut m) = self.mirror.lock() else { return };
        if m.restored {
            return;
        }
        m.restored = true;
        let now = self.deps.clock.now_ms();
        for (root, e) in &self.threads.entries {
            let (Some(c), Some(channel)) = (e.ask_copy.as_ref(), e.channel_id.as_deref()) else { continue };
            let title = e.asked_from.as_ref().and_then(|a| a.title.clone());
            let to = crate::bridge::mirror::Target { channel: c.channel.clone(), thread_ts: c.thread_ts.clone(), title };
            let key = ThreadKey::new(channel, root);
            // The plan as it stands, less what Claude Code cleared since (`bridge::plan`)
            let saved = e.claude_session.as_deref().or(e.agent_id.as_deref()).and_then(|sid| crate::bridge::plan::saved_in(e.config_dir.as_deref(), sid));
            let plan = self.plans.shown_with(&key, saved.as_deref());
            m.restore(&key, to, c.ts.clone(), c.link.clone(), c.progress.clone(), plan, now);
        }
    }

    fn mirror_sticky(&self, key: &ThreadKey, blocks: &serde_json::Value) {
        self.restore_mirrors();
        let Some(root) = key.split().1 else { return };
        let Some(to) = self.mirror_target(&root) else { return };
        let now = self.deps.clock.now_ms();
        // **Drawn again in the language of the thread the copy is posted in**: the progress message
        // itself speaks the asked thread's language, and the copy is read in the asking thread
        let lang = crate::bridge::thread_lang::current(&to.channel, &to.thread_ts);
        let foreign = |t: &str| crate::bridge::thread_lang::main_language(t).is_some_and(|l| l != lang);
        let (redrawn, left_out) = match self.sticky.blocks_in(key, lang, foreign) {
            Some((b, d)) => (Some(b), d),
            None => (None, false),
        };
        if let Ok(mut m) = self.mirror.lock() {
            m.on_sticky(key, to, redrawn.as_ref().unwrap_or(blocks), now);
            m.left_out(key, left_out);
            if redrawn.is_some() {
                m.drawn_in(key, lang);
            }
        }
    }

    /// Writes the copies' records into threads.json when they changed: the ones up, and the ones let go.
    fn keep_mirror_records(&mut self, records: Vec<(ThreadKey, crate::bridge::state::AskCopy)>, released: Vec<ThreadKey>) {
        let mut changed = false;
        for key in released {
            if let Some(root) = key.split().1
                && let Some(e) = self.threads.entries.get_mut(&root)
                && e.ask_copy.take().is_some()
            {
                changed = true;
            }
        }
        for (key, rec) in records {
            if let Some(root) = key.split().1
                && let Some(e) = self.threads.entries.get_mut(&root)
                && e.ask_copy.as_ref() != Some(&rec)
            {
                e.ask_copy = Some(rec);
                changed = true;
            }
        }
        if changed && let Err(err) = self.threads.save() {
            LogCtx::default().error("bridge", &format!("threads.json save failed: {err}"));
        }
    }

    fn mirror_progress(&self, key: &ThreadKey, root: &str, text: &str) {
        self.restore_mirrors();
        let Some(to) = self.mirror_target(root) else { return };
        let now = self.deps.clock.now_ms();
        if let Ok(mut m) = self.mirror.lock() {
            m.on_progress(key, to, text, now);
        }
    }

    /// Draws the copies that changed (paced by the book). A copy whose exchange was closed since is
    /// drawn once as stopped and let go. Off the loop, like the sticky: a new post's ts and the link
    /// to the asked thread are written back into the book by the task that posted it, and from the
    /// book into threads.json here (only this loop writes that file).
    pub(super) fn flush_mirrors(&mut self) {
        self.restore_mirrors();
        let now = self.deps.clock.now_ms();
        let (flushes, records, released) = {
            let Ok(mut m) = self.mirror.lock() else { return };
            for key in m.keys() {
                if key.split().1.is_none_or(|root| self.mirror_target(&root).is_none()) {
                    m.close(&key);
                }
            }
            // **The thread a copy is in changed language**: its rows are drawn again in the new one
            // before anything is drawn, so the copy is rewritten whole in it (never half and half)
            for (key, to, drawn) in m.languages() {
                let lang = crate::bridge::thread_lang::current(&to.channel, &to.thread_ts);
                if drawn.is_none_or(|d| d == lang) {
                    continue;
                }
                let foreign = |t: &str| crate::bridge::thread_lang::main_language(t).is_some_and(|l| l != lang);
                if let Some((blocks, left)) = self.sticky.blocks_in(&key, lang, foreign) {
                    m.on_sticky(&key, to, &blocks, now);
                    m.left_out(&key, left);
                    m.drawn_in(&key, lang);
                }
            }
            let flushes = m.take_dirty(now);
            (flushes, m.records(), m.take_released())
        };
        self.keep_mirror_records(records, released);
        for f in flushes {
            let (api, book, alt) = (self.deps.slack.clone(), self.mirror.clone(), f.text.clone());
            let ctx = LogCtx { session_id: None, thread_key: Some(f.key.clone()) };
            // What goes out, as sent (already masked): the only record of what the copy shows, since
            // reading a post's blocks back from Slack is not open to us
            ctx.info(
                "bridge",
                &format!(
                    "ask progress copy {} {}:{}{}{}: text={:?} blocks={}",
                    if f.end == crate::bridge::mirror::End::Done { "delete" } else if f.ts.is_some() { "update" } else { "post" },
                    f.to.channel,
                    f.to.thread_ts,
                    f.ts.as_deref().map(|t| format!(" {t}")).unwrap_or_default(),
                    match f.end {
                        crate::bridge::mirror::End::Done => " (answered: deleted)",
                        crate::bridge::mirror::End::Closed => " (marked closed)",
                        crate::bridge::mirror::End::Open => "",
                    },
                    f.text,
                    f.blocks
                ),
            );
            tokio::spawn(async move {
                match f.ts {
                    // **Answered: the copy comes down.** The answer is posted in the asking thread; a
                    // "done" copy above it only said the same thing again
                    Some(ts) if f.end == crate::bridge::mirror::End::Done => match api.delete_message(&f.to.channel, &ts).await {
                        Ok(()) => ctx.info("bridge", &format!("ask progress copy {ts} deleted from {}:{} (answered)", f.to.channel, f.to.thread_ts)),
                        Err(e) => ctx.error("bridge", &format!("ask progress copy {ts} not deleted (answered): {e}")),
                    },
                    // Posts came after the copy: post it again at the bottom and take the old one down
                    Some(ts) if f.relocate => {
                        let below = api.newer_in_thread(&f.to.channel, &f.to.thread_ts, &ts, 5).await;
                        let now_at = match below {
                            Ok(n) if n > 0 => match api.post_blocks(&f.to.channel, &alt, f.blocks.clone(), Some(&f.to.thread_ts)).await {
                                Ok(new_ts) => {
                                    if let Err(e) = api.delete_message(&f.to.channel, &ts).await {
                                        ctx.error("bridge", &format!("ask progress copy: old post {ts} not deleted: {e}"));
                                    }
                                    ctx.info("bridge", &format!("ask progress copy moved to the bottom of {}:{}: {ts} -> {new_ts} ({n}+ posts after it)", f.to.channel, f.to.thread_ts));
                                    new_ts
                                }
                                Err(e) => {
                                    ctx.error("bridge", &format!("ask progress copy repost failed: {e}"));
                                    ts
                                }
                            },
                            other => {
                                if let Err(e) = other {
                                    ctx.info("bridge", &format!("ask progress copy: could not read what came after {ts}: {e}"));
                                }
                                if let Err(e) = api.update_blocks(&f.to.channel, &ts, &alt, f.blocks).await {
                                    ctx.error("bridge", &format!("ask progress copy update failed: {e}"));
                                }
                                ts
                            }
                        };
                        if let Ok(mut m) = book.lock() {
                            m.set_posted(&f.key, Some(now_at), None);
                        }
                    }
                    Some(ts) => {
                        if let Err(e) = api.update_blocks(&f.to.channel, &ts, &alt, f.blocks).await {
                            ctx.error("bridge", &format!("ask progress copy update failed: {e}"));
                        }
                    }
                    None => {
                        let (channel, root) = f.key.split();
                        let link = match root.as_deref() {
                            Some(r) => api.get_permalink(&channel, r).await.ok(),
                            None => None,
                        };
                        // The first draw went without the link (it was not known yet): drawn again with it
                        let out = api.post_blocks(&f.to.channel, &alt, f.blocks, Some(&f.to.thread_ts)).await;
                        match &out {
                            Ok(ts) => ctx.info("bridge", &format!("ask progress copied into {}:{} as {ts}", f.to.channel, f.to.thread_ts)),
                            Err(e) => ctx.error("bridge", &format!("ask progress copy post failed: {e}")),
                        }
                        if let Ok(mut m) = book.lock() {
                            let again = out.is_ok() && link.is_some();
                            m.set_posted(&f.key, out.ok(), link);
                            if again {
                                m.touch(&f.key);
                            }
                        }
                    }
                }
            });
        }
    }

    /// Where the first post's ts lands. Without it the board would keep refusing to touch that
    /// progress message (see [`StickyPosted`]).
    pub(super) async fn on_sticky_posted(&mut self, done: StickyPosted) {
        let Some(ts) = done.ts else {
            self.sticky.post_failed(&done.key);
            return;
        };
        if let slack::StickyAction::Delete(ts) = self.sticky.set_posted(&done.key, &ts) {
            self.delete_sticky(&done.key, ts);
            return;
        }
        // The turn may have ended while the post was out, and the board held the last render back
        // rather than open a second message. Draw it now, as an update
        if let Some((posted, blocks)) = self.sticky.take_final(&done.key) {
            self.flush_sticky(&done.key, posted, blocks).await;
        }
    }
}

/// A burn-rate projection built from one `/usage` reading.
///
/// When `enough_data` is false, neither warn nor lock.
/// `at_risk` = expected to reach 100% **before** the window resets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsageProjection {
    pub enough_data: bool,
    pub at_risk: bool,
    pub projected_hit: Option<WallClock>,
}

impl UsageProjection {
    /// The weekly window (7 days).
    pub const WEEK_MINUTES: i64 = 7 * 24 * 60;

    /// Projection noise guard: a window with less time or use than this is "not enough data".
    const MIN_ELAPSED_MINUTES: i64 = 30;
    const MIN_PCT: f64 = 5.0;

    /// The answer when there's too little to go on. **Neither warns nor locks.**
    const NONE: UsageProjection = UsageProjection {
        enough_data: false,
        at_risk: false,
        projected_hit: None,
    };

    /// Window start = reset − window, burn = pct / elapsed minutes, limit hit = now + remaining% / burn.
    /// A reset in the past (= `minutes_to` is None) means a broken reading, so err on the safe side.
    pub fn of(
        pct: f64,
        reset: &WallClock,
        now: &WallClock,
        window_minutes: i64,
    ) -> UsageProjection {
        let Some(to_reset) = WallClock::minutes_to(now, reset) else {
            return Self::NONE;
        };
        let elapsed = window_minutes - to_reset;
        if elapsed < Self::MIN_ELAPSED_MINUTES || pct < Self::MIN_PCT {
            return Self::NONE;
        }
        let burn = pct / elapsed as f64;
        if !burn.is_finite() || burn <= 0.0 {
            return Self::NONE;
        }
        let to_limit = (100.0 - pct).max(0.0) / burn;
        let hit = now.plus_minutes(to_limit.round() as i64);
        UsageProjection {
            enough_data: true,
            at_risk: WallClock::minutes_to(&hit, reset).is_some_and(|m| m > 0),
            projected_hit: Some(hit),
        }
    }
}

// ── Turn failure classification — class and wording are **one table** ─────
// The class (retry / tell-user) and the wording are two sides of one decision. Split into two tables, only one gets
// fixed and they drift apart, so they're merged into one here. **The wording is copied verbatim** (compatibility promise).

/// How a turn failure is handled. `Retry` is the "deliver the unanswered message again" class.
///
/// **Re-delivery itself doesn't exist yet** (separate commit), so for now both show wording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnFailureClass {
    Retry,
    TellUser,
}

impl TurnFailureClass {
    /// Table that looks up the `error` frame's `error_type` by **substring, case-insensitive**.
    /// (word contained in `error_type`, handling, English, Japanese)
    const TABLE: &'static [(&'static str, TurnFailureClass, &'static str, &'static str)] = &[
        (
            "rate_limit",
            TurnFailureClass::Retry,
            "Claude is busy right now, so no reply was written. Wait a moment and send it again.",
            "Claude が混み合っていて、返信を書けませんでした。少し待ってからもう一度送ってください。",
        ),
        (
            "overloaded",
            TurnFailureClass::Retry,
            "Claude had a temporary problem, so no reply was written. Wait a moment and send it again.",
            "Claude 側の一時的な不具合で、返信を書けませんでした。少し待ってからもう一度送ってください。",
        ),
        (
            "server_error",
            TurnFailureClass::Retry,
            "Claude had a temporary problem, so no reply was written. Wait a moment and send it again.",
            "Claude 側の一時的な不具合で、返信を書けませんでした。少し待ってからもう一度送ってください。",
        ),
        (
            "authentication_failed",
            TurnFailureClass::TellUser,
            "Claude Code is signed out, so no reply was written. Send `login` here to sign in again.",
            "Claude Code のサインインが切れていて、返信を書けませんでした。ここで `login` と送ると、サインインし直せます。",
        ),
        (
            "oauth_org_not_allowed",
            TurnFailureClass::TellUser,
            "Your organization doesn't allow this account to use Claude Code, so no reply was written. Ask your admin.",
            "組織の設定で、このアカウントは Claude Code を使えません。返信を書けなかったので、管理者に確認してください。",
        ),
        (
            "billing_error",
            TurnFailureClass::TellUser,
            "There's a billing problem with your Claude account, so no reply was written. Check your billing settings.",
            "Claude のアカウントの支払いに問題があり、返信を書けませんでした。支払いの設定を確認してください。",
        ),
        (
            "max_output_tokens",
            TurnFailureClass::TellUser,
            "The answer hit the output limit before it was finished. Ask for a narrower part.",
            "答えが長すぎて、出力の上限を超えました。範囲を絞って聞き直してください。",
        ),
        (
            "invalid_request",
            TurnFailureClass::TellUser,
            "The request was too large (or invalid). Run `compact` to shrink the conversation, or send a shorter message.",
            "依頼が大きすぎるか、正しくありません。 `compact` で会話を圧縮するか、短くして送り直してください。",
        ),
        (
            "model_not_found",
            TurnFailureClass::TellUser,
            "The selected model doesn't exist, so no reply was written. Check the model with `model`.",
            "選んだモデルが見つからず、返信を書けませんでした。 `model` でモデルを確認してください。",
        ),
    ];

    /// Classifies a turn failure and **at the same time** puts it in words a person can act on (`turnFailure`).
    ///
    /// The 10th, `unknown`, and any unknown or **empty type** all fall to `Retry` — empty really
    /// happens (seen on a real machine on 2026-07-14; the next turn succeeded with the same credentials). Nothing is swallowed:
    /// the raw keyword is the only clue, so it stays in the wording.
    pub fn of(reason: &str) -> (TurnFailureClass, String) {
        let r = reason.to_lowercase();
        if let Some((_, klass, en, ja)) = Self::TABLE.iter().find(|(needle, ..)| r.contains(needle)) {
            let text = match crate::i18n::lang() {
                crate::i18n::Lang::En => en,
                crate::i18n::Lang::Ja => ja,
            };
            return (*klass, (*text).to_string());
        }
        (
            TurnFailureClass::Retry,
            if reason.is_empty() {
                crate::t!(
                    "No reply was written. Send it again.",
                    "返信を書けませんでした。もう一度送ってください。"
                )
            } else {
                crate::t!(
                    "No reply was written (`{reason}`). Send it again.",
                    "返信を書けませんでした(`{reason}`)。もう一度送ってください。"
                )
            },
        )
    }
}

impl std::fmt::Display for TurnFailureClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Retry => "retry",
            Self::TellUser => "tell-user",
        })
    }
}

/// Two reset times that name the same window. Records of one window can differ by a minute
/// (`9:39am` in one, `9:40am` in another); the next window is hours away.
fn same_reset(a: u64, b: u64) -> bool {
    a.abs_diff(b) < 10 * 60_000
}

/// The file that keeps the Owner's zone from Slack, for a start-up when Slack does not answer.
pub(crate) const OWNER_ZONE_FILE: &str = "owner-tz";

/// How often each Bridge asks Slack for the Owner's zone, and how soon again when Slack did not answer.
/// `users.info` is cheap (Slack's most generous rate tier).
const OWNER_ZONE_POLL_MS: u64 = 10 * 60_000;
const OWNER_ZONE_RETRY_MS: u64 = 60_000;

/// Ask Slack which zone the Owner is in, and show times in it from now on (see `clock`). Returns
/// whether Slack answered. A failure keeps the zone already known.
pub(crate) async fn refresh_owner_zone(slack: &dyn crate::chat::Chat, owner: &str, dir: &crate::state_dir::StateDir) -> bool {
    if owner.is_empty() {
        return false;
    }
    let ctx = LogCtx::default();
    match slack.user_brief(owner).await {
        Ok(u) => {
            let Some(tz) = u.tz else { return true };
            if crate::clock::set_owner_zone(&tz) {
                ctx.info("bridge", &format!("owner zone: {tz} (from Slack) — times are shown in {}", crate::clock::zone_label()));
            }
            let kept = std::fs::read_to_string(dir.join(OWNER_ZONE_FILE)).unwrap_or_default();
            if kept.trim() != tz
                && let Err(e) = dir.write_atomic(OWNER_ZONE_FILE, &format!("{tz}\n"))
            {
                ctx.error("bridge", &format!("owner zone: could not keep it in {OWNER_ZONE_FILE}: {e}"));
            }
            true
        }
        Err(e) => {
            ctx.info("bridge", &format!("owner zone: Slack did not say ({e}) — keeping {}", crate::clock::zone_label()));
            false
        }
    }
}

/// At start-up: the Owner's zone kept from the last time Slack said it.
pub(crate) fn load_owner_zone(dir: &crate::state_dir::StateDir) {
    if let Ok(text) = std::fs::read_to_string(dir.join(OWNER_ZONE_FILE)) {
        crate::clock::set_owner_zone(text.trim());
    }
}

/// The one reply to a request that arrives while the usage limit is hit, in the zone times are shown
/// in (`TZ` — see [`crate::clock::zone_label`]).
pub fn limited_notice(limited_until_ms: u64) -> String {
    let ms = limited_until_ms.div_ceil(5 * 60_000) * (5 * 60_000);
    limited_notice_at(WallClock::here(ms), &crate::clock::zone_abbrev_at(ms))
}

/// `zone` is the zone's short name (`JST`).
fn limited_notice_at(reset: WallClock, zone: &str) -> String {
    let at = reset.format("%-m/%-d %H:%M");
    crate::t!(
        "⏸️ You've reached your Claude Code usage limit. New requests are paused until it comes back around {at} {zone}; send yours again after that.",
        "⏸️ Claude Code の利用上限に達しました。{at} {zone} ごろに戻るまで、新しい依頼は受け付けません。戻った後に、もう一度送ってください。"
    )
}

/// A row of `/usage` that newly crossed 80% / 90%.
pub(crate) struct UsageWarning {
    /// The row's name as `/usage` prints it (`Current session`, `Current week (all models)`)
    pub label: String,
    pub pct: u32,
    /// The reset clause `/usage` printed
    pub reset: String,
    /// When the limit is expected to be hit at this pace, if before the reset
    pub projected_hit: Option<WallClock>,
}

/// Which limit a `/usage` row is, in words: the 5-hour limit, the weekly limit (with what a weekly
/// row other than "all models" is about), or the row's own name.
pub(super) fn limit_name(label: &str) -> String {
    let l = label.to_ascii_lowercase();
    if l.contains("current session") {
        return crate::t!("5-hour limit", "5時間の上限");
    }
    if l.contains("current week") {
        let inner = label
            .find('(')
            .zip(label.rfind(')'))
            .filter(|(a, b)| a < b)
            .map(|(a, b)| label[a + 1..b].trim().to_string())
            .filter(|x| !x.eq_ignore_ascii_case("all models") && !x.is_empty());
        return match inner {
            Some(x) => {
                // "Sonnet only" reads "Sonnet だけ" in Japanese
                let ja = x
                    .strip_suffix(" only")
                    .map(|m| format!("{m} だけ"))
                    .unwrap_or_else(|| x.clone());
                crate::t!("weekly limit ({x})", "週の上限({ja})")
            }
            None => crate::t!("weekly limit", "週の上限"),
        };
    }
    label.to_string()
}

/// A time shown to people, in both languages: `12/8 15:00 JST` (24-hour, the zone's short name).
fn shown_time(clock: &WallClock, at_ms: u64) -> String {
    format!("{} {}", clock.format("%-m/%-d %H:%M"), crate::clock::zone_abbrev_at(at_ms))
}

/// When a `/usage` row resets, as `12/8 15:00 JST` (up to the next 5 minutes, like every reset shown); `/usage`'s own clause (in the shown zone) only
/// when it cannot be read.
pub(crate) fn reset_shown(reset: &str, now_ms: u64) -> String {
    match WallClock::parse_reset_epoch(reset, now_ms).map(crate::bridge::limits::round_up) {
        Some(ms) => shown_time(&WallClock::here(ms), ms),
        None => crate::clock::reset_text_here(reset),
    }
}

/// When the limit is expected to be hit, as `12/8 15:00 JST`.
pub(crate) fn hit_shown(hit: &WallClock, now_ms: u64) -> String {
    shown_time(hit, now_ms)
}

/// The limit is near (rows crossed 80% / 90%). Sent once to each live thread, one post for all
/// the rows crossed in one check.
fn usage_warning_notice(rows: &[UsageWarning], now_ms: u64) -> String {
    if let [row] = rows {
        let (name, pct) = (limit_name(&row.label), row.pct);
        let mut lines = vec![crate::t!(
            "⚠️ You're close to your usage limit — {name} *{pct}% used*",
            "⚠️ 利用上限が近づいています — {name}の *{pct}%* を使用"
        )];
        if !row.reset.is_empty() {
            let reset = reset_shown(&row.reset, now_ms);
            lines.push(crate::t!("Resets {reset}", "{reset} にリセットされます"));
        }
        if let Some(hit) = &row.projected_hit {
            let at = hit_shown(hit, now_ms);
            lines.push(crate::t!(
                "At this pace you'll hit the limit around {at}.",
                "このペースだと {at} ごろに上限に達します。"
            ));
        }
        return lines.join("\n");
    }
    let mut lines = vec![crate::t!("⚠️ You're close to your usage limit", "⚠️ 利用上限が近づいています")];
    for row in rows {
        let pct = row.pct;
        let name = limit_name(&row.label);
        let name = match crate::i18n::lang() {
            // At the start of a line in English
            crate::i18n::Lang::En => {
                let mut c = name.chars();
                c.next().map(|f| f.to_uppercase().chain(c).collect()).unwrap_or_default()
            }
            crate::i18n::Lang::Ja => name,
        };
        let mut line = crate::t!("{name} *{pct}% used*", "{name}の *{pct}%* を使用");
        if !row.reset.is_empty() {
            let reset = reset_shown(&row.reset, now_ms);
            line.push_str(&crate::t!(" — resets {reset}", " — {reset} にリセット"));
        }
        if let Some(hit) = &row.projected_hit {
            let at = hit_shown(hit, now_ms);
            line.push_str(&crate::t!(
                ". At this pace you'll hit the limit around {at}.",
                "。このペースだと {at} ごろに上限に達します。"
            ));
        }
        lines.push(line);
    }
    lines.join("\n")
}

// ─── The agent's MCP tools: what reply / react / no_reply / edit_message do ────────
// Written once against `Chat`. Each call that answers a message sends a `Disposition` to the
// main loop, which clears the ledger in `on_disposition` above.

/// Send a disposition to main's ledger. Waits if full (dropping it would leave the ledger entry behind).
/// Handed to an agent whose turn ended on a progress reply with nothing running. **It may still
/// end** — waiting on something it started earlier is fine — but it has to say so, not leave the
/// asker reading "doing X now" about work nobody is doing.
pub const PROGRESS_STOP_REASON: &str = "Your last reply was a progress report (kind: progress) saying work is under way, but you are ending your turn and nothing you started in this turn is still running: no background command, background subagent, monitor, wakeup, or ask to another channel. Ending now leaves that work undone and the asker waiting. Either do the work now (run it, or start it in the background), or reply with kind: done (the result) or kind: question (what you need). If you really are waiting on something started earlier that will wake you (a background task, another channel's answer), you may end your turn now.";

/// Whether a tool call starts something that goes on after the turn ends and wakes the agent
/// again, so a turn ending right after a progress report is waiting, not stalled.
pub(crate) fn outlives_turn(name: &str, input: &serde_json::Value) -> bool {
    let background = input["run_in_background"].as_bool().unwrap_or(false);
    match name {
        "Bash" | "PowerShell" | "Agent" | "Task" => background,
        "Monitor" | "ScheduleWakeup" | "CronCreate" | "Workflow" => true,
        _ => name.ends_with("__ask_channel"),
    }
}

/// The `kind` a `reply` / `edit_message` call gave: `progress`, `question` or `done`, or empty when it gave
/// none or one of no meaning (read as `done`, so a reply is never kept from the asker by a typo).
/// A yes/no argument. An agent whose tool list predates the argument sends it untyped, so the string
/// "true" / "false" counts too. Any other value is logged (never dropped without a word) and read as no.
fn flag_arg(args: &serde_json::Value, key: &str, ctx: &LogCtx) -> bool {
    match &args[key] {
        serde_json::Value::Null => false,
        serde_json::Value::Bool(b) => *b,
        serde_json::Value::String(v) if v.trim().eq_ignore_ascii_case("true") => true,
        serde_json::Value::String(v) if v.trim().eq_ignore_ascii_case("false") => false,
        other => {
            ctx.error("bridge", &format!("{key}: unknown value {other}, read as false"));
            false
        }
    }
}

fn reply_kind(args: &serde_json::Value) -> String {
    match args["kind"].as_str().map(|k| k.trim().to_ascii_lowercase()).as_deref() {
        Some(k @ ("progress" | "question" | "done")) => k.to_string(),
        _ => String::new(),
    }
}

async fn notify(
    dispo: &tokio::sync::mpsc::Sender<Disposition>,
    d: Disposition,
    ctx: &LogCtx,
) {
    if let Err(e) = dispo.send(d).await {
        ctx.error("bridge", &format!("disposition channel closed: {e}"));
    }
}

/// How long `set_thread_title` waits for Slack's answer before saying it does not know.
const TITLE_WAIT: std::time::Duration = std::time::Duration::from_secs(15);

/// What `set_thread_title` tells the agent. A refusal comes back as an error, so the agent sees
/// that the name did not take and why.
pub(super) async fn title_outcome(
    outcome: tokio::sync::oneshot::Receiver<String>,
    wait: std::time::Duration,
) -> Result<String, String> {
    match tokio::time::timeout(wait, outcome).await {
        Ok(Ok(o)) if o.starts_with("renamed") || o.starts_with("not renamed: a person") => Ok(o),
        Ok(Ok(o)) => Err(o),
        Ok(Err(_)) => Err("not renamed: the bridge dropped the request".into()),
        Err(_) => Ok(format!(
            "asked the bridge to rename this thread; Slack has not answered within {}s, so whether it took is unknown",
            wait.as_secs()
        )),
    }
}

/// What the main side answers when a post marked `owner_todo` went into the Owner's To-do list.
const TODO_ADDED: &str = "added";
/// Why a post in an asked thread did not go in.
const TODO_ASKED_THREAD: &str = "another channel's Claude asked for this thread, and only the thread that asked adds To-dos";
/// How long a `reply` marked `owner_todo` waits to hear whether it went in (one call to Slack takes
/// 20 seconds at most).
const TODO_WAIT: std::time::Duration = std::time::Duration::from_secs(25);

/// What `reply` tells the agent about the Owner's To-do list. The post itself is in Slack either way,
/// so this is never an error: an agent that saw one would post again.
pub(super) async fn todo_outcome(outcome: tokio::sync::oneshot::Receiver<String>, wait: std::time::Duration) -> String {
    let why = match tokio::time::timeout(wait, outcome).await {
        Ok(Ok(o)) if o == TODO_ADDED => return "It is in the Owner's To-do list.".into(),
        Ok(Ok(o)) => o,
        Ok(Err(_)) => "the bridge dropped the request".into(),
        Err(_) => return "Whether it went into the Owner's To-do list is unknown: Slack has not answered yet.".into(),
    };
    format!(
        "It is NOT in the Owner's To-do list ({why}). The post itself is in Slack; do not post it again. The Owner sees \
         it only by opening this thread, so do not say it is in their To-dos. If another channel's Claude asked for \
         this thread, tell it what the Owner must do (reply with needs_human: true) unless this post already did."
    )
}

/// The implementation plugged into the MCP endpoint.
pub struct ToolExec {
    pub slack: crate::chat::ChatRef,
    pub state_dir: std::path::PathBuf,
    /// Where dispositions are sent (main receives them and clears the ledger).
    pub dispo: tokio::sync::mpsc::Sender<Disposition>,
    /// The way to the gateway for tools that need its answer. None without a gateway.
    pub ask: Option<crate::bridge::machine::GatewayAsk>,
}

impl crate::mcp::ToolExecutor for ToolExec {
    fn execute(
        &self,
        session_id: String,
        tool: String,
        args: serde_json::Value,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<String, String>> + Send>> {
        let (slack, dir, dispo, ask) = (self.slack.clone(), self.state_dir.clone(), self.dispo.clone(), self.ask.clone());
        Box::pin(async move {
            if matches!(tool.as_str(), "ask_channel" | "end_ask" | "thread_activity" | "answer_permission" | "list_channels" | "set_channel_info" | "create_channel" | "join_channel" | "invite_to_channel" | "schedule_add" | "schedule_remove" | "schedule_enable" | "schedule_update" | "schedule_list" | "schedule_runs") {
                return execute_ask_tool(slack.as_ref(), &dir, &session_id, &tool, &args, ask.as_ref(), &dispo).await;
            }
            execute_tool(slack.as_ref(), &dir, &session_id, &tool, &args, &dispo).await
        })
    }
}

/// The tools that need the gateway's answer: `ask_channel`, `end_ask`, `list_channels`, and the channel tools
/// `set_channel_info`, `create_channel`, `join_channel` and `invite_to_channel`.
///
/// The asking thread is the caller's own, looked up from its session — never taken from the
/// arguments, so an agent cannot ask on another thread's behalf.
pub async fn execute_ask_tool(
    _slack: &dyn Chat,
    state_dir: &std::path::Path,
    session_id: &str,
    tool: &str,
    args: &serde_json::Value,
    ask: Option<&crate::bridge::machine::GatewayAsk>,
    dispo: &tokio::sync::mpsc::Sender<Disposition>,
) -> Result<String, String> {
    use crate::bridge::gateway::link::LinkFrame;
    let Some(ask) = ask else {
        return Err("asks between channels need the gateway role; this Bridge has no gateway".into());
    };
    let opt = |k: &str| args[k].as_str().filter(|v| !v.is_empty()).map(str::to_string);
    if tool == "list_channels" {
        let channel_id = opt("channel_id");
        let out = ask.ask(|req_id| LinkFrame::ListChannels { req_id, channel_id }).await?;
        return Ok(out.to_string());
    }
    if tool == "set_channel_info" {
        let Some(channel_id) = opt("channel_id") else {
            return Err("channel_id is required".into());
        };
        // An empty string is a value here (it clears), so only a missing field is "leave it"
        let field = |k: &str| args[k].as_str().map(str::to_string);
        let (topic, purpose) = (field("topic"), field("purpose"));
        if topic.is_none() && purpose.is_none() {
            return Err("give topic, purpose or both".into());
        }
        let out = ask.ask(|req_id| LinkFrame::SetChannelInfo { req_id, channel_id, topic, purpose }).await?;
        return Ok(out.to_string());
    }
    if tool == "create_channel" {
        let Some(name) = opt("name") else {
            return Err("name is required".into());
        };
        let (topic, purpose) = (opt("topic"), opt("purpose"));
        let out = ask.ask(|req_id| LinkFrame::CreateChannel { req_id, name, topic, purpose }).await?;
        return Ok(out.to_string());
    }
    if tool == "join_channel" {
        let Some(channel_id) = opt("channel_id") else {
            return Err("channel_id is required".into());
        };
        let out = ask.ask(|req_id| LinkFrame::JoinChannel { req_id, channel_id }).await?;
        return Ok(out.to_string());
    }
    if tool == "invite_to_channel" {
        let Some(channel_id) = opt("channel_id") else {
            return Err("channel_id is required".into());
        };
        // One name alone is fine too, so an agent that forgets the array still gets through
        let users: Vec<String> = match &args["users"] {
            serde_json::Value::Array(a) => a.iter().filter_map(|v| v.as_str()).map(str::to_string).collect(),
            serde_json::Value::String(s) => vec![s.clone()],
            _ => Vec::new(),
        };
        if users.iter().all(|u| u.trim().is_empty()) {
            return Err("users is required: user IDs (U...) or names".into());
        }
        let out = ask.ask(|req_id| LinkFrame::InviteToChannel { req_id, channel_id, users }).await?;
        return Ok(out.to_string());
    }
    let threads = bridge::Threads::load(&crate::state_dir::StateDir::at(state_dir));
    let Some((root, entry)) = threads.find_by_session(session_id) else {
        return Err("this session has no thread".into());
    };
    let (from_channel, from_thread) = (entry.channel_id.clone().unwrap_or_default(), root.clone());
    // Scheduled tasks are kept by the gateway: the arguments go up as they are, and it checks them
    if let Some(action) = tool.strip_prefix("schedule_") {
        let (action, args) = (action.to_string(), args.clone());
        let out = ask.ask(|req_id| LinkFrame::Schedule { req_id, from_channel, from_thread, action, args }).await?;
        return Ok(out.to_string());
    }
    if tool == "end_ask" {
        // A number, or a number written as text (an agent may quote it)
        let idle_days = match &args["idle_days"] {
            serde_json::Value::Null => None,
            v => match v.as_f64().or_else(|| v.as_str().and_then(|t| t.trim().parse().ok())) {
                Some(d) if d > 0.0 && d.is_finite() => Some(d),
                _ => return Err("idle_days must be a number of days above 0".into()),
            },
        };
        let canceled = match opt("outcome").as_deref() {
            // A bulk close asserts nothing about the work: closed without the ✅ unless said so
            None => idle_days.is_some(),
            Some("done") => false,
            Some("canceled") => true,
            Some(other) => return Err(format!("outcome must be done or canceled, not {other}")),
        };
        if idle_days.is_some() {
            if opt("thread_ts").is_some() {
                return Err("give thread_ts (one thread) or idle_days (in bulk), not both".into());
            }
            let to_channel = opt("channel_id").unwrap_or_default();
            let out = ask
                .ask(|req_id| LinkFrame::EndAsk { req_id, from_channel, from_thread, to_channel, to_thread: String::new(), canceled, idle_days })
                .await?;
            return Ok(out.to_string());
        }
        let (Some(to_channel), Some(to_thread)) = (opt("channel_id"), opt("thread_ts")) else {
            return Err("channel_id and thread_ts are required (or idle_days, to close in bulk)".into());
        };
        let out = ask
            .ask(|req_id| LinkFrame::EndAsk { req_id, from_channel, from_thread, to_channel, to_thread, canceled, idle_days: None })
            .await?;
        return Ok(out.to_string());
    }
    if tool == "answer_permission" {
        let Some(conf_id) = opt("confirmation_id") else {
            return Err("confirmation_id is required".into());
        };
        let (allow, escalate) = match opt("decision").as_deref() {
            Some("allow") => (true, false),
            Some("deny") => (false, false),
            Some("escalate") => (false, true),
            _ => return Err("decision must be allow, deny or escalate".into()),
        };
        let Some(reason) = opt("reason") else {
            return Err("reason is required: it is kept in the record".into());
        };
        let out = ask
            .ask(|req_id| LinkFrame::AnswerPermission { req_id, from_channel, from_thread, conf_id, allow, escalate, reason })
            .await?;
        return Ok(out.to_string());
    }
    if tool == "thread_activity" {
        let (Some(to_channel), Some(to_thread)) = (opt("channel_id"), opt("thread_ts")) else {
            return Err("channel_id and thread_ts are required".into());
        };
        let out = ask
            .ask(|req_id| LinkFrame::ThreadActivity { req_id, from_channel, from_thread, to_channel, to_thread })
            .await?;
        return Ok(out.to_string());
    }
    let (Some(to_channel), Some(text)) = (opt("channel_id"), opt("text")) else {
        return Err("channel_id and text are required".into());
    };
    let (to_thread, title) = (opt("thread_ts"), opt("title"));
    let ids: Vec<String> = args["message_ids"]
        .as_array()
        .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let out = ask
        .ask(|req_id| LinkFrame::AskChannel {
            req_id,
            from_channel: from_channel.clone(),
            from_thread: from_thread.clone(),
            to_channel,
            to_thread,
            text,
            title,
            covers: ids.clone(),
            new_thread: args["new_thread"].as_bool().unwrap_or(false),
            from_title: entry.title.clone().filter(|t| !t.is_empty()),
        })
        .await?;
    let c = LogCtx {
        session_id: Some(session_id.to_string()),
        thread_key: Some(ThreadKey::new(&from_channel, &from_thread)),
    };
    c.info("bridge", &format!("disposition=ask covers=[{}]", ids.join(",")));
    // The gateway names this thread from the request too, if it has no name yet. Taken out of the
    // answer: it is for this Bridge, not the agent
    let mut out = out;
    let auto = out
        .as_object_mut()
        .and_then(|o| o.remove("auto_title"))
        .and_then(|v| serde_json::from_value::<crate::chat::AutoTitle>(v).ok());
    if let Some(t) = auto {
        let d = Disposition {
            kind: "title",
            channel_id: from_channel.clone(),
            thread_ts: Some(from_thread.clone()),
            message_ids: Vec::new(),
            session_id: session_id.to_string(),
            title: Some(bridge::TitleAsk::auto(&t)),
            body: None,
        };
        notify(dispo, d, &c).await;
    }
    // Posted: the ask answers the messages it was given, like a reply. Without ids it answers nothing
    // (an ask is not the end of the conversation the way a bare reply is)
    if !ids.is_empty() {
        let d = Disposition {
            kind: "ask",
            channel_id: from_channel,
            thread_ts: Some(from_thread),
            message_ids: ids,
            session_id: session_id.to_string(),
            title: None,
            body: None,
        };
        notify(dispo, d, &c).await;
    }
    Ok(out.to_string())
}

/// Validate all attachments **before posting**. The gate that posts nothing, not even the text,
/// if even one is unreadable or too large.
fn check_attachment_sizes(paths: &[String], max_bytes: u64) -> Result<(), String> {
    for p in paths {
        let meta = std::fs::metadata(p).map_err(|e| format!("file not found: {p} ({e})"))?;
        if meta.len() > max_bytes {
            return Err(format!(
                "file too large: {p} ({:.1}MB, max {}MB)",
                meta.len() as f64 / 1024.0 / 1024.0,
                max_bytes / 1024 / 1024
            ));
        }
    }
    Ok(())
}
/// Send a long body in pieces. Returns the ts of the **first** post (later pieces follow it).
/// The limit and split mode can be changed in access.json (`textChunkLimit` / `chunkMode`).
pub async fn post_chunked(
    slack: &dyn Chat,
    state_dir: &std::path::Path,
    channel: &str,
    text: &str,
    thread_ts: Option<&str>,
    markdown: bool,
) -> Result<String, String> {
    let a = bridge::Access::load(&crate::state_dir::StateDir::at(state_dir));
    let limit = a
        .text_chunk_limit
        .unwrap_or(slack::MAX_CHUNK_LIMIT)
        .clamp(1, slack::MAX_CHUNK_LIMIT);
    let mut first: Option<String> = None;
    // Splitting is the same for Markdown. A long table cut in the middle means the second post no longer starts as a table,
    // but sending it unsplit makes Slack reject the whole body — being cut beats being rejected
    for part in slack::chunk(text, limit, a.chunk_mode.as_deref() == Some("newline")) {
        let ts = if markdown {
            slack.post_markdown(channel, &part, thread_ts).await?
        } else {
            slack.post_message(channel, &part, thread_ts).await?
        };
        first.get_or_insert(ts);
    }
    first.ok_or_else(|| "nothing to post".to_string())
}

/// Run a tool the agent called. Failures are returned as strings and always logged too.
///
/// Dispositions (reply / react / no_reply / edit with message_ids) are **only logged and
/// sent to `dispo`** — clearing the ledger is done on the main side, which holds Threads
/// (the Slack action notifies; the Bridge tracks).
pub async fn execute_tool(
    slack: &dyn Chat,
    state_dir: &std::path::Path,
    session_id: &str,
    tool: &str,
    args: &serde_json::Value,
    dispo: &tokio::sync::mpsc::Sender<Disposition>,
) -> Result<String, String> {
    let ctx = LogCtx {
        session_id: Some(session_id.to_string()),
        thread_key: None,
    };
    let s = |k: &str| args[k].as_str().unwrap_or_default().to_string();
    let opt = |k: &str| args[k].as_str().map(str::to_string);
    // The inbound ids this covers. Empty is not an error (a reply goes through as UNSPECIFIED)
    let ids: Vec<String> = args["message_ids"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default();
    // Destination of the disposition log. Anything without a root falls into the session log
    let dctx = |root: Option<&str>| LogCtx {
        session_id: Some(session_id.to_string()),
        thread_key: root.map(|t| ThreadKey::new(&s("channel_id"), t)),
    };
    let out = match tool {
        "reply" => {
            let files: Vec<String> = args["files"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect()
                })
                .unwrap_or_default();
            let thread = opt("thread_ts");
            // Do not post to a thread whose root is gone. **Do not drop it silently** —
            // still cover the ledger, recording "decided not to send" rather than "lost"
            if let Some(t) = thread.as_deref()
                && !s("channel_id").starts_with('D')
                && slack.thread_root_gone(&s("channel_id"), t).await
            {
                let c = dctx(Some(t));
                c.info(
                    "bridge",
                    &format!(
                        "disposition=reply-suppressed thread={t} covers=[{}] \
                         (thread root deleted)",
                        ids.join(",")
                    ),
                );
                notify(
                    dispo,
                    Disposition {
                        kind: "reply",
                        channel_id: s("channel_id"),
                        thread_ts: thread.clone(),
                        message_ids: ids,
                        session_id: session_id.to_string(),
                        title: None,
                        body: None,
                    },
                    &c,
                )
                .await;
                return Ok("reply suppressed: the thread root was deleted".to_string());
            }
            // Attachments are validated **before** the text is posted — if even one
            // is rejected, the text is not posted either
            // What is left, after a person's `done`: say under it how to end the thread all the same
            let holds_done = crate::bridge::done_check::Holds::of(&args["holds_done"]);
            let text = match (holds_done, thread.as_deref()) {
                (Some(h), Some(t)) => {
                    let lang = crate::bridge::thread_lang::current(&s("channel_id"), t);
                    format!("{}\n\n{}", s("text").trim_end(), crate::i18n::with(lang, || crate::bridge::done_check::how_to_end_line(h)))
                }
                _ => s("text"),
            };
            let posted = match check_attachment_sizes(&files, slack::MAX_ATTACHMENT_BYTES) {
                Err(e) => Err(e),
                // Send a long body in pieces. Unsplit, Slack rejects the whole body
                Ok(()) => {
                    post_chunked(slack, 
                        state_dir,
                        &s("channel_id"),
                        &text,
                        thread.as_deref(),
                        // **Markdown is the default**. Back to mrkdwn only with `markdown: false`
                        args["markdown"].as_bool().unwrap_or(true),
                    )
                    .await
                }
            };
            async {
                let ts = posted?;
                // One file per call, in order.
                // If this fails, only the text remains — known, and there is no fallback
                let mut uploaded = Vec::new();
                for f in &files {
                    let path = std::path::Path::new(f);
                    let id = slack
                        .upload_file(&s("channel_id"), thread.as_deref(), path)
                        .await
                        .map_err(|e| format!("text posted but attachment upload failed: {e}"))?;
                    if !id.is_empty() {
                        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| id.clone());
                        uploaded.push(crate::chat::InboundFile { id, name });
                    }
                }
                // Cover only when the post succeeded — never clear the ledger with a reply Slack did not accept
                let c = dctx(thread.as_deref());
                c.info(
                    "bridge",
                    &format!(
                        "disposition=reply thread={} covers=[{}]{}",
                        thread.as_deref().unwrap_or("-"),
                        ids.join(","),
                        if ids.is_empty() { " (UNSPECIFIED)" } else { "" }
                    ),
                );
                let owner_todo = flag_arg(args, "owner_todo", &c);
                let (todo_answer, todo) = ToolAnswer::new();
                let d = Disposition {
                    kind: "reply",
                    channel_id: s("channel_id"),
                    thread_ts: thread.clone(),
                    message_ids: ids,
                    session_id: session_id.to_string(),
                    title: None,
                    body: Some(DispoBody {
                        text: s("text"),
                        ts: ts.clone(),
                        needs_human: args["needs_human"].as_bool().unwrap_or(false),
                        kind: reply_kind(&args),
                        owner_todo,
                        todo_answer,
                        holds_done,
                        files: uploaded,
                    }),
                };
                notify(dispo, d, &c).await;
                if !owner_todo {
                    return Ok(format!("posted ts={ts}"));
                }
                Ok(format!("posted ts={ts}\n{}", todo_outcome(todo, TODO_WAIT).await))
            }
            .await
        }
        "react" => {
            let (channel, message_ts, emoji) = (s("channel_id"), s("message_ts"), s("emoji"));
            match slack.add_reaction(&channel, &message_ts, &emoji).await {
                Err(e) => Err(e),
                Ok(()) => {
                    // react's args carry no thread. The ledger key is **the root at delivery**, so
                    // look it up with replies. Looked up by a reply's ts, the first entry
                    // is not necessarily the parent, so the root is **thread_ts, not that ts**.
                    // Outside a thread (no thread_ts), message_ts itself is the root
                    let root = match opt("thread_ts") {
                        Some(t) => Some(t),
                        None => match slack.replies(&channel, &message_ts, 1).await {
                            Ok(m) => Some(
                                m.first()
                                    .and_then(|f| f.thread_ts.clone())
                                    .unwrap_or_else(|| message_ts.clone()),
                            ),
                            // Only when the lookup fails is the root unknown — do not fire
                            Err(e) => {
                                let m = format!("react: thread-root lookup failed: {e}");
                                ctx.debug("bridge", &m);
                                None
                            }
                        },
                    };
                    let c = dctx(root.as_deref().or(Some(&message_ts)));
                    let m = format!("disposition=react message_ts={message_ts} emoji={emoji}");
                    c.info("bridge", &m);
                    match root {
                        Some(t) => {
                            let d = Disposition {
                                kind: "react",
                                channel_id: channel,
                                thread_ts: Some(t),
                                message_ids: vec![message_ts],
                                session_id: session_id.to_string(),
                                title: None,
                                body: None,
                            };
                            notify(dispo, d, &c).await;
                        }
                        // A different root would hit another thread's ledger — do not fire, leave it (best-effort)
                        None => c.debug(
                            "bridge",
                            &format!(
                                "react: thread root unknown for message_ts={message_ts} \
                                 — skipping disposition disarm (best-effort)"
                            ),
                        ),
                    }
                    Ok("reacted".to_string())
                }
            }
        }
        "edit_message" => {
            // Same default as reply. If "posting" an answer and "replacing it by edit" did not
            // look the same, the writer would have to learn when to use which
            let md = args["markdown"].as_bool().unwrap_or(true);
            let edited = if md {
                slack.update_markdown(&s("channel_id"), &s("message_ts"), &s("text"))
                    .await
            } else {
                slack.update_message(&s("channel_id"), &s("message_ts"), &s("text"))
                    .await
            };
            match edited {
                Err(e) => Err(e),
                Ok(()) => {
                    // Only edits with message_ids are an "answer". Without them it is a progress edit
                    // and the ledger is not touched
                    if !ids.is_empty() {
                        let thread = opt("thread_ts");
                        let c = dctx(thread.as_deref().or(ids.first().map(String::as_str)));
                        c.info(
                            "bridge",
                            &format!(
                                "disposition=edit thread={} covers=[{}]",
                                thread.as_deref().unwrap_or("-"),
                                ids.join(",")
                            ),
                        );
                        let d = Disposition {
                            kind: "edit",
                            channel_id: s("channel_id"),
                            thread_ts: thread,
                            message_ids: ids,
                            session_id: session_id.to_string(),
                            title: None,
                            body: Some(DispoBody {
                                text: s("text"),
                                ts: s("message_ts"),
                                needs_human: args["needs_human"].as_bool().unwrap_or(false),
                                kind: reply_kind(&args),
                                owner_todo: false,
                                todo_answer: ToolAnswer::default(),
                                holds_done: None,
                                files: Vec::new(),
                            }),
                        };
                        notify(dispo, d, &c).await;
                    }
                    Ok("edited".to_string())
                }
            }
        }
        "fetch_messages" => {
            let limit = args["limit"].as_u64().unwrap_or(20).min(100) as u16;
            let channel = s("channel");
            match opt("thread_ts") {
                Some(ts) => slack.replies(&channel, &ts, limit).await,
                None => slack.history(&channel, limit).await,
            }
            .map(|m| FetchedMsg::render_all(&m))
        }
        "download_attachment" => slack::download_attachment(slack, &s("file_id"), state_dir).await,
        "no_reply" => {
            // Nothing is shown in Slack. But silence is a disposition — record it and clear the ledger.
            let thread = opt("thread_ts");
            let c = dctx(thread.as_deref().or(ids.first().map(String::as_str)));
            c.info(
                "bridge",
                &format!(
                    "disposition=no_reply thread={} covers=[{}]{}",
                    thread.as_deref().unwrap_or("-"),
                    ids.join(","),
                    opt("reason")
                        .filter(|r| !r.is_empty())
                        .map(|r| format!(" reason={r}"))
                        .unwrap_or_default()
                ),
            );
            let d = Disposition {
                kind: "no_reply",
                channel_id: s("channel_id"),
                thread_ts: thread,
                message_ids: ids,
                session_id: session_id.to_string(),
                title: None,
                body: Some(DispoBody {
                    text: opt("reason").unwrap_or_default(),
                    ts: String::new(),
                    ..Default::default()
                }),
            };
            notify(dispo, d, &c).await;
            Ok("recorded — nothing posted".to_string())
        }
        "end_session" => {
            // The ending happens on the main side, after this turn's reply has landed. The thread
            // is looked up there from the session, so an agent can only end its own
            let done = match opt("outcome").as_deref() {
                Some("done") => true,
                Some("ended") => false,
                other => return Err(format!("outcome must be done or ended, not {}", other.unwrap_or("missing"))),
            };
            let c = dctx(None);
            c.info("bridge", &format!("disposition=end_session outcome={}{} covers=[{}]", if done { "done" } else { "ended" }, if flag_arg(args, "close_anyway", &c) { " (the person said to end it anyway)" } else { "" }, ids.join(",")));
            let d = Disposition {
                kind: if done { "end_done" } else { "end" },
                channel_id: String::new(),
                thread_ts: None,
                message_ids: ids.clone(),
                session_id: session_id.to_string(),
                title: None,
                body: None,
            };
            notify(dispo, d, &c).await;
            Ok(format!(
                "this session ends once your turn is over{}. Do not write anything more",
                if done { " and the thread is marked done" } else { "" }
            ))
        }
        "set_thread_title" => {
            // The rename happens on the main side (it holds Threads, so it knows whether a person
            // already named this thread). Nothing is posted to Slack from here. Missing channel and
            // thread are taken from the caller's own session there. The call waits for the outcome
            // so the agent hears whether the name took
            let thread = opt("thread_ts").filter(|t| !t.is_empty());
            let c = dctx(thread.as_deref());
            let title = s("title");
            c.info("bridge", &format!("disposition=title thread={} title=\"{title}\"", thread.as_deref().unwrap_or("-")));
            let (answer, outcome) = bridge::ToolAnswer::new();
            let d = Disposition {
                kind: "title",
                channel_id: s("channel_id"),
                thread_ts: thread,
                message_ids: Vec::new(),
                session_id: session_id.to_string(),
                title: Some(bridge::TitleAsk { name: title, answer, auto: None }),
                body: None,
            };
            notify(dispo, d, &c).await;
            title_outcome(outcome, TITLE_WAIT).await
        }
        other => Err(format!("unknown tool: {other}")),
    };
    match out {
        Ok(v) => {
            ctx.info("tools", &format!("{tool} ok"));
            Ok(v)
        }
        Err(e) => {
            ctx.error("tools", &format!("{tool} failed: {e}"));
            Err(e)
        }
    }
}

/// The text an edit wrote, masked: the board draws its diff from this input, and a value written
/// to `.env` would otherwise show in the thread as it is. Only the strings the diff reads are touched.
fn redacted_edit_input(name: &str, input: &serde_json::Value) -> serde_json::Value {
    use crate::bridge::activity::redact;
    let mut input = input.clone();
    if !slack::sticky::EDIT_TOOLS.contains(&name) {
        return input;
    }
    let mask = |v: &mut serde_json::Value, field: &str| {
        if let Some(t) = v[field].as_str() {
            v[field] = serde_json::Value::String(redact(t));
        }
    };
    for field in ["old_string", "new_string", "content"] {
        mask(&mut input, field);
    }
    if let Some(edits) = input["edits"].as_array_mut() {
        for e in edits {
            mask(e, "old_string");
            mask(e, "new_string");
        }
    }
    input
}

#[cfg(test)]
pub(crate) mod tests {

    #[test]
    fn a_tool_is_named_by_what_it_does() {
        use crate::i18n::{with, Lang};
        let ja = |t: &str| with(Lang::Ja, || super::tool_in_words(t));
        assert_eq!(ja("mcp__claude_ai_Plaud__authenticate").as_deref(), Some("Plaud へのサインイン"));
        assert_eq!(ja("mcp__claude_ai_Google_Drive__search").as_deref(), Some("Google Drive の接続を使った操作"));
        assert_eq!(ja("Bash").as_deref(), Some("コマンドの実行"));
        assert_eq!(ja("mcp__agentgw__reply"), None);
        assert_eq!(ja("SomethingNew"), None);
        for lang in [Lang::Ja, Lang::En] {
            let text = with(lang, || super::owner_wait_text("U1", 61, "01:12 JST".into(), false, "mcp__claude_ai_Plaud__authenticate"));
            println!("COPY {text}");
            assert!(!text.contains("mcp__"), "{text}");
            let wait = with(lang, || super::owner_wait_text("U1", 61, "01:12 JST".into(), true, ""));
            println!("COPY {wait}");
        }
    }

    #[test]
    fn only_work_that_goes_on_after_the_turn_counts_as_waiting() {
        use super::outlives_turn;
        let bg = serde_json::json!({"command": "cargo dist", "run_in_background": true});
        let fg = serde_json::json!({"command": "cargo dist"});
        assert!(outlives_turn("Bash", &bg) && outlives_turn("Agent", &bg));
        assert!(!outlives_turn("Bash", &fg) && !outlives_turn("Agent", &fg));
        assert!(outlives_turn("Monitor", &fg) && outlives_turn("ScheduleWakeup", &fg));
        assert!(outlives_turn("mcp__agentgw__ask_channel", &fg));
        assert!(!outlives_turn("mcp__agentgw__reply", &fg) && !outlives_turn("Read", &fg));
    }

    #[test]
    fn a_reply_kind_is_one_of_three_or_none() {
        let k = |v: serde_json::Value| super::reply_kind(&serde_json::json!({ "kind": v }));
        assert_eq!(k("progress".into()), "progress");
        assert_eq!(k(" Question ".into()), "question");
        assert_eq!(k("done".into()), "done");
        assert_eq!(k("interim".into()), "", "unknown is read as done");
        assert_eq!(super::reply_kind(&serde_json::json!({})), "");
    }

    #[test]
    fn a_flag_takes_a_bool_or_the_string_an_old_tool_list_sends() {
        let ctx = crate::log::LogCtx::default();
        let f = |v: serde_json::Value| super::flag_arg(&serde_json::json!({ "owner_todo": v }), "owner_todo", &ctx);
        assert!(f(true.into()));
        assert!(f("true".into()), "an agent with an old tool list sends the string");
        assert!(f(" True ".into()));
        assert!(!f(false.into()) && !f("false".into()));
        assert!(!f("yes".into()) && !f(1.into()), "anything else is no (and logged)");
        assert!(!super::flag_arg(&serde_json::json!({}), "owner_todo", &ctx));
    }

    fn q(multi: bool) -> crate::agent::Question {
        crate::agent::Question {
            title: "?".into(),
            header: "H".into(),
            options: vec!["A".into(), "B".into(), "C".into()],
            details: vec![String::new(); 3],
            multi,
        }
    }

    /// What Slack sends with Submit, read into answers — ticks sorted, words over a pick, and the
    /// first unanswered question named rather than typed into the dialog half done.
    #[test]
    fn answers_are_read_from_the_forms_state() {
        use crate::agent::Answer;
        let qs = [q(false), q(true), q(false)];
        let state = serde_json::json!({"values": {
            "q0": {"qa0": {"type": "radio_buttons", "selected_option": {"value": "2"}}},
            "q1": {"qa1": {"type": "checkboxes", "selected_options": [{"value": "2"}, {"value": "0"}]}},
            "q2": {"qa2": {"type": "radio_buttons", "selected_option": {"value": "1"}}},
            "t2": {"ta2": {"type": "plain_text_input", "value": "  my own words "}},
        }});
        assert_eq!(
            answers_from_state(&qs, &state),
            Ok(vec![Answer::Pick(2), Answer::Picks(vec![0, 2]), Answer::Text("my own words".into())])
        );
        let half = serde_json::json!({"values": {
            "q0": {"qa0": {"type": "radio_buttons", "selected_option": {"value": "0"}}},
            "q1": {"qa1": {"type": "checkboxes", "selected_options": []}},
        }});
        assert_eq!(answers_from_state(&qs, &half), Err(1));
    }
    use super::*;
    use crate::chat::fake::FakeChat;

    /// One wall-clock time. The date isn't what the tests are about, so make it writable in one line.
    fn wc(year: i32, month: u32, day: u32, hour: u32, minute: u32) -> WallClock {
        WallClock::new(year, month, day, hour, minute).expect("valid wall clock")
    }

    /// Classification is **substring, case-insensitive**. Anything not in the table and empty both fall to the retry class,
    /// and the raw keyword stays in the wording (it's the only clue, so don't hide it).
    #[test]
    fn turn_failure_classifies_and_speaks() {
        use TurnFailureClass::*;
        let (k, t) = TurnFailureClass::of("API Error: rate_limit_error");
        assert_eq!(k, Retry);
        assert!(t.contains("Claude is busy"), "{t}");

        let (k, t) = TurnFailureClass::of("BILLING_ERROR");
        assert_eq!(k, TellUser);
        assert!(t.contains("billing problem"), "{t}");

        let (k, t) = TurnFailureClass::of("unknown");
        assert_eq!(k, Retry);
        assert_eq!(t, "No reply was written (`unknown`). Send it again.");

        // "Type arrived empty", as happened on a real machine — don't swallow it; say it with keyword-less wording
        let (k, t) = TurnFailureClass::of("");
        assert_eq!(k, Retry);
        assert_eq!(t, "No reply was written. Send it again.");
    }

    /// The Owner's zone comes from their Slack profile and is kept for the next start-up; a Slack that
    /// does not answer changes nothing.
    #[tokio::test]
    async fn the_owners_zone_is_asked_of_slack_and_kept() {
        use crate::chat::{UserBrief, fake::FakeChat};
        let tmp = std::env::temp_dir().join(format!("agentgw-owner-tz-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let dir = crate::state_dir::StateDir::at(&tmp);
        let _one = crate::clock::OWNER_ZONE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut chat = FakeChat::in_channels(&[]);
        chat.users = vec![UserBrief {
            id: "U_OWNER".into(),
            name: "owner".into(),
            is_bot: false,
            deleted: false,
            tz: Some("Asia/Tokyo".into()),
        }];
        // Unknown user: Slack did not answer, nothing is kept
        assert!(!refresh_owner_zone(&chat, "U_NOBODY", &dir).await);
        assert!(!tmp.join(OWNER_ZONE_FILE).exists());
        assert!(refresh_owner_zone(&chat, "U_OWNER", &dir).await);
        assert_eq!(std::fs::read_to_string(tmp.join(OWNER_ZONE_FILE)).unwrap(), "Asia/Tokyo\n");
        assert_eq!(crate::clock::zone_label(), "Asia/Tokyo");
        // The Owner travels: the next ask follows them, and the kept value with it
        chat.users[0].tz = Some("America/New_York".into());
        assert!(refresh_owner_zone(&chat, "U_OWNER", &dir).await);
        assert_eq!(crate::clock::zone_label(), "America/New_York");
        assert_eq!(std::fs::read_to_string(tmp.join(OWNER_ZONE_FILE)).unwrap(), "America/New_York\n");
        // Slack stops answering: the zone known stays
        assert!(!refresh_owner_zone(&chat, "U_GONE", &dir).await);
        assert_eq!(crate::clock::zone_label(), "America/New_York");
        // A restart without Slack: the kept value is used
        crate::clock::set_owner_zone("Asia/Tokyo");
        load_owner_zone(&dir);
        assert_eq!(crate::clock::zone_label(), "America/New_York");
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn format_limit_reply_names_the_reset_time() {
        let tokyo = tokyo_wall;
        // Measured values (checked with Python zoneinfo): epoch ms → Asia/Tokyo wall clock
        let out = limited_notice_at(tokyo(1_782_635_400_000), "JST"); // 2026-06-28 17:30 JST
        assert_eq!(
            out,
            "⏸️ You've reached your Claude Code usage limit. New requests are paused until it comes back around 6/28 17:30 JST; send yours again after that."
        );
        // An example where minutes are zero-padded
        let out = limited_notice_at(tokyo(1_785_283_500_000), "JST"); // 2026-07-29 09:05 JST
        assert!(out.contains("7/29 09:05 JST"), "{out}");
    }

    /// The notice of 2026-11-29 said `11/28 18:09 (Asia/Tokyo)` for a reset at 18:09 UTC.
    /// From the record a host on UTC writes to the notice, the time is Tokyo's and says so.
    #[test]
    fn limit_notice_from_a_utc_record_is_in_the_shown_zone() {
        let now = 1_795_881_900_000u64; // 2026-11-28T16:05:00Z (01:05 JST)
        for text in ["You've hit your 5-hour limit · resets 6:09pm (UTC)", "resets Nov 28, 6:09pm (UTC)"] {
            let reset = WallClock::parse_reset_epoch_in(text, now, 0).unwrap();
            assert_eq!(
                limited_notice_at(tokyo_wall(reset), "JST"),
                "⏸️ You've reached your Claude Code usage limit. New requests are paused until it comes back around 11/29 03:09 JST; send yours again after that.",
                "{text}"
            );
        }
    }

    /// The same reset shown to an Owner whose zone is another (New York, -5:00 in November).
    #[test]
    fn limit_notice_in_another_shown_zone() {
        let reset = WallClock::parse_reset_epoch_in("resets 6:09pm (UTC)", 1_795_881_900_000, 0).unwrap();
        assert_eq!(
            limited_notice_at(WallClock::at_offset(reset, -5 * 3_600_000), "EST"),
            "⏸️ You've reached your Claude Code usage limit. New requests are paused until it comes back around 11/28 13:09 EST; send yours again after that."
        );
    }

    /// Epoch ms → the wall clock in Tokyo (+9:00), for tests that pin the host's zone.
    fn tokyo_wall(ms: u64) -> WallClock {
        WallClock::tokyo(ms)
    }

    fn sample_now() -> WallClock {
        wc(2026, 7, 29, 13, 0)
    }

    #[test]
    fn project_usage_not_enough_data_below_threshold() {
        let now = wc(2026, 7, 29, 10, 0);
        let reset = wc(2026, 7, 29, 15, 0);
        let p = UsageProjection::of(3.0, &reset, &now, 300); // pct<5% → enough_data=false
        assert!(!p.enough_data);
        // Also not taken when the whole window hasn't elapsed (reset exactly one window ahead)
        assert!(!UsageProjection::of(40.0, &reset, &now, 300).enough_data);
    }

    /// A 12-hour time (`4:30pm`, `2:27 am`) left in a text people see.
    pub(crate) fn has_am_pm(text: &str) -> bool {
        let t = text.to_ascii_lowercase();
        ["am", "pm"].iter().any(|m| {
            t.match_indices(m).any(|(i, _)| {
                let before = t[..i].trim_end();
                let after = t[i + 2..].chars().next();
                before.ends_with(|c: char| c.is_ascii_digit()) && !after.is_some_and(|c| c.is_ascii_alphanumeric())
            })
        })
    }

    #[test]
    fn usage_warnings_name_the_limit_and_write_japanese_times_with_the_zone() {
        crate::clock::set_owner_zone("Asia/Tokyo");
        let week = UsageWarning {
            label: "Current week (all models)".into(),
            pct: 85,
            reset: "Dec 8, 3pm (Asia/Tokyo)".into(),
            projected_hit: WallClock::new(2026, 12, 7, 21, 0),
        };
        let now = 1_796_400_000_000; // 2026-12-05
        let ja = crate::i18n::with(crate::i18n::Lang::Ja, || usage_warning_notice(std::slice::from_ref(&week), now));
        let mut lines = ja.lines();
        assert_eq!(lines.next(), Some("⚠️ 利用上限が近づいています — 週の上限の *85%* を使用"));
        let reset = lines.next().unwrap();
        assert_eq!(reset, "12/8 15:00 JST にリセットされます", "{ja}");
        let pace = lines.next().unwrap();
        assert!(pace.starts_with("このペースだと 12/7 21:00 ") && pace.ends_with(" ごろに上限に達します。"), "{ja}");
        let en = crate::i18n::with(crate::i18n::Lang::En, || usage_warning_notice(std::slice::from_ref(&week), now));
        assert!(en.starts_with("⚠️ You're close to your usage limit — weekly limit *85% used*\nResets 12/8 15:00 JST\n"), "{en}");
        assert!(en.contains("\nAt this pace you'll hit the limit around 12/7 21:00 JST."), "{en}");
        for text in [&ja, &en] {
            assert!(!has_am_pm(text), "24-hour times only: {text}");
        }

        let other = UsageWarning { label: "Current week (Sonnet only)".into(), pct: 90, reset: String::new(), projected_hit: None };
        let ja = crate::i18n::with(crate::i18n::Lang::Ja, || usage_warning_notice(std::slice::from_ref(&other), now));
        assert_eq!(ja, "⚠️ 利用上限が近づいています — 週の上限(Sonnet だけ)の *90%* を使用");

        let session = UsageWarning { label: "Current session".into(), pct: 82, reset: String::new(), projected_hit: None };
        let both = crate::i18n::with(crate::i18n::Lang::En, || usage_warning_notice(&[session, other], now));
        assert_eq!(
            both,
            "⚠️ You're close to your usage limit\n5-hour limit *82% used*\nWeekly limit (Sonnet only) *90% used*"
        );
    }

    #[test]
    fn project_usage_at_risk_when_burn_rate_outpaces_reset() {
        let now = sample_now();
        let reset = wc(2026, 7, 29, 17, 30);
        // Elapsed 300-270=30 min with 40% used → burn=1.333%/min → remaining 60% ÷ 1.333 = hit in 45 min
        // Runs out sooner than the 270 min until reset → at_risk
        let p = UsageProjection::of(40.0, &reset, &now, 300);
        assert!(p.enough_data);
        assert!(p.at_risk);
        assert_eq!(p.projected_hit, Some(wc(2026, 7, 29, 13, 45)));
        // The weekly window (10080 min) has a long elapsed time and a gentle burn, so the same % may not run out
        let week_reset = wc(2026, 8, 3, 9, 0);
        let w = UsageProjection::of(20.0, &week_reset, &now, UsageProjection::WEEK_MINUTES);
        assert!(w.enough_data);
        assert!(!w.at_risk);
    }

    // ── the agent's MCP tools ──

    /// Everything needed to call execute_tool (with a receiver for dispositions).
    fn harness() -> (
        FakeChat,
        std::path::PathBuf,
        tokio::sync::mpsc::Sender<Disposition>,
        tokio::sync::mpsc::Receiver<Disposition>,
    ) {
        let (tx, rx) = tokio::sync::mpsc::channel(8);
        // Assumes the root is alive (suppression for deleted threads has its own test)
        (
            FakeChat::with_live_root(),
            std::path::PathBuf::from("/tmp"),
            tx,
            rx,
        )
    }

    #[test]
    fn oversized_or_missing_attachment_is_rejected() {
        let path = std::env::temp_dir().join(format!("sc-size-{}.bin", std::process::id()));
        std::fs::write(&path, vec![0u8; 10]).unwrap();
        let paths = vec![path.to_string_lossy().to_string()];
        let err = check_attachment_sizes(&paths, 5).unwrap_err();
        let ok = check_attachment_sizes(&paths, slack::MAX_ATTACHMENT_BYTES);
        let _ = std::fs::remove_file(&path);
        assert!(err.contains("too large"), "{err}");
        assert!(ok.is_ok());
        assert!(
            check_attachment_sizes(&["/nonexistent/nope.bin".to_string()], 5).is_err()
        );
    }

    /// **Standard Markdown is the default**. `**bold**` and tables that an LLM writes naturally render as is.
    #[tokio::test]
    async fn reply_defaults_to_standard_markdown() {
        let (api, dir, tx, _rx) = harness();
        execute_tool(
                &api,
            &dir,
            "sid-1",
            "reply",
            &serde_json::json!({"channel_id": "C1", "text": "# 見出し"}),
            &tx,
        )
        .await
        .unwrap();
        assert!(
            api.calls()
                .iter()
                .any(|c| c.starts_with("post_md C1")),
            "{:?}",
            api.calls()
        );
    }

    /// The way back to legacy mrkdwn stays (for text deliberately written with `*bold*`).
    #[tokio::test]
    async fn reply_can_fall_back_to_mrkdwn() {
        let (api, dir, tx, _rx) = harness();
        execute_tool(
                &api,
            &dir,
            "sid-1",
            "reply",
            &serde_json::json!({"channel_id": "C1", "text": "*太字*", "markdown": false}),
            &tx,
        )
        .await
        .unwrap();
        assert!(
            api.calls().iter().any(|c| c.starts_with("post C1")),
            "{:?}",
            api.calls()
        );
        assert!(!api.calls().iter().any(|c| c.starts_with("post_md")));
    }

    /// `edit_message` has the same default — if posts and edits looked different, the writer would have to learn which to use.
    #[tokio::test]
    async fn edit_message_defaults_to_standard_markdown_too() {
        let (api, dir, tx, _rx) = harness();
        execute_tool(
                &api,
            &dir,
            "sid-1",
            "edit_message",
            &serde_json::json!({"channel_id": "C1", "message_ts": "1.0", "text": "## 答え"}),
            &tx,
        )
        .await
        .unwrap();
        assert!(
            api.calls()
                .iter()
                .any(|c| c.starts_with("update_md C1")),
            "{:?}",
            api.calls()
        );
    }

    /// A state dir whose threads.json says session `sid` runs thread C1/1.0.
    fn dir_with_session(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("agentgw-asktool-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sd = crate::state_dir::StateDir::at(dir.clone());
        let mut t = crate::bridge::state::Threads::load(&sd);
        t.upsert("1.0", crate::bridge::state::ThreadEntry {
            agent_id: Some("sid".into()),
            channel_id: Some("C1".into()),
            ..Default::default()
        });
        t.save().unwrap();
        dir
    }

    /// A gateway that answers every request with `answer`, and the requests it saw.
    fn answering(answer: Result<serde_json::Value, String>) -> (crate::bridge::machine::GatewayAsk, std::sync::Arc<std::sync::Mutex<Vec<crate::bridge::gateway::link::LinkFrame>>>) {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let ask = crate::bridge::machine::GatewayAsk::new(tx);
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let (a2, s2) = (ask.clone(), seen.clone());
        tokio::spawn(async move {
            while let Some(f) = rx.recv().await {
                let id = match &f {
                    crate::bridge::gateway::link::LinkFrame::AskChannel { req_id, .. }
                    | crate::bridge::gateway::link::LinkFrame::ListChannels { req_id, .. }
                    | crate::bridge::gateway::link::LinkFrame::SetChannelInfo { req_id, .. }
                    | crate::bridge::gateway::link::LinkFrame::CreateChannel { req_id, .. }
                    | crate::bridge::gateway::link::LinkFrame::JoinChannel { req_id, .. }
                    | crate::bridge::gateway::link::LinkFrame::InviteToChannel { req_id, .. } => req_id.clone(),
                    _ => continue,
                };
                s2.lock().unwrap().push(f);
                a2.answer(&id, answer.clone());
            }
        });
        (ask, seen)
    }

    #[tokio::test]
    async fn ask_channel_without_a_gateway_says_so_and_posts_nothing() {
        let (api, _dir, tx, mut rx) = harness();
        let dir = dir_with_session("nogw");
        let args = serde_json::json!({"channel_id": "C2", "text": "hi"});
        let e = execute_ask_tool(&api, &dir, "sid", "ask_channel", &args, None, &tx).await.unwrap_err();
        assert!(e.contains("gateway"), "{e}");
        assert!(api.calls().is_empty());
        assert!(rx.try_recv().is_err());
    }

    #[tokio::test]
    async fn ask_channel_names_the_calling_thread_and_covers_ids_only_when_posted() {
        let (api, _dir, tx, mut rx) = harness();
        let dir = dir_with_session("covers");
        let args = serde_json::json!({"channel_id": "C2", "text": "check", "message_ids": ["1.5"]});
        let (refusing, _) = answering(Err("this exchange has ended; ask again in a new thread".into()));
        assert!(execute_ask_tool(&api, &dir, "sid", "ask_channel", &args, Some(&refusing), &tx).await.is_err());
        assert!(rx.try_recv().is_err(), "a refusal answers nothing");
        let (ok, seen) = answering(Ok(serde_json::json!({"thread_ts": "2.1", "status": "delivered"})));
        let out = execute_ask_tool(&api, &dir, "sid", "ask_channel", &args, Some(&ok), &tx).await.unwrap();
        assert!(out.contains("2.1"), "{out}");
        match &seen.lock().unwrap()[0] {
            crate::bridge::gateway::link::LinkFrame::AskChannel { from_channel, from_thread, to_channel, .. } => {
                assert_eq!((from_channel.as_str(), from_thread.as_str(), to_channel.as_str()), ("C1", "1.0", "C2"));
            }
            other => panic!("{other:?}"),
        }
        let d = rx.try_recv().expect("the ask answers the message it was given");
        assert_eq!((d.kind, d.message_ids.clone()), ("ask", vec!["1.5".to_string()]));
    }

    #[tokio::test]
    async fn list_channels_asks_the_gateway() {
        let (api, _dir, tx, _rx) = harness();
        let dir = dir_with_session("list");
        let (gw, _) = answering(Ok(serde_json::json!({"channels": [{"id": "C2"}]})));
        let out = execute_ask_tool(&api, &dir, "sid", "list_channels", &serde_json::json!({}), Some(&gw), &tx).await.unwrap();
        assert!(out.contains("C2"), "{out}");
    }

    #[tokio::test]
    async fn set_channel_info_asks_the_gateway() {
        let (api, _dir, tx, _rx) = harness();
        let dir = dir_with_session("setinfo");
        let (gw, seen) = answering(Ok(serde_json::json!({"id": "C2", "topic": "role=cos"})));
        let args = serde_json::json!({"channel_id": "C2", "topic": "role=cos"});
        let out = execute_ask_tool(&api, &dir, "sid", "set_channel_info", &args, Some(&gw), &tx).await.unwrap();
        assert!(out.contains("role=cos"), "{out}");
        match seen.lock().unwrap().first() {
            Some(crate::bridge::gateway::link::LinkFrame::SetChannelInfo { channel_id, topic, purpose, .. }) => {
                assert_eq!((channel_id.as_str(), topic.as_deref(), purpose.as_deref()), ("C2", Some("role=cos"), None));
            }
            other => panic!("{other:?}"),
        }
        let none = serde_json::json!({"channel_id": "C2"});
        let err = execute_ask_tool(&api, &dir, "sid", "set_channel_info", &none, Some(&gw), &tx).await.unwrap_err();
        assert!(err.contains("topic, purpose"), "{err}");
    }

    #[tokio::test]
    async fn create_and_join_channel_ask_the_gateway() {
        use crate::bridge::gateway::link::LinkFrame;
        let (api, _dir, tx, _rx) = harness();
        let dir = dir_with_session("create");
        let (gw, seen) = answering(Ok(serde_json::json!({"id": "C9"})));
        let args = serde_json::json!({"name": "home-lead", "topic": "role=lead"});
        execute_ask_tool(&api, &dir, "sid", "create_channel", &args, Some(&gw), &tx).await.unwrap();
        execute_ask_tool(&api, &dir, "sid", "join_channel", &serde_json::json!({"channel_id": "C9"}), Some(&gw), &tx).await.unwrap();
        let seen = seen.lock().unwrap().clone();
        assert!(matches!(&seen[0], LinkFrame::CreateChannel { name, topic: Some(t), purpose: None, .. } if name == "home-lead" && t == "role=lead"), "{seen:?}");
        assert!(matches!(&seen[1], LinkFrame::JoinChannel { channel_id, .. } if channel_id == "C9"), "{seen:?}");
        let err = execute_ask_tool(&api, &dir, "sid", "create_channel", &serde_json::json!({}), Some(&gw), &tx).await.unwrap_err();
        assert!(err.contains("name"), "{err}");
    }

    #[tokio::test]
    async fn invite_to_channel_asks_the_gateway() {
        use crate::bridge::gateway::link::LinkFrame;
        let (api, _dir, tx, _rx) = harness();
        let dir = dir_with_session("invite");
        let (gw, seen) = answering(Ok(serde_json::json!({"invited": [{"id": "U9"}]})));
        let args = serde_json::json!({"channel_id": "C2", "users": ["Linear", "U9"]});
        execute_ask_tool(&api, &dir, "sid", "invite_to_channel", &args, Some(&gw), &tx).await.unwrap();
        // A single name not in an array still goes through
        let one = serde_json::json!({"channel_id": "C2", "users": "Linear"});
        execute_ask_tool(&api, &dir, "sid", "invite_to_channel", &one, Some(&gw), &tx).await.unwrap();
        let got = seen.lock().unwrap().clone();
        assert!(matches!(&got[0], LinkFrame::InviteToChannel { channel_id, users, .. } if channel_id == "C2" && users == &["Linear", "U9"]), "{got:?}");
        assert!(matches!(&got[1], LinkFrame::InviteToChannel { users, .. } if users == &["Linear"]), "{got:?}");
        let none = serde_json::json!({"channel_id": "C2", "users": []});
        assert!(execute_ask_tool(&api, &dir, "sid", "invite_to_channel", &none, Some(&gw), &tx).await.unwrap_err().contains("users"));
        assert_eq!(seen.lock().unwrap().len(), 2, "a refused call asks nothing");
    }

    #[tokio::test]
    async fn reply_with_files_uploads_after_posting_text() {
        let (api, dir, tx, mut rx) = harness();
        let path = std::env::temp_dir().join(format!("sc-reply-{}.txt", std::process::id()));
        std::fs::write(&path, b"x").unwrap();
        let args = serde_json::json!({
            "channel_id": "C1", "text": "hi", "thread_ts": "1.0",
            "files": [path.to_string_lossy()],
        });
        let out = execute_tool(&api, &dir, "sid", "reply", &args, &tx)
            .await
            .unwrap();
        let _ = std::fs::remove_file(&path);
        assert!(out.starts_with("posted ts="), "{out}");
        let calls = api.calls();
        let post = calls
            .iter()
            .position(|c| c.starts_with("post"))
            .unwrap();
        let upload = calls
            .iter()
            .position(|c| c.starts_with("upload "))
            .unwrap();
        assert!(
            post < upload,
            "text must post before file upload: {calls:?}"
        );
        assert!(
            calls
                .iter()
                .any(|c| c.starts_with("upload C1 1.0 ")),
            "{calls:?}"
        );
        // The uploaded file goes with the answer, for the thread that asked
        let d = rx.try_recv().expect("a disposition");
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        assert_eq!(d.body.unwrap().files, vec![crate::chat::InboundFile { id: format!("F_{name}"), name }]);
    }

    /// `holds_done`: agentgw adds the line saying how to end the thread all the same — under the post
    /// only, the thread that asked gets the agent's own words.
    #[tokio::test]
    async fn a_reply_that_holds_a_done_says_how_to_end_the_thread_anyway() {
        use crate::bridge::done_check::Holds;
        for (flag, holds, line) in [
            (serde_json::json!("ends"), Holds::Ends, "To end this thread anyway, write `done` again."),
            (serde_json::json!("did_it"), Holds::DidIt, "When you have done your part, write `done`. To end this thread anyway, write \"end it anyway\"."),
            (serde_json::json!(true), Holds::DidIt, "When you have done your part"),
        ] {
            let (api, dir, tx, mut rx) = harness();
            let args = serde_json::json!({"channel_id": "C1", "text": "The names are not in yet.", "thread_ts": "1.0", "holds_done": flag});
            execute_tool(&api, &dir, "sid", "reply", &args, &tx).await.unwrap();
            let posted = api.calls().join("\n");
            assert!(posted.contains(&format!("The names are not in yet.\n\n{line}")), "{posted}");
            let body = rx.try_recv().expect("a disposition").body.unwrap();
            assert!(body.holds_done == Some(holds) && body.text == "The names are not in yet.", "{body:?}");
        }
    }

    /// Validation comes before posting the text — if even one is unreadable, **nothing** is posted.
    #[tokio::test]
    async fn reply_with_unreadable_file_posts_nothing() {
        let (api, dir, tx, mut rx) = harness();
        let args = serde_json::json!({
            "channel_id": "C1", "text": "hi", "files": ["/nonexistent/nope.bin"],
        });
        assert!(
            execute_tool(&api, &dir, "sid", "reply", &args, &tx)
                .await
                .is_err()
        );
        assert!(api.calls().is_empty(), "{:?}", api.calls());
        assert!(
            rx.try_recv().is_err(),
            "a refused reply disposes of nothing"
        );
    }

    /// Do not post to a thread whose root is gone. **Do not drop it silently** — still cover the ledger.
    #[tokio::test]
    async fn a_reply_into_a_deleted_thread_is_suppressed_but_still_disposes() {
        let (mut api, dir, tx, mut rx) = harness();
        api.gone_roots = vec!["1.0".into()].into();
        let out = execute_tool(
                &api,
                &dir,
                "sid-1",
                "reply",
                &serde_json::json!({
                    "channel_id": "C1", "text": "hi", "thread_ts": "1.0",
                    "message_ids": ["1.1"],
                }),
                &tx,
            )
            .await
            .unwrap();
        assert!(out.contains("suppressed"), "{out}");
        assert!(!api.calls().iter().any(|c| c.starts_with("post")), "投稿はしない");
        let d = rx.try_recv().unwrap();
        assert_eq!(d.kind, "reply", "台帳は覆う(未応答のまま残さない)");
        assert_eq!(d.message_ids, vec!["1.1"]);
    }

    #[tokio::test]
    async fn reply_posts_to_the_thread() {
        let (api, dir, tx, mut rx) = harness();
        let out = execute_tool(
                &api,
                &dir,
                "sid-1",
                "reply",
                &serde_json::json!({"channel_id": "C1", "text": "hi", "thread_ts": "1.0"}),
                &tx,
            )
            .await
            .unwrap();
        assert!(out.contains("9.0"), "{out}");
        assert_eq!(api.calls(), vec!["post_md C1 1.0 hi"]);
        // **Send** even with empty ids — deciding "empty = the whole thread is done" is the job of main, which holds the ledger
        assert!(rx.try_recv().unwrap().message_ids.is_empty());
    }

    #[tokio::test]
    async fn unknown_tool_is_an_error() {
        let (api, dir, tx, _rx) = harness();
        let out = execute_tool(&api, &dir, "sid-1", "nope", &serde_json::json!({}), &tx)
            .await;
        assert!(out.is_err());
    }

    #[tokio::test]
    async fn reply_emits_disposition_with_covers() {
        let (api, dir, tx, mut rx) = harness();
        let args = serde_json::json!({"channel_id": "C1", "text": "hi", "thread_ts": "1.0",
            "message_ids": ["1.1", "1.2"]});
        execute_tool(&api, &dir, "sid", "reply", &args, &tx)
            .await
            .unwrap();
        let d = rx.try_recv().unwrap();
        assert_eq!((d.kind, d.message_ids.len()), ("reply", 2));
        assert_eq!(d.thread_ts.as_deref(), Some("1.0"));
    }

    #[tokio::test]
    async fn a_failed_post_disposes_of_nothing() {
        let (_, dir, tx, mut rx) = harness();
        let api = FakeChat::failing();
        let args = serde_json::json!({"channel_id": "C1", "text": "hi", "message_ids": ["1.1"]});
        assert!(
            execute_tool(&api, &dir, "sid", "reply", &args, &tx)
                .await
                .is_err()
        );
        assert!(
            rx.try_recv().is_err(),
            "Slack が受けていない返信で台帳を消してはいけない"
        );
    }

    #[tokio::test]
    async fn no_reply_emits_disposition_and_posts_nothing() {
        let (api, dir, tx, mut rx) = harness();
        let args =
            serde_json::json!({"channel_id": "C1", "message_ids": ["1.1"], "thread_ts": "1.0"});
        execute_tool(&api, &dir, "sid", "no_reply", &args, &tx)
            .await
            .unwrap();
        assert!(api.calls().is_empty()); // nothing shown in Slack
        assert_eq!(rx.try_recv().unwrap().kind, "no_reply");
    }

    #[tokio::test]
    async fn edit_without_ids_is_not_a_disposition() {
        let (api, dir, tx, mut rx) = harness();
        let args = serde_json::json!({"channel_id": "C1", "message_ts": "9.9", "text": "v2"});
        execute_tool(&api, &dir, "sid", "edit_message", &args, &tx)
            .await
            .unwrap();
        assert!(rx.try_recv().is_err()); // a progress edit does not touch the ledger
    }

    #[tokio::test]
    async fn edit_with_ids_covers_them() {
        let (api, dir, tx, mut rx) = harness();
        let args = serde_json::json!({"channel_id": "C1", "message_ts": "9.9", "text": "v2",
            "thread_ts": "1.0", "message_ids": ["1.1"]});
        execute_tool(&api, &dir, "sid", "edit_message", &args, &tx)
            .await
            .unwrap();
        let d = rx.try_recv().unwrap();
        assert_eq!((d.kind, d.thread_ts.as_deref()), ("edit", Some("1.0")));
    }

    #[tokio::test]
    async fn react_covers_the_reacted_ts_under_the_thread_root() {
        let (mut api, dir, tx, mut rx) = harness();
        // A message outside a thread (no thread_ts) — the root is message_ts itself
        api.msgs = vec![FetchedMsg {
            ts: "1.5".into(),
            user: "U1".into(),
            text: "standalone".into(),
            thread_ts: None,
        }];
        let args = serde_json::json!({"channel_id": "C1", "message_ts": "1.5", "emoji": "eyes"});
        execute_tool(&api, &dir, "sid", "react", &args, &tx)
            .await
            .unwrap();
        let d = rx.try_recv().unwrap();
        assert_eq!((d.kind, d.thread_ts.as_deref()), ("react", Some("1.5")));
        assert_eq!(d.message_ids, vec!["1.5".to_string()]);
    }

    #[tokio::test]
    async fn react_to_a_reply_keys_off_the_thread_root_not_the_replied_ts() {
        let (mut api, dir, tx, mut rx) = harness();
        // A reaction on a **reply** inside a thread. The first entry replies returns is not necessarily the parent, so
        // the ledger key must be thread_ts (1.0), not that ts (1.5)
        api.msgs = vec![FetchedMsg {
            ts: "1.5".into(),
            user: "U1".into(),
            text: "a reply".into(),
            thread_ts: Some("1.0".into()),
        }];
        let args = serde_json::json!({"channel_id": "C1", "message_ts": "1.5", "emoji": "eyes"});
        execute_tool(&api, &dir, "sid", "react", &args, &tx)
            .await
            .unwrap();
        let d = rx.try_recv().unwrap();
        assert_eq!(
            d.thread_ts.as_deref(),
            Some("1.0"),
            "返信の ts を根にしてはいけない"
        );
        assert_eq!(
            d.message_ids,
            vec!["1.5".to_string()],
            "覆うのはリアクトした ts"
        );
    }

    #[tokio::test]
    async fn react_without_a_resolvable_root_skips_the_disposition() {
        // Only when the root lookup **fails** is the root unknown
        let (mut api, dir, tx, mut rx) = harness();
        api.replies_fail = true;
        let args = serde_json::json!({"channel_id": "C1", "message_ts": "1.5", "emoji": "eyes"});
        execute_tool(&api, &dir, "sid", "react", &args, &tx)
            .await
            .unwrap();
        assert!(
            rx.try_recv().is_err(),
            "根が不明なまま台帳を消すと誤射する(best-effort)"
        );
    }

    /// A command ending under a running turn leaves the thread busy. The old per-command status
    /// sender wrote `idle` here, and the thread stopped looking busy while the agent worked on.
    #[test]
    fn a_command_ending_under_a_running_turn_leaves_the_thread_busy() {
        use crate::chat::Presence;
        let (mut b, k) = (PresenceBook::default(), ThreadKey::new("C1", "1.0"));
        assert_eq!(b.add(&k, Reason::Turn), Some(Presence::Working));
        assert_eq!(b.add(&k, Reason::Command("usage")), None, "もう busy");
        assert_eq!(
            b.remove(&k, &Reason::Command("usage")),
            None,
            "ターンが残っているので何も言わない"
        );
        assert_eq!(b.remove(&k, &Reason::Turn), Some(Presence::Idle));
    }

    /// **The first word always goes out.** A fresh process knows nothing about what the previous
    /// one told Slack, so starting from "idle" would swallow the clear a restart-crossing turn needs.
    #[test]
    fn the_first_word_goes_out_even_when_it_is_idle() {
        use crate::chat::Presence;
        let (mut b, k) = (PresenceBook::default(), ThreadKey::new("C1", "1.0"));
        assert_eq!(
            b.remove(&k, &Reason::Turn),
            Some(Presence::Idle),
            "まだ何も送っていないので、空でも1回言う"
        );
        assert_eq!(b.remove(&k, &Reason::Turn), None, "2度目は黙る");
    }

    /// Waiting wins: a turn is always in flight when the agent stops to ask.
    #[test]
    fn waiting_wins_over_a_running_turn_and_gives_way_when_answered() {
        use crate::chat::Presence;
        let (mut b, k) = (PresenceBook::default(), ThreadKey::new("C1", "1.0"));
        b.add(&k, Reason::Turn);
        assert_eq!(b.add(&k, Reason::Perm), Some(Presence::Waiting));
        assert_eq!(b.remove(&k, &Reason::Perm), Some(Presence::Working));
    }

    /// What is holding the thread, by name, for the log.
    #[test]
    fn the_holders_are_named() {
        let (mut b, k) = (PresenceBook::default(), ThreadKey::new("C1", "1.0"));
        b.add(&k, Reason::Turn);
        b.add(&k, Reason::Command("model"));
        assert_eq!(b.holders(&k), "command model, turn");
        b.clear(&k);
        assert_eq!(b.holders(&k), "-");
    }
}
