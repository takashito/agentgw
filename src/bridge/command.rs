//! "Body commands" the Bridge answers by itself — parsing them and running them.
//!
//! The first half is parsing (all pure functions, no I/O).
//! The second half (`// ── running commands ──`) runs them: a parsed command is executed in `impl Bridge`
//! (`handle_command` is the entry point; sign-in / sign-out outcomes go back to main as `CmdFx`).
//!
//! Commands are the **detection** layer of three (detect / parse / render). The single rule here:
//! "fire only when the **whole** message is that command".
//! A sentence that merely contains the word passes through and reaches the agent as a normal message.
//!
//! Looking at `agent::` from here follows the dependency direction (Bridge → agent). Never the reverse.
//! The reply text lives with whoever runs the command (`command/agent.rs` / `command/bridge.rs`).
//!
//! Sections, in order of role:
//!
//! 1. Reading the body   `Message` (the only place mentions and invisible characters are removed)
//! 2. Command detection  `Cmd` / `PwdMode` / `OwnerCmd` — the bare-word vocabulary is the single table `Cmd::WORDS`
//! 3. Usage-limit watch  `UsageWatch` (reading and writing times is `clock::WallClock`)
//! 4. Tool permission    `ToolPermission`
//! 5. Execution          `SignIn` and the entry point `handle_command`. The bodies split into those acting on
//!    the thread's agent (`command/agent.rs`) and those about the Bridge itself (`command/bridge.rs`)

pub(in crate::bridge) mod agent;
pub(in crate::bridge) mod bridge;

use crate::clock::WallClock;

use crate::agent::UsageRow;
use crate::agent::Agent;
use std::path::Path;

use super::Bridge;
use crate::chat::InboundMsg;
use crate::log::LogCtx;
use crate::chat::ThreadKey;
use crate::chat::slack::SlackId;
use crate::agent::SpawnOutcome;
use std::collections::HashMap;

// ── Section 1: reading the body ──────────────────────────────────────────────

/// The body of one message delivered to the Bridge. Command detection goes through here.
///
/// The single rule: "fire only when the **whole** message is that command".
/// A sentence that merely contains the word passes through and reaches the agent as a normal message.
#[derive(Clone, Copy)]
pub struct Message<'a> {
    text: &'a str,
    bot_user_id: Option<&'a str>,
}

impl<'a> Message<'a> {
    pub fn new(text: &'a str, bot_user_id: Option<&'a str>) -> Self {
        Self { text, bot_user_id }
    }

    /// The body with only **our own** mention removed. Others' mentions stay — `<@other> stop` is addressed to
    /// someone else, so for us it is no longer a bare command. Case and whitespace are preserved (path arguments need them).
    fn without_mention(&self) -> String {
        let Some(bot) = self.bot_user_id.filter(|b| !b.is_empty()) else {
            return self.text.to_string();
        };
        let needle = format!("<@{bot}");
        let mut out = String::with_capacity(self.text.len());
        let mut rest = self.text;
        while let Some(i) = rest.find(&needle) {
            let after = &rest[i + needle.len()..];
            // Strip only `<@ID>` and `<@ID|label>`. A different id that merely shares the prefix is kept
            let tail = match after.strip_prefix('>') {
                Some(t) => Some(t),
                None => after
                    .strip_prefix('|')
                    .and_then(|t| t.find('>').map(|j| &t[j + 1..])),
            };
            match tail {
                Some(t) => {
                    out.push_str(&rest[..i]);
                    out.push(' ');
                    rest = t;
                }
                None => {
                    let cut = i + needle.len();
                    out.push_str(&rest[..cut]);
                    rest = &rest[cut..];
                }
            }
        }
        out.push_str(rest);
        out
    }

    /// The body with our mention removed and variation selectors / ZWJ removed (invisible; Slack's `text`
    /// attaches them to emoji). Case and whitespace are kept. A body that starts with a code mark
    /// (`` `schedules` ``, `` `model opus` ``, a ``` block) is read without its backticks: people copy a
    /// command shown to them as code, marks and all.
    fn cleaned(&self) -> String {
        let s: String = self.without_mention().chars().filter(|c| !matches!(c, '\u{FE0F}' | '\u{200D}')).collect();
        if s.trim_start().starts_with('`') { s.replace('`', " ") } else { s }
    }

    /// The message normalized for comparison: [`Self::cleaned`] + trim + lowercase.
    pub fn normalized(&self) -> String {
        self.cleaned().trim().to_lowercase()
    }

    /// True only when the body is, **as a whole**, the `name` command. A long sentence that contains the word
    /// is never a bare command. An unknown `name` is false.
    pub fn is(&self, name: &str) -> bool {
        let normalized = self.normalized();
        Cmd::WORDS
            .iter()
            .find(|(n, ..)| *n == name)
            .is_some_and(|(_, words, _)| words.contains(&normalized.as_str()))
    }

    /// The body is one of the bare command words (`exit`, `status`, `help` …) other than `resume`:
    /// a post the thread's agent does not wake up for.
    pub fn is_a_word_command(&self) -> bool {
        let normalized = self.normalized();
        Cmd::WORDS
            .iter()
            .any(|(n, words, _)| *n != "resume" && words.contains(&normalized.as_str()))
    }

    /// When the body starts with `verb`, the words **after** it; otherwise None.
    /// Case is preserved (path arguments need it) — lowercase it when comparing.
    pub fn verb_args(&self, verb: &str) -> Option<Vec<String>> {
        let cleaned = self.cleaned();
        let mut words = cleaned.split_whitespace();
        let first = words.next().unwrap_or("");
        (first.to_lowercase() == verb).then(|| words.map(str::to_string).collect())
    }

    /// The words after `verb` with the marks a copy from Slack brings along taken off (`*bold*`,
    /// `` `code` ``, `_italic_`, `~strike~`), and words left empty by that dropped. For account names:
    /// a name copied out of the `account` list arrives as `*acc-eu*`. (Seen 2026-12-06.)
    pub fn verb_names(&self, verb: &str) -> Option<Vec<String>> {
        let marks: &[char] = &['*', '`', '_', '~', '\u{200b}', '\u{a0}'];
        self.verb_args(verb).map(|words| {
            words.iter().map(|w| w.trim_matches(|c: char| marks.contains(&c) || c.is_whitespace()).to_string()).filter(|w| !w.is_empty()).collect()
        })
    }

    /// Whether the body mentions **us** (`containsSelfMention`).
    /// In a channel, a message is delivered only if this holds or the thread is active.
    pub fn mentions_bot(&self) -> bool {
        self.bot_user_id
            .filter(|b| !b.is_empty())
            .is_some_and(|_| self.without_mention() != self.text)
    }

    /// Whether the body names **someone other than us**. If `<@` remains after removing our own mention,
    /// it is addressed to someone else (`<@someone> hey` — it does flow into a running thread,
    /// but it is not meant for us).
    pub fn mentions_someone_else(&self) -> bool {
        self.without_mention().contains("<@")
    }
}

// ── Section 2: command detection ─────────────────────────────────────────────
// The five that take arguments (`model` / `effort` / `mode` / `pwd` / access verbs) are detected by **shape**:
// only known model names count as arguments, so "explain model to me" is a sentence and goes to the agent as-is.

/// The 16 commands the Bridge answers by itself.
#[derive(Debug, PartialEq, Eq)]
pub enum Cmd {
    /// `login <name>`: sign in (making it first) the account `name` on this machine.
    LoginAs(String),
    /// `logout <name>`: sign that account out and stop the conversations running on it.
    LogoutAs(String),
    /// `account` (list this machine's accounts) / `account <name>` (this channel's new
    /// conversations use it).
    Account(Option<String>),
    /// `account-change` / `account-change <setting>`: whether a conversation started on another account
    /// is copied to the one signed in now without asking
    AccountCopy(Option<crate::accounts::CopyMode>),
    Stop,
    Exit,
    /// `done`: ends the agent like `exit` and marks the thread finished (✅ on its first post).
    Done,
    Resume,
    Help,
    Status,
    Context,
    Usage,
    Compact,
    Restart,
    /// `login` that arrives when an Owner already exists (when unset, it is handled before the gate)
    Login,
    Logout,
    /// `None` = bare `model` (show the current value) / `Some(name)` = switch
    Model(Option<String>),
    /// `None` = bare `effort` / `Some(level)` = set
    Effort(Option<String>),
    /// `None` = bare `mode` (show the current value) / `Some(name)` = switch
    Mode(Option<String>),
    /// `pwd` — show where this thread works. `true` when it was bare; anything after it gets the usage.
    Pwd(bool),
    /// `cd …` — move **this thread**. Always the thread, wherever it was typed.
    Cd(Target),
    /// `route …` — set **this channel's** machine and folder, which decides where its *next* thread
    /// starts. Live threads keep what they have.
    Route(Target),
    /// Bare `route` — which machine handles this channel and the others. **The gateway answers it**;
    /// a machine passes it up (the gateway never sees a follow-up in a running thread — it carries no mention).
    Routes,
    /// `machines` / `machine` — the gateway and every machine it knows, with where each can be reached.
    Machines,
    /// `channel` / `channels` — every channel with its machine, folder, account and running
    /// conversations, the same as its topic's line. **The gateway answers it**. `true` = `channel -a`:
    /// archived channels too, marked as such (left out otherwise).
    Channels(bool),
    /// `schedules` — the scheduled tasks, one line each. **The gateway answers it** (it keeps them).
    Schedules,
    /// `schedules <label>`: the tasks with that label.
    SchedulesOf(String),
    /// `update [version]` — the gateway, then every machine one at a time. `None` = the latest release.
    /// **The gateway runs it**; wherever it is typed, it is passed up.
    Update(Option<String>),
    /// `rename-machine <from> <to>` — give a machine a new name. **The gateway runs it**: it holds
    /// every record that names a machine. `None` = the arguments weren't two words (answer the usage).
    RenameMachine(Option<(String, String)>),
    Owner(OwnerCmd),
}

impl Cmd {
    /// The vocabulary of every bare-word command in **one table**.
    /// Name, synonyms and variants sit on one row, so neither `parse` nor `label` needs another table.
    /// The five that take arguments (`model` / `effort` / `mode` / `pwd` / access verbs) can't be recognised
    /// without reading the argument, so they are parsed separately below.
    const WORDS: [(&str, &[&str], Cmd); 16] = [
        // stop: word, `:shortcode:`, raw emoji — Slack's `text` may send any of them
        (
            "stop",
            &[
                "stop",
                ":red_circle:",
                ":octagonal_sign:",
                ":black_square_for_stop:",
                ":hand:",
                ":raised_hand:",
                ":x:",
                "🔴",
                "🛑",
                "⏹",
                "✋",
                "❌",
            ],
            Cmd::Stop,
        ),
        // `done` alone marks the thread finished; `exit` / `bye` only end the agent
        ("exit", &["exit", "bye"], Cmd::Exit),
        ("done", &["done"], Cmd::Done),
        ("resume", &["resume"], Cmd::Resume),
        ("status", &["status", "ステータス"], Cmd::Status),
        ("context", &["context", "ctx"], Cmd::Context),
        ("usage", &["usage", "usg"], Cmd::Usage),
        // A bare question mark is the natural "what can you do?"
        ("help", &["help", "ヘルプ", "?", "？"], Cmd::Help),
        ("compact", &["compact"], Cmd::Compact),
        ("restart", &["restart"], Cmd::Restart),
        ("login", &["login"], Cmd::Login),
        ("logout", &["logout"], Cmd::Logout),
        // Bare `route` shows the table. With an argument it sets this channel's own line, which is
        // parsed by shape further down — the words here only match a message that is the word alone
        ("route", &["route"], Cmd::Routes),
        ("machines", &["machines", "machine"], Cmd::Machines),
        ("channel", &["channel", "channels"], Cmd::Channels(false)),
        ("schedules", &["schedules"], Cmd::Schedules),
    ];

    /// If the **whole** body is a command, return it. The five that need their argument read
    /// (model / effort / mode / pwd / owner verbs) are checked by shape last. The values `model` / `effort` / `mode`
    /// accept come from `agent`'s vocabulary (the Bridge passes `deps.agent`).
    pub fn parse(msg: &Message<'_>, agent: &dyn Agent) -> Option<Cmd> {
        // Bare-word commands — checked in table order (normalize only once)
        let normalized = msg.normalized();
        if let Some((_, _, cmd)) = Self::WORDS
            .into_iter()
            .find(|(_, words, _)| words.contains(&normalized.as_str()))
        {
            return Some(cmd);
        }
        if let Some(m) = Self::value_of(msg, "model", |v| agent.canonical_model(v)) {
            return Some(Cmd::Model(m));
        }
        if let Some(l) = Self::value_of(msg, "effort", Self::listed(agent.effort_levels())) {
            return Some(Cmd::Effort(l));
        }
        if let Some(m) = Self::value_of(msg, "mode", Self::listed(agent.modes())) {
            return Some(Cmd::Mode(m));
        }
        // `cd` and `route` before `pwd`: each owns its own word, so the order only fixes which usage
        // a mistyped argument gets
        if let Some(t) = Self::target(msg, "cd") {
            return Some(Cmd::Cd(t));
        }
        if let Some(t) = Self::target(msg, "route") {
            return Some(Cmd::Route(t));
        }
        if let Some(bare) = Self::pwd(msg) {
            return Some(Cmd::Pwd(bare));
        }
        // Only a version counts as its argument, so "update the docs" stays a sentence
        if let Some(v) = Self::value_of(msg, "update", |v| {
            crate::setup::update::older("0.0.0", v).then(|| crate::setup::update::version_of(v).to_string())
        }) {
            return Some(Cmd::Update(v));
        }
        // The names are checked by the gateway, which can say which rule a name broke
        if let Some(args) = msg.verb_args("rename-machine") {
            let shaped = |n: &String| crate::bridge::state::is_machine_name(n);
            match args.as_slice() {
                [] => return Some(Cmd::RenameMachine(None)),
                [from, to] if shaped(from) && shaped(to) => return Some(Cmd::RenameMachine(Some((from.clone(), to.clone())))),
                _ => {} // not two machine names: a sentence for the agent
            }
        }
        // `channel -a`: archived channels too. Only that switch — any other word is a sentence
        for verb in ["channel", "channels"] {
            if let Some(args) = msg.verb_args(verb)
                && let [a] = args.as_slice()
                && matches!(a.trim_matches('`'), "-a" | "--all")
            {
                return Some(Cmd::Channels(true));
            }
        }
        // `schedules <label>`: one word (labels are one word)
        if let Some(args) = msg.verb_args("schedules")
            && let [label] = args.as_slice()
        {
            return Some(Cmd::SchedulesOf(label.clone()));
        }
        // `login <name>` / `logout <name>`: one word after the verb (a sentence is not a command)
        for (verb, make) in [("login", Cmd::LoginAs as fn(String) -> Cmd), ("logout", Cmd::LogoutAs)] {
            if let Some(args) = msg.verb_names(verb)
                && let [name] = args.as_slice()
                && crate::accounts::valid_name(name)
            {
                return Some(make(name.clone()));
            }
        }
        if let Some(args) = msg.verb_names("account-change") {
            match args.as_slice() {
                [] => return Some(Cmd::AccountCopy(None)),
                [v] if let Some(mode) = crate::accounts::CopyMode::parse(v) => return Some(Cmd::AccountCopy(Some(mode))),
                _ => {}
            }
        }
        if let Some(args) = msg.verb_names("account").or_else(|| msg.verb_names("accounts")) {
            match args.as_slice() {
                [] => return Some(Cmd::Account(None)),
                // Not an account name ("account を見せて"): a sentence for the agent
                [name] if crate::accounts::valid_name(name) => return Some(Cmd::Account(Some(name.clone()))),
                _ => {}
            }
        }
        Self::owner(msg).map(Cmd::Owner)
    }

    /// The name shown in logs and refusals.
    pub fn label(&self) -> String {
        let name = match self {
            Cmd::Stop => "stop",
            Cmd::Exit => "exit",
            Cmd::Done => "done",
            Cmd::Resume => "resume",
            Cmd::Help => "help",
            Cmd::Status => "status",
            Cmd::Context => "context",
            Cmd::Usage => "usage",
            Cmd::Compact => "compact",
            Cmd::Restart => "restart",
            Cmd::Login => "login",
            Cmd::Logout | Cmd::LogoutAs(_) => "logout",
            Cmd::LoginAs(_) => "login",
            Cmd::Account(_) => "account",
            Cmd::AccountCopy(_) => "account-change",
            Cmd::Model(_) => "model",
            Cmd::Effort(_) => "effort",
            Cmd::Mode(_) => "mode",
            Cmd::Pwd(_) => "pwd",
            Cmd::Cd(_) => "cd",
            Cmd::Route(_) => "route",
            Cmd::Routes => "route",
            Cmd::Machines => "machines",
            Cmd::Channels(_) => "channel",
            Cmd::Schedules | Cmd::SchedulesOf(_) => "schedules",
            Cmd::Update(_) => "update",
            Cmd::RenameMachine(_) => "rename-machine",
            Cmd::Owner(oc) => return format!("owner-command '{}'", oc.verb),
        };
        format!("'{name}'")
    }

    /// Shared parsing for the three shaped as "bare verb = show current value / verb + **known value** = set"
    /// (`model` / `effort` / `mode`). Returns
    /// None = not a command / `Some(None)` = bare verb / `Some(Some(value))` = set.
    /// Case-insensitive; an unknown value (one for which `accept` returns None) is not a command (it reaches the agent as a sentence).
    fn value_of(
        msg: &Message<'_>,
        verb: &str,
        accept: impl Fn(&str) -> Option<String>,
    ) -> Option<Option<String>> {
        let args = msg.verb_args(verb)?;
        if args.len() > 1 {
            return None;
        }
        let Some(raw) = args.first() else {
            return Some(None);
        };
        accept(&raw.to_lowercase()).map(Some)
    }

    /// An `accept` that takes only values in the list (for `effort` / `mode`).
    fn listed(known: &'static [&'static str]) -> impl Fn(&str) -> Option<String> {
        move |v| known.contains(&v).then(|| v.to_string())
    }

    /// Parse as a `pwd` command. Returns None if it isn't one, so "change how pwd works" reaches the agent
    /// as a sentence. A path may contain spaces, so **all** the rest is joined as the path
    /// (`pwd` has no label argument, so nothing can be confused). `~…` is shaped like a path too, so it fires
    /// and gets the "use an absolute path" answer (better than vanishing into the agent's turn).
    /// A path starts with `/`, `~` or `.`. Any other first word names a machine — `pwd dev` means the
    /// machine *dev*, never a folder called dev (write `./dev` or `~/dev` for that). A machine form is
    /// one word (`pwd dev`) or a word with a colon (`pwd dev:~/a b`); anything else is a sentence.
    /// Where a `cd` or a `route` points. **Both take the same shapes** — only the scope differs, and
    /// that scope is in the verb, not in where the message happened to be typed.
    pub(crate) fn target(msg: &Message<'_>, verb: &str) -> Option<Target> {
        let args = msg.verb_args(verb)?;
        // The bare verb says nothing about where to go
        let Some(first) = args.first() else {
            return Some(Target::Usage);
        };
        if first.starts_with(['/', '~', '.']) {
            return Some(Target::Path(args.join(" ")));
        }
        let joined = args.join(" ");
        // Not the shape of a target (a machine, `machine:path` or a path): a sentence for the agent
        let (machine, path) = match joined.split_once(':') {
            Some((m, p)) => (m.to_string(), Some(p.trim().to_string()).filter(|p| !p.is_empty())),
            None if args.len() == 1 => (joined, None),
            None => return None,
        };
        crate::bridge::state::is_machine_name(&machine).then_some(Target::Machine { machine, path })
    }

    /// `pwd` **shows, and nothing else** — anything after it is a mistake to point out rather than a
    /// sentence for the agent. Setting moved to `cd` (this thread) and `route` (this channel), so one
    /// word no longer means three things and the heavier of them is no longer chosen by where the
    /// message was typed. `true` = a bare `pwd`.
    pub(crate) fn pwd(msg: &Message<'_>) -> Option<bool> {
        // Anything after it is a sentence for the agent ("pwd が違う")
        msg.verb_args("pwd")?.is_empty().then_some(true)
    }

    /// Whether this is an **attempt** at the verb or just a sentence that starts with that word. Decided only by
    /// the **shape** of the first argument: `on`/`off` where a switch goes, a bot where a bot goes, nothing for verbs that take nothing.
    /// That tells "let's talk about warm" is a sentence. Whether the attempt is **complete** or the value valid is not checked —
    /// `warm on` without the channel is still an attempt and gets the usage line from dispatch.
    fn looks_like_owner(verb: &str, args: &[String]) -> bool {
        let first = args.first().map(String::as_str).unwrap_or("");
        match verb {
            "warm" => matches!(first.to_lowercase().as_str(), "on" | "off"),
            "allow-bot" | "remove-bot" => {
                SlackId::is_bot(first) || SlackId::from_user_mention(first).is_some()
            }
            // set-home takes no argument shape, so the whole message must be the bare word
            "set-home" => args.is_empty(),
            _ => false,
        }
    }

    /// Parse as an Owner management command. Some only when the first word is a verb **and** the rest has
    /// that verb's argument shape. Bot / channel mentions contain no spaces, so a plain split doesn't break them.
    fn owner(msg: &Message<'_>) -> Option<OwnerCmd> {
        OWNER_COMMAND_VERBS.iter().find_map(|verb| {
            let args = msg.verb_args(verb)?;
            Self::looks_like_owner(verb, &args).then_some(OwnerCmd { verb, args })
        })
    }

    // ── A command is a **button** — it fires when pressed, or not at all
    // A command has side effects the sender expects "now",
    // but a message can arrive long after it was sent (Slack redelivers events it got no receipt for,
    // and hands over everything posted while we were down). Normal requests are unaffected — a request
    // that had to wait for a restart is still delivered.

    /// Why this command must **not** run, or None if it may. An unreadable `ts` never
    /// blocks (fail-open: a command the Owner just pressed must always work).
    pub fn stale_reason(
        &self,
        message_ts: &str,
        bridge_started_at_ms: u64,
        retry_num: u32,
    ) -> Option<String> {
        if retry_num > 0 {
            return Some(format!("Slack redelivered it (retry {retry_num})"));
        }
        let posted_at_ms = message_ts.parse::<f64>().ok()? * 1000.0;
        if !posted_at_ms.is_finite() || posted_at_ms <= 0.0 {
            return None;
        }
        let started = bridge_started_at_ms as f64;
        (posted_at_ms < started).then(|| {
            let secs = ((started - posted_at_ms) / 1000.0).round() as i64;
            format!("posted {secs}s before this Bridge started listening")
        })
    }
}

/// Where a parsed `cd` or `route` points. **The same shapes for both** — the scope is the verb.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// A folder on the machine already in charge (`/…`, `~/…`, `./…`).
    Path(String),
    /// A machine, and with it a folder there. **The gateway answers these** (it's the one that knows
    /// the machines); a Bridge that sees one has no machine by that name.
    Machine { machine: String, path: Option<String> },
    /// The message starts with the verb but what follows is none of the forms. **Answer with the usage**
    /// rather than handing it to the agent: a mistyped path used to vanish into the conversation.
    Usage,
}

// Access management is not an MCP tool: the Owner sends a plain message and the Bridge parses it here and
// runs it **before delivery** (it never reaches the agent = zero prompt-injection surface).

const OWNER_COMMAND_VERBS: [&str; 4] = ["allow-bot", "remove-bot", "set-home", "warm"];

/// One parsed Owner command (`allow-bot U123` etc.).
///
/// `verb` is one of [`OWNER_COMMAND_VERBS`] — an unknown word never forms a command, so
/// an "invalid verb" state does not exist.
#[derive(Debug, PartialEq, Eq)]
pub struct OwnerCmd {
    pub verb: &'static str,
    pub args: Vec<String>,
}

// ── Section 3: usage-limit watch ─────────────────────────────────────────────

/// The decisions for reading `/usage` periodically and noticing that a limit is near or hit.
///
/// "When to read (interval)", "where to warn (thresholds)" and "when it is blocked (reset)" act together,
/// so they live in one place.
pub struct UsageWatch;

impl UsageWatch {
    /// Usage thresholds at which to warn.
    const WARN_THRESHOLDS: [u32; 2] = [80, 90];
    /// The normal interval, and the interval when hitting the limit is expected.
    pub const POLL_MS: u64 = 60 * 60 * 1000;
    pub const POLL_AT_RISK_MS: u64 = 15 * 60 * 1000;

    /// Thresholds above the last warned one that were **newly crossed this time** (`newlyCrossedThresholds`).
    /// Usage only rises within a window, so a drop means the window changed — the caller resets
    /// `last_warned` to 0 to re-arm the warnings.
    pub fn newly_crossed(usage_pct: u32, last_warned: u32) -> Vec<u32> {
        Self::WARN_THRESHOLDS
            .into_iter()
            .filter(|t| usage_pct >= *t && *t > last_warned)
            .collect()
    }

    /// The **latest** reset time among the windows that have hit their limit (`bindingLimitResetEpoch`).
    ///
    /// Every row is checked — the weekly wall applies even when session usage is low. Following the earlier reset
    /// would run into a wall that is still up, so take the **later** one. None if no window has hit its limit.
    pub fn binding_limit_reset(rows: &[UsageRow], now_ms: u64, limit_pct: f64) -> Option<u64> {
        rows.iter()
            .filter(|r| r.pct.parse::<f64>().unwrap_or(0.0) >= limit_pct)
            .filter_map(|r| WallClock::parse_reset_epoch(&r.reset, now_ms))
            .filter(|reset| *reset > now_ms)
            .max()
    }
}


// ── Section 4: tool permission — standing rules applied before asking a human ─
// The gatekeeper that makes sure only tools worth asking about are asked about. **Without it** the agent asks a
// human for permission to use its own reply tool (`reply`) = asking on Slack "may I answer on Slack?",
// and it stalls with nobody pressing the button.

/// The tool prefix of this agent's own MCP server. It matches **this implementation's server name**
/// (`agentgw` in `--mcp-config`).
const OWN_MCP_PREFIX: &str = "mcp__agentgw__";

/// The standing rule's answer. `Ask` = the rules don't decide (ask a human).
#[derive(Debug, PartialEq, Eq)]
pub enum ToolPermission {
    /// Allow without asking. The string is the reason (carried in the message returned to the agent).
    Allow(&'static str),
    /// Deny without asking. Things that must never be put to a human as "is this OK?".
    Deny(&'static str),
    /// The rules don't decide — ask a human.
    Ask,
}

impl ToolPermission {
    /// Apply the standing rules. **Pure function** — the state directory is used only to recognise our own files.
    pub fn decide(tool_name: &str, tool_input: &serde_json::Value, state_dir: &Path) -> Self {
        let field = |k: &str| tool_input.get(k).and_then(|v| v.as_str()).unwrap_or("");
        let (skill, file_path) = (field("skill"), field("file_path"));
        let threads_file = state_dir.join("threads.json");
        let access_file = state_dir.join("access.json");
        let is =
            |p: &std::path::Path| !file_path.is_empty() && std::path::Path::new(file_path) == p;

        // Self-trust: the agent's only way to answer is its own tool, so asking a human for `reply`
        // permission is asking on Slack "may I answer on Slack?". Execution rights are the Bridge's,
        // and the Bridge decides at run time what is allowed
        if tool_name.starts_with(OWN_MCP_PREFIX) {
            return Self::Allow("own MCP tool");
        }
        if tool_name == "Skill" && skill.starts_with("agentgw:") {
            return Self::Allow("own skill");
        }
        if tool_name == "WebSearch" || tool_name == "WebFetch" {
            return Self::Allow("read-only web tool");
        }
        if tool_name == "Read" && (is(&threads_file) || is(&access_file)) {
            return Self::Allow("own state read");
        }

        // Structural denial: access belongs to the Owner and only the Owner's DM commands change it
        // (the Bridge parses them itself). An agent writing it directly is privilege escalation,
        // so deny on the spot without asking a human "allow this?"
        if (tool_name == "Edit" || tool_name == "Write")
            && (is(&access_file) || file_path.ends_with("/.agentgw/access.json"))
        {
            return Self::Deny(
                "a worker cannot edit access.json directly — access changes are the Owner\u{2019}s DM commands",
            );
        }

        Self::Ask
    }

    /// The permission hook's response. Claude Code v2 wants `{decision:{behavior}}` nested inside
    /// `hookSpecificOutput` — a **different shape** from stop's flat one
    pub fn decision_output(behavior: &str, message: &str) -> serde_json::Value {
        serde_json::json!({
            "hookSpecificOutput": {
                "hookEventName": "PermissionRequest",
                "decision": { "behavior": behavior, "message": message },
            }
        })
    }
}

/// Sign-in / sign-out progress. Only `command/agent.rs` touches it.
#[derive(Default)]
pub(super) struct SignIn {
    /// The sign-ins waiting for a code: one per channel, each in a window of its own, so one left
    /// open keeps nobody else from signing in.
    pending: HashMap<String, Login>,
    /// Sign-ins started so far; names the next window.
    started: u32,
    /// Whether a sign-out is running. Prevents a double `logout` from running `claude auth logout` twice,
    /// with the second teardown tripping over the first one's cleanup
    signing_out: bool,
    /// Sign-in expiry watch: when it was last checked (0 = not yet) and the last known state
    /// (`None` = not known yet. Notify once, at the moment it is found expired)
    checked_at_ms: u64,
    last_known: Option<bool>,
}

/// One sign-in under way.
#[derive(Clone)]
struct Login {
    /// Who started it: only their message is its code.
    user: String,
    /// The thread it was started in: where its link is, and its code is asked for.
    thread_ts: String,
    /// The account it is for: (name, its folder). `None` = the config folder agentgw itself runs
    /// with (the very first sign-in, before there is an Owner to name folders by).
    account: Option<(String, String)>,
    /// Its window (`Agent::login_begin`).
    seat: String,
    /// Set when a new `login` in its channel took its place: the tasks watching its window then end
    /// without a word.
    replaced: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl SignIn {
    /// A sign-in started in `channel` is waiting for its pasted code.
    pub(super) fn awaiting_code(&self, channel: &str) -> bool {
        self.pending.contains_key(channel)
    }
}

// ── running commands ─────────────────────────────────────────────────────────

/// A state-change note that a spawned command sends back to the main loop.
///
/// Sign-in and sign-out run for tens of seconds inside a spawned task (waiting on the browser round trip),
/// so state updates are **handed back** to the main loop — tmux and polling belong to the task, access.json and
/// the sign-in state (`SignIn`) to main (the same shape as dispo_rx).
pub(super) enum CmdFx {
    /// The outcome of a sign-in. Success or failure, the login session is torn down and the pending seat freed
    /// (the **start** is registered synchronously by main — leaving the seat-taking to the spawn lets a second one steal it).
    /// `bound` = the person to make Owner
    LoginFinished {
        channel: String,
        /// The window it ran in.
        seat: String,
        bound: Option<String>,
    },
    /// An account's sign-in or sign-out finished: what the sign-in watch knows changes with it.
    AccountSignedIn { name: String, signed_in: bool, email: String },
    LogoutFinished {
        /// `Err` = still signed in (or nothing says otherwise), and why.
        result: Result<(), String>,
        /// The config folder it was about (`None` = agentgw's own).
        folder: Option<String>,
        channel: String,
        thread_ts: String,
    },
    /// A window right after startup showed **a screen nobody can answer**. tmux polling belongs to the task,
    /// the gate and notification to main (the same shape as LoginFinished).
    SpawnScreen {
        outcome: SpawnOutcome,
        /// Who to name in the log (`thread=…` / `pool session=…`)
        what: String,
        /// The thread waiting on this agent. None for a warm pool agent (nobody is waiting yet)
        key: Option<ThreadKey>,
        session_id: String,
    },
    /// Slack took the agent's rename. The name is remembered only now, so a refused one leaves the
    /// thread's old name in place (the rename itself runs off the loop, like every Slack call).
    ThreadTitled { root_ts: String, title: String },
    /// A person wrote `done` in a thread that carries an issue, and the issue was looked up
    /// ([`crate::bridge::done_check`]).
    DoneLooked { msg: Box<InboundMsg>, root_ts: String, issue: String, look: crate::bridge::done_check::Look },
}

impl CmdFx {
    /// The thread this outcome is posted into, when it has one.
    pub(super) fn thread_key(&self) -> Option<ThreadKey> {
        match self {
            CmdFx::LogoutFinished { channel, thread_ts, .. } => Some(ThreadKey::new(channel, thread_ts)),
            CmdFx::SpawnScreen { key, .. } => key.clone(),
            CmdFx::DoneLooked { msg, root_ts, .. } => Some(ThreadKey::new(&msg.channel, root_ts)),
            CmdFx::LoginFinished { .. } | CmdFx::ThreadTitled { .. } | CmdFx::AccountSignedIn { .. } => None,
        }
    }
}

impl Bridge {
    /// Hand a command to the gateway, which answers in the thread itself. `false` = there is no gateway
    /// (a Bridge on its own), so the caller says what it can.
    fn ask_the_gateway(
        &self,
        frame: crate::bridge::gateway::link::LinkFrame,
        ctx: &LogCtx,
    ) -> bool {
        let Some(up) = &self.ask_gateway else {
            return false;
        };
        match up.send(frame) {
            Ok(()) => true,
            Err(e) => {
                ctx.error("bridge", &format!("could not ask the gateway: {e}"));
                false
            }
        }
    }

    /// Body commands the Bridge answers itself. **true = consumed** — the caller stops there.
    ///
    /// Authorization is a single rule: is the sender the Owner. Regardless of channel or DM,
    /// or whether we were mentioned. A command from anyone else is logged and dropped — if it fell through to the agent
    /// it would become "an unanswered message respawned forever" and clog the thread.
    pub(super) async fn handle_command(&mut self, msg: &InboundMsg, key: &ThreadKey, root_ts: &str) -> bool {
        // Cmd::parse does all the detection — if it matches nothing, it is not a command
        let msg_body = crate::bridge::command::Message::new(&msg.text, self.bot_user_id.as_deref());
        let Some(cmd) = crate::bridge::command::Cmd::parse(&msg_body, self.deps.agent.as_ref()) else {
            return false;
        };
        let label = cmd.label();

        let ctx = LogCtx {
            session_id: None,
            thread_key: Some(key.clone()),
        };
        let sender = msg.user.as_deref().unwrap_or("");
        // Today the gate drops non-Owners first, so this is never reached. Kept anyway — the original had
        // a context delivery that lets the agent "read" non-Owner messages, and the day that is
        // ported the gate starts letting non-Owners through. Command authorization will still be **here** then
        if self.access.owner.is_empty() || msg.user.as_deref() != Some(self.access.owner.as_str()) {
            // Only `login` carries one more piece of context — it lands here because it arrived while an Owner
            // **already exists** (without one, the shortcut before the gate handles it)
            let note = match cmd {
                Cmd::Login => " while an Owner is bound",
                _ => "",
            };
            ctx.info(
                "bridge",
                &format!(
                    "slack-events: {label} from non-owner {sender}{note} — \
                     ignoring (not delivered to worker) msg={}",
                    msg.ts
                ),
            );
            return true;
        }
        let dm = msg.channel_kind == crate::chat::ChannelKind::Dm;

        // `done` does not always end the thread: the agent may have asked the person to do something,
        // or the thread's issue may still be open (`bridge::done_check`)
        if cmd == Cmd::Done {
            ctx.info("bridge", &format!("slack-events: done command msg={} channel={} dm={dm}", msg.ts, msg.channel));
            return self.on_done(msg, key, root_ts, &ctx).await;
        }

        match cmd {
            // stop. ESC goes through tmux, so it
            // works even when MCP is dead — which is usually exactly when you want to stop
            Cmd::Stop => {
                ctx.info(
                    "bridge",
                    &format!(
                        "slack-events: stop command msg={} channel={} dm={dm}",
                        msg.ts, msg.channel
                    ),
                );
                self.user_stop(msg, key, root_ts, &ctx);
            }
            // exit. Ends **only the agent** — the thread stays
            Cmd::Exit => {
                ctx.info("bridge", &format!("slack-events: exit command msg={} channel={} dm={dm}", msg.ts, msg.channel));
                self.user_exit(msg, key, root_ts, false, None, &ctx).await;
            }
            Cmd::Done => unreachable!("taken by `on_done` above"),
            // resume. Hand the line over to the local terminal
            Cmd::Resume => {
                ctx.info(
                    "bridge",
                    &format!(
                        "slack-events: resume command msg={} channel={} dm={dm}",
                        msg.ts, msg.channel
                    ),
                );
                self.user_resume(msg, key, root_ts, &ctx);
            }
            Cmd::Help => {
                ctx.info(
                    "bridge",
                    &format!(
                        "slack-events: help command msg={} channel={} dm={dm}",
                        msg.ts, msg.channel
                    ),
                );
                self.post(
                    &msg.channel,
                    root_ts,
                    // Any machine with a gateway can hand its channel over — it passes the command up
                    bridge::help(
                        self.fleet || self.ask_gateway.is_some(),
                        self.deps.agent.as_ref(),
                    ),
                    key,
                );
            }
            // status. Never goes through an agent, so it answers
            // even when every agent is stuck
            Cmd::Status => {
                ctx.info(
                    "bridge",
                    &format!(
                        "slack-events: status command msg={} channel={} dm={dm}",
                        msg.ts, msg.channel
                    ),
                );
                self.user_status(msg, key, root_ts, &ctx);
            }
            Cmd::Context => {
                ctx.info(
                    "bridge",
                    &format!(
                        "slack-events: context command msg={} channel={} dm={dm}",
                        msg.ts, msg.channel
                    ),
                );
                self.user_context(msg, key, root_ts, &ctx);
            }
            Cmd::Usage => {
                ctx.info(
                    "bridge",
                    &format!(
                        "slack-events: usage command msg={} channel={} dm={dm}",
                        msg.ts, msg.channel
                    ),
                );
                self.user_usage(msg, key, root_ts, &ctx);
            }
            Cmd::Compact => {
                ctx.info(
                    "bridge",
                    &format!(
                        "slack-events: compact command msg={} channel={} dm={dm}",
                        msg.ts, msg.channel
                    ),
                );
                self.user_compact(msg, key, root_ts, &ctx);
            }
            // restart. The only command that replaces
            // this Bridge itself — only the progress checklist spans the two processes
            Cmd::Restart => {
                ctx.info(
                    "bridge",
                    &format!(
                        "slack-events: restart command msg={} channel={} dm={dm}",
                        msg.ts, msg.channel
                    ),
                );
                let channel = msg.channel.clone();
                self.maintenance_restart("slack restart command", Some((&channel, root_ts)), &ctx)
                    .await;
            }
            // `login` with an Owner present. Even with an Owner set, **this machine's** Claude Code
            // sign-in can expire separately (2026-09-18: one machine had expired and there was no way to restore it from Slack).
            // So ask for the actual state, and if expired start signing in here (on this machine).
            // If already signed in, stop — falling through to the agent makes it ask back "log in to what?"
            // With separate sign-ins, bare `login` is `login default`: the Owner's own folder
            // On a Mac too once `login default` gave `default` its own folder: that folder is what
            // runs, so it is the one asked, not the ordinary sign-in
            // A bare `login` / `logout` in a channel is about the account that channel's
            // conversations run on (the thread's, else the channel's, else `default` — as `usage`):
            // on a channel set to `personal`, `login` answered about `default` (2026-12-11)
            Cmd::Login if self.message_account(&msg.channel, root_ts) != crate::accounts::DEFAULT => {
                let name = self.message_account(&msg.channel, root_ts);
                ctx.info("bridge", &format!("slack-events: login (this channel's {name}) command msg={} channel={} dm={dm}", msg.ts, msg.channel));
                self.account_login(&msg.channel, sender, root_ts, &name).await;
            }
            Cmd::Logout if self.message_account(&msg.channel, root_ts) != crate::accounts::DEFAULT => {
                let name = self.message_account(&msg.channel, root_ts);
                ctx.info("bridge", &format!("slack-events: logout (this channel's {name}) command msg={} channel={} dm={dm}", msg.ts, msg.channel));
                self.account_logout(&msg.channel, root_ts, &name).await;
            }
            Cmd::Login
                if crate::accounts::separate_sign_ins()
                    || crate::accounts::holds_sign_in(&crate::accounts::folder(self.deps.dir.path(), &self.access.owner, crate::accounts::DEFAULT)) =>
            {
                ctx.info("bridge", &format!("slack-events: login (default) command msg={} channel={} dm={dm}", msg.ts, msg.channel));
                self.account_login(&msg.channel, sender, root_ts, crate::accounts::DEFAULT).await;
            }
            Cmd::Login => {
                let signed_in = self.deps.agent.signed_in().await;
                if signed_in == Some(true) {
                    ctx.info(
                        "bridge",
                        &format!(
                            "slack-events: login command from Owner while already signed in — \
                             replying already-signed-in msg={} channel={} dm={dm}",
                            msg.ts, msg.channel
                        ),
                    );
                    self.post(
                        &msg.channel,
                        root_ts,
                        {
                            let owner = &self.access.owner;
                            crate::t!(
                                "Already signed in (owner: <@{owner}>). To switch accounts, send `logout`, then `login`.",
                                "既にサインインしています(Owner: <@{owner}>)。アカウントを切り替えるには、`logout` のあとに `login` を送ってください。"
                            )
                        },
                        key,
                    );
                } else {
                    ctx.info(
                        "bridge",
                        &format!(
                            "slack-events: login command from Owner — this machine's agent is {} — \
                             starting sign-in here msg={} channel={} dm={dm}",
                            if signed_in == Some(false) { "signed out" } else { "of unknown sign-in state" },
                            msg.ts,
                            msg.channel
                        ),
                    );
                    self.start_login(msg.channel.clone(), sender.to_string(), root_ts.to_string(), None);
                }
            }
            Cmd::LoginAs(name) => {
                ctx.info("bridge", &format!("slack-events: login {name} command msg={} channel={} dm={dm}", msg.ts, msg.channel));
                self.account_login(&msg.channel, sender, root_ts, &name).await;
            }
            Cmd::LogoutAs(name) => {
                ctx.info("bridge", &format!("slack-events: logout {name} command msg={} channel={} dm={dm}", msg.ts, msg.channel));
                self.account_logout(&msg.channel, root_ts, &name).await;
            }
            Cmd::Account(name) => {
                ctx.info(
                    "bridge",
                    &format!("slack-events: account {} command msg={} channel={} dm={dm}", name.as_deref().unwrap_or("(list)"), msg.ts, msg.channel),
                );
                match name {
                    None => self.account_list(&msg.channel, root_ts).await,
                    Some(n) => self.account_set(&msg.channel, root_ts, &n).await,
                }
            }
            Cmd::AccountCopy(mode) => {
                ctx.info(
                    "bridge",
                    &format!("slack-events: account-change {} command msg={} channel={} dm={dm}", mode.map_or("(show)", |m| m.as_str()), msg.ts, msg.channel),
                );
                self.account_copy(&msg.channel, root_ts, mode).await;
            }
            Cmd::Logout => {
                ctx.info(
                    "bridge",
                    &format!(
                        "slack-events: logout command msg={} channel={} dm={dm}",
                        msg.ts, msg.channel
                    ),
                );
                self.user_logout(&msg.channel, root_ts);
            }
            Cmd::Model(name) => {
                let what = match &name {
                    Some(n) => format!("model command ({n})"),
                    None => "model show command".to_string(),
                };
                ctx.info(
                    "bridge",
                    &format!(
                        "slack-events: {what} msg={} channel={} dm={dm}",
                        msg.ts, msg.channel
                    ),
                );
                self.user_model(msg, name, key, root_ts, &ctx);
            }
            Cmd::Effort(level) => {
                let what = match &level {
                    Some(l) => format!("effort command ({l})"),
                    None => "effort show command".to_string(),
                };
                ctx.info(
                    "bridge",
                    &format!(
                        "slack-events: {what} msg={} channel={} dm={dm}",
                        msg.ts, msg.channel
                    ),
                );
                self.user_effort(msg, level, key, root_ts, &ctx);
            }
            Cmd::Mode(name) => {
                let what = match &name {
                    Some(n) => format!("mode command ({n})"),
                    None => "mode show command".to_string(),
                };
                ctx.info(
                    "bridge",
                    &format!(
                        "slack-events: {what} msg={} channel={} dm={dm}",
                        msg.ts, msg.channel
                    ),
                );
                self.user_mode(msg, name, key, root_ts, &ctx);
            }
            Cmd::Pwd(bare) => {
                ctx.info(
                    "bridge",
                    &format!(
                        "slack-events: pwd command bare={bare} msg={} channel={} dm={dm}",
                        msg.ts, msg.channel
                    ),
                );
                let out = match bare {
                    true => self.pwd_answer(msg, root_ts),
                    false => super::command::bridge::pwd_usage(),
                };
                self.post(&msg.channel, root_ts, out, key);
            }
            // `cd` moves this thread, `route` sets this channel's default. **Same shapes, and the same
            // road** — only the scope differs, and it rides along as `for_thread`
            ref c @ (Cmd::Cd(ref target) | Cmd::Route(ref target)) => {
                let (target, for_thread) = (target.clone(), matches!(c, Cmd::Cd(_)));
                let verb = if for_thread { "cd" } else { "route" };
                ctx.info(
                    "bridge",
                    &format!(
                        "slack-events: {verb} command msg={} channel={} dm={dm}",
                        msg.ts, msg.channel
                    ),
                );
                // **A message under the channel is not in a thread**, so there is nothing for `cd` to
                // move. What that person is after is this channel's machine or its default folder,
                // and that is `route`'s job — say so rather than writing a row for a thread that
                // does not exist yet
                if for_thread && msg.thread_ts.is_none() {
                    self.post(&msg.channel, root_ts, bridge::cd_outside_a_thread(), key);
                    return true;
                }
                // Which machines exist is the gateway's knowledge — ask it, and it answers in this thread
                if let Target::Machine { machine, path } = &target
                    && self.ask_the_gateway(
                        crate::bridge::gateway::link::LinkFrame::PwdOn {
                            channel: msg.channel.clone(),
                            thread_ts: root_ts.to_string(),
                            machine: machine.clone(),
                            path: path.clone(),
                            thread_only: for_thread,
                        },
                        &ctx,
                    )
                {
                    return true;
                }
                if let Some(out) = self
                    .set_target(msg, target, for_thread, key, root_ts, &ctx)
                    .await
                {
                    self.post(&msg.channel, root_ts, out, key);
                }
            }
            // Same: only the gateway knows the machines
            Cmd::Machines => {
                ctx.info("bridge", &format!("slack-events: machines command msg={}", msg.ts));
                if !self.ask_the_gateway(
                    crate::bridge::gateway::link::LinkFrame::Machines {
                        channel: msg.channel.clone(),
                        thread_ts: root_ts.to_string(),
                    },
                    &ctx,
                ) {
                    let text = crate::t!(
                        "This machine works on its own — there are no other machines.",
                        "このマシンは単独で動いていて、ほかのマシンはありません。"
                    );
                    self.post(&msg.channel, root_ts, text, key);
                }
            }
            // Same: only the gateway knows every channel's machine and account
            Cmd::Channels(all) => {
                ctx.info("bridge", &format!("slack-events: channel command msg={}", msg.ts));
                if !self.ask_the_gateway(
                    crate::bridge::gateway::link::LinkFrame::ChannelList {
                        channel: msg.channel.clone(),
                        thread_ts: root_ts.to_string(),
                        all,
                    },
                    &ctx,
                ) {
                    let text = crate::t!(
                        "This machine works on its own — there is no gateway to list the channels.",
                        "このマシンは単独で動いていて、チャンネルの一覧を出すゲートウェイがありません。"
                    );
                    self.post(&msg.channel, root_ts, text, key);
                }
            }
            // Same: only the gateway keeps the scheduled tasks
            Cmd::Schedules | Cmd::SchedulesOf(_) => {
                ctx.info("bridge", &format!("slack-events: schedules command msg={}", msg.ts));
                let label = if let Cmd::SchedulesOf(l) = &cmd { l.clone() } else { String::new() };
                // A word no scheduled task carries as a label is a sentence for the agent
                // ("schedules を見せて"), not a label to answer "none" about
                if !label.is_empty()
                    && let Some(ask) = self.accounts.ask.clone()
                {
                    let got = ask
                        .ask_within(
                            |req_id| crate::bridge::gateway::link::LinkFrame::Schedule {
                                req_id,
                                from_channel: msg.channel.clone(),
                                from_thread: root_ts.to_string(),
                                action: "list".into(),
                                args: serde_json::json!({ "label": label }),
                            },
                            std::time::Duration::from_secs(5),
                        )
                        .await;
                    if let Ok(v) = &got
                        && v["tasks"].as_array().is_some_and(|t| t.is_empty())
                    {
                        ctx.info("bridge", &format!("schedules: no task has the label {label:?}; to the agent"));
                        return false;
                    }
                }
                if !self.ask_the_gateway(
                    crate::bridge::gateway::link::LinkFrame::Schedules {
                        channel: msg.channel.clone(),
                        thread_ts: root_ts.to_string(),
                        label,
                    },
                    &ctx,
                ) {
                    let text = crate::t!(
                        "Scheduled tasks are kept by a gateway; this machine has none.",
                        "定期タスクはゲートウェイが持ちます。このマシンにはありません。"
                    );
                    self.post(&msg.channel, root_ts, text, key);
                }
            }
            // Same: only the gateway knows every channel and machine
            Cmd::Routes => {
                ctx.info(
                    "bridge",
                    &format!("slack-events: channels command msg={}", msg.ts),
                );
                if !self.ask_the_gateway(
                    crate::bridge::gateway::link::LinkFrame::Routes {
                        channel: msg.channel.clone(),
                        thread_ts: root_ts.to_string(),
                    },
                    &ctx,
                ) {
                    let text = crate::t!(
                        "This machine works on its own — there are no other machines.",
                        "このマシンは単独で動いていて、ほかのマシンはありません。"
                    );
                    self.post(&msg.channel, root_ts, text, key);
                }
            }
            // Same: only the gateway keeps the records that name machines
            Cmd::RenameMachine(names) => {
                ctx.info("bridge", &format!("slack-events: rename-machine command msg={}", msg.ts));
                let Some((from, to)) = names else {
                    let text = crate::t!(
                        "Usage: `rename-machine <old name> <new name>`",
                        "使い方: `rename-machine <今の名前> <新しい名前>`"
                    );
                    self.post(&msg.channel, root_ts, text, key);
                    return true;
                };
                let ask = crate::bridge::gateway::link::LinkFrame::RenameMachine {
                    channel: msg.channel.clone(),
                    thread_ts: root_ts.to_string(),
                    from,
                    to,
                };
                if !self.ask_the_gateway(ask, &ctx) {
                    let text = crate::t!(
                        "This machine works on its own — there are no other machines.",
                        "このマシンは単独で動いていて、ほかのマシンはありません。"
                    );
                    self.post(&msg.channel, root_ts, text, key);
                }
            }
            // Same: only the gateway knows every machine, and it is the one that goes first
            Cmd::Update(version) => {
                ctx.info("bridge", &format!("slack-events: update command msg={}", msg.ts));
                if !self.ask_the_gateway(
                    crate::bridge::gateway::link::LinkFrame::StartUpdate {
                        channel: msg.channel.clone(),
                        thread_ts: root_ts.to_string(),
                        version: version.clone(),
                    },
                    &ctx,
                ) {
                    // **No machines: this one is the whole fleet.** Replace itself, then the same
                    // restart as SIGUSR1 (agents keep running). Off the main loop — a download takes a while
                    let (slack, channel, thread) = (self.deps.slack.clone(), msg.channel.clone(), root_ts.to_string());
                    tokio::spawn(async move {
                        let text = match crate::setup::update::update_alone(version.as_deref()).await {
                            Ok(None) => {
                                let me = env!("CARGO_PKG_VERSION");
                                crate::t!("Already on v{me}.", "すでに v{me} です。")
                            }
                            Ok(Some(tag)) => {
                                let _ = std::process::Command::new("kill")
                                    .args(["-USR1", &std::process::id().to_string()])
                                    .status();
                                crate::t!("Updated to {tag}. Restarting…", "{tag} に上げました。再起動します…")
                            }
                            Err(e) => crate::t!("Cannot update: {e}", "update できません: {e}"),
                        };
                        let _ = slack.post_message_no_unfurl(&channel, &text, Some(&thread)).await;
                    });
                }
            }
            Cmd::Owner(oc) => {
                ctx.info(
                    "bridge",
                    &format!(
                        "slack-events: owner-command '{}' args=[{}] msg={} channel={} dm={dm}",
                        oc.verb,
                        oc.args.join(" "),
                        msg.ts,
                        msg.channel
                    ),
                );
                self.owner_command(msg, oc, dm, root_ts, key, &ctx).await;
            }
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_commands_take_one_name() {
        let agent = crate::agent::fake::FakeAgent::default();
        let parse = |t: &str| Cmd::parse(&Message::new(t, Some("UBOT")), &agent);
        assert_eq!(parse("login"), Some(Cmd::Login));
        assert_eq!(parse("login acc-eu"), Some(Cmd::LoginAs("acc-eu".into())));
        assert_eq!(parse("<@UBOT> logout eu"), Some(Cmd::LogoutAs("eu".into())));
        assert_eq!(parse("logout"), Some(Cmd::Logout));
        assert_eq!(parse("account"), Some(Cmd::Account(None)));
        assert_eq!(parse("accounts"), Some(Cmd::Account(None)));
        assert_eq!(parse("account-change"), Some(Cmd::AccountCopy(None)));
        assert_eq!(parse("account-change ask-never"), Some(Cmd::AccountCopy(Some(crate::accounts::CopyMode::AskNever))));
        assert_eq!(parse("account-change ASK-EVERY"), Some(Cmd::AccountCopy(Some(crate::accounts::CopyMode::AskEvery))));
        assert_ne!(parse("account-change maybe"), Some(Cmd::AccountCopy(None)), "a value it does not know is not the command");
        assert_eq!(parse("account acc-jp"), Some(Cmd::Account(Some("acc-jp".into()))));
        assert_eq!(parse("account for the new project please"), None, "a sentence is not a command");
        assert_eq!(parse("login to the dashboard"), None);
        // Copied out of the `account` list or a reply, the name brings its marks along
        for t in ["account *acc-eu*", "account * acc-eu *", "account `acc-eu`", "account _acc-eu_", "account ~acc-eu~", "account\u{3000}acc-eu\u{3000}", "account *acc-eu* "] {
            assert_eq!(parse(t), Some(Cmd::Account(Some("acc-eu".into()))), "{t:?}");
        }
        assert_eq!(parse("login *personal*"), Some(Cmd::LoginAs("personal".into())));
        assert_eq!(parse("logout `personal`"), Some(Cmd::LogoutAs("personal".into())));
        // Words after the verb that are not an account name: a sentence for the agent, not an error
        // (Owner, 2026-12-06: "login した" was answered with the account-name rule)
        for t in ["login した", "logout したい", "account を見せて", "account Bad_Name", "login 3DM", "accounts どうなってる"] {
            assert_eq!(parse(t), None, "{t:?}");
        }
    }

    #[test]
    fn a_command_copied_as_code_is_still_a_command() {
        let agent = crate::agent::fake::FakeAgent::default();
        let parse = |t: &str| Cmd::parse(&Message::new(t, Some("UBOT")), &agent);
        assert_eq!(parse("`schedules`"), Some(Cmd::Schedules));
        assert_eq!(parse("<@UBOT> `schedules`"), Some(Cmd::Schedules));
        assert_eq!(parse("`schedules followup`"), Some(Cmd::SchedulesOf("followup".into())));
        assert_eq!(parse("`schedules` followup"), Some(Cmd::SchedulesOf("followup".into())));
        assert_eq!(parse("```\nstatus\n```"), Some(Cmd::Status));
        assert_eq!(parse("`effort` `high`"), Some(Cmd::Effort(Some("high".into()))));
        assert_eq!(parse("`stop`"), Some(Cmd::Stop));
        // Code further in is a sentence, as before
        assert_eq!(parse("look at `status` please"), None);
    }

    /// `channel` leaves archived channels out; `channel -a` asks for them too. Any other word after
    /// it is a sentence for the agent.
    #[test]
    fn channel_takes_only_the_a_switch() {
        let agent = crate::agent::fake::FakeAgent::default();
        let parse = |t: &str| Cmd::parse(&Message::new(t, Some("UBOT")), &agent);
        assert_eq!(parse("channel"), Some(Cmd::Channels(false)));
        assert_eq!(parse("<@UBOT> channels"), Some(Cmd::Channels(false)));
        for t in ["channel -a", "<@UBOT> channel -a", "channels -a", "`channel -a`", "channel --all"] {
            assert_eq!(parse(t), Some(Cmd::Channels(true)), "{t:?}");
        }
        for t in ["channel -b", "channel -a please", "channel の一覧を見せて"] {
            assert_eq!(parse(t), None, "{t:?}");
        }
    }

    /// Threshold crossing, and choosing when to lift the gate.
    #[test]
    fn the_usage_monitor_warns_once_per_threshold_and_gates_until_the_latest_wall() {
        // Return only crossed thresholds (don't warn twice at the same one)
        assert_eq!(UsageWatch::newly_crossed(75, 0), Vec::<u32>::new());
        assert_eq!(UsageWatch::newly_crossed(80, 0), vec![80]);
        assert_eq!(
            UsageWatch::newly_crossed(95, 0),
            vec![80, 90],
            "一気に跨いだら両方"
        );
        assert_eq!(
            UsageWatch::newly_crossed(95, 80),
            vec![90],
            "済んだ節目は出さない"
        );
        assert_eq!(UsageWatch::newly_crossed(95, 90), Vec::<u32>::new());

        let now = 1_785_387_600_000u64; // 2026-07-30T05:00Z = 14:00 JST on the 30th
        let row = |label: &str, pct: &str, reset: &str| UsageRow {
            label: label.into(),
            pct: pct.into(),
            reset: reset.into(),
        };
        // No window at its limit means no gate
        assert_eq!(
            UsageWatch::binding_limit_reset(&[row("Current session", "99", "at 11pm (Asia/Tokyo)")], now, 100.0),
            None
        );
        // The weekly wall applies even when the session is low. Block until the **later** one
        let rows = [
            row("Current session", "100", "at 4pm (Asia/Tokyo)"),
            row("Current week (all models)", "100", "at 11pm (Asia/Tokyo)"),
        ];
        let reset = UsageWatch::binding_limit_reset(&rows, now, 100.0).unwrap();
        assert_eq!(reset, WallClock::parse_reset_epoch("at 11pm (Asia/Tokyo)", now).unwrap());
        // A reset already in the past is not taken (the empty reset of a 0% row drops out the same way)
        assert_eq!(
            UsageWatch::binding_limit_reset(&[row("Current session", "100", "")], now, 100.0),
            None
        );
    }

    /// Telling who is named. Messages addressed to others also flow into a running thread,
    /// so "were we named" and "was someone else named" are answered separately.
    #[test]
    fn tells_our_own_mention_apart_from_someone_elses() {
        fn m<'a>(t: &'a str) -> Message<'a> {
            Message::new(t, Some("UBOT"))
        }
        assert!(m("<@UBOT> やって").mentions_bot());
        assert!(!m("<@UBOT> やって").mentions_someone_else());
        // Addressed to someone else — we are not named
        assert!(!m("<@UOTHER> おーい").mentions_bot());
        assert!(m("<@UOTHER> おーい").mentions_someone_else());
        // Both — we are called too
        assert!(m("<@UBOT> <@UOTHER> と相談して").mentions_bot());
        assert!(m("<@UBOT> <@UOTHER> と相談して").mentions_someone_else());
        // A plain follow-up naming nobody
        assert!(!m("ありがとう").mentions_bot());
        assert!(!m("ありがとう").mentions_someone_else());
        // Same with the display-name form (`<@ID|label>`)
        assert!(m("<@UBOT|claude> やって").mentions_bot());
    }

    /// Standing rules. **Letting our own MCP tools through is the key** — without it the agent
    /// asks on Slack "may I answer on Slack?" and stalls with nobody pressing the button.
    #[test]
    fn standing_tool_policy_lets_the_worker_answer_and_refuses_access_writes() {
        use ToolPermission as P;
        let dir = std::path::Path::new("/st");
        let none = serde_json::json!({});
        let file = |p: &str| serde_json::json!({ "file_path": p });

        // Our own: don't ask
        assert_eq!(
            P::decide("mcp__agentgw__reply", &none, dir),
            P::Allow("own MCP tool")
        );
        assert_eq!(
            P::decide(
                "Skill",
                &serde_json::json!({"skill": "agentgw:status"}),
                dir
            ),
            P::Allow("own skill")
        );
        assert_eq!(
            P::decide("WebFetch", &none, dir),
            P::Allow("read-only web tool")
        );
        assert_eq!(
            P::decide("Read", &file("/st/threads.json"), dir),
            P::Allow("own state read")
        );

        // Privilege escalation is refused without asking
        assert!(matches!(
            P::decide("Write", &file("/st/access.json"), dir),
            P::Deny(_)
        ));
        assert!(matches!(
            P::decide("Edit", &file("/home/u/.agentgw/access.json"), dir),
            P::Deny(_)
        ));

        // Everything else is a human's call
        assert_eq!(
            P::decide("Bash", &serde_json::json!({"command": "rm -rf /"}), dir),
            P::Ask
        );
        assert_eq!(P::decide("Read", &file("/etc/passwd"), dir), P::Ask);
        // Other MCP servers are not let through
        assert_eq!(P::decide("mcp__other__do_thing", &none, dir), P::Ask);
    }

    /// The response shape is **different** from stop's flat one. Get the nesting wrong and Claude Code ignores it.
    #[test]
    fn perm_decision_output_is_the_nested_shape() {
        let v = ToolPermission::decision_output("allow", "Slack bridge (own MCP tool)");
        assert_eq!(
            v["hookSpecificOutput"]["hookEventName"],
            "PermissionRequest"
        );
        assert_eq!(v["hookSpecificOutput"]["decision"]["behavior"], "allow");
        assert_eq!(
            v["hookSpecificOutput"]["decision"]["message"],
            "Slack bridge (own MCP tool)"
        );
    }



    #[test]
    fn whole_message_only_is_a_command() {
        assert!(Message::new("stop", None).is("stop"));
        assert!(Message::new("  STOP ", None).is("stop"));
        assert!(Message::new("🛑", None).is("stop")); // emoji alias
        assert!(Message::new(":red_circle:", None).is("stop"));
        assert!(!Message::new("stop the deploy", None).is("stop")); // doesn't fire mid-sentence
        assert!(Message::new("？", None).is("help")); // full-width
        assert!(Message::new("ステータス", None).is("status"));
        assert!(Message::new("bye", None).is("exit"));
        // Our own bot mention is stripped. Others' mentions are not
        assert!(Message::new("<@UBOT> stop", Some("UBOT")).is("stop"));
        assert!(!Message::new("<@UOTHER> stop", Some("UBOT")).is("stop"));
    }

    #[test]
    fn arg_commands_parse_by_shape() {
        let agent = crate::agent::fake::FakeAgent::default();
        let model = |v: &str| agent.canonical_model(v);
        let modes = Cmd::listed(agent.modes());
        assert_eq!(
            Cmd::value_of(&Message::new("model opus", None), "model", model),
            Some(Some("opus".into()))
        );
        assert_eq!(
            Cmd::value_of(&Message::new("model sonet", None), "model", model),
            Some(Some("sonnet".into()))
        );
        assert_eq!(
            Cmd::value_of(&Message::new("model", None), "model", model),
            Some(None)
        );
        assert_eq!(
            Cmd::value_of(
                &Message::new("model の説明をして", None),
                "model",
                model
            ),
            None
        ); // a sentence passes through
        assert_eq!(
            Cmd::value_of(
                &Message::new("effort xhigh", None),
                "effort",
                Cmd::listed(agent.effort_levels())
            ),
            Some(Some("xhigh".into()))
        );
        assert_eq!(
            Cmd::value_of(&Message::new("mode plan", None), "mode", &modes),
            Some(Some("plan".into()))
        );
        assert_eq!(
            Cmd::value_of(&Message::new("MODE", None), "mode", &modes),
            Some(None)
        );
        assert_eq!(
            Cmd::value_of(&Message::new("mode bypass", None), "mode", &modes),
            None
        ); // not among the arguments = a sentence
        assert_eq!(
            Cmd::value_of(&Message::new("mode を実装して", None), "mode", &modes),
            None
        );
        // `pwd` shows and takes nothing. Anything after it does not fit the command, so the message
        // is a sentence for the agent (Owner, 2026-12-06: "フォーマットに合わない場合は、Agent に送らないとだめ")
        assert_eq!(Cmd::pwd(&Message::new("pwd", None)), Some(true));
        assert_eq!(Cmd::pwd(&Message::new("pwd /srv/app", None)), None);
        assert_eq!(Cmd::pwd(&Message::new("pwd の使い方", None)), None);
        assert_eq!(Cmd::pwd(&Message::new("please pwd", None)), None); // not the first word = a sentence

        // `cd` and `route` read the same shapes — the scope is the verb, not where it was typed
        for verb in ["cd", "route"] {
            let t = |body: &str| Cmd::target(&Message::new(body, None), verb);
            let on = |m: &str, p: Option<&str>| {
                Some(Target::Machine { machine: m.into(), path: p.map(str::to_string) })
            };
            assert!(matches!(t(&format!("{verb} /a b/c")), Some(Target::Path(p)) if p == "/a b/c"));
            assert_eq!(t(&format!("{verb} ./dev")), Some(Target::Path("./dev".into())));
            // A path starts with / ~ or . — any other first word is a machine
            assert_eq!(t(&format!("{verb} /a:b")), Some(Target::Path("/a:b".into())));
            assert_eq!(t(&format!("{verb} laptop")), on("laptop", None));
            assert_eq!(t(&format!("{verb} laptop:")), on("laptop", None));
            assert_eq!(t(&format!("{verb} hub:~/a b")), on("hub", Some("~/a b")));
            // Starts with the verb but isn't one of the forms → a sentence for the agent (Owner, 2026-12-06)
            assert_eq!(t(&format!("{verb} is handy")), None);
            assert_eq!(t(&format!("{verb} 何か変な値")), None);
            assert_eq!(t(verb), Some(Target::Usage)); // bare: says nothing about where
            assert_eq!(t(&format!("please {verb} /x")), None);
        }
        assert!(Cmd::owner(&Message::new("confirm-asks off", None)).is_none(), "gone with the Run button");
        let oc = Cmd::owner(&Message::new("warm on <#C1|general>", None)).unwrap();
        assert_eq!((oc.verb, oc.args.len()), ("warm", 2));
        assert!(Cmd::owner(&Message::new("warm の話をしよう", None)).is_none()); // no on/off = a sentence
        assert!(Cmd::owner(&Message::new("set-home", None)).is_some());
        assert!(Cmd::owner(&Message::new("set-home here", None)).is_none()); // with an argument, it's a sentence
    }

    /// Minimal net for the hand-written scans (id shape, mention, stripping our own mention).
    #[test]
    fn id_shapes_and_mentions() {
        assert!(SlackId::is_user("U012AB") && !SlackId::is_user("U") && !SlackId::is_user("BU12"));
        assert!(SlackId::is_bot("B01") && SlackId::is_channel("C01") && SlackId::is_channel("G01"));
        assert_eq!(
            SlackId::from_user_mention("<@U01|alice>").as_deref(),
            Some("U01")
        );
        assert_eq!(SlackId::from_user_mention("U01").as_deref(), Some("U01")); // a bare id works too
        assert_eq!(
            SlackId::from_channel_mention("<#C01|general>").as_deref(),
            Some("C01")
        );
        assert_eq!(SlackId::from_channel_mention("<@U01>"), None);
        // Our mention is stripped and the argument's case is preserved
        assert_eq!(
            Message::new("<@UBOT> pwd /Users/Me", Some("UBOT"))
                .verb_args("pwd")
                .unwrap(),
            ["/Users/Me"]
        );
        let agent = crate::agent::fake::FakeAgent::default();
        let is_command = |text: &str| Cmd::parse(&Message::new(text, None), &agent).is_some();
        assert!(is_command("restart") && is_command("pwd"));
        assert!(!is_command("restart してください"));
    }

    #[test]
    fn update_takes_only_a_version_as_its_argument() {
        let agent = crate::agent::fake::FakeAgent::default();
        let parse = |text: &str| Cmd::parse(&Message::new(text, None), &agent);
        assert_eq!(parse("update"), Some(Cmd::Update(None)));
        assert_eq!(parse("update v0.56.0"), Some(Cmd::Update(Some("0.56.0".into()))));
        assert_eq!(parse("update 0.56.0"), Some(Cmd::Update(Some("0.56.0".into()))));
        // A sentence goes to the agent
        assert_eq!(parse("update the docs"), None);
    }

    #[test]
    fn rename_machine_takes_two_names() {
        let agent = crate::agent::fake::FakeAgent::default();
        let parse = |text: &str| Cmd::parse(&Message::new(text, None), &agent);
        let parse_ours = |text: &str| Cmd::parse(&Message::new(text, Some("UBOT")), &agent);
        assert_eq!(
            parse_ours("<@UBOT> rename-machine tyo-mpv5l mac"),
            Some(Cmd::RenameMachine(Some(("tyo-mpv5l".into(), "mac".into()))))
        );
        assert_eq!(parse("rename-machine Old New"), Some(Cmd::RenameMachine(Some(("Old".into(), "New".into())))));
        // The bare verb gets the usage; anything else but two names is a sentence for the agent
        assert_eq!(parse("rename-machine"), Some(Cmd::RenameMachine(None)));
        assert_eq!(parse("rename-machine mac"), None);
        assert_eq!(parse("rename-machine a b c"), None);
    }

    #[test]
    fn stale_command_detection() {
        // A ts posted before startup (=100_000ms) is dead as a command
        assert!(Cmd::Stop.stale_reason("99.000000", 100_000, 0).is_some());
        assert!(Cmd::Stop.stale_reason("101.000000", 100_000, 0).is_none());
        assert!(Cmd::Stop.stale_reason("101.000000", 100_000, 1).is_some()); // redelivery
        assert!(Cmd::Stop.stale_reason("garbage", 100_000, 0).is_none()); // fail-open
    }

}
