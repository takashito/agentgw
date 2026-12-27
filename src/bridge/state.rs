//! What the Bridge remembers and decides on its own. Its only I/O is the state files.

use std::collections::HashMap;
use std::path::PathBuf;

use crate::chat::{ChannelKind, InboundMsg, ThreadKey};
use crate::log::LogCtx;
use crate::state_dir::{StateDir, json_obj, write_atomic_at};


/// A stable, tmux-safe key per repo. djb2 → base36. Built by [`PoolKey::of_cwd`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PoolKey(String);

impl PoolKey {
    /// A stable, tmux-safe pool key per repo. djb2 → base36 (hashed as i32, then
    /// base36 as u32). Keeps window names short whatever the path length.
    pub fn of_cwd(cwd: &str) -> PoolKey {
        PoolKey(Self::key_str(cwd))
    }

    fn key_str(cwd: &str) -> String {
        let mut h: i32 = 5381;
        // Same as JS charCodeAt = UTF-16 code units
        for u in cwd.encode_utf16() {
            h = h.wrapping_shl(5).wrapping_add(h).wrapping_add(u as i32);
        }
        let mut n = h as u32;
        if n == 0 {
            return "repo-0".to_string();
        }
        let mut buf = Vec::new();
        while n > 0 {
            buf.push(char::from_digit(n % 36, 36).unwrap() as u8);
            n /= 36;
        }
        buf.reverse();
        format!("repo-{}", String::from_utf8(buf).unwrap())
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for PoolKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl PartialEq<&str> for PoolKey {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

/// One lifecycle milestone (which event number / ms since the previous one / ms since spawn).
///
/// Arrival times are stamped on **one clock**, so the gaps between events are authoritative
/// (no clock skew between processes mixed in).
pub struct Milestone {
    pub seq: u32,
    pub since_prev_ms: u64,
    pub since_spawn_ms: u64,
}

impl Milestone {
    /// The lifecycle log text; must not change by a single character.
    pub fn message(&self, key: &ThreadKey, event: &str) -> String {
        format!(
            "thread={key} #{} {event} +{}ms (since spawn +{}ms)",
            self.seq, self.since_prev_ms, self.since_spawn_ms
        )
    }
}

/// The per-thread timeline itself. The thing that stamps [`Milestone`]s.
///
/// Its job is to own **one clock** (so no clock skew between processes leaks in; gaps always come from here).
#[derive(Default)]
pub struct Lifecycle {
    /// key → (spawn_at, prev_at, seq)
    state: HashMap<ThreadKey, (u64, u64, u32)>,
}

impl Lifecycle {
    pub fn new() -> Self {
        Self::default()
    }

    /// `spawn` (or the first event for an unknown key) resets that key's timeline.
    pub fn record(&mut self, key: &ThreadKey, event: &str, now_ms: u64) -> Milestone {
        let s = self.state.entry(key.clone()).or_insert((now_ms, now_ms, 0));
        if event == "spawn" {
            *s = (now_ms, now_ms, 0);
        }
        s.2 += 1;
        let m = Milestone {
            seq: s.2,
            // The wall clock can go backwards — clamp negative gaps to 0
            since_prev_ms: now_ms.saturating_sub(s.1),
            since_spawn_ms: now_ms.saturating_sub(s.0),
        };
        s.1 = now_ms;
        m
    }
}

// ─── ledgers: threads.json / access.json ───────────────────────────────────────
// Only threads' agent_id/channel_id/repo_path and access's owner/routes are used.
// The rest round-trips through the flatten catch-all (so production JSON carries over unconverted on switchover day).

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// A dialog offered to a thread as buttons, written down so a restart does not orphan them.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PendingDialog {
    /// The tag the buttons carry.
    #[serde(rename = "reqId")]
    pub req_id: String,
    /// ts of the post whose buttons are waiting.
    #[serde(rename = "promptTs")]
    pub prompt_ts: String,
    /// The window whose screen holds the dialog.
    pub window: String,
    /// What was asked, so the answered post can show it again.
    pub dialog: crate::agent::Dialog,
    /// The question tool's questions, when the prompt is its form. Empty for a dialog read off
    /// the screen, which is answered row by row instead.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<crate::agent::Question>,
    /// When it was posted (epoch ms). Records written before this was kept have none; the
    /// post's own ts says it then.
    #[serde(rename = "postedMs", default, skip_serializing_if = "Option::is_none")]
    pub posted_ms: Option<u64>,
}

/// One thread in threads.json = **what the Bridge remembers about that thread**
/// (which session handles it / where it runs / what was allowed).
///
/// Unknown fields round-trip through `extra` — so production JSON carries over unconverted on switchover day.
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct ThreadEntry {
    /// **The on-disk name is `session_id`, as in the Bun version.**
    /// The alias also accepts dev state written back when it was the custom `agent_id` —
    /// if the names disagreed, dropping production's threads.json in on switchover day would make every
    /// thread look like "no session" and start over in a new session (key to unconverted carry-over).
    #[serde(
        rename = "session_id",
        alias = "agent_id",
        skip_serializing_if = "Option::is_none"
    )]
    pub agent_id: Option<String>,
    /// The id Claude Code itself gives the conversation, when it is not `agent_id`: a conversation
    /// copied to another account goes on as a new conversation with an id of its own, while the agent
    /// keeps answering to `agent_id`. The next waking continues this one, not the original (which
    /// would ask about the account again and make one more copy).
    #[serde(rename = "claudeSessionId", skip_serializing_if = "Option::is_none")]
    pub claude_session: Option<String>,
    /// Tool names **a person clicked** "don't ask again" for in this thread.
    /// There is no path for a session to write this itself (a structural guard against prompt injection).
    #[serde(rename = "allowedTools", skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_path: Option<String>,
    /// The thread's topic (first 60 characters of the opening message). Becomes the link text in `status`.
    /// Written in the same shape as before — so production values are read as-is on switchover day
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    /// A person named this thread's session by hand (Slack's `agent_session_title_changed`).
    /// **Their name wins from then on** — neither the opening message nor the agent overwrites it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title_locked: Option<bool>,
    /// The name the thread's session carries now, as far as this Bridge knows: what the agent set
    /// (written once Slack took it) or what a person renamed it to. Rides every delivery as
    /// `thread_title`, so the agent can tell when the conversation has moved on from it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The newest message this Bridge saw in the thread: its ts, and the first 60 characters.
    ///
    /// **`status` links to this, not to the root.** A permalink to the root opens the thread at its
    /// first message, leaving a long thread to be scrolled by hand (user, 2026-09-22). Slack's
    /// permalink for a reply carries the root in `thread_ts`, so it opens the same thread, already
    /// down where the conversation is.
    #[serde(rename = "lastTs", skip_serializing_if = "Option::is_none")]
    pub last_ts: Option<String>,
    #[serde(rename = "lastText", skip_serializing_if = "Option::is_none")]
    pub last_text: Option<String>,
    /// Requests handed over that **have no reply yet** (moved from pending.json on 2026-08-02).
    ///
    /// **Not the same as** the entry's `pending` (inside `extra`) — that one is the delivery queue of
    /// "not handed over yet"; this one marks "handed over but no reply". The names are confusing, so
    /// this uses the Bun version's name (inflight). Written in one place only: [`Ledger::flush`].
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub inflight: Vec<Inflight>,
    /// ts of permission prompts waiting for a person right now. **More than one** — tool calls can come
    /// in parallel.
    ///
    /// Only the paper in Slack is kept. The way back to the agent's hook is a channel inside the process
    /// and cannot be carried over, so a restart leaves a prompt whose buttons do nothing; this is what
    /// lets the next start say so instead of leaving it there.
    #[serde(rename = "permPrompts", default, skip_serializing_if = "Vec::is_empty")]
    pub perm_prompts: Vec<String>,
    /// ts of the MCP servers' confirmations waiting for a person ([`crate::bridge`]'s `confirm`). As with
    /// a permission prompt, the way back to the agent dies with the process: after a restart Claude Code
    /// draws the confirmation itself, and this post is rewritten to say so.
    #[serde(rename = "confirmPrompts", default, skip_serializing_if = "Vec::is_empty")]
    pub confirm_prompts: Vec<String>,
    /// The question or dialog this thread is waiting on an answer to, if any.
    ///
    /// **Kept whole, unlike a permission prompt.** A permission prompt's way back to the agent
    /// is a channel inside the process and dies with it, so the next start can only apologise.
    /// A dialog is different: it is still on the agent's screen, and answering it is pressing
    /// keys. All the next start needs is what was asked and where — so it is written down, and
    /// the buttons keep working across a restart.
    #[serde(rename = "dialogPrompt", default, skip_serializing_if = "Option::is_none")]
    pub dialog_prompt: Option<PendingDialog>,
    /// Where this conversation was before it was moved here.
    ///
    /// **Told to the agent when it is woken**, because every path in its own record is from the old
    /// place and the same files are not promised to be here.
    #[serde(rename = "movedFrom", skip_serializing_if = "Option::is_none")]
    pub moved_from: Option<MovedFrom>,
    /// The Claude Code account this thread's conversation was started on (`account <name>`).
    /// Woken again (`--resume`) on the same one; absent = `default` (or a thread from before
    /// accounts).
    #[serde(rename = "account", default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    /// The config folder (`CLAUDE_CONFIG_DIR`) this thread's conversation was last started with;
    /// absent = agentgw's own (`~/.claude`), which is what every conversation from before accounts
    /// ran on. Compared with its account's folder now, to tell whether it must be started again.
    #[serde(rename = "configDir", default, skip_serializing_if = "Option::is_none")]
    pub config_dir: Option<String>,
    /// The machine this thread is being handled by. **Written and read by the gateway only** — a
    /// machine has no use for it, since everything reaching a machine is already its own.
    ///
    /// **This is what stops a channel's assignment from dragging live threads with it.** Before it,
    /// forwarding went by channel alone: pointing a channel at another machine sent an ongoing
    /// thread's messages somewhere that had never heard of it, and they were dropped as not
    /// addressed to anyone (measured 2026-09-23).
    ///
    /// **Only threads the bot is in are recorded** — a message addressed to it, or its own post. So
    /// a record also answers "is this the bot's conversation" (what lets the gateway answer a
    /// follow-up without a mention while the thread's machine is offline).
    ///
    /// Absent means the bot has not been in the thread, or it started before this was recorded.
    /// Then the channel's assignment decides, which is what every thread did before.
    ///
    /// **On disk it is `machine`.** The earlier `bridge` key was written for every thread in a
    /// channel, the bot's or not, so it cannot answer that question; [`Threads::load`] drops it.
    #[serde(rename = "machine", skip_serializing_if = "Option::is_none")]
    pub bridge: Option<String>,
    /// This thread was opened by **an agent in another thread** asking for something (`ask_channel`).
    ///
    /// The gateway keeps it to check follow-ups and to know where replies go back; the machine running
    /// the thread keeps it to know which threads to tell when a person is needed here.
    #[serde(rename = "askedFrom", skip_serializing_if = "Option::is_none")]
    pub asked_from: Option<AskedFrom>,
    /// Requests from the asking agent that this thread's agent passed on (`ask_channel`) or only
    /// acknowledged: it still owes that agent an answer, and its next real reply is it.
    #[serde(rename = "askOwed", default, skip_serializing_if = "Vec::is_empty")]
    pub ask_owed: Vec<String>,
    /// Owed requests already woken once after the agent's window was lost (a machine reboot).
    /// A second loss before the answer tells the asker instead of waking them again.
    #[serde(rename = "owedResumed", default, skip_serializing_if = "Vec::is_empty")]
    pub owed_resumed: Vec<String>,
    /// This asked thread's copy of its progress in the thread that asked (`bridge::mirror`): kept here
    /// so a restart rewrites the same post, and marks it done, instead of opening a second one.
    #[serde(rename = "askCopy", default, skip_serializing_if = "Option::is_none")]
    pub ask_copy: Option<AskCopy>,
    /// Where the thread stands after a `done` that did not end it, its issue being open
    /// ([`crate::bridge::done_check`]).
    #[serde(rename = "doneCheck", default, skip_serializing_if = "Option::is_none")]
    pub done_check: Option<crate::bridge::done_check::DoneCheck>,
    /// The newest `done` taken in this thread, by its ts. One that comes in after a restart is told
    /// by this from one the process before already took.
    #[serde(rename = "doneSeen", default, skip_serializing_if = "Option::is_none")]
    pub done_seen: Option<String>,
    /// The scheduled run (`S12-R5`) this thread was opened for: by its instruction, or by a request from
    /// it. **Nobody marks such a thread done**, so the bot's Home takes it for finished once its work is
    /// over. Gone once a person writes in the thread: it is theirs to finish then.
    #[serde(rename = "openedByRun", default, skip_serializing_if = "Option::is_none")]
    pub opened_by_run: Option<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// The post copying an asked thread's progress into the thread that asked: where it is, and what it
/// last showed of the progress report (the sticky's rows are drawn again by the next turn).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AskCopy {
    pub channel: String,
    #[serde(rename = "threadTs")]
    pub thread_ts: String,
    pub ts: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub link: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<String>,
}

/// Where an asked thread was asked from, and how far the exchange has got.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AskedFrom {
    pub channel: String,
    pub thread_ts: String,
    pub state: AskState,
    /// The gateway delivered a request and no answer or dead end has come back yet.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub outstanding: bool,
    /// Replies that could not be handed over because the asking machine was offline.
    #[serde(default, skip_serializing_if = "no_missed")]
    pub missed: u32,
    /// A person closed the asking thread (`exit`): replies are no longer delivered there. Closing a
    /// thread now also closes what it asked (`state` = `Ended`); this stays for records from before.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub origin_closed: bool,
    /// The line in the asking thread that says what was asked (`📤 …`), rewritten as the ask moves on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<String>,
    /// The few words naming the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// The exchange was closed and its agent has not yet been told to stop (`"done"` / `"canceled"`,
    /// what it closed as): set together with the close, cleared once the stop reaches the machine,
    /// sent again when an offline machine comes back. Kept in threads.json so a restart keeps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stop_owed: Option<String>,
    /// Closed by someone other than the thread the exchange belongs to: in bulk (`end_ask` with
    /// `idle_days`) or from another thread of the asking channel. A follow-up opens it again, so a
    /// close made from afar can be undone by simply carrying on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub reopenable: bool,
    /// The issue the request is about (`OPS-41`), read from the head of the request or its title, so
    /// a later new ask for the same issue can be pointed here. Absent on records from before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub issue: Option<String>,
    /// Closed because a person typed `exit` in a thread above it (or in this thread): which thread,
    /// and when. When that thread is written in again, the exchange opens again
    /// (`AGENTGW_RESUME_AFTER_EXIT`), the top of the tree first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_closed: Option<ExitMark>,
    /// What the asked thread's last reply to this request said it was (`done` / `question` /
    /// `progress`), until a new request in the exchange is delivered. Absent before its first reply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_kind: Option<String>,
}

/// The `exit` that closed an exchange: the thread it was typed in, and when (ms).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ExitMark {
    pub channel: String,
    pub thread_ts: String,
    pub at_ms: u64,
}

fn no_missed(n: &u32) -> bool {
    *n == 0
}

/// `Ended` refuses follow-ups (a person typed `exit` in the asked thread, or the asking agent closed it
/// with `end_ask`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AskState {
    Approved,
    /// `pending` is an ask left waiting for the Run button, which no longer exists: it was never
    /// delivered, so it reads as ended.
    #[serde(alias = "pending")]
    Ended,
}

/// Where a moved conversation used to live.
#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq, Eq)]
pub struct MovedFrom {
    pub machine: String,
    pub path: String,
}

impl ThreadEntry {
    pub fn new(channel_id: &str, agent_id: &str) -> Self {
        Self {
            agent_id: Some(agent_id.to_string()),
            channel_id: Some(channel_id.to_string()),
            ..Default::default()
        }
    }

    /// Whether a thread stands above this one that takes what it asks to the Owner. A scheduled run that
    /// asked is over within minutes and has nobody to take it to: such a thread asks the Owner itself.
    pub fn asked_by_thread(&self) -> bool {
        self.asked_from.as_ref().is_some_and(|a| !crate::chat::is_quiet(&a.channel))
    }

    /// The threads.json entry shell used when binding a worker claimed from the pool to a thread.
    /// The caller puts claimed.session_id into `agent_id`.
    pub fn for_pool_assignment(channel_id: &str, cwd: &str, topic: Option<String>) -> ThreadEntry {
        ThreadEntry {
            channel_id: Some(channel_id.to_string()),
            repo_path: Some(cwd.to_string()),
            topic,
            ..Default::default()
        }
    }
}

/// threads.json — top level is thread_ts → entry. BTreeMap for a stable key order.
#[derive(Default)]
pub struct Threads {
    pub entries: BTreeMap<String, ThreadEntry>,
    path: Option<PathBuf>,
}

impl Threads {
    pub fn from_str(src: &str) -> serde_json::Result<Self> {
        Ok(Self {
            entries: Self::drop_old_routes(serde_json::from_str(src)?),
            path: None,
        })
    }

    /// **Don't stay quiet about failing to read.** "No file" (first start = normal) and "there but
    /// unreadable / corrupt" (an accident) mean opposite things, yet both were squashed into "empty" by
    /// `.ok()`. To `Bridge::reap_stray_windows` an empty table means "every window's owner is
    /// unknown", so **running agents got closed one after another** (3 of them on a real machine, 2026-08-03).
    /// And not a single log line came out, so there was no way to trace why afterwards. **Missing is
    /// normal, unreadable is an accident** — keep them apart and log only the accident as error.
    pub fn load(dir: &StateDir) -> Self {
        let path = dir.join("threads.json");
        let entries = match std::fs::read_to_string(&path) {
            Ok(src) => serde_json::from_str(&src).unwrap_or_else(|e| {
                LogCtx::default().error(
                    "bridge",
                    &format!(
                        "threads.json is corrupt ({e}) — every thread lost its worker; \
                         live windows are NOT closed, but delivery starts from scratch"
                    ),
                );
                Default::default()
            }),
            // First start. There are simply no threads yet, so start empty without a word
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Default::default(),
            Err(e) => {
                LogCtx::default().error(
                    "bridge",
                    &format!("could not read threads.json ({e}) — every thread lost its worker"),
                );
                Default::default()
            }
        };
        Self {
            entries: Self::unlink_same_channel_asks(Self::drop_shared_agents(Self::drop_old_routes(entries))),
            path: Some(path),
        }
    }

    /// **The threads of one channel are not linked** (the Owner's call, 2026-12-01): a thread asked from
    /// another thread of its own channel, recorded before that, loses the link — what it owed the asker,
    /// and its progress copy there, go with it. The thread and its agent are left running, and what it
    /// asked of other channels stays as it is. Done at load, so both the gateway (its asks) and the
    /// machine (where it tells the asker) start without it; the file follows at the next save.
    fn unlink_same_channel_asks(mut entries: BTreeMap<String, ThreadEntry>) -> BTreeMap<String, ThreadEntry> {
        for (ts, e) in entries.iter_mut() {
            let same = matches!((&e.channel_id, &e.asked_from), (Some(c), Some(a)) if *c == a.channel);
            if same {
                LogCtx::default().info(
                    "bridge",
                    &format!("threads.json: {ts} was asked from another thread of its own channel; unlinked"),
                );
                e.asked_from = None;
                e.ask_owed.clear();
                e.owed_resumed.clear();
                e.ask_copy = None;
            }
        }
        entries
    }

    /// **One agent belongs to one thread.** When two rows name the same session, the newest thread keeps
    /// it and the older ones let go: an agent is only ever handed on to a thread that started later.
    /// Left shared, every hook resolved to the older thread, so the newer one never saw its messages
    /// taken in and warned they never arrived (a stale pool designation once handed one agent to two).
    fn drop_shared_agents(mut entries: BTreeMap<String, ThreadEntry>) -> BTreeMap<String, ThreadEntry> {
        let ts = |k: &str| k.parse::<f64>().unwrap_or(0.0);
        let mut owner: BTreeMap<String, String> = BTreeMap::new();
        for (k, e) in &entries {
            if let Some(sid) = &e.agent_id {
                let newer = owner.get(sid).is_none_or(|o| ts(k) > ts(o));
                if newer {
                    owner.insert(sid.clone(), k.clone());
                }
            }
        }
        for (k, e) in entries.iter_mut() {
            let Some(sid) = e.agent_id.clone() else { continue };
            if owner.get(&sid) != Some(k) {
                LogCtx::default().info(
                    "bridge",
                    &format!(
                        "thread {k} let go of session {sid} — thread {} holds it too and is newer",
                        owner[&sid]
                    ),
                );
                e.agent_id = None;
            }
        }
        entries
    }

    /// Forget the old `bridge` key: it was written for every thread in a channel, whether the bot
    /// was in it or not (2026-09-30, user's decision to drop rather than keep). A row that held nothing
    /// else goes with it. The file itself is rewritten on the next save.
    fn drop_old_routes(mut entries: BTreeMap<String, ThreadEntry>) -> BTreeMap<String, ThreadEntry> {
        for e in entries.values_mut() {
            e.extra.remove("bridge");
        }
        entries.retain(|_, e| serde_json::to_value(&*e).is_ok_and(|v| v != serde_json::json!({})));
        entries
    }

    pub fn to_string_pretty(&self) -> serde_json::Result<String> {
        serde_json::to_string_pretty(&self.entries)
    }

    pub fn save(&self) -> std::io::Result<()> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        write_atomic_at(path, &self.to_string_pretty()?)
    }

    pub fn get(&self, thread_ts: &str) -> Option<&ThreadEntry> {
        self.entries.get(thread_ts)
    }

    /// Whether this thread is **already running** (`isThreadActive`). If so, a channel
    /// follow-up is accepted without a mention. `pending` / `paused` count as not running.
    pub fn is_active(&self, thread_ts: &str) -> bool {
        !matches!(self.status_of(thread_ts), "pending" | "paused" | "none")
    }

    /// `getThreadStatus` — an unknown thread is `none`, an entry without `status` is `active`.
    pub fn status_of(&self, thread_ts: &str) -> &str {
        match self.get(thread_ts) {
            None => "none",
            Some(e) => match e.extra.get("status").and_then(|v| v.as_str()) {
                Some(s @ ("pending" | "paused")) => s,
                _ => "active",
            },
        }
    }

    /// Parks a not-yet-delivered message in threads.json (`enqueuePending`).
    /// **Idempotent on message_id** — the same message is never queued twice. Creates a minimal entry if missing
    /// (never drop it just because there is nowhere to park it).
    pub fn enqueue_pending(&mut self, thread_ts: &str, channel: &str, msg: &InboundMsg) {
        let e = self.entries.entry(thread_ts.to_string()).or_default();
        if e.channel_id.is_none() {
            e.channel_id = Some(channel.to_string());
        }
        let mut queue = match e.extra.get("pending") {
            Some(serde_json::Value::Array(a)) => a.clone(),
            _ => Vec::new(),
        };
        if queue
            .iter()
            .any(|m| m["meta"]["message_id"].as_str() == Some(msg.ts.as_str()))
        {
            return;
        }
        let mut parked = serde_json::json!({
            "meta": {
                "channel_id": msg.channel,
                "message_id": msg.ts,
                "thread_ts": thread_ts,
                "user": msg.user,
            },
            // Keep the body and attachments **as they are**, so the same envelope can be built on restore
            "text": msg.text,
            "file_paths": msg.file_paths,
            "file_errors": msg.file_errors,
        });
        // Whose words these are: without it another agent's reply or the gateway's notice came back
        // after a restart as a person's message
        if let Some(from) = msg.from_agent.as_ref().and_then(|o| serde_json::to_value(o).ok()) {
            parked["from_agent"] = from;
        }
        queue.push(parked);
        e.extra
            .insert("pending".into(), serde_json::Value::Array(queue));
    }

    /// Takes out the parked messages and **deletes** them (`drainPending`).
    pub fn drain_pending(&mut self, thread_ts: &str) -> Vec<InboundMsg> {
        let Some(e) = self.entries.get_mut(thread_ts) else {
            return Vec::new();
        };
        let Some(serde_json::Value::Array(queue)) = e.extra.remove("pending") else {
            return Vec::new();
        };
        let channel_kind = |c: &str| {
            if c.starts_with('D') {
                ChannelKind::Dm
            } else {
                ChannelKind::Channel
            }
        };
        queue
            .into_iter()
            .filter_map(|m| {
                let channel = m["meta"]["channel_id"].as_str()?.to_string();
                Some(InboundMsg {
                    channel_kind: channel_kind(&channel),
                    channel,
                    ts: m["meta"]["message_id"].as_str()?.to_string(),
                    thread_ts: Some(thread_ts.to_string()),
                    user: m["meta"]["user"].as_str().map(str::to_string),
                    is_bot: false,
                    bot_id: None,
                    text: m["text"].as_str().unwrap_or_default().to_string(),
                    files: Vec::new(),
                    file_paths: m["file_paths"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default(),
                    file_errors: m["file_errors"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default(),
                    reaction: None,
                    deleted_ts: None,
                    edited: None,
                    session_title: None,
                    from_agent: serde_json::from_value(m["from_agent"].clone()).ok(),
                })
            })
            .collect()
    }

    /// Roots of threads holding parked messages (where to pick up again at startup).
    pub fn threads_with_pending(&self) -> Vec<String> {
        self.entries
            .iter()
            .filter(|(_, e)| {
                matches!(e.extra.get("pending"), Some(serde_json::Value::Array(a)) if !a.is_empty())
            })
            .map(|(ts, _)| ts.clone())
            .collect()
    }

    /// Counts one more consecutive bot post and returns the streak (`bumpBotStreak`). 0 if there is no entry —
    /// **nothing to count** (a thread nobody has spoken in yet).
    pub fn bump_bot_streak(&mut self, thread_ts: &str) -> u64 {
        let Some(e) = self.entries.get_mut(thread_ts) else {
            return 0;
        };
        let next = e
            .extra
            .get("bot_streak")
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(0)
            + 1;
        e.extra.insert("bot_streak".into(), next.into());
        next
    }

    /// Loop breaker — pauses this thread (`pauseThread`). Bots can't get in until a person speaks.
    pub fn pause(&mut self, thread_ts: &str) {
        if let Some(e) = self.entries.get_mut(thread_ts) {
            e.extra
                .insert("status".into(), serde_json::Value::String("paused".into()));
        }
    }

    /// A person spoke — reset the streak and resume a paused thread (`resetThreadStreak`).
    /// `pending` (not started yet) is left alone. Returns whether it was paused.
    pub fn reset_bot_streak(&mut self, thread_ts: &str) -> bool {
        let was_paused = self.status_of(thread_ts) == "paused";
        let Some(e) = self.entries.get_mut(thread_ts) else {
            return false;
        };
        if e.extra.get("status").and_then(|v| v.as_str()) == Some("pending") {
            return false;
        }
        e.extra.insert("bot_streak".into(), 0u64.into());
        if was_paused {
            e.extra
                .insert("status".into(), serde_json::Value::String("active".into()));
        }
        was_paused
    }

    pub fn upsert(&mut self, thread_ts: &str, entry: ThreadEntry) {
        self.entries.insert(thread_ts.to_string(), entry);
    }

    /// Every thread that has a machine recorded — the gateway's forwarding table.
    pub fn bridges(&self) -> BTreeMap<String, String> {
        self.entries
            .iter()
            .filter_map(|(ts, e)| Some((ts.clone(), e.bridge.clone()?)))
            .collect()
    }

    /// Record which machine is handling a thread, leaving the row's other settings alone.
    ///
    /// **Only the Bridge writes threads.json**, so the gateway asks for this instead of writing the
    /// file itself — two writers would each save a whole file built from its own older copy, and
    /// whichever finished last would silently undo the other.
    pub fn set_bridge(&mut self, thread_ts: &str, bridge_id: &str) {
        self.entries
            .entry(thread_ts.to_string())
            .or_default()
            .bridge = Some(bridge_id.to_string());
    }

    /// Every asked thread: its ts → (its channel, where it was asked from). What the gateway starts from.
    pub fn asked(&self) -> std::collections::HashMap<String, (String, AskedFrom)> {
        self.entries
            .iter()
            .filter_map(|(ts, e)| Some((ts.clone(), (e.channel_id.clone()?, e.asked_from.clone()?))))
            .collect()
    }

    /// Write (or with `None`, clear) where a thread was asked from, leaving the rest of the row alone.
    pub fn set_asked(&mut self, thread_ts: &str, channel: &str, asked_from: Option<AskedFrom>) {
        let e = self.entries.entry(thread_ts.to_string()).or_default();
        if e.channel_id.is_none() {
            e.channel_id = Some(channel.to_string());
        }
        e.asked_from = asked_from;
    }

    /// Every thread that went to machine `from` goes to `to` now. Nothing else on the rows changes.
    /// Returns how many rows were rewritten.
    pub fn rename_bridge(&mut self, from: &str, to: &str) -> usize {
        let mut n = 0;
        for e in self.entries.values_mut() {
            if e.bridge.as_deref() == Some(from) {
                e.bridge = Some(to.to_string());
                n += 1;
            }
        }
        n
    }

    /// Keeps only the keys that may be put back on the ledger at startup (`Bridge::restore_pending`).
    ///
    /// **Only threads whose agent is alive.** Nobody will answer a dead thread's pending replies,
    /// so loading them would leave the silence watcher waiting forever. Keys whose thread can't be found or
    /// that have no session yet are dropped for the same reason. `alive` is session_id → alive (measured from tmux pids).
    pub fn surviving(&self, keys: &[ThreadKey], alive: impl Fn(&str) -> bool) -> Vec<ThreadKey> {
        keys.iter()
            .filter(|key| {
                key.split()
                    .1
                    .and_then(|ts| self.get(&ts))
                    .and_then(|e| e.agent_id.as_deref())
                    .is_some_and(&alive)
            })
            .cloned()
            .collect()
    }

    pub fn find_by_session(&self, session_id: &str) -> Option<(&String, &ThreadEntry)> {
        self.entries
            .iter()
            .find(|(_, e)| e.agent_id.as_deref() == Some(session_id))
    }

    /// Whether "don't ask again" was clicked for this tool in this thread.
    pub fn thread_tool_allowed(&self, thread_ts: &str, tool: &str) -> bool {
        self.get(thread_ts)
            .and_then(|e| e.allowed_tools.as_ref())
            .is_some_and(|v| v.iter().any(|t| t == tool))
    }

    /// Remembers "don't ask again in this thread". **Called only when a person clicks the button.**
    /// Creates a minimal shell if the thread has no record yet.
    pub fn grant_thread_tool(&mut self, thread_ts: &str, tool: &str) {
        if thread_ts.is_empty() || tool.is_empty() {
            return;
        }
        let mut e = self.get(thread_ts).cloned().unwrap_or_default();
        let allowed = e.allowed_tools.get_or_insert_with(Vec::new);
        if !allowed.iter().any(|t| t == tool) {
            allowed.push(tool.to_string());
        }
        self.upsert(thread_ts, e);
    }

    // ── warm pool ──

    /// Whether the pool may be claimed. **Only threads we don't know yet** qualify.
    /// An existing thread loses the conversation unless it resumes/delivers in its own session.
    pub fn should_claim_pool(entry: Option<&ThreadEntry>) -> bool {
        entry.is_none()
    }
}

/// `"pools"` in access.json — cwd → the session ID **designated** for the pool. Keyed by cwd
/// (human-readable); [`PoolKey`] can be derived from the cwd, so it isn't stored. BTreeMap for a stable key order.
///
/// What it holds is not the pool itself but the **designation**, which outlives a Bridge process. When starting
/// a pool agent, `--resume` if designated, otherwise cut a new ID and designate it here. Without this, every
/// restart would cut a throwaway session and claude's session history would fill up with pool sessions.
///
/// Only four things drop a designation: claiming it for a thread (graduation) / a failed resume / the session ending /
/// the cwd no longer being a pool target.
///
/// **Moved from pools.json into access.json on 2026-08-02.** Writes go per key through
/// [`StateDir::patch_json`], so they don't clobber the path that writes the settings.
#[derive(Default)]
pub struct Pools {
    entries: BTreeMap<String, String>,
    dir: Option<StateDir>,
}

impl Pools {
    pub fn load(dir: &StateDir) -> Self {
        Self {
            entries: serde_json::from_value(
                dir.read_json_or("access.json", json_obj())["pools"].clone(),
            )
            .unwrap_or_default(),
            dir: Some(dir.clone()),
        }
    }

    pub fn from_str(src: &str) -> serde_json::Result<Self> {
        Ok(Self {
            entries: serde_json::from_str(src)?,
            dir: None,
        })
    }

    pub fn to_string_pretty(&self) -> serde_json::Result<String> {
        serde_json::to_string_pretty(&self.entries)
    }

    pub fn save(&self) -> std::io::Result<()> {
        let Some(dir) = &self.dir else {
            return Ok(());
        };
        dir.patch_json("access.json", "pools", serde_json::to_value(&self.entries)?)
    }

    /// Every designated session_id (any cwd). Window cleanup uses this to check "does it have an owner" —
    /// **the in-memory pool is not enough**. Right after the Bridge restarts, the pool isn't up
    /// yet, and live pool agents would look ownerless.
    pub fn sessions(&self) -> impl Iterator<Item = &str> {
        self.entries.values().map(String::as_str)
    }

    /// The session designated for this cwd's pool. If any, it is started with `--resume`.
    pub fn session_of(&self, cwd: &str) -> Option<&str> {
        self.entries.get(cwd).map(String::as_str)
    }

    pub fn nominate(&mut self, cwd: &str, session_id: &str) {
        self.entries.insert(cwd.to_string(), session_id.to_string());
    }

    pub fn release(&mut self, cwd: &str) -> Option<String> {
        self.entries.remove(cwd)
    }

    /// Drops this session_id's designation (called where the cwd isn't at hand). Returns the cwd if dropped.
    pub fn release_session(&mut self, session_id: &str) -> Option<String> {
        // ponytail: a handful of pools at most — no reverse index needed
        let cwd = self
            .entries
            .iter()
            .find(|(_, sid)| sid.as_str() == session_id)
            .map(|(cwd, _)| cwd.clone())?;
        self.entries.remove(&cwd);
        Some(cwd)
    }

    /// Designated `(cwd, session_id)` pairs. Walked by the pickup at startup.
    pub fn rows(&self) -> Vec<(String, String)> {
        self.entries
            .iter()
            .map(|(cwd, sid)| (cwd.clone(), sid.clone()))
            .collect()
    }
}

/// Settings for one channel in access.json = **where things run when someone speaks in this channel**.
///
/// repo_path is the working directory, warm is whether to pre-start, allowed_tools are standing permissions.
/// Like [`ThreadEntry`], unknown fields round-trip through `extra`.
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Route {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo_path: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Whether to pre-start this channel's repo. Unset = follow the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warm: Option<bool>,
    /// Tool names **a person clicked** "don't ask again" for in this channel.
    #[serde(rename = "allowedTools", skip_serializing_if = "Option::is_none")]
    pub allowed_tools: Option<Vec<String>>,
    /// The machine that handles this channel (a machine's name / the gateway's own name).
    /// **Unset = this machine handles it itself** (the default for a standalone Bridge).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bridge: Option<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// One end of a link, as access.json records it. **The gateway keeps one per machine, a machine keeps
/// one for its gateway** — the key it sits under (`machines` / `gateway`) says which.
///
/// This is the whole record of how a machine connects. It used to be three `.env` keys — the ssh
/// targets, the dial URLs, and the addresses to open — and one fact split three ways is a fact that
/// can disagree with itself: an address stayed open long after the route that asked for it was gone.
///
/// Unknown fields round-trip through `extra`, like the rest of access.json.
#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
pub struct Link {
    /// Which kind of route this is — see the `LAN` / `TAILSCALE` / `TUNNEL` / `PUBLIC` constants.
    /// Kept as text so a kind written by a newer version survives a round trip.
    #[serde(rename = "type", default, skip_serializing_if = "String::is_empty")]
    pub kind: String,
    /// **What the machine dials.** Everything about which address must be open is read off this.
    #[serde(rename = "linkUrl", default, skip_serializing_if = "String::is_empty")]
    pub link_url: String,
    /// The machine's own hostname, as it says on connecting.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub host: String,
    /// The machine's own address, as it says on connecting.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub address: String,
    /// Where the gateway ssh's to hold the tunnel open. `TUNNEL` only.
    #[serde(rename = "sshTarget", skip_serializing_if = "Option::is_none")]
    pub ssh_target: Option<String>,
    /// When this link last carried a connection.
    #[serde(rename = "lastSeen", default, skip_serializing_if = "String::is_empty")]
    pub last_seen: String,
    /// The agentgw version the machine said it runs when it last connected. Empty for a machine too
    /// old to say — `update` can't reach those, so they are installed by hand once.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version: String,
    /// Its build label (`0.65.0+e1a48c9`). Empty for a machine too old to say.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub build: String,
    /// What it runs on (`x86_64-unknown-linux-musl`). Empty for a machine too old to say.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub triple: String,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Link {
    /// On the same network as the gateway.
    pub const LAN: &'static str = "lan";
    /// Over a tailnet — either through what terminates TLS on 443, or straight to the link port.
    pub const TAILSCALE: &'static str = "tailscale";
    /// Through an ssh tunnel the gateway holds open.
    pub const TUNNEL: &'static str = "tunnel";
    /// At a URL someone wrote down by hand.
    pub const PUBLIC: &'static str = "public";

    /// The address the gateway must hold open for this link, if any. **Read off `linkUrl`**: that is
    /// what the machine dials, so what has to answer there is exactly what has to be open.
    ///
    /// Nothing to open for a tunnel (its exit is our loopback) or for `wss://` (a front terminates TLS
    /// and forwards to our loopback). Loopback itself is always open, so neither is named here.
    ///
    /// The name in the URL is **ours**, so `resolve` is ours to do — the caller asks the OS.
    pub fn required_address(&self, resolve: impl Fn(&str) -> Option<String>) -> Option<String> {
        if self.kind == Self::TUNNEL {
            return None;
        }
        let (scheme, rest) = self.link_url.trim().split_once("://")?;
        if scheme == "wss" || scheme == "https" {
            return None;
        }
        let (host, port) = rest.split('/').next()?.rsplit_once(':')?;
        if host.parse::<std::net::IpAddr>().is_ok() {
            return (!is_loopback(host)).then(|| format!("{host}:{port}"));
        }
        let ip = resolve(host)?;
        (!is_loopback(&ip)).then(|| format!("{ip}:{port}"))
    }
}

fn is_loopback(host: &str) -> bool {
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

/// The builds of one `update local`, one per kind of machine (see [`Access::last_local`]).
#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
pub struct LocalBuilds {
    /// The build label (`0.80.0+44a9b05`).
    #[serde(default)]
    pub build: String,
    /// `triple` → `files/` id.
    #[serde(default)]
    pub files: BTreeMap<String, String>,
    /// **Builds the fleet ran before**, newest last: what machines were on when a rollout reached
    /// them. A machine back on one of these is behind; one on a build of the same version that is
    /// not here (one put on that machine alone, to try it) is left as it is.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub past: Vec<String>,
    /// **A build tried on some machines only** (`update local --only`), when the gateway is one of
    /// them. The build above stays the fleet's: machines that come back are brought to it, not to
    /// the one being tried (see `Fleet::fleet_build`). Cleared by the next full rollout.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub trial: String,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

/// An `update` going through the fleet: the gateway first, then each machine **one at a time**.
#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
pub struct Rollout {
    /// The version everything is going to (`0.56.0`).
    pub target: String,
    /// Where the progress message is, so the next process edits the same one.
    #[serde(default)]
    pub channel: String,
    #[serde(rename = "threadTs", default)]
    pub thread_ts: String,
    #[serde(rename = "progressTs", default)]
    pub progress_ts: String,
    /// In the order they go. The gateway is first.
    #[serde(default)]
    pub machines: Vec<RolloutStep>,
    /// Where the binaries come from: [`Rollout::RELEASE`] (GitHub) or [`Rollout::LOCAL`] (builds
    /// uploaded to the gateway's `files/`).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub source: String,
    /// The build label everything is going to, when known (`0.65.0+e1a48c9`). Empty for a release
    /// made before there were labels — then the version alone decides.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub build: String,
    /// `local` only: the build for each kind of machine, as a `files/` id (`triple` → id).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub files: BTreeMap<String, String>,
    /// **One machine that came back on an old build**, brought up alone (see `Fleet::catch_up_one`).
    /// Only changes the words people see.
    #[serde(rename = "catchUp", default, skip_serializing_if = "std::ops::Not::not")]
    pub catch_up: bool,
    /// `update local --only`: the machines it goes to, besides the gateway. Empty = every machine.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub only: Vec<String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Rollout {
    pub const RELEASE: &'static str = "";
    pub const LOCAL: &'static str = "local";

    /// What the rollout is going to, as people read it: the build when known, else the version.
    pub fn goal(&self) -> &str {
        if self.build.is_empty() { &self.target } else { &self.build }
    }

    /// Whether a machine running `runs` is there. `runs` is its build when it says one and the
    /// rollout knows its own, otherwise its version — so a machine too old to say a build is
    /// judged on the version as before, and one on a local build of the same version is not.
    pub fn done_on(&self, runs: &str) -> bool {
        runs == self.target || (!self.build.is_empty() && runs == self.build)
    }

    /// Whether `id` has been told to update and is on its way (restarting, then reconnecting).
    pub fn updating(&self, id: &str) -> bool {
        self.machines
            .iter()
            .any(|s| s.id == id && s.state == RolloutStep::UPDATING)
    }

    /// The machines this rollout could not bring up to its goal, with why: those that failed or
    /// timed out, and those too old to be told. One away when its turn came is not here — home was
    /// already told it was lost.
    pub fn not_updated(&self) -> Vec<(String, String)> {
        self.machines
            .iter()
            .filter_map(|s| match s.state.as_str() {
                RolloutStep::FAILED => Some((s.id.clone(), s.note.clone())),
                RolloutStep::TOO_OLD => Some((s.id.clone(), "too old to be updated this way".to_string())),
                _ => None,
            })
            .collect()
    }

    /// What to compare for a machine that runs `version` and says `build` (see [`Self::done_on`]).
    pub fn runs(&self, version: &str, build: &str) -> String {
        if self.build.is_empty() || build.is_empty() {
            version.to_string()
        } else {
            build.to_string()
        }
    }
}

/// One machine's part in a [`Rollout`].
#[derive(Serialize, Deserialize, Clone, Default, Debug, PartialEq)]
pub struct RolloutStep {
    pub id: String,
    /// The version it ran when the rollout started. Empty = it never said.
    #[serde(default)]
    pub from: String,
    /// One of the `RolloutStep::` constants. Kept as text so a newer state survives a round trip.
    #[serde(default)]
    pub state: String,
    /// When it was told to update (ms since the epoch).
    #[serde(rename = "startedMs", default, skip_serializing_if = "is_zero")]
    pub started_ms: u64,
    /// Why it failed.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub note: String,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

impl RolloutStep {
    pub const PENDING: &'static str = "pending";
    pub const UPDATING: &'static str = "updating";
    pub const DONE: &'static str = "done";
    pub const FAILED: &'static str = "failed";
    pub const OFFLINE: &'static str = "offline";
    /// Never said its version: too old to understand `update`.
    pub const TOO_OLD: &'static str = "tooOld";

    pub fn new(id: &str, from: &str) -> Self {
        RolloutStep {
            id: id.to_string(),
            from: from.to_string(),
            state: Self::PENDING.to_string(),
            ..Default::default()
        }
    }

    /// Still to do something about (anything else is where it ended).
    pub fn open(&self) -> bool {
        self.state == Self::PENDING || self.state == Self::UPDATING
    }
}

/// What the gateway does next for a [`Rollout`].
#[derive(Debug, PartialEq, Eq)]
pub enum RolloutNext {
    /// Tell this machine to update.
    Send(String),
    /// A machine is on its way; look again later.
    Wait,
    /// Every machine has ended one way or another.
    Finished,
}

impl Rollout {
    /// Move the rollout on from what is known now, and say what to do. **Pure** — the gateway passes
    /// in who is connected and what each said it runs (`me` answers with `my_version`: the gateway
    /// is not connected to itself). Machines go one at a time: the next one is only told once the one
    /// before has ended, and **ending badly doesn't stop the rest**.
    pub fn advance(
        &mut self,
        me: &str,
        my_version: &str,
        connected: &[String],
        version_of: impl Fn(&str) -> String,
        now_ms: u64,
    ) -> RolloutNext {
        let target = self.goal().to_string();
        let (version, build) = (self.target.clone(), self.build.clone());
        // The same rule as `done_on` — `self` is borrowed by the loop
        let there = |runs: &str| runs == version || (!build.is_empty() && runs == build);
        for step in self.machines.iter_mut().filter(|s| s.open()) {
            let is_me = step.id == me;
            let here = is_me || connected.iter().any(|c| c == &step.id);
            let runs = if is_me { my_version.to_string() } else { version_of(&step.id) };
            if here && there(&runs) {
                step.state = RolloutStep::DONE.to_string();
                continue;
            }
            if step.state == RolloutStep::PENDING {
                if !here {
                    step.state = RolloutStep::OFFLINE.to_string();
                    continue;
                }
                if runs.is_empty() {
                    step.state = RolloutStep::TOO_OLD.to_string();
                    continue;
                }
                step.state = RolloutStep::UPDATING.to_string();
                step.started_ms = now_ms;
                return RolloutNext::Send(step.id.clone());
            }
            // On its way: it has the time it takes to download, restart and reconnect
            if now_ms.saturating_sub(step.started_ms) > crate::setup::update::COME_BACK_MS {
                step.state = RolloutStep::FAILED.to_string();
                step.note = crate::t!(
                    "did not come back on {target} within 5 minutes",
                    "5分以内に {target} で戻ってきませんでした"
                );
                continue;
            }
            return RolloutNext::Wait;
        }
        RolloutNext::Finished
    }

    /// The machine said it could not update. Only the one on its way can fail — a stray answer from
    /// another is ignored.
    pub fn failed(&mut self, id: &str, why: &str) -> bool {
        match self
            .machines
            .iter_mut()
            .find(|s| s.id == id && s.state == RolloutStep::UPDATING)
        {
            Some(step) => {
                step.state = RolloutStep::FAILED.to_string();
                step.note = why.to_string();
                true
            }
            None => false,
        }
    }
}

/// access.json. Empty owner = nobody gets in (fail-closed).
#[derive(Serialize, Deserialize, Clone, Default, Debug)]
pub struct Access {
    #[serde(default)]
    pub owner: String,
    #[serde(default)]
    pub routes: BTreeMap<String, Route>,
    /// Bot ids allowed in. Always written out (the key stays even when empty).
    #[serde(rename = "allowedBots", default)]
    pub allowed_bots: Vec<String>,
    #[serde(rename = "homeChannel", skip_serializing_if = "Option::is_none")]
    pub home_channel: Option<String>,
    /// Reaction name for the receive ack. If unset, [`Access::ack_emoji`] returns "eyes".
    #[serde(rename = "ackReaction", skip_serializing_if = "Option::is_none")]
    pub ack_reaction: Option<String>,
    /// Body length limit per post. Both default and max are `slack::MAX_CHUNK_LIMIT`.
    #[serde(rename = "textChunkLimit", skip_serializing_if = "Option::is_none")]
    pub text_chunk_limit: Option<usize>,
    /// How to split. `"newline"` looks for a break at paragraph → line → word. By default it cuts hard at the limit.
    #[serde(rename = "chunkMode", skip_serializing_if = "Option::is_none")]
    pub chunk_mode: Option<String>,
    /// **A gateway's machines**, one record each. Empty on a machine.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub machines: BTreeMap<String, Link>,
    /// **A machine's gateway.** Unset on a gateway.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gateway: Option<Link>,
    /// **An `update` in progress**, on the gateway. Kept here rather than in memory because the
    /// gateway replaces itself halfway through: the process that finishes is not the one that started.
    ///
    /// **Ending it can't go through [`Access::save`]**: a save lays only the keys it writes over the
    /// file, and an empty one isn't written, so the old rollout stayed on disk and the gateway kept
    /// finishing it every 2 seconds. The gateway clears the key itself (`Fleet::end_update`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub update: Option<Rollout>,
    /// **The builds the last `update local` handed out**, on the gateway: kept after the rollout so a
    /// machine that was away gets the same build when it is back (see `Fleet::catch_up_one`).
    /// Replaced by the next `update local`, dropped by a release rollout. Cleared with `patch_json`,
    /// like `update`.
    #[serde(rename = "lastLocal", skip_serializing_if = "Option::is_none")]
    pub last_local: Option<LocalBuilds>,
    /// **Channels taken away from a machine that still has its own row for them** (channel → that
    /// machine), on the gateway. A machine replays every folder it has on each handshake, and a
    /// channel with no row here is taken on that word — so a channel unassigned with `unroute` or
    /// `remove-machine` would go straight back to the machine the next time it connected. A replay
    /// from the machine named here is ignored instead. The row goes once the channel is assigned
    /// again. **Emptying it can't go through [`Access::save`]** (an empty map isn't written), so the
    /// gateway clears the key itself, like `update`.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub released: BTreeMap<String, String>,
    #[serde(flatten)]
    pub extra: serde_json::Map<String, serde_json::Value>,
}

impl Access {
    /// Emoji for the receive ack ("eyes" when unset).
    pub fn ack_emoji(&self) -> &str {
        self.ack_reaction.as_deref().unwrap_or("eyes")
    }

    pub fn from_str(src: &str) -> serde_json::Result<Self> {
        serde_json::from_str(src)
    }

    /// If missing, owner is empty = fail-closed.
    ///
    /// **Missing is normal, unreadable is an accident** — the same distinction [`Threads::load`] had to
    /// learn. Fail-closed means a corrupt file turns the bot into a black hole: every message is dropped at
    /// the door, including the one that would fix the owner. That must not happen without a word.
    pub fn load(dir: &StateDir) -> Self {
        let (access, complaint) = Self::from_read(std::fs::read_to_string(dir.join("access.json")));
        if let Some(why) = complaint {
            LogCtx::default().error("bridge", &why);
        }
        access
    }

    /// What to make of what the file said, and what to complain about. **Pure**, so the two cases can be
    /// told apart in a test: `None` = nothing to say.
    fn from_read(read: std::io::Result<String>) -> (Self, Option<String>) {
        match read {
            Ok(src) => match Self::from_str(&src) {
                Ok(access) => (access, None),
                Err(e) => (
                    Self::default(),
                    Some(format!(
                        "access.json is corrupt ({e}) — nobody is the owner, so every message is \
                         refused until it is fixed or removed"
                    )),
                ),
            },
            // First start, or never set up. Fail-closed and quiet
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Self::default(), None),
            Err(e) => (
                Self::default(),
                Some(format!(
                    "could not read access.json ({e}) — nobody is the owner, so every message is refused"
                )),
            ),
        }
    }

    pub fn to_string_pretty(&self) -> serde_json::Result<String> {
        serde_json::to_string_pretty(self)
    }

    /// **Never overwrite the whole file** — lay only the keys we own over what is on disk.
    /// The same file also holds keys only the Bridge touches (`endpoints` / `pools`), so
    /// the side writing the settings must not wipe them — **nor write them back**: they ride along in
    /// `extra` as they were when this copy was read, and laying that over a newer value revives it.
    pub fn save(&self, dir: &StateDir) -> std::io::Result<()> {
        let mut root = dir.read_json_or("access.json", serde_json::json!({}));
        let mine = serde_json::to_value(self)?;
        match (root.as_object_mut(), mine.as_object()) {
            (Some(root), Some(mine)) => {
                for (k, v) in mine {
                    if matches!(k.as_str(), "endpoints" | "pools") {
                        continue;
                    }
                    root.insert(k.clone(), v.clone());
                }
            }
            // Disk is corrupt / empty — write our own view as is
            _ => root = mine,
        }
        dir.write_atomic("access.json", &serde_json::to_string_pretty(&root)?)
    }

    /// Channel → handling machine. Collects **only rows that name a machine**
    /// (`routes` also has rows with just a work path; passing them as-is would make every row "assigned").
    pub fn bridges(&self) -> BTreeMap<String, String> {
        self.routes
            .iter()
            .filter_map(|(ch, r)| Some((ch.clone(), r.bridge.clone()?)))
            .collect()
    }

    /// Sets the machine handling this channel. Leaves the row's other settings, like the work path, alone.
    pub fn set_bridge(&mut self, channel: &str, bridge_id: &str) {
        self.routes.entry(channel.to_string()).or_default().bridge = Some(bridge_id.to_string());
    }

    // ── mutations (AccessOp) ──
    // Applies a mutation as a pure function — prev is untouched; returns a new Access plus human-facing message and warnings.
    // Validation failure is Err (the caller reports it). **No authorization here.**
    // Message, warning and error wording is kept verbatim.
    /// Applies a mutation as a pure function — self is untouched; returns a new Access plus human-facing
    /// message and warnings. Validation failure is Err (the caller reports it). **No authorization here.**
    pub fn apply(&self, op: AccessOp) -> Result<(Access, String, Vec<String>), String> {
        let mut access = self.clone();
        let mut warnings = Vec::new();
        let message = match op {
            AccessOp::BotAllow(id) => {
                if !crate::chat::slack::SlackId::is_bot(&id) {
                    return Err(not_a_bot());
                }
                if !access.allowed_bots.contains(&id) {
                    access.allowed_bots.push(id.clone());
                }
                crate::t!("Added {id} to the allowed bots.", "{id} を許可 bot に追加しました。")
            }
            AccessOp::BotRemove(id) => {
                if !crate::chat::slack::SlackId::is_bot(&id) {
                    return Err(not_a_bot());
                }
                let had = access.allowed_bots.contains(&id);
                access.allowed_bots.retain(|x| *x != id);
                if had {
                    crate::t!("Removed {id} from the allowed bots.", "{id} を許可 bot から外しました。")
                } else {
                    crate::t!("{id} is not an allowed bot.", "{id} は許可 bot ではありません。")
                }
            }
            AccessOp::SetRepo { channel, path } => {
                // A DM can have a folder too (Owner's decision, 2026-12-08)
                let dm = crate::chat::slack::SlackId::is_dm(&channel);
                if !dm && !crate::chat::slack::SlackId::is_channel(&channel) {
                    return Err(crate::t!(
                        "Only a channel or a DM can be given a folder, and `{channel}` is neither.",
                        "作業フォルダを割り当てられるのはチャンネルと DM だけで、`{channel}` はどちらでもありません。"
                    ));
                }
                if !is_absolute_path(&path) {
                    return Err(crate::t!(
                        "The project path must be absolute: \"{path}\"",
                        "プロジェクトのパスは絶対パスで指定してください: \"{path}\""
                    ));
                }
                access.routes.entry(channel.clone()).or_default().repo_path = Some(path.clone());
                // `<#C…>` renders as a clickable `#channel-name` — the Owner sees the name they typed
                // (not the raw internal id).
                if dm {
                    crate::t!("This DM now works in the folder `{path}`.", "この DM に作業フォルダ `{path}` を割り当てました。")
                } else {
                    crate::t!("<#{channel}> now works in the folder `{path}`.", "<#{channel}> に作業フォルダ `{path}` を割り当てました。")
                }
            }
            AccessOp::SetWarm { channel, on } => {
                // Warm pool keys are cwds, so this only means something for channels with a repo
                // (channels without one are served by the resident Home pool). Keep the flag, but say so.
                if !crate::chat::slack::SlackId::is_channel(&channel) {
                    return Err(crate::t!(
                        "Only channels can have Claude started ahead of time. Name a channel: `warm on|off <#channel>`",
                        "Claude を前もって起動しておけるのはチャンネルだけです。チャンネルを指定してください: `warm on|off <#channel>`"
                    ));
                }
                let route = access.routes.entry(channel.clone()).or_default();
                let has_repo = !route.repo_path.as_deref().unwrap_or("").is_empty();
                route.warm = Some(on);
                if !has_repo {
                    warnings.push(crate::t!("<#{channel}> has no folder yet. This takes effect once you give it one with `route <folder>` in that channel.", "<#{channel}> には、まだ作業フォルダが割り当てられていません。そのチャンネルで `route <フォルダ>` を送って割り当てると効きます。"));
                }
                if on {
                    crate::t!(
                        "Claude for <#{channel}> will be started ahead of time, so the first message gets a faster reply.",
                        "<#{channel}> の Claude を前もって起動しておきます。最初のメッセージへの返事が速くなります。"
                    )
                } else {
                    crate::t!(
                        "Claude for <#{channel}> will no longer be started ahead of time. The first message waits for it to start.",
                        "<#{channel}> の Claude を前もって起動するのをやめました。最初のメッセージは起動を待つぶん遅くなります。"
                    )
                }
            }
            AccessOp::SetHome(channel) => {
                let ch = channel.trim();
                if ch.is_empty() {
                    access.home_channel = None;
                    crate::t!("The home channel is no longer set.", "Home チャンネルの設定を解除しました。")
                } else {
                    if !crate::chat::slack::SlackId::is_channel(ch) {
                        return Err(crate::t!(
                            "Only a channel can receive notices. Send `set-home` in the channel you want them in.",
                            "通知先にできるのはチャンネルだけです。通知を出したいチャンネルで `set-home` を送ってください。"
                        ));
                    }
                    access.home_channel = Some(ch.to_string());
                    crate::t!("<#{ch}> is now the home channel.", "<#{ch}> を Home チャンネルに設定しました。")
                }
            }
        };
        Ok((access, message, warnings))
    }

    /// Where this channel's agent starts. Falls back to home with no explicit route (the second return value
    /// says so — pwd's "no route (Home fallback)" display). **pwd and spawn both read this one.**
    pub fn repo_path(&self, channel: &str, home: &str) -> (String, bool) {
        match self
            .routes
            .get(channel)
            .and_then(|r| r.repo_path.as_deref())
            .filter(|p| !p.is_empty())
        {
            Some(p) => (p.to_string(), false),
            None => (home.to_string(), true),
        }
    }

    // ── warm pool: pool granularity (pure logic) ──

    /// The set of pools to keep stocked = **the cwds that should have a pool agent waiting** (fixed when agents start).
    /// A pure function of access alone.
    /// - Empty if owner is unset (serving nobody, pre-starting is pure waste)
    /// - **Only channels that said `warm on` get one.** Unset means off: every `route` used to add an
    ///   agent that sat idle for weeks, and `status` gave no hint that an unset channel counted as on.
    /// - One per **distinct folder** — a channel without a folder of its own warms the home folder. The flag
    ///   is per channel but pools are per folder, so one opted-in channel is enough (OR), and the other
    ///   channels in that folder still claim the agent when it is there.
    /// - DMs have no route, so they never warm one of their own; they take the home agent if a channel
    ///   keeps one, and start cold otherwise.
    /// `me` is this machine's name: **a folder on another machine is not ours to warm**. The gateway keeps
    /// a copy of every channel's folder (for `route`), and without this check it started warming
    /// agents in folders that only exist on the machines it hands those channels to.
    pub fn pool_targets(&self, home_dir: &str, me: &str) -> Vec<String> {
        if self.owner.is_empty() {
            return Vec::new();
        }
        let mut targets: Vec<String> = Vec::new();
        for cfg in self.routes.values() {
            if cfg.bridge.as_deref().is_some_and(|b| b != me) || cfg.warm != Some(true) {
                continue;
            }
            let folder = cfg.repo_path.as_deref().filter(|p| !p.is_empty()).unwrap_or(home_dir);
            // ponytail: linear search — pool count is folder count (a few at most). Switch to a HashSet if it grows.
            if !targets.iter().any(|cwd| cwd == folder) {
                targets.push(folder.to_string());
            }
        }
        targets
    }
}

/// One mutation of the access ledger. An empty string for `SetHome` clears Home.
#[derive(Clone, Debug)]
pub enum AccessOp {
    BotAllow(String),
    BotRemove(String),
    SetRepo { channel: String, path: String },
    SetWarm { channel: String, on: bool },
    SetHome(String),
}


// ─── warm pool: pool granularity (pure logic) ──────────────────────

/// Where to post the start/stop home notice (only the decision, as a pure function).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoticeTarget {
    Home(String),
    /// ponytail: the Rust version has no way to open a DM yet. The caller falls back to one log line.
    OwnerDm(String),
    None_,
}

impl NoticeTarget {
    /// home_channel > Owner DM > silence (the caller still logs).
    pub fn of(home_channel: Option<&str>, owner: &str) -> NoticeTarget {
        match home_channel {
            Some(ch) => NoticeTarget::Home(ch.to_string()),
            None if !owner.is_empty() => NoticeTarget::OwnerDm(owner.to_string()),
            None => NoticeTarget::None_,
        }
    }
}

/// One pool's state as seen from the registry. Only these two bits matter for the start decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PoolStatus {
    pub present: bool,
    pub gave_up: bool,
}

impl PoolStatus {
    /// Whether this pool should be started now. **A given-up worker is not retried**
    /// (so spawn doesn't loop forever where MCP never comes up).
    pub fn needs_launch(this: Option<PoolStatus>) -> bool {
        match this {
            None => true,
            Some(s) => !s.present && !s.gave_up,
        }
    }

    /// Whether it is time to give up on a pool that is starting (MCP init timeout).
    pub fn should_give_up(spawned_at_ms: u64, now_ms: u64, timeout_ms: u64) -> bool {
        now_ms.saturating_sub(spawned_at_ms) > timeout_ms
    }
}

/// At startup, what to do with a pool agent still designated in [`Pools`] (pure logic).
#[derive(Debug, PartialEq, Eq)]
pub enum PoolRestore {
    /// It is still alive — adopt it as this process's pool agent (same as inheriting a thread agent).
    Adopt,
    /// It is dead — keep the designation; refill starts the same session_id with `--resume`.
    Respawn,
    /// The cwd is no longer a pool target — shut it down and drop the designation.
    Discard,
}

impl PoolRestore {
    pub fn decide(configured: bool, alive: bool) -> Self {
        match (configured, alive) {
            (false, _) => Self::Discard,
            (true, true) => Self::Adopt,
            (true, false) => Self::Respawn,
        }
    }
}

// ─── machine names and project paths ────────────────────────────────────────────

/// A machine's name: `[A-Za-z0-9][A-Za-z0-9_.-]*`. Narrow on purpose — names show up in logs, in
/// the `route` table and in dial paths, and nothing is gained by accepting `..`.
pub fn is_machine_name(s: &str) -> bool {
    let mut cs = s.chars();
    cs.next().is_some_and(|c| c.is_ascii_alphanumeric())
        && cs.all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-')
}

/// A Windows absolute path: a drive letter, a colon, then a separator (`C:\x`, `C:/x`) or nothing.
/// Told by its shape rather than by the OS this runs on — the gateway answers for a Windows machine
/// from Linux.
pub fn is_windows_absolute(p: &str) -> bool {
    let b = p.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b.len() == 2 || b[2] == b'\\' || b[2] == b'/')
}

/// Absolute on the machine it names: `/…`, or `C:\…` on Windows.
pub fn is_absolute_path(p: &str) -> bool {
    p.starts_with('/') || is_windows_absolute(p)
}

/// A project path as typed → the absolute path to store. No shell ever sees it (tmux gets it as is),
/// so `~` and `./` are resolved against `home` — the home directory of the machine running the agents.
/// A trailing `/` is dropped. **A Windows home (`C:\Users\x`) joins with `\`**, and there `~\x` and
/// `.\x` work as well as `~/x` and `./x`.
pub fn absolute_project_path(typed: &str, home: &str) -> String {
    let windows = is_windows_absolute(home);
    let is_sep = |c: char| c == '/' || (windows && c == '\\');
    let sep = if windows { "\\" } else { "/" };
    // On Windows, a typed `/` is the same separator; store one kind
    let native = |s: &str| if windows { s.replace('/', "\\") } else { s.to_string() };
    let home = home.trim_end_matches(is_sep);
    let abs = match typed.strip_prefix('~') {
        Some("") => home.to_string(),
        Some(rest) if rest.starts_with(is_sep) => format!("{home}{}", native(rest)),
        _ if is_absolute_path(typed) => native(typed),
        _ => {
            let rel = typed.strip_prefix("./").or_else(|| typed.strip_prefix(".\\").filter(|_| windows)).unwrap_or(typed);
            format!("{home}{sep}{}", native(rel))
        }
    };
    match abs.trim_end_matches(is_sep) {
        "" => "/".to_string(),
        // A bare drive is its root
        p if windows && p.len() == 2 => format!("{p}\\"),
        p => p.to_string(),
    }
}

/// The answer when a project folder isn't there. Said the same way wherever `pwd` is answered.
pub fn no_such_folder(path: &str, machine: &str) -> String {
    crate::t!(
        "There's no folder `{path}` on *{machine}*. Nothing was changed.",
        "*{machine}* に `{path}` というフォルダがありません。何も変えていません。"
    )
}

/// Check that `abs` is a folder on this machine, making it first when `create` is set.
pub fn ensure_folder(abs: &str, machine: &str, create: bool) -> Result<(), String> {
    if create && let Err(e) = std::fs::create_dir_all(abs) {
        return Err(could_not_create_folder(abs, machine, &e.to_string()));
    }
    if std::path::Path::new(abs).is_dir() {
        Ok(())
    } else {
        Err(no_such_folder(abs, machine))
    }
}

pub fn could_not_create_folder(path: &str, machine: &str, why: &str) -> String {
    crate::t!(
        "Couldn't create `{path}` on *{machine}*: {why}. Nothing was changed.",
        "*{machine}* に `{path}` を作れませんでした: {why}。何も変えていません。"
    )
}

/// What the offer turns into when the Owner answers No.
pub fn folder_not_created(path: &str) -> String {
    crate::t!(
        "`{path}` was not created. Nothing was changed.",
        "`{path}` は作りませんでした。何も変えていません。"
    )
}

/// The offer to create a folder that `route` or `cd` could not find.
///
/// **It travels inside the button**, so nothing has to be remembered while the question is open and
/// the answer still works after a restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderOffer {
    pub channel: String,
    pub thread_ts: String,
    /// Absolute, as resolved on the machine that looked for it.
    pub path: String,
    /// `cd` (this thread) rather than `route` (this channel).
    pub for_thread: bool,
    /// The machine the command named, which makes the answer the gateway's: it alone can hand a
    /// channel over. `None` = the machine running this thread answers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine: Option<String>,
}

impl FolderOffer {
    pub fn encode(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    pub fn decode(value: &str) -> Option<Self> {
        serde_json::from_str(value).ok()
    }

    pub fn question(&self, machine: &str) -> String {
        let path = &self.path;
        crate::t!(
            "There's no folder `{path}` on **{machine}**. Create it?",
            "**{machine}** に `{path}` というフォルダがありません。作りますか?"
        )
    }
}

/// The answer to "which machine should handle this channel?", asked when the bot is brought into a
/// channel that has no machine. Like [`FolderOffer`] it travels inside the button, so a restart
/// between the question and the press loses nothing.
///
/// `deny_unknown_fields`: a [`FolderOffer`] also has `channel` and `machine`, and must never read as one.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct JoinOffer {
    pub channel: String,
    /// `None` = "later": leave the channel with the gateway.
    pub machine: Option<String>,
}

impl JoinOffer {
    pub fn encode(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    pub fn decode(value: &str) -> Option<Self> {
        serde_json::from_str(value).ok()
    }
}

/// How to address the bot in a hint: a real mention, so Slack shows whatever the app is named.
/// **Outside the code span** — Slack does not resolve a mention inside backticks.
fn mention(bot: Option<&str>) -> String {
    bot.map(|b| format!("<@{b}> ")).unwrap_or_default()
}

/// "Offline: `a`, `b` — …" for the machines that can't be picked now. Empty when there are none.
fn offline_line(bot: Option<&str>, offline: &[String]) -> String {
    if offline.is_empty() {
        return String::new();
    }
    let names = offline.iter().map(|m| format!("`{m}`")).collect::<Vec<_>>().join(", ");
    let at = mention(bot);
    format!(
        "\n{}",
        crate::t!(
            "Offline: {names} — once connected, choose one with {at}`route <machine>`.",
            "オフライン: {names} — つながったら {at}`route <マシン>` で選べます。"
        )
    )
}

/// The question posted when the bot joins a channel with no machine.
pub fn join_question(owner: &str, bot: Option<&str>, offline: &[String]) -> String {
    let at = mention(bot);
    let ask = crate::t!(
        "<@{owner}> Which machine should handle this channel? It works in that machine's home folder; for another folder, use {at}`route <machine>:<path>`.",
        "<@{owner}> このチャンネルをどのマシンに任せますか? 作業ディレクトリはそのマシンのホームです。別のフォルダにするときは {at}`route <マシン>:<パス>` を使ってください。"
    );
    ask + &offline_line(bot, offline)
}

/// The question once "later" is pressed.
pub fn join_later_text(gateway: &str, bot: Option<&str>) -> String {
    let at = mention(bot);
    crate::t!(
        "For now **{gateway}** (the gateway) handles this channel. Choose a machine any time with {at}`route <machine>`.",
        "ひとまずゲートウェイ(**{gateway}**)が受けます。{at}`route <マシン>` でいつでも決められます。"
    )
}

/// The question when a machine was set some other way before the press.
pub fn join_already_text(machine: &str, bot: Option<&str>) -> String {
    let at = mention(bot);
    crate::t!(
        "**{machine}** already handles this channel. To change it, use {at}`route <machine>`.",
        "このチャンネルはすでに **{machine}** が受け持っています。変えるときは {at}`route <マシン>` を使ってください。"
    )
}

/// The question once a machine is picked; the handover itself is reported in its thread.
pub fn join_picked_text(machine: &str) -> String {
    crate::t!(
        "Handing this channel to **{machine}**…",
        "このチャンネルを **{machine}** に任せます…"
    )
}

/// Why a channel got its machine without a question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaimReason {
    /// An agent on that machine created or joined the channel.
    AgentJoined,
    /// It was the only machine there was to pick.
    OnlyChoice,
}

/// The one line posted when a channel got its machine without a question.
pub fn join_claimed_text(machine: &str, why: ClaimReason, bot: Option<&str>, offline: &[String]) -> String {
    let at = mention(bot);
    let head = match why {
        ClaimReason::AgentJoined => crate::t!(
            "This channel is handled by **{machine}**, whose agent brought the bot in. To change it, use {at}`route <machine>`.",
            "このチャンネルは **{machine}** が受け持ちます(そのマシンのエージェントがボットを入れたため)。変えるときは {at}`route <マシン>` を使ってください。"
        ),
        ClaimReason::OnlyChoice => crate::t!(
            "This channel is handled by **{machine}**, the only machine connected. To change it, use {at}`route <machine>`.",
            "このチャンネルは **{machine}** が受け持ちます(いま選べるマシンがほかに無いため)。変えるときは {at}`route <マシン>` を使ってください。"
        ),
    };
    head + &offline_line(bot, offline)
}

// ─── decisions: dedup → gate → decide ────────────────────────────────────────────

/// Loop-breaker threshold — once this many bot posts in a row land in one thread,
/// stop until a person speaks.
pub const LOOP_LIMIT: u64 = 5;

// ─── disposition: the ledger and the Stop contract ──────────────────────────────────────────

/// Ledger of messages delivered but **not yet answered**. thread_key → unanswered list.
///
/// Three states: track / received / disposed.
///
/// ponytail: linear scan over a Vec of a few items per thread. Insertion order matters (pending order is
/// the resend and log order), so no HashMap.
#[derive(Default)]
pub struct Ledger {
    /// Keys that go empty are removed (a key exists = at least one unanswered item).
    by_key: HashMap<ThreadKey, Vec<Inflight>>,
    /// Changed. Only [`Ledger::flush`] on the 500ms tick writes it out — mutating methods just
    /// set this, so there is no path where someone touching the ledger forgets to save and loses it.
    dirty: bool,
}

/// One unanswered item. Listed as `inflight` inside a threads.json entry.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Inflight {
    id: String,
    received: bool,
    /// The envelope that was delivered. **Resending is impossible without it** — for a long time this
    /// held only the id. None before delivery.
    envelope: Option<String>,
    /// Resends used on turn failure. **Kept in the item itself**, so when the item is answered and dropped
    /// the budget goes with it (no separate map to clean up).
    retries: u32,
    /// A request from an agent in another channel. Answering it sends the answer back to that agent.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    from_agent: bool,
    /// Something coming back from an agent this thread asked (its reply, or a notice).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    agent_return: bool,
}

impl Ledger {
    /// Picks up from pending.json (once at startup). **If the ledger were volatile, threads spanning a restart
    /// would drop out of the silence watcher** — knowing no unanswered items, "thinking" would never show again.
    /// The caller decides which threads actually get reloaded with [`Ledger::retain_keys`] (only
    /// those of live agents).
    pub fn load(threads: &Threads) -> Self {
        let by_key = threads
            .entries
            .iter()
            .filter(|(_, e)| !e.inflight.is_empty())
            .filter_map(|(ts, e)| {
                Some((
                    ThreadKey::new(e.channel_id.as_deref()?, ts),
                    e.inflight.clone(),
                ))
            })
            .collect();
        Self {
            by_key,
            dirty: false,
        }
    }

    /// Writes to threads.json if changed. Called on the 500ms tick and once right before exiting.
    ///
    /// **Mirrors the ledger into the entries as is** (removed keys become empty). This included, only
    /// `Threads::save` writes threads.json, so no second write path appears.
    ///
    /// ponytail: granularity is one tick. If the process dies instantly the last 500ms are lost, but
    /// all that is lost is the "waiting for an answer" mark — not the message itself or the delivery record.
    pub fn flush(&mut self, threads: &mut Threads) -> Option<std::io::Result<()>> {
        if !self.dirty {
            return None;
        }
        self.dirty = false;
        let mut want: HashMap<String, Vec<Inflight>> = self
            .by_key
            .iter()
            .filter_map(|(k, v)| k.split().1.map(|ts| (ts, v.clone())))
            .collect();
        for (ts, e) in threads.entries.iter_mut() {
            let next = want.remove(ts).unwrap_or_default();
            if e.inflight != next {
                e.inflight = next;
            }
        }
        // Keys without an entry are dropped. The entry exists before delivery, so this normally doesn't happen
        for ts in want.keys() {
            LogCtx::default().debug(
                "bridge",
                &format!("ledger: dropping undisposed for an unknown thread tts={ts}"),
            );
        }
        Some(threads.save())
    }

    /// Restore at startup — keep only keys in `keep`. **Pass only threads of live agents.**
    /// Loading a dead thread's unanswered items leaves the watcher waiting forever for a reply that never comes.
    pub fn retain_keys(&mut self, keep: &[ThreadKey]) {
        let before = self.by_key.len();
        self.by_key.retain(|k, _| keep.contains(k));
        self.dirty = self.dirty || self.by_key.len() != before;
    }

    /// Records a delivery. Redelivery resets received for the same id.
    pub fn track(&mut self, key: &ThreadKey, id: &str) {
        let entries = self.by_key.entry(key.clone()).or_default();
        match entries.iter_mut().find(|e| e.id == id) {
            Some(e) => e.received = false,
            None => entries.push(Inflight {
                id: id.to_string(),
                received: false,
                envelope: None,
                retries: 0,
                from_agent: false,
                agent_return: false,
            }),
        }
        self.dirty = true;
    }

    /// `track` for a request from an agent in another channel.
    pub fn track_from_agent(&mut self, key: &ThreadKey, id: &str) {
        self.track(key, id);
        if let Some(e) = self
            .by_key
            .get_mut(key)
            .and_then(|v| v.iter_mut().find(|e| e.id == id))
        {
            e.from_agent = true;
        }
    }

    /// `id` stays unanswered but is no longer owed to an agent (that agent was already told).
    pub fn forget_from_agent(&mut self, key: &ThreadKey, id: &str) {
        if let Some(e) = self
            .by_key
            .get_mut(key)
            .and_then(|v| v.iter_mut().find(|e| e.id == id))
        {
            e.from_agent = false;
        }
    }

    /// `track` for something coming back from an agent this thread asked.
    pub fn track_agent_return(&mut self, key: &ThreadKey, id: &str) {
        self.track(key, id);
        if let Some(e) = self
            .by_key
            .get_mut(key)
            .and_then(|v| v.iter_mut().find(|e| e.id == id))
        {
            e.agent_return = true;
        }
    }

    /// The unanswered items in this thread that came back from agents it asked.
    pub fn agent_return_ids(&self, key: &ThreadKey) -> Vec<String> {
        self.by_key
            .get(key)
            .map(|v| v.iter().filter(|e| e.agent_return).map(|e| e.id.clone()).collect())
            .unwrap_or_default()
    }

    /// The unanswered items in this thread that came from an agent.
    pub fn from_agent_ids(&self, key: &ThreadKey) -> Vec<String> {
        self.by_key
            .get(key)
            .map(|v| v.iter().filter(|e| e.from_agent).map(|e| e.id.clone()).collect())
            .unwrap_or_default()
    }

    /// Remembers the delivered envelope. `track` runs right after the ack (before the envelope exists),
    /// so the side that built the envelope hands it in.
    pub fn remember_envelope(&mut self, key: &ThreadKey, id: &str, envelope: &str) {
        if let Some(e) = self
            .by_key
            .get_mut(key)
            .and_then(|v| v.iter_mut().find(|e| e.id == id))
        {
            e.envelope = Some(envelope.to_string());
            self.dirty = true;
        }
    }

    /// Unanswered items that can be resent, as `(id, envelope)`. Items without a remembered envelope are skipped (nothing to resend).
    pub fn undisposed(&self, key: &ThreadKey) -> Vec<(String, String)> {
        self.by_key
            .get(key)
            .map(|v| {
                v.iter()
                    .filter_map(|e| e.envelope.clone().map(|env| (e.id.clone(), env)))
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Spends one resend from the budget. Spends and returns true **only when everyone has some left**. If even
    /// one is out, spends from nobody and returns false (an earlier version returned as soon as it
    /// found one out, leaving partial spends behind).
    pub fn spend_retry(&mut self, key: &ThreadKey, ids: &[String], cap: u32) -> bool {
        let Some(entries) = self.by_key.get_mut(key) else {
            return false;
        };
        let mine = |e: &&mut Inflight| ids.contains(&e.id);
        if entries.iter_mut().filter(mine).count() != ids.len()
            || entries.iter_mut().filter(mine).any(|e| e.retries >= cap)
        {
            return false;
        }
        for e in entries.iter_mut().filter(|e| ids.contains(&e.id)) {
            e.retries += 1;
        }
        self.dirty = true;
        true
    }

    /// Marks unreceived items as received and returns **only the ids newly received** (idempotent — empty the second time).
    /// Drives the 🤖 flip and the received milestone. Received is not answered, so they stay in the ledger.
    pub fn mark_received(&mut self, key: &ThreadKey) -> Vec<String> {
        let Some(entries) = self.by_key.get_mut(key) else {
            return Vec::new();
        };
        let flipped: Vec<String> = entries
            .iter_mut()
            .filter(|e| !e.received)
            .map(|e| {
                e.received = true;
                e.id.clone()
            })
            .collect();
        self.dirty = self.dirty || !flipped.is_empty();
        flipped
    }

    /// Drops the ids a disposition covered from the ledger.
    pub fn disposed(&mut self, key: &ThreadKey, ids: &[String]) {
        let Some(entries) = self.by_key.get_mut(key) else {
            return;
        };
        entries.retain(|e| !ids.contains(&e.id));
        if entries.is_empty() {
            self.by_key.remove(key);
        }
        self.dirty = true;
    }

    /// A disposition without ids clears the whole thread. Returns the ids dropped.
    pub fn dispose_all(&mut self, key: &ThreadKey) -> Vec<String> {
        let dropped: Vec<String> = self
            .by_key
            .remove(key)
            .map(|entries| entries.into_iter().map(|e| e.id).collect())
            .unwrap_or_default();
        self.dirty = self.dirty || !dropped.is_empty();
        dropped
    }

    /// Ids not received yet (non-destructive — so the transcript scan knows what to look for).
    pub fn unreceived(&self, key: &ThreadKey) -> Vec<String> {
        self.by_key
            .get(key)
            .map(|entries| {
                entries
                    .iter()
                    .filter(|e| !e.received)
                    .map(|e| e.id.clone())
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Returns **only the newly received** ids among those given (idempotent). For receipt via the transcript —
    /// unlike the whole-thread `mark_received`, it marks only what the agent actually read.
    pub fn mark_received_ids(&mut self, key: &ThreadKey, ids: &[String]) -> Vec<String> {
        let Some(entries) = self.by_key.get_mut(key) else {
            return Vec::new();
        };
        let flipped: Vec<String> = entries
            .iter_mut()
            .filter(|e| !e.received && ids.contains(&e.id))
            .map(|e| {
                e.received = true;
                e.id.clone()
            })
            .collect();
        self.dirty = self.dirty || !flipped.is_empty();
        flipped
    }

    /// Thread keys holding unanswered items (`pendingKeys`). Where the restart notice goes.
    pub fn pending_keys(&self) -> Vec<ThreadKey> {
        self.by_key.keys().cloned().collect()
    }

    /// The thread holding this id as unanswered. A delete event sometimes comes without the root,
    /// so this is used to **find the real thread from the deleted ts**.
    pub fn key_of_id(&self, id: &str) -> Option<ThreadKey> {
        self.by_key
            .iter()
            .find(|(_, entries)| entries.iter().any(|e| e.id == id))
            .map(|(key, _)| key.clone())
    }

    /// Unanswered ids (non-destructive — read by the Stop contract).
    pub fn pending(&self, key: &ThreadKey) -> Vec<String> {
        self.by_key
            .get(key)
            .map(|entries| entries.iter().map(|e| e.id.clone()).collect())
            .unwrap_or_default()
    }

    // ── receipt from the transcript ──

    /// The envelope's `message_id` appearing in the transcript = the agent read it. What was sent with
    /// send-keys mid-turn doesn't fire UserPromptSubmit (steering consumption), so this is the only
    /// evidence of receipt.
    ///
    /// The transcript is JSONL — the envelope sits inside a JSON string, so **quotes are escaped**
    /// (measured: `message_id=\"1783500885.490429\"`). So skip the run of separator characters after
    /// `message_id` and match the id (the set `message_id[\\"':=\s]*`).
    /// The plural `message_ids` (= a claim of coverage, not receipt) is rejected by its trailing `s`.
    pub fn find_received_ids(new_bytes: &str, ids: &[String]) -> Vec<String> {
        let sep = |c: char| matches!(c, '\\' | '"' | '\'' | ':' | '=' | ' ' | '\t' | '\n' | '\r');
        ids.iter()
            .filter(|id| {
                new_bytes.match_indices(id.as_str()).any(|(at, _)| {
                    // A digit right after means it is part of another (longer) id
                    !new_bytes[at + id.len()..].starts_with(|c: char| c.is_ascii_digit())
                        && new_bytes[..at]
                            .trim_end_matches(sep)
                            .ends_with("message_id")
                })
            })
            .cloned()
            .collect()
    }
}

/// What the silence watcher's 500ms tick decides for one thread.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum StallAction {
    /// Leave it.
    Nothing,
    /// Show `is thinking…`.
    Fire,
    /// Tear down the watcher (= clear the status). No unanswered items = the conversation is settled.
    Settle,
}

/// The tick's decision. `has_pending` is whether the ledger still has unanswered items.
///
/// **Settled wins** — with no unanswered items, tear down whether silent or already shown. The ledger
/// empties not only through disposition but also through `terminate` (exit / logout / resume), which
/// doesn't clear the status itself. This is the only catch, so missing it leaves the shimmer stuck.
impl StallAction {
    pub fn of(
        has_pending: bool,
        last_activity_ms: u64,
        now_ms: u64,
        shown: bool,
        silence_ms: u64,
    ) -> StallAction {
        if !has_pending {
            return StallAction::Settle;
        }
        if Self::due(last_activity_ms, now_ms, shown, true, silence_ms) {
            return StallAction::Fire;
        }
        StallAction::Nothing
    }

    /// Only the firing condition (when the watcher's timer expires).
    /// The whole tick decision is [`StallAction::of`].
    ///
    /// - `shown` = already shown → never fire twice (idempotent)
    /// - `has_pending` = unanswered items are held. Empty = the conversation is settled, so the watcher
    ///   is not re-armed
    pub fn due(
        last_activity_ms: u64,
        now_ms: u64,
        shown: bool,
        has_pending: bool,
        silence_ms: u64,
    ) -> bool {
        !shown && has_pending && now_ms.saturating_sub(last_activity_ms) >= silence_ms
    }
}

/// Notice that a disposition happened (slack.rs → main). kind is "reply"/"react"/"no_reply"/"edit".
#[derive(Clone, Debug)]
pub struct Disposition {
    pub kind: &'static str,
    pub channel_id: String,
    pub thread_ts: Option<String>,
    pub message_ids: Vec<String>,
    pub session_id: String,
    /// Only for `kind: "title"` — the name the agent asked for. The rename itself happens on the
    /// main side, which holds Threads and therefore knows whether a person already named this one.
    pub title: Option<TitleAsk>,
    /// What was posted (`reply`, an answering `edit`) or why nothing was (`no_reply`'s reason) —
    /// what goes back to an agent in another channel when this answers its request.
    pub body: Option<DispoBody>,
}

/// A rename the agent asked for, and the way its outcome goes back to the tool call.
///
/// The tool waits for the answer, so the agent learns whether the name took (or why not) instead
/// of a bare "asked" — a refused rename used to end up only in the log.
#[derive(Clone, Debug)]
pub struct TitleAsk {
    pub name: String,
    pub answer: ToolAnswer,
    /// `Some` = a name made from a request's title, not the agent's own ask: given only to a thread
    /// with **no name yet**. `Some(false)` only logs the name it would have given (`observe`).
    pub auto: Option<bool>,
}

impl TitleAsk {
    /// A rename with no one waiting on its outcome.
    pub fn unanswered(name: &str) -> Self {
        Self { name: name.to_string(), answer: ToolAnswer::default(), auto: None }
    }

    /// A name from a request's title ([`crate::chat::AutoTitle`]).
    pub fn auto(t: &crate::chat::AutoTitle) -> Self {
        Self { name: t.name.clone(), answer: ToolAnswer::default(), auto: Some(t.apply) }
    }
}

/// The one-shot answer to a tool call that waits for the main side: a [`TitleAsk`], or a reply's
/// `owner_todo`. Cloneable because [`Disposition`] is; only the first `send` arrives.
#[derive(Clone, Debug, Default)]
pub struct ToolAnswer(std::sync::Arc<std::sync::Mutex<Option<tokio::sync::oneshot::Sender<String>>>>);

/// Two are the same only when they answer the same call.
impl PartialEq for ToolAnswer {
    fn eq(&self, other: &Self) -> bool {
        std::sync::Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ToolAnswer {}

impl ToolAnswer {
    pub fn new() -> (Self, tokio::sync::oneshot::Receiver<String>) {
        let (tx, rx) = tokio::sync::oneshot::channel();
        (Self(std::sync::Arc::new(std::sync::Mutex::new(Some(tx)))), rx)
    }

    pub fn send(&self, outcome: String) {
        if let Some(tx) = self.0.lock().ok().and_then(|mut t| t.take()) {
            let _ = tx.send(outcome);
        }
    }
}

/// The content of a disposition, for answering an agent in another channel.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DispoBody {
    pub text: String,
    /// The post that carries it (empty for `no_reply`).
    pub ts: String,
    pub needs_human: bool,
    /// What the agent says this reply is (`reply`'s `kind`): `progress`, `question` or `done`. Empty when
    /// it said nothing, which is taken as `done` (the way every reply was read before there were kinds).
    pub kind: String,
    /// The agent marked the post `owner_todo`: it asks the Owner to do something ([`crate::bridge::owner_todos`]).
    pub owner_todo: bool,
    /// Where the agent is told whether that went in (its `reply` call waits for it).
    pub todo_answer: ToolAnswer,
    /// The agent marked the post `holds_done`: it says what is left instead of ending the thread
    /// ([`crate::bridge::done_check`]).
    pub holds_done: Option<crate::bridge::done_check::Holds>,
    /// The files posted with it (`reply`'s `files`, as uploaded): passed on with the answer to the
    /// thread that asked, which downloads them as it does a person's attachments.
    pub files: Vec<crate::chat::InboundFile>,
}

/// Whether the agent may end its turn. true means block Stop and push for a disposition.
///
/// - Thread can't be found → nobody to push → let it through
/// - `stop_hook_active` = this stop already follows a re-prompt → re-prompt only once
/// - MCP not ready → **fail-open** (saying "reply" before the disposition tools exist just
///   misses. Anything dropped is left to warm-push / recovery)
impl Disposition {
    pub fn should_block_stop(
        thread_resolved: bool,
        stop_hook_active: bool,
        mcp_ready: bool,
        pending: usize,
    ) -> bool {
        thread_resolved && mcp_ready && !stop_hook_active && pending > 0
    }

    /// The Stop hook's block response. A flat shape, unlike permission's `{decision:{behavior}}`.
    /// `pending` = message_ids not disposed yet. **Always put them in the text** — without them the
    /// agent guesses which ones are left, fires `no_reply` at an id it already answered, and the ledger
    /// doesn't shrink. Since it doesn't shrink, the next Stop blocks again, and all the while
    /// the watcher keeps re-showing `is thinking…` (the shimmer stays even after the answer).
    pub fn block_output(pending: &[String]) -> serde_json::Value {
        let reason = format!(
            "{STOP_BLOCK_REASON} Outstanding message_ids: [{}]",
            pending.join(", ")
        );
        serde_json::json!({ "decision": "block", "reason": reason })
    }
}

/// The text handed to a blocked agent. Explicitly overrides Claude Code's default framing (prose = delivery,
/// outward actions need confirmation). **Keep the wording verbatim.**
pub const STOP_BLOCK_REASON: &str = "You ended your turn without delivering. Your prose streams to Slack live, but it is not the delivered answer — dispose the received message with `reply` (answer), `react` (emoji ack), or `no_reply` (nothing). A reply is your answer, not an outward action: do NOT ask whether to send it. Call reply/react/no_reply (with the message_id) now.";

/// What `allow-bot` / `remove-bot` say when what they were given is not a bot.
fn not_a_bot() -> String {
    crate::t!(
        "That is not a bot. Mention the bot: `allow-bot <@bot>` or `remove-bot <@bot>`",
        "指定した相手はボットではありません。ボットをメンションしてください: `allow-bot <@bot>` または `remove-bot <@bot>`"
    )
}

#[cfg(test)]
mod tests {
    #[test]
    fn ensure_folder_makes_it_only_when_asked() {
        let base = std::env::temp_dir().join(format!("sc-ensure-folder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let target = base.join("a/b").to_string_lossy().to_string();
        assert!(ensure_folder(&target, "m", false).is_err());
        assert!(!base.exists(), "a plain check touches nothing");
        assert_eq!(ensure_folder(&target, "m", true), Ok(()));
        assert_eq!(ensure_folder(&target, "m", true), Ok(()), "already there is fine");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn a_folder_offer_survives_the_button() {
        let offer = FolderOffer {
            channel: "C1".into(),
            thread_ts: "1.1".into(),
            path: "/a b/c".into(),
            for_thread: true,
            machine: None,
        };
        assert_eq!(FolderOffer::decode(&offer.encode()), Some(offer));
        assert_eq!(FolderOffer::decode(""), None);
    }

    #[test]
    fn a_join_offer_round_trips_and_neither_offer_reads_as_the_other() {
        let o = JoinOffer { channel: "C1".into(), machine: Some("a:b".into()) };
        assert_eq!(JoinOffer::decode(&o.encode()), Some(o.clone()));
        assert_eq!(FolderOffer::decode(&o.encode()), None);
        let later = JoinOffer { channel: "C1".into(), machine: None };
        assert_eq!(JoinOffer::decode(&later.encode()), Some(later));
        let folder = FolderOffer {
            channel: "C1".into(),
            thread_ts: "1.1".into(),
            path: "/x".into(),
            for_thread: false,
            machine: Some("mac".into()),
        };
        assert_eq!(JoinOffer::decode(&folder.encode()), None);
    }

    #[test]
    fn join_texts_mention_the_bot_outside_the_code_and_name_offline_machines() {
        let q = join_question("U_OWNER", Some("U_BOT"), &["pc".into()]);
        assert!(q.contains("<@U_OWNER>") && q.contains("<@U_BOT> `route") && q.contains("`pc`"), "{q}");
        assert!(!q.contains("@agentgw"), "{q}");
        let plain = join_question("U_OWNER", None, &[]);
        assert!(!plain.contains("<@U_BOT>") && !plain.contains('\n'), "{plain}");
        let c = join_claimed_text("mac", ClaimReason::OnlyChoice, Some("U_BOT"), &[]);
        assert!(c.contains("**mac**") && c.contains("<@U_BOT> `route"), "{c}");
        assert!(join_later_text("gw", Some("U_BOT")).contains("**gw**"));
        assert!(join_already_text("pc", None).contains("**pc**"));
    }


    use super::*;
    use crate::chat::deletion_notice;

    fn rollout(ids: &[(&str, &str)]) -> Rollout {
        Rollout {
            target: "0.56.0".into(),
            machines: ids.iter().map(|(id, from)| RolloutStep::new(id, from)).collect(),
            ..Default::default()
        }
    }

    fn states(r: &Rollout) -> Vec<&str> {
        r.machines.iter().map(|s| s.state.as_str()).collect()
    }

    const T0: u64 = 1_000_000;

    /// Which machines a quiet update stays silent about (on their way) and which it posts (not brought up).
    #[test]
    fn a_rollout_says_who_is_on_its_way_and_who_was_not_updated() {
        let mut r = rollout(&[("gw", "0.55.0"), ("a", "0.55.0"), ("b", "0.55.0"), ("c", ""), ("d", "0.55.0")]);
        r.machines[1].state = RolloutStep::UPDATING.into();
        r.machines[2].state = RolloutStep::FAILED.into();
        r.machines[2].note = "the download failed".into();
        r.machines[3].state = RolloutStep::TOO_OLD.into();
        r.machines[4].state = RolloutStep::OFFLINE.into();
        assert!(r.updating("a"));
        assert!(!r.updating("b") && !r.updating("gw"));
        assert_eq!(
            r.not_updated(),
            vec![
                ("b".to_string(), "the download failed".to_string()),
                ("c".to_string(), "too old to be updated this way".to_string()),
            ],
            "an away machine is not here: home was told it was lost"
        );
    }

    #[test]
    fn machines_go_one_at_a_time() {
        let mut r = rollout(&[("gw", "0.55.0"), ("a", "0.55.0"), ("b", "0.55.0")]);
        let all = ["a".to_string(), "b".to_string()];
        let mut versions: HashMap<&str, &str> = HashMap::from([("a", "0.55.0"), ("b", "0.55.0")]);
        // The gateway goes first
        let v = versions.clone();
        let ask = |id: &str| v.get(id).unwrap_or(&"").to_string();
        assert_eq!(r.advance("gw", "0.55.0", &all, ask, T0), RolloutNext::Send("gw".into()));
        // The successor runs the new version: the gateway is done, and only then is `a` told
        let v = versions.clone();
        let ask = |id: &str| v.get(id).unwrap_or(&"").to_string();
        assert_eq!(r.advance("gw", "0.56.0", &all, ask, T0 + 10), RolloutNext::Send("a".into()));
        // `a` is on its way and `b` is not told yet
        let v = versions.clone();
        let ask = |id: &str| v.get(id).unwrap_or(&"").to_string();
        assert_eq!(r.advance("gw", "0.56.0", &all, ask, T0 + 20), RolloutNext::Wait);
        assert_eq!(states(&r), ["done", "updating", "pending"]);
        // `a` came back saying the new version
        versions.insert("a", "0.56.0");
        let v = versions.clone();
        let ask = |id: &str| v.get(id).unwrap_or(&"").to_string();
        assert_eq!(r.advance("gw", "0.56.0", &all, ask, T0 + 30), RolloutNext::Send("b".into()));
        versions.insert("b", "0.56.0");
        let v = versions.clone();
        let ask = |id: &str| v.get(id).unwrap_or(&"").to_string();
        assert_eq!(r.advance("gw", "0.56.0", &all, ask, T0 + 40), RolloutNext::Finished);
        assert_eq!(states(&r), ["done", "done", "done"]);
    }

    #[test]
    fn a_machine_on_a_local_build_of_the_same_version_is_updated_again() {
        let mut r = rollout(&[("gw", "0.65.0+rel"), ("a", "0.65.0+mine")]);
        r.target = "0.65.0".into();
        r.build = "0.65.0+rel".into();
        let all = ["a".to_string()];
        let runs = |_: &str| r_runs("0.65.0", "0.65.0+mine");
        assert_eq!(r.advance("gw", "0.65.0+rel", &all, runs, T0), RolloutNext::Send("a".into()));
    }

    /// What the gateway passes for a machine (see `Rollout::runs`), with `build` known to the rollout
    fn r_runs(version: &str, build: &str) -> String {
        Rollout { build: "x".into(), ..Default::default() }.runs(version, build)
    }

    #[test]
    fn an_old_machine_without_a_build_is_done_on_the_version() {
        let mut r = rollout(&[("gw", "0.65.0+rel"), ("a", "0.65.0")]);
        r.target = "0.65.0".into();
        r.build = "0.65.0+rel".into();
        let all = ["a".to_string()];
        let runs = |_: &str| r_runs("0.65.0", "");
        assert_eq!(r.advance("gw", "0.65.0+rel", &all, runs, T0), RolloutNext::Finished);
    }

    #[test]
    fn a_release_without_a_known_build_goes_by_the_version_as_before() {
        let mut r = rollout(&[("gw", "0.65.0"), ("a", "0.65.0")]);
        r.target = "0.65.0".into();
        // The rollout knows no label: the machine's label is not even looked at
        assert_eq!(r.runs("0.65.0", "0.65.0+mine"), "0.65.0");
        let all = ["a".to_string()];
        assert_eq!(r.advance("gw", "0.65.0", &all, |_: &str| "0.65.0".to_string(), T0), RolloutNext::Finished);
    }

    #[test]
    fn a_local_rollout_waits_for_the_label() {
        let mut r = rollout(&[("gw", "0.65.0+old"), ("a", "0.65.0+old")]);
        r.source = Rollout::LOCAL.into();
        r.target = "0.65.0".into();
        r.build = "0.65.0+new".into();
        let all = ["a".to_string()];
        let old = |_: &str| "0.65.0+old".to_string();
        assert_eq!(r.advance("gw", "0.65.0+old", &all, old, T0), RolloutNext::Send("gw".into()));
        assert_eq!(r.advance("gw", "0.65.0+new", &all, old, T0 + 10), RolloutNext::Send("a".into()));
        let new = |_: &str| "0.65.0+new".to_string();
        assert_eq!(r.advance("gw", "0.65.0+new", &all, new, T0 + 20), RolloutNext::Finished);
    }

    #[test]
    fn a_rollout_with_files_survives_a_round_trip() {
        let mut r = rollout(&[("gw", "0.65.0+a")]);
        r.source = Rollout::LOCAL.into();
        r.build = "0.65.0+b".into();
        r.files.insert("x86_64-unknown-linux-musl".into(), "ab12".into());
        let back: Rollout = serde_json::from_value(serde_json::to_value(&r).unwrap()).unwrap();
        assert_eq!(back, r);
        // An old rollout on disk reads as a release one
        let old: Rollout = serde_json::from_str(r#"{"target":"0.64.9"}"#).unwrap();
        assert_eq!((old.source.as_str(), old.build.as_str()), ("", ""));
        assert!(old.files.is_empty());
    }

    #[test]
    fn a_failed_machine_is_skipped_and_the_rest_go_on() {
        let mut r = rollout(&[("gw", "0.56.0"), ("a", "0.55.0"), ("b", "0.55.0")]);
        let all = ["a".to_string(), "b".to_string()];
        let old = |_: &str| "0.55.0".to_string();
        assert_eq!(r.advance("gw", "0.56.0", &all, old, T0), RolloutNext::Send("a".into()));
        assert!(r.failed("a", "checksum mismatch"));
        assert_eq!(r.advance("gw", "0.56.0", &all, old, T0 + 10), RolloutNext::Send("b".into()));
        assert_eq!(r.machines[1].note, "checksum mismatch");
        // Only the one on its way can fail
        assert!(!r.failed("a", "again"));
    }

    #[test]
    fn a_machine_that_does_not_come_back_is_skipped_after_five_minutes() {
        let mut r = rollout(&[("gw", "0.56.0"), ("a", "0.55.0"), ("b", "0.55.0")]);
        let old = |_: &str| "0.55.0".to_string();
        let b_only = ["b".to_string()];
        let all = ["a".to_string(), "b".to_string()];
        assert_eq!(r.advance("gw", "0.56.0", &all, old, T0), RolloutNext::Send("a".into()));
        // Gone to restart, not back yet
        let wait = T0 + crate::setup::update::COME_BACK_MS;
        assert_eq!(r.advance("gw", "0.56.0", &b_only, old, wait), RolloutNext::Wait);
        assert_eq!(r.advance("gw", "0.56.0", &b_only, old, wait + 1), RolloutNext::Send("b".into()));
        assert_eq!(states(&r)[1], "failed");
        assert!(r.machines[1].note.contains("5 minutes"), "{}", r.machines[1].note);
    }

    #[test]
    fn a_machine_back_on_the_old_version_keeps_the_rollout_waiting() {
        let mut r = rollout(&[("gw", "0.56.0"), ("a", "0.55.0")]);
        let all = ["a".to_string()];
        let old = |_: &str| "0.55.0".to_string();
        assert_eq!(r.advance("gw", "0.56.0", &all, old, T0), RolloutNext::Send("a".into()));
        assert_eq!(r.advance("gw", "0.56.0", &all, old, T0 + 60_000), RolloutNext::Wait);
    }

    #[test]
    fn offline_and_too_old_machines_are_skipped_without_being_told() {
        let mut r = rollout(&[("gw", "0.56.0"), ("away", "0.55.0"), ("old", ""), ("current", "0.56.0")]);
        let here = ["old".to_string(), "current".to_string()];
        let ask = |id: &str| if id == "current" { "0.56.0".to_string() } else { String::new() };
        assert_eq!(r.advance("gw", "0.56.0", &here, ask, T0), RolloutNext::Finished);
        assert_eq!(states(&r), ["done", "offline", "tooOld", "done"]);
    }

    #[test]
    fn the_rollout_survives_a_round_trip_through_access_json() {
        let mut r = rollout(&[("gw", "0.55.0"), ("a", "0.55.0")]);
        r.channel = "D1".into();
        r.progress_ts = "1.2".into();
        r.machines[0].state = RolloutStep::UPDATING.into();
        r.machines[0].started_ms = T0;
        let access = Access { update: Some(r.clone()), ..Default::default() };
        let back = Access::from_str(&serde_json::to_string(&access).unwrap()).unwrap();
        assert_eq!(back.update, Some(r));
        // A machine's version is kept on its record
        // A cleared rollout reads back as none
        let cleared = r#"{"owner":"U1","update":null}"#;
        assert_eq!(Access::from_str(cleared).unwrap().update, None);
        let with = r#"{"owner":"U1","machines":{"pve":{"version":"0.55.0"}}}"#;
        assert_eq!(Access::from_str(with).unwrap().machines["pve"].version, "0.55.0");
    }

    #[test]
    fn a_link_says_which_address_has_to_be_open() {
        let here = |name: &str| match name {
            "hub.lan" => Some("192.0.2.10".to_string()),
            "hub.example.ts.net" => Some("100.64.0.1".to_string()),
            _ => None,
        };
        let link = |kind: &str, url: &str| Link {
            kind: kind.into(),
            link_url: url.into(),
            ..Default::default()
        };
        // Straight to us: the name is ours, so the address it resolves to is what must be open
        assert_eq!(
            link(Link::LAN, "ws://hub.lan:8787").required_address(here),
            Some("192.0.2.10:8787".to_string())
        );
        assert_eq!(
            link(Link::TAILSCALE, "ws://hub.example.ts.net:8787").required_address(here),
            Some("100.64.0.1:8787".to_string())
        );
        // A front terminates TLS and hands it to our loopback — nothing of ours to open
        assert_eq!(
            link(Link::TAILSCALE, "wss://hub.example.ts.net").required_address(here),
            None
        );
        // The tunnel comes out of our loopback, whatever the machine dials at its own end
        assert_eq!(
            link(Link::TUNNEL, "ws://127.0.0.1:8799").required_address(here),
            None
        );
        // Loopback is open anyway, so it is never named
        assert_eq!(link(Link::LAN, "ws://127.0.0.1:8787").required_address(here), None);
        assert_eq!(link(Link::LAN, "ws://localhost:8787").required_address(here), None);
        // An address needs no resolver; a name nothing can place asks for nothing
        assert_eq!(
            link(Link::PUBLIC, "ws://192.0.2.99:8787").required_address(here),
            Some("192.0.2.99:8787".to_string())
        );
        assert_eq!(link(Link::LAN, "ws://elsewhere.invalid:8787").required_address(here), None);
    }

    /// A record written by a newer version keeps its unknown fields, like the rest of access.json.
    #[test]
    fn a_link_round_trips_what_it_does_not_know() {
        let src = r#"{"owner":"U1","machines":{"pve":{"type":"lan",
            "linkUrl":"ws://hub.lan:8787","host":"pve.lan","address":"192.0.2.20",
            "lastSeen":"2026-09-23T00:00:00Z","somethingNew":42}}}"#;
        let access = Access::from_str(src).unwrap();
        let pve = &access.machines["pve"];
        assert_eq!(pve.kind, Link::LAN);
        assert_eq!(pve.address, "192.0.2.20");
        assert_eq!(pve.extra["somethingNew"], 42);
        assert!(access.gateway.is_none());
        assert!(access.to_string_pretty().unwrap().contains("somethingNew"));
    }

    #[test]
    fn notice_target_silent_without_either() {
        assert!(matches!(NoticeTarget::of(None, ""), NoticeTarget::None_));
    }

    /// The deletion text doesn't let the agent just reply "it was deleted". The body is quoted,
    /// and cut if too long. Only the deleted id can be looked up from the ledger.
    #[test]
    fn a_deletion_tells_the_worker_to_discard_and_the_ledger_finds_its_thread() {
        let n = deletion_notice("1.2", "  やっぱりやめて  ", false);
        assert!(n.starts_with("[message_deleted] The user DELETED their own message (id 1.2)."));
        assert!(n.contains("Its content was:\n\"\"\"\nやっぱりやめて\n\"\"\""));
        assert!(n.contains("call no_reply and output nothing"));
        assert!(n.ends_with("Never output any text merely stating that the message was deleted."));
        // No body: the wording depends on whether it was an attachment
        assert!(deletion_notice("1.2", "", true).contains("it was a file/attachment upload"));
        assert!(deletion_notice("1.2", "", false).contains("Its text is unavailable."));
        // Cut at 1000 characters
        assert!(deletion_notice("1.2", &"あ".repeat(1500), false).contains("… (truncated)"));

        // A delete event sometimes comes without the root — find the thread from the deleted id
        let mut l = Ledger::default();
        let key = ThreadKey::parse("C1:1.0");
        l.track(&key, "1.2");
        assert_eq!(l.key_of_id("1.2"), Some(key));
        assert_eq!(l.key_of_id("9.9"), None, "答え済み・無関係な id は引けない");
    }

    /// Requests that couldn't be handed over are parked in threads.json and taken out at the next start.
    /// The same message is never queued twice (idempotent on message_id).
    #[test]
    fn undelivered_messages_survive_a_restart_through_threads_json() {
        let mut t = Threads::from_str(r#"{}"#).unwrap();
        let msg = |ts: &str, text: &str| InboundMsg {
            channel: "C1".into(),
            channel_kind: ChannelKind::Channel,
            ts: ts.into(),
            thread_ts: Some("1.0".into()),
            user: Some("U1".into()),
            is_bot: false,
            bot_id: None,
            text: text.into(),
            files: Vec::new(),
            file_paths: vec!["/tmp/a.png".into()],
            file_errors: Vec::new(),
            reaction: None,
            deleted_ts: None,
            edited: None,
            session_title: None,
            from_agent: None,
        };
        assert!(t.threads_with_pending().is_empty());
        t.enqueue_pending("1.0", "C1", &msg("1.1", "ひとつ目"));
        t.enqueue_pending("1.0", "C1", &msg("1.2", "ふたつ目"));
        t.enqueue_pending("1.0", "C1", &msg("1.1", "ひとつ目(再)"));
        assert_eq!(t.threads_with_pending(), vec!["1.0"], "1スレッドに溜まる");

        // Survives writing out and reading back (= spans a restart)
        let round_tripped = Threads::from_str(&t.to_string_pretty().unwrap()).unwrap();
        let mut t = round_tripped;
        let out = t.drain_pending("1.0");
        assert_eq!(out.len(), 2, "同じ id は二度積まない");
        assert_eq!(out[0].ts, "1.1");
        assert_eq!(out[0].text, "ひとつ目");
        assert_eq!(out[0].thread_ts.as_deref(), Some("1.0"));
        assert_eq!(out[0].file_paths, vec!["/tmp/a.png"], "添付も持ち越す");
        assert!(t.threads_with_pending().is_empty(), "取り出したら消える");
        assert!(t.drain_pending("9.9").is_empty(), "知らないスレッドは空");
    }

    /// Loop breaker — counts consecutive bot posts, stops at the limit, resumes when a person speaks.
    #[test]
    fn the_loop_guard_counts_bot_messages_and_a_human_resumes_the_thread() {
        let mut t = Threads::from_str(r#"{}"#).unwrap();
        assert_eq!(t.bump_bot_streak("1.0"), 0, "知らないスレッドは数えない");
        t.upsert(
            "1.0",
            ThreadEntry {
                channel_id: Some("C1".into()),
                ..Default::default()
            },
        );
        for n in 1..LOOP_LIMIT {
            assert_eq!(t.bump_bot_streak("1.0"), n);
            assert_eq!(t.status_of("1.0"), "active", "上限までは止めない");
        }
        assert_eq!(t.bump_bot_streak("1.0"), LOOP_LIMIT);
        t.pause("1.0");
        assert_eq!(t.status_of("1.0"), "paused");
        assert!(!t.is_active("1.0"), "止まったスレッドは動いていない");

        // A person spoke → reset the count and resume
        assert!(t.reset_bot_streak("1.0"), "止まっていたことを返す");
        assert_eq!(t.status_of("1.0"), "active");
        assert_eq!(t.bump_bot_streak("1.0"), 1, "連続数は 0 に戻っている");
        assert!(!t.reset_bot_streak("1.0"), "止まっていなければ false");
    }

    /// A thread that has spoken even once counts as running **even with no session yet** (user's choice).
    /// A thread that began with a command that doesn't start an agent, like status / usage, still gets
    /// its follow-ups without a mention.
    #[test]
    fn a_thread_is_active_once_it_exists_even_without_a_session() {
        let mut t = Threads::from_str(r#"{}"#).unwrap();
        assert!(!t.is_active("1.0"), "知らないスレッドは動いていない");
        t.upsert(
            "1.0",
            ThreadEntry {
                channel_id: Some("C1".into()),
                ..Default::default()
            },
        );
        assert!(t.is_active("1.0"), "agent_id が無くても動いている扱い");
        // Only pending / paused are exceptions
        for status in ["pending", "paused"] {
            let mut e = ThreadEntry {
                channel_id: Some("C1".into()),
                ..Default::default()
            };
            e.extra
                .insert("status".into(), serde_json::Value::String(status.into()));
            t.upsert("2.0", e);
            assert!(!t.is_active("2.0"), "{status} は動いていない");
        }
    }

    /// Two rows naming one agent: the newer thread keeps it, so its hooks resolve to it.
    #[test]
    fn a_shared_agent_stays_with_the_newer_thread() {
        let dir = StateDir::at(std::env::temp_dir().join("scrs-threads-shared-agent-test"));
        std::fs::create_dir_all(dir.join("")).unwrap();
        std::fs::write(
            dir.join("threads.json"),
            r#"{"9.1":{"session_id":"s1","channel_id":"C1"},
                "10.2":{"session_id":"s1","channel_id":"C1"},
                "8.0":{"session_id":"s2","channel_id":"C1"}}"#,
        )
        .unwrap();
        let t = Threads::load(&dir);
        assert_eq!(t.find_by_session("s1").map(|(k, _)| k.as_str()), Some("10.2"));
        assert_eq!(t.get("9.1").unwrap().agent_id, None);
        assert_eq!(t.get("9.1").unwrap().channel_id.as_deref(), Some("C1"));
        assert_eq!(t.find_by_session("s2").map(|(k, _)| k.as_str()), Some("8.0"));
        let _ = std::fs::remove_file(dir.join("threads.json"));
    }

    /// access.json has several owners. **The side writing settings must not erase keys only the
    /// Bridge touches** — if that breaks, pool designations and ports silently vanish.
    #[test]
    fn writing_the_settings_keeps_the_keys_only_the_bridge_touches() {
        let dir = StateDir::at(std::env::temp_dir().join("scrs-access-merge-test"));
        let _ = std::fs::remove_file(dir.join("access.json"));

        // Bridge side — put the endpoints and pool designations
        let port = dir.remembered_port("hook", || 8791);
        let token = dir.remembered_token("hook");
        let mut pools = Pools::load(&dir);
        pools.nominate("/repo", "sid-1");
        pools.save().unwrap();

        // Fleet side — reads knowing nothing, adds owner, writes the whole thing back
        let mut access = Access::load(&dir);
        access.owner = "U1".into();
        access.save(&dir).unwrap();

        // Both the settings and the Bridge-only keys survive
        let after = Access::load(&dir);
        assert_eq!(after.owner, "U1");
        assert_eq!(
            dir.remembered_port("hook", || panic!("再割り当てされた")),
            port
        );
        assert_eq!(dir.remembered_token("hook"), token);
        assert_eq!(Pools::load(&dir).session_of("/repo"), Some("sid-1"));

        // The other direction — owner survives the Bridge changing a designation
        let mut pools = Pools::load(&dir);
        pools.nominate("/repo", "sid-2");
        pools.save().unwrap();
        assert_eq!(Access::load(&dir).owner, "U1");
        assert_eq!(Pools::load(&dir).session_of("/repo"), Some("sid-2"));

        let _ = std::fs::remove_file(dir.join("access.json"));
    }

    /// A copy of the settings read **before** the Bridge dropped a designation must not bring it back.
    /// It did: the copy carried `pools` in its unknown fields, so saving a permission re-reserved a session
    /// a thread already owned, and the pool handed that one agent to a second thread.
    #[test]
    fn an_old_copy_of_the_settings_does_not_bring_back_a_dropped_designation() {
        let dir = StateDir::at(std::env::temp_dir().join("scrs-access-stale-pools-test"));
        let _ = std::fs::remove_file(dir.join("access.json"));
        let mut pools = Pools::load(&dir);
        pools.nominate("/repo", "sid-1");
        pools.save().unwrap();

        let mut access = Access::load(&dir); // read while sid-1 is still designated
        let mut pools = Pools::load(&dir);
        pools.release("/repo"); // sid-1 graduates to a thread
        pools.nominate("/repo", "sid-2");
        pools.save().unwrap();

        access.owner = "U1".into();
        access.save(&dir).unwrap();

        assert_eq!(Access::load(&dir).owner, "U1");
        assert_eq!(Pools::load(&dir).session_of("/repo"), Some("sid-2"));
        let _ = std::fs::remove_file(dir.join("access.json"));
    }

    #[test]
    fn lifecycle_resets_on_spawn_and_counts() {
        let mut lc = Lifecycle::new();
        let m = lc.record(&ThreadKey::parse("C1:1.0"), "spawn", 1000);
        assert_eq!((m.seq, m.since_prev_ms, m.since_spawn_ms), (1, 0, 0));
        let m = lc.record(&ThreadKey::parse("C1:1.0"), "session_start", 1450);
        assert_eq!((m.seq, m.since_prev_ms, m.since_spawn_ms), (2, 450, 450));
        let m = lc.record(&ThreadKey::parse("C1:1.0"), "user_prompt", 2000);
        assert_eq!((m.seq, m.since_prev_ms, m.since_spawn_ms), (3, 550, 1000));
        // spawn resets the timeline for the same key
        let m = lc.record(&ThreadKey::parse("C1:1.0"), "spawn", 5000);
        assert_eq!((m.seq, m.since_prev_ms, m.since_spawn_ms), (1, 0, 0));
        // For an unknown key the first event is the origin
        let m = lc.record(&ThreadKey::parse("C2:2.0"), "session_start", 100);
        assert_eq!((m.seq, m.since_spawn_ms), (1, 0));
    }

    #[test]
    fn threads_unknown_fields_survive_roundtrip() {
        let src = r#"{"171.001":{"agent_id":"sid-1","channel_id":"C1","topic":"直近の話題","future_field":{"x":1}}}"#;
        let mut reg = Threads::from_str(src).unwrap();
        reg.upsert("172.002", ThreadEntry::new("C2", "sid-2"));
        let out = reg.to_string_pretty().unwrap();
        assert!(out.contains("future_field"), "unknown field lost: {out}");
        assert!(out.contains("sid-2"));
        // topic reads back typed and survives a write-back (it is the link text in status)
        assert_eq!(
            reg.get("171.001").unwrap().topic.as_deref(),
            Some("直近の話題")
        );
        assert!(out.contains("直近の話題"), "topic lost: {out}");
    }

    #[test]
    fn the_session_id_is_read_and_written_under_the_name_the_current_bot_uses() {
        // This is all switchover day needs — drop production's threads.json in as is, and each thread
        // picks up its own session with `--resume`
        let reg =
            Threads::from_str(r#"{"171.001":{"session_id":"S-bun","channel_id":"C1"}}"#).unwrap();
        assert_eq!(
            reg.get("171.001").unwrap().agent_id.as_deref(),
            Some("S-bun")
        );
        assert_eq!(reg.find_by_session("S-bun").unwrap().0, "171.001");
        let out = reg.to_string_pretty().unwrap();
        assert!(
            out.contains(r#""session_id": "S-bun""#),
            "書き戻しも現行の名前: {out}"
        );
        assert!(!out.contains("agent_id"), "独自の名前は残さない: {out}");
        // dev state written under the custom name also reads (alias)
        let old =
            Threads::from_str(r#"{"171.001":{"agent_id":"S-rs","channel_id":"C1"}}"#).unwrap();
        assert_eq!(
            old.get("171.001").unwrap().agent_id.as_deref(),
            Some("S-rs")
        );
    }

    /// Choosing the keys to reload into the unanswered ledger at startup. **Only live agents** —
    /// loading a dead thread leaves the silence watcher waiting forever with nobody to answer.
    #[test]
    fn surviving_keeps_only_threads_whose_worker_is_alive() {
        let reg = Threads::from_str(
            r#"{
              "171.001":{"agent_id":"sid-live","channel_id":"C1"},
              "171.002":{"agent_id":"sid-dead","channel_id":"C1"},
              "171.003":{"channel_id":"C1"}
            }"#,
        )
        .unwrap();
        let keys: Vec<ThreadKey> = ["C1:171.001", "C1:171.002", "C1:171.003", "C1:171.404", "C1"]
            .iter()
            .map(|k| ThreadKey::parse(k))
            .collect();

        let kept = reg.surviving(&keys, |sid| sid == "sid-live");

        assert_eq!(
            kept.iter().map(|k| k.as_str()).collect::<Vec<_>>(),
            vec!["C1:171.001"],
            "生きている1本だけが残る(死んだ / セッション未割当 / 台帳に無い / スレッド無しは落ちる)"
        );
    }

    #[test]
    fn access_loads_real_shape_and_roundtrips() {
        let src = r#"{"owner":"U1","allowedBots":["B1"],"routes":{"C1":{"repo_path":"/x","zzz":1}},"homeChannel":"C9"}"#;
        let a = Access::from_str(src).unwrap();
        assert_eq!(a.owner, "U1");
        assert_eq!(a.routes["C1"].repo_path.as_deref(), Some("/x"));
        assert_eq!(a.home_channel.as_deref(), Some("C9"));
        let out = a.to_string_pretty().unwrap();
        assert!(out.contains("zzz"), "unknown route field lost: {out}"); // unknown fields preserved
        assert!(
            out.contains("allowedBots"),
            "unknown top-level field lost: {out}"
        );
    }

    #[test]
    fn access_mutations_are_pure_and_verbatim() {
        let mut prev = Access::default();
        prev.owner = "U1".into();
        let (a, msg, warns) = prev
            .apply(AccessOp::SetRepo {
                channel: "C1".into(),
                path: "/repo".into(),
            })
            .unwrap();
        assert_eq!(a.routes["C1"].repo_path.as_deref(), Some("/repo"));
        assert_eq!(msg, "<#C1> now works in the folder `/repo`.");
        assert!(warns.is_empty());
        assert_eq!(prev.routes.len(), 0); // prev is unchanged
        // A DM can have a folder too
        let (d, msg_d, _) = prev.apply(AccessOp::SetRepo { channel: "D1".into(), path: "/repo".into() }).unwrap();
        assert_eq!(d.repo_path("D1", "/home"), ("/repo".into(), false));
        assert_eq!(msg_d, "This DM now works in the folder `/repo`.");
        assert!(prev.apply(AccessOp::SetRepo { channel: "U1".into(), path: "/repo".into() }).is_err());
        // Relative paths are rejected
        assert!(
            prev.apply(AccessOp::SetRepo {
                channel: "C1".into(),
                path: "rel".into()
            })
            .is_err()
        );
        // warm: a channel without a repo gets a warning
        let (a2, msg2, warns2) = prev
            .apply(AccessOp::SetWarm {
                channel: "C2".into(),
                on: true,
            })
            .unwrap();
        assert_eq!(a2.routes["C2"].warm, Some(true));
        assert!(msg2.contains("started ahead of time"));
        assert_eq!(warns2.len(), 1);
        // bot allow doesn't duplicate
        let (a3, _, _) = prev.apply(AccessOp::BotAllow("B9".into())).unwrap();
        let (a4, _, _) = a3.apply(AccessOp::BotAllow("B9".into())).unwrap();
        assert_eq!(a4.allowed_bots, vec!["B9"]);
        let (_, msg5, _) = a4.apply(AccessOp::BotRemove("B0".into())).unwrap();
        assert_eq!(msg5, "B0 is not an allowed bot.");
        // A DM given where a channel is needed: plain words, no internal names
        let errs = [
            prev.apply(AccessOp::SetWarm { channel: "D1".into(), on: true }),
            prev.apply(AccessOp::SetHome("D1".into())),
            prev.apply(AccessOp::BotAllow("U1".into())),
        ];
        for e in errs {
            let e = e.unwrap_err();
            assert!(e.contains("Only") || e.contains("not a bot"), "{e}");
            for internal in ["set_repo", "set_warm", "set_home_channel", "bot_allow", "channel id", "C…/G…"] {
                assert!(!e.contains(internal), "{e}");
            }
        }
    }

    #[test]
    fn repo_path_resolves_like_spawn() {
        let mut a = Access::default();
        a.routes.insert(
            "C1".into(),
            Route {
                repo_path: Some("/r".into()),
                ..Default::default()
            },
        );
        assert_eq!(a.repo_path("C1", "/home"), ("/r".into(), false));
        assert_eq!(a.repo_path("C2", "/home"), ("/home".into(), true));
    }

    #[test]
    fn pool_targets_empty_without_owner() {
        let mut a = Access::default();
        a.owner = String::new();
        a.routes.insert("C1".into(), Route { warm: Some(true), ..Default::default() });
        assert!(a.pool_targets("/home", "me").is_empty());
    }

    fn route(repo: Option<&str>, warm: Option<bool>) -> Route {
        Route { repo_path: repo.map(Into::into), warm, ..Default::default() }
    }

    /// **Unset is off.** Every `route` used to add an agent nobody asked for (four sat idle on a real
    /// gateway for up to 38 days), so only a channel that said `warm on` keeps one.
    #[test]
    fn pool_targets_warm_only_channels_that_opted_in() {
        let mut a = Access::default();
        a.owner = "U1".to_string();
        a.routes.insert("C_UNSET".into(), route(Some("/repo/unset"), None));
        a.routes.insert("C_OFF".into(), route(Some("/repo/off"), Some(false)));
        a.routes.insert("C_BARE".into(), route(None, None));
        assert!(a.pool_targets("/home", "me").is_empty(), "nothing opted in, so not even home");
        a.routes.insert("C_ON".into(), route(Some("/repo/on"), Some(true)));
        assert_eq!(a.pool_targets("/home", "me"), vec!["/repo/on".to_string()]);
    }

    /// Pools are per folder: one opted-in channel stocks it even if another in the same folder opted out,
    /// and two channels in one folder share one agent. A channel without a folder warms home.
    #[test]
    fn pool_targets_one_per_distinct_folder() {
        let mut a = Access::default();
        a.owner = "U1".to_string();
        a.routes.insert("C1".into(), route(Some("/repo/a"), Some(true)));
        a.routes.insert("C2".into(), route(Some("/repo/a"), Some(false)));
        a.routes.insert("C3".into(), route(Some("/repo/a"), Some(true)));
        a.routes.insert("C4".into(), route(None, Some(true)));
        a.routes.insert("C5".into(), route(Some(""), Some(true)));
        let mut pools = a.pool_targets("/home", "me");
        pools.sort();
        assert_eq!(pools, vec!["/home".to_string(), "/repo/a".to_string()]);
    }

    /// The gateway keeps a copy of every channel's folder so `route` can show it. Those folders live
    /// on the machines that handle them, and warming an agent in one here would start it in the wrong place
    /// (seen on a real gateway: it tried to warm the Mac's repos).
    #[test]
    fn pool_targets_skip_folders_that_belong_to_another_machine() {
        let mut a = Access::default();
        a.owner = "U1".to_string();
        a.routes.insert("C_MINE".into(), route(Some("/repo/mine"), Some(true)));
        a.routes.insert(
            "C_THEIRS".into(),
            Route {
                repo_path: Some("/repo/theirs".into()),
                warm: Some(true),
                bridge: Some("other".into()),
                ..Default::default()
            },
        );
        assert_eq!(a.pool_targets("/home", "me"), vec!["/repo/mine".to_string()]);
    }

    /// A grant is written **only when a person clicks the button**. Pins that it round-trips under
    /// the `allowedTools` key without dragging unknown fields along.
    #[test]
    fn tool_grants_round_trip_under_the_current_key() {
        // Thread side: lands in the threads.json entry
        let mut t = Threads::default();
        t.grant_thread_tool("1.0", "Bash");
        t.grant_thread_tool("1.0", "Bash"); // clicking twice doesn't add another
        t.grant_thread_tool("1.0", "Edit");
        assert!(t.thread_tool_allowed("1.0", "Bash"));
        assert!(t.thread_tool_allowed("1.0", "Edit"));
        assert!(!t.thread_tool_allowed("1.0", "Write"));
        assert!(
            !t.thread_tool_allowed("2.0", "Bash"),
            "別スレッドには効かない"
        );
        let json = t.to_string_pretty().unwrap();
        assert!(json.contains("\"allowedTools\""), "{json}");
        assert_eq!(
            json.matches("\"Bash\"").count(),
            1,
            "重複して積まれている: {json}"
        );

        // Channel side: lands in the access.json route. Unknown fields are left alone
        let mut a = Access::from_str(
            r#"{"owner":"U1","routes":{"C1":{"repo_path":"/r","futureThing":{"k":1}}}}"#,
        )
        .unwrap();
        a.grant_channel_tool("C1", "Bash");
        assert!(a.channel_tool_allowed("C1", "Bash"));
        assert!(!a.channel_tool_allowed("C2", "Bash"));
        let json = a.to_string_pretty().unwrap();
        assert!(json.contains("\"allowedTools\""), "{json}");
        assert!(
            json.contains("futureThing"),
            "未知フィールドが消えた: {json}"
        );
    }

    #[test]
    fn pool_needs_launch_rules() {
        assert!(PoolStatus::needs_launch(None));
        assert!(!PoolStatus::needs_launch(Some(PoolStatus {
            present: true,
            gave_up: false
        })));
        assert!(!PoolStatus::needs_launch(Some(PoolStatus {
            present: false,
            gave_up: true
        })));
        // A given-up pool agent is **shut down and removed**, so present is always false from then on. Looking only at
        // "not there" would respawn it; the line above is the stopper / refill after a claim goes through below
        assert!(PoolStatus::needs_launch(Some(PoolStatus {
            present: false,
            gave_up: false
        })));
    }

    /// The designation stays in the file — this is what stops "cut a new pool session on every restart".
    #[test]
    fn pool_nominations_survive_a_reload() {
        let dir = StateDir::at(std::env::temp_dir().join(format!("scpool-{}", std::process::id())));
        std::fs::create_dir_all(dir.path()).unwrap();
        let _ = std::fs::remove_file(dir.join("pools.json"));

        let mut p = Pools::load(&dir);
        assert_eq!(p.session_of("/repo/a"), None, "空のうちは指名なし");
        p.nominate("/repo/a", "sid-a");
        p.nominate("/home/u", "sid-h");
        p.save().unwrap();

        // Same as another process starting — the designation reads back as is
        let again = Pools::load(&dir);
        assert_eq!(again.session_of("/repo/a"), Some("sid-a"));
        assert_eq!(again.session_of("/home/u"), Some("sid-h"));
        assert_eq!(
            again.rows(),
            vec![
                ("/home/u".to_string(), "sid-h".to_string()),
                ("/repo/a".to_string(), "sid-a".to_string()),
            ],
            "キー順は安定(BTreeMap)"
        );
    }

    /// Graduation (a claim) drops by cwd; a session ending drops by session_id.
    #[test]
    fn pool_nominations_are_released_both_ways() {
        let mut p = Pools::from_str(r#"{"/repo/a":"sid-a","/repo/b":"sid-b"}"#).unwrap();
        assert_eq!(p.release("/repo/a").as_deref(), Some("sid-a"));
        assert_eq!(p.session_of("/repo/a"), None);
        assert_eq!(p.release_session("sid-b").as_deref(), Some("/repo/b"));
        assert!(p.rows().is_empty());
        // Dropping an unknown one doesn't break anything
        assert_eq!(p.release("/repo/zzz"), None);
        assert_eq!(p.release_session("sid-zzz"), None);
    }

    /// The paper left in Slack rides threads.json. **Nothing is written when there is none** — a
    /// threads.json from a Bridge that never had this field comes back byte for byte.
    #[test]
    fn permission_prompts_survive_a_round_trip_and_stay_invisible_when_empty() {
        let mut t = Threads::from_str(r#"{"1.1":{"session_id":"s1","channel_id":"C1"}}"#).unwrap();
        assert!(!t.to_string_pretty().unwrap().contains("permPrompts"));
        t.entries.get_mut("1.1").unwrap().perm_prompts = vec!["9.9".to_string()];
        let again = Threads::from_str(&t.to_string_pretty().unwrap()).unwrap();
        assert_eq!(again.entries["1.1"].perm_prompts, vec!["9.9".to_string()]);
    }

    /// **Missing is normal, corrupt is an accident**, and the two lead to the same fail-closed result:
    /// nobody is the owner, so every message is refused — including the one that would fix it. The
    /// accident has to say so. `threads.json` learned this on a real machine; this file had the same
    /// `.ok()` until it was pointed out.
    #[test]
    fn a_corrupt_access_file_is_told_apart_from_a_missing_one() {
        let missing = Access::from_read(Err(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "no such file",
        )));
        assert!(missing.0.owner.is_empty(), "fail-closed either way");
        assert_eq!(missing.1, None, "a first start says nothing");

        let corrupt = Access::from_read(Ok("{ not json".to_string()));
        assert!(corrupt.0.owner.is_empty());
        let said = corrupt.1.expect("a corrupt file must not pass in silence");
        assert!(said.contains("access.json is corrupt"), "{said}");
        assert!(said.contains("every message is"), "{said}");

        let unreadable = Access::from_read(Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "denied",
        )));
        assert!(unreadable.1.is_some(), "there but unreadable is an accident too");

        let good = Access::from_read(Ok(r#"{"owner":"U1"}"#.to_string()));
        assert_eq!(good.0.owner, "U1");
        assert_eq!(good.1, None);
    }

    /// A **corrupt** (not just unknown-field) pools.json starts empty (doesn't block startup).
    #[test]
    fn a_broken_pools_file_starts_empty() {
        assert!(Pools::from_str("{ not json").is_err());
        let p = Pools::load(&StateDir::at("/nonexistent-dir-3f9"));
        assert!(p.rows().is_empty());
        // There is a path, but that doesn't mean save can't fail (no parent). The caller logs a save failure
        assert!(p.save().is_err());
    }

    #[test]
    fn pool_restore_decides_by_configuration_and_liveness() {
        // A live pool agent is adopted (one the previous Bridge left running on exit)
        assert_eq!(PoolRestore::decide(true, true), PoolRestore::Adopt);
        // A dead one keeps its designation and is restarted with `--resume`
        assert_eq!(PoolRestore::decide(true, false), PoolRestore::Respawn);
        // A cwd no longer in the pool targets is dropped, alive or not
        assert_eq!(PoolRestore::decide(false, true), PoolRestore::Discard);
        assert_eq!(PoolRestore::decide(false, false), PoolRestore::Discard);
    }

    #[test]
    fn ledger_tracks_receives_and_disposes() {
        let mut l = Ledger::default();
        l.track(&ThreadKey::parse("C1:1.0"), "1.1");
        l.track(&ThreadKey::parse("C1:1.0"), "1.2");
        assert_eq!(l.pending(&ThreadKey::parse("C1:1.0")), vec!["1.1", "1.2"]);
        // Keys holding unanswered items = where the restart notice goes (keys that go empty are removed)
        assert_eq!(l.pending_keys(), vec!["C1:1.0"]);
        // mark_received returns only the newly received (empty the second time = idempotent)
        assert_eq!(
            l.mark_received(&ThreadKey::parse("C1:1.0")),
            vec!["1.1", "1.2"]
        );
        assert!(l.mark_received(&ThreadKey::parse("C1:1.0")).is_empty());
        // Received but still unanswered — stays in pending (received and answered are different states)
        assert_eq!(l.pending(&ThreadKey::parse("C1:1.0")).len(), 2);
        l.disposed(&ThreadKey::parse("C1:1.0"), &["1.1".to_string()]);
        assert_eq!(l.pending(&ThreadKey::parse("C1:1.0")), vec!["1.2"]);
        // A disposition without ids clears the whole thread
        assert_eq!(l.dispose_all(&ThreadKey::parse("C1:1.0")), vec!["1.2"]);
        assert!(l.pending(&ThreadKey::parse("C1:1.0")).is_empty());
        assert!(
            l.pending_keys().is_empty(),
            "全消化した鍵は予告先に残らない"
        );
        // Redelivery resets received
        l.track(&ThreadKey::parse("C1:1.0"), "1.3");
        l.mark_received(&ThreadKey::parse("C1:1.0"));
        l.track(&ThreadKey::parse("C1:1.0"), "1.3");
        assert_eq!(l.mark_received(&ThreadKey::parse("C1:1.0")), vec!["1.3"]);
    }

    /// The two preconditions for resending. Items without a remembered envelope are not resend candidates (nothing to send).
    /// The budget is **per message** and is spent only when all have some — if even one is out, nobody is charged.
    #[test]
    fn ledger_remembers_envelopes_and_spends_retry_budget_atomically() {
        let key = ThreadKey::parse("C1:1.0");
        let mut l = Ledger::default();
        l.track(&key, "m1");
        l.track(&key, "m2");
        assert!(
            l.undisposed(&key).is_empty(),
            "封筒が無ければ再送候補に出ない"
        );

        l.remember_envelope(&key, "m1", "envelope-1");
        assert_eq!(
            l.undisposed(&key),
            vec![("m1".to_string(), "envelope-1".to_string())]
        );

        // m2 has no remembered envelope, so spending the budget for both together fails
        let both = ["m1".to_string(), "m2".to_string()];
        l.remember_envelope(&key, "m2", "envelope-2");
        assert!(l.spend_retry(&key, &both, 1));
        assert!(!l.spend_retry(&key, &both, 1), "2回目は予算切れ");

        // The budget goes away with the item — another message starts from full
        l.disposed(&key, &both);
        l.track(&key, "m3");
        l.remember_envelope(&key, "m3", "envelope-3");
        assert!(l.spend_retry(&key, &["m3".to_string()], 1));

        // Don't spend if an id not in the ledger is mixed in (counts don't match = a broken precondition)
        assert!(!l.spend_retry(&key, &["m3".to_string(), "nope".to_string()], 9));
    }

    /// The ledger spans Bridge processes (inside threads.json entries). It is written only when something
    /// changed, and the caller narrows the keys to reload (only threads of live agents).
    #[test]
    fn ledger_round_trips_through_threads_json_and_keeps_only_the_kept_keys() {
        let dir = StateDir::at(std::env::temp_dir().join(format!("scled-{}", std::process::id())));
        let (live, dead) = (ThreadKey::parse("C1:1.0"), ThreadKey::parse("C1:2.0"));
        // Where the ledger lives. An entry without channel_id can't form a key, so always give it one
        let mut threads = Threads::load(&dir);
        for ts in ["1.0", "2.0"] {
            threads.upsert(ts, ThreadEntry::new("C1", "sid-1"));
        }
        let mut l = Ledger::load(&threads);
        assert!(l.flush(&mut threads).is_none(), "変更が無ければ書かない");

        l.track(&live, "m1");
        l.remember_envelope(&live, "m1", "envelope-1");
        l.track(&live, "m2");
        l.mark_received(&live);
        l.track(&dead, "m9");
        assert!(l.spend_retry(&live, &["m1".to_string()], 2));
        l.flush(&mut threads).unwrap().unwrap();
        assert!(
            l.flush(&mut threads).is_none(),
            "2回目は dirty が下りている"
        );

        // Successor process: load only the live one, drop dead
        let mut next = Ledger::load(&Threads::load(&dir));
        assert_eq!(next.pending_keys().len(), 2);
        next.retain_keys(std::slice::from_ref(&live));
        assert_eq!(next.pending(&live), vec!["m1", "m2"]);
        assert!(next.pending(&dead).is_empty());
        // Envelope, receipt and used budget all carry over (resend preconditions are the same after restore)
        assert_eq!(
            next.undisposed(&live),
            vec![("m1".to_string(), "envelope-1".to_string())]
        );
        assert!(next.unreceived(&live).is_empty(), "受領済みは受領のまま");
        assert!(
            !next.spend_retry(&live, &["m1".to_string()], 1),
            "予算は使用済み"
        );

        std::fs::remove_dir_all(dir.path()).ok();
    }

    #[test]
    fn ledger_marks_only_the_ids_the_worker_actually_read() {
        let mut l = Ledger::default();
        l.track(&ThreadKey::parse("C1:1.0"), "1.1");
        l.track(&ThreadKey::parse("C1:1.0"), "1.2");
        assert_eq!(
            l.unreceived(&ThreadKey::parse("C1:1.0")),
            vec!["1.1", "1.2"]
        );
        // Only 1.2 appeared in the transcript → 1.1 is still unreceived
        assert_eq!(
            l.mark_received_ids(&ThreadKey::parse("C1:1.0"), &["1.2".to_string()]),
            vec!["1.2"]
        );
        assert_eq!(l.unreceived(&ThreadKey::parse("C1:1.0")), vec!["1.1"]);
        // Idempotent — empty the second time
        assert!(
            l.mark_received_ids(&ThreadKey::parse("C1:1.0"), &["1.2".to_string()])
                .is_empty()
        );
        // Received but still unanswered — stays in pending
        assert_eq!(l.pending(&ThreadKey::parse("C1:1.0")).len(), 2);
        assert!(
            l.mark_received_ids(&ThreadKey::parse("C9:9.9"), &["1.1".to_string()])
                .is_empty()
        );
    }

    #[test]
    fn transcript_scan_finds_the_envelope_id_escaped_in_jsonl() {
        let ids = vec!["1783500885.490429".to_string(), "1.2".to_string()];
        // A real transcript (JSONL) puts the envelope in a JSON string = quotes are escaped
        let real = r#"{"type":"user","message":{"content":"<channel source=\"plugin:agentgw:agentgw\" channel_id=\"C1\" message_id=\"1783500885.490429\" user=\"U1\">\nhi\n</channel>"}}"#;
        assert_eq!(
            Ledger::find_received_ids(real, &ids),
            vec!["1783500885.490429"]
        );
        // Also catches the raw unescaped form (logs and other paths)
        assert_eq!(
            Ledger::find_received_ids(r#"message_id="1.2""#, &ids),
            vec!["1.2"]
        );
        // message_ids (plural) is a claim of coverage, not receipt
        assert!(Ledger::find_received_ids(r#"message_ids=[\"1.2\"]"#, &ids).is_empty());
        // A mere mention isn't receipt either
        assert!(Ledger::find_received_ids("the message 1.2 arrived", &ids).is_empty());
        // Don't grab part of another id (1.2 is inside 1.25 but is a different id)
        assert!(Ledger::find_received_ids(r#"message_id=\"1.25\""#, &ids).is_empty());
        assert!(Ledger::find_received_ids("", &ids).is_empty());
    }

    #[test]
    fn stop_block_truth_table() {
        assert!(Disposition::should_block_stop(true, false, true, 1)); // unanswered → block
        assert!(!Disposition::should_block_stop(false, false, true, 1)); // unknown thread → let through
        assert!(!Disposition::should_block_stop(true, true, true, 1)); // already re-prompted → only once
        assert!(!Disposition::should_block_stop(true, false, false, 1)); // MCP not ready → fail-open, let through
        assert!(!Disposition::should_block_stop(true, false, true, 0)); // all answered → let through
    }

    #[test]
    fn stall_watchdog_truth_table() {
        const S: u64 = 5_000; // default silence window
        // Fires exactly at expiry (the same boundary as a setTimeout of the silence window)
        assert!(StallAction::due(0, S, false, true, S));
        assert!(
            !StallAction::due(0, S - 1, false, true, S),
            "1ms 手前ではまだ黙る"
        );
        assert!(
            !StallAction::due(0, S, true, true, S),
            "出している間は二度撃たない"
        );
        assert!(
            !StallAction::due(0, S, false, false, S),
            "未応答が無い = 決着済み。応答待ちを蒸し返さない"
        );
        // Activity resets the clock to 0 (the caller sets last_activity to now)
        assert!(!StallAction::due(S, S, false, true, S));
        // A clock going backwards doesn't panic, it stays quiet (saturating_sub)
        assert!(!StallAction::due(S * 2, S, false, true, S));
    }

    #[test]
    fn stall_tick_action_table() {
        use StallAction::{Fire, Nothing, Settle};
        const S: u64 = 5_000;
        // Unanswered + silence expired → show
        assert_eq!(StallAction::of(true, 0, S, false, S), Fire);
        // Unanswered + still talking / already shown → leave it
        assert_eq!(StallAction::of(true, S, S, false, S), Nothing);
        assert_eq!(StallAction::of(true, 0, S, true, S), Nothing);
        // No unanswered items = settled → tear down. **Even when silent / already shown / with recent activity.**
        // This is the only catch for the ledger emptying through terminate (exit / logout / resume),
        // so returning anything but Settle here leaves the shimmer stuck
        assert_eq!(StallAction::of(false, 0, S, true, S), Settle);
        assert_eq!(StallAction::of(false, 0, S, false, S), Settle);
        assert_eq!(
            StallAction::of(false, S, S, false, S),
            Settle,
            "直前の活動より決着が優先"
        );
    }

    #[test]
    fn stop_block_output_shape() {
        let v = Disposition::block_output(&["1.1".to_string(), "2.2".to_string()]);
        assert_eq!(v["decision"], "block");
        let reason = v["reason"].as_str().unwrap();
        assert!(reason.starts_with("You ended your turn without delivering."));
        // Name the ids still left — without it the agent misses and the ledger doesn't shrink
        assert!(
            reason.ends_with("Outstanding message_ids: [1.1, 2.2]"),
            "{reason}"
        );
    }

    #[test]
    fn project_paths_become_absolute_under_home() {
        for (typed, want) in [
            ("/srv/app", "/srv/app"),
            ("/srv/app/", "/srv/app"),
            ("~", "/home/me"),
            ("~/dev/x", "/home/me/dev/x"),
            ("./dev/x", "/home/me/dev/x"),
            ("/", "/"),
        ] {
            assert_eq!(absolute_project_path(typed, "/home/me"), want, "{typed}");
        }
    }

    /// A Windows machine's home is `C:\Users\me`: absolute paths keep their drive, the rest joins
    /// with `\` (2026-11-14: `route <machine>` was refused because `C:\Users\me` did not start with `/`)
    #[test]
    fn project_paths_on_a_windows_machine() {
        for (typed, want) in [
            (r"D:\work\app", r"D:\work\app"),
            (r"D:\work\app\", r"D:\work\app"),
            ("D:/work/app", r"D:\work\app"),
            ("~", r"C:\Users\me"),
            (r"~\dev\x", r"C:\Users\me\dev\x"),
            ("~/dev/x", r"C:\Users\me\dev\x"),
            (r".\dev\x", r"C:\Users\me\dev\x"),
            ("dev", r"C:\Users\me\dev"),
            ("C:", r"C:\"),
        ] {
            assert_eq!(absolute_project_path(typed, r"C:\Users\me"), want, "{typed}");
        }
        assert!(is_absolute_path(r"C:\Users\me") && is_absolute_path("/srv") && !is_absolute_path("dev"));
    }

    #[test]
    fn renaming_a_machine_rewrites_only_its_threads() {
        let mut t = Threads::default();
        t.set_bridge("1.1", "old");
        t.set_bridge("2.2", "old");
        t.set_bridge("3.3", "pve");
        t.entries.get_mut("1.1").unwrap().agent_id = Some("s1".into());
        t.entries.insert("4.4".into(), ThreadEntry::default());

        assert_eq!(t.rename_bridge("old", "mac"), 2);

        let b = t.bridges();
        assert_eq!(b.get("1.1").map(String::as_str), Some("mac"));
        assert_eq!(b.get("2.2").map(String::as_str), Some("mac"));
        assert_eq!(b.get("3.3").map(String::as_str), Some("pve"));
        assert!(!b.contains_key("4.4"));
        assert_eq!(t.get("1.1").unwrap().agent_id.as_deref(), Some("s1"), "the rest of the row stays");
    }

    #[test]
    fn machine_names_are_narrow() {
        for ok in ["hub", "laptop", "a.b_c", "9"] {
            assert!(is_machine_name(ok), "{ok}");
        }
        for bad in ["", "-x", ".x", "a b", "の使い方", "a/b", "<@U1>"] {
            assert!(!is_machine_name(bad), "{bad}");
        }
    }
}

#[cfg(test)]
mod ask_record_tests {
    use super::*;
    use crate::chat::ThreadKey;

    #[test]
    fn asked_from_roundtrips_and_keeps_unknown_fields() {
        let raw = r#"{"session_id":"s","askedFrom":{"channel":"C1","thread_ts":"1.1","state":"approved"},"zzz":1}"#;
        let e: ThreadEntry = serde_json::from_str(raw).unwrap();
        let a = e.asked_from.clone().unwrap();
        assert_eq!((a.channel.as_str(), a.thread_ts.as_str(), a.state), ("C1", "1.1", AskState::Approved));
        assert!(!a.outstanding && a.missed == 0 && !a.origin_closed);
        let back = serde_json::to_value(&e).unwrap();
        assert_eq!(back["zzz"], 1);
        assert_eq!(back["askedFrom"]["state"], "approved");
        assert!(back["askedFrom"].get("missed").is_none(), "defaults are not written");
    }

    #[test]
    fn a_thread_without_an_ask_writes_no_asked_from() {
        let v = serde_json::to_value(ThreadEntry::default()).unwrap();
        assert!(v.get("askedFrom").is_none());
    }

    #[test]
    fn an_old_confirm_asks_setting_is_kept_but_not_read() {
        let raw = r#"{"routes":{"C1":{"confirmAsks":false}}}"#;
        let a: Access = serde_json::from_str(raw).unwrap();
        let v = serde_json::to_value(&a).unwrap();
        assert_eq!(v["routes"]["C1"]["confirmAsks"], false, "left as it was");
    }

    #[test]
    fn an_ask_left_waiting_for_run_reads_as_ended() {
        let raw = r#"{"channel":"C1","thread_ts":"1.1","state":"pending","request":"do it"}"#;
        let a: AskedFrom = serde_json::from_str(raw).unwrap();
        assert_eq!(a.state, AskState::Ended);
    }

    #[test]
    fn the_ledger_remembers_which_items_came_from_an_agent() {
        let k = ThreadKey::new("C1", "1.0");
        let mut l = Ledger::default();
        l.track(&k, "1.1");
        l.track_from_agent(&k, "1.2");
        assert_eq!(l.from_agent_ids(&k), vec!["1.2".to_string()]);
    }

    /// A link between two threads of one channel, recorded before they were made independent, is
    /// dropped at load; one from another channel stays.
    #[test]
    fn a_link_inside_one_channel_is_dropped_at_load() {
        let dir = crate::state_dir::StateDir::at(std::env::temp_dir().join(format!("agentgw-unlink-{}", std::process::id())));
        let _ = std::fs::remove_dir_all(dir.path());
        std::fs::create_dir_all(dir.path()).unwrap();
        let raw = r#"{
            "2.2": {"channel_id": "C1", "askedFrom": {"channel": "C1", "thread_ts": "1.1", "state": "approved", "outstanding": true}, "askOwed": ["2.2"]},
            "3.3": {"channel_id": "C2", "askedFrom": {"channel": "C1", "thread_ts": "2.2", "state": "approved"}}
        }"#;
        std::fs::write(dir.join("threads.json"), raw).unwrap();
        let t = Threads::load(&dir);
        let same = t.get("2.2").unwrap();
        assert!(same.asked_from.is_none() && same.ask_owed.is_empty());
        assert_eq!(t.get("3.3").unwrap().asked_from.as_ref().map(|a| a.channel.as_str()), Some("C1"));
        assert_eq!(t.asked().len(), 1);
        let _ = std::fs::remove_dir_all(dir.path());
    }
}
