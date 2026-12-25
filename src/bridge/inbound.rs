//! What arrives from Slack, and the gate it passes through: the envelope handed to the agent,
//! edits / deletions / reactions, duplicate suppression, and the owner gate.
//! The message types themselves ([`InboundMsg`] and friends) live in `chat.rs`.
//!
//! `impl Access` here holds only the gate (`gate`, per-channel tool grants); `Access`
//! itself is persisted state and lives in `state.rs`.

use super::{Bridge, Host};
use crate::bridge::turn::{Reason, Stall};
use crate::agent::Window;
use crate::agent::{Envelope, SessionId, SpawnReq, WorkerState};
use crate::bridge::state as bridge;
use crate::bridge::state::{Access, ThreadEntry};
use crate::log::LogCtx;
use crate::chat::ThreadKey;
use crate::bridge::{inbound, worker};
use crate::chat::{ChannelKind, InboundMsg, Reaction, slack};

/// Deadline after which the agent is killed even if draining hasn't finished. Reuses the
/// receipt timeout (30 s) rather than adding another knob.
const DRAIN_TIMEOUT_MS: u64 = 30_000;

/// Retry attempt count Slack stamps on a redelivery. Fixed at 0: slack-morphism 2.24.0's
/// Socket Mode envelope only keeps `envelope_id` and `accepts_response_payload`, and the
/// `retry_attempt` Slack sends is dropped before the push-event callback sees it. Re-arrivals
/// of the same (channel, ts) are dropped by dedup, so all the stale check has left is
/// "was it posted before this Bridge started listening".
const RETRY_NUM: u32 = 0;

/// This message → the envelope text handed to the agent. `ts` is now **at delivery** (`now_ms`),
/// `thread_ts` is the resolved thread root (the thread's ts, or the message's own ts).
/// How long a delivery may run before the watchdog gives up on it. The real one takes at most 1.2 s;
/// this is twenty-five times that, so it only ever fires on something genuinely wedged.
const DELIVERY_STUCK_MS: u64 = 30_000;

/// How long a window that refused a delivery is left alone. Long enough that a person reads one notice
/// instead of a column of them, short enough that a passing modal costs one wait.
const DELIVERY_RETRY_WAIT_MS: u64 = 30_000;

/// Why a thread's agent was cut off from its work — only the words said about it differ.
#[derive(Clone, Copy)]
enum CutOff {
    /// The machine restarted and the agent's window went with it.
    Restart,
    /// A delivery found no usable window (gone, duplicated, or at the sign-in screen).
    WindowLost,
}

/// How long a delivered body may go unproven before the person is told. **Generous on purpose**: a body
/// taken as mid-turn steering is only recorded when the turn reaches it, which is as long as the tool
/// call it lands in. Short enough and a long build would produce a warning about a message that arrives
/// fine.
const RECEIPT_GRACE_MS: u64 = 180_000;

/// How often a body that sits unsent in the input box gets Enter pressed again, and how many times.
/// The retries inside the delivery itself cover the first second or two; these cover a box that is
/// still full well after it (2026-11-30, a Windows machine: a body sat unsent for 3 minutes until
/// the notice, the agent's own record showing it never took it in). Enter alone cannot make a
/// second copy, which is why this presses and never types.
const UNSENT_NUDGE_EVERY_MS: u64 = 20_000;
const UNSENT_NUDGE_MAX: u32 = 3;

/// How long a window may keep refusing a message before the agent that asked for this thread (another
/// channel's) is told it has not got through. A passing refusal clears within a retry or two
/// ([`DELIVERY_RETRY_WAIT_MS`] apart), so this is four of them: only trouble that stays is reported.
const ASKER_UNDELIVERED_MS: u64 = 120_000;

/// A screen's lines as one log line (` ⏎ ` between them), cut at 800 characters.
fn one_line(screen: &str) -> String {
    let joined = screen.lines().map(str::trim_end).collect::<Vec<_>>().join(" ⏎ ");
    joined.chars().take(800).collect()
}

// A time of day for a notice to another agent, in the Owner's zone (`14:53 JST`): the agent copies it
// into what it writes for the Owner.
use crate::clock::clock_time as owner_clock;

/// `title` is the thread's current name (`None` = it has none yet, sent as an empty `thread_title`).
pub fn envelope(msg: &InboundMsg, root_ts: &str, title: Option<&str>, now_ms: u64) -> String {
    envelope_guarded(msg, root_ts, title, None, None, false, now_ms)
}

/// What a conversation woken after its machine restarted is given: why it is being woken, then the
/// messages it had not answered, as they were first delivered. English: read by the agent.
pub fn resume_prompt(envelopes: &[&str]) -> String {
    format!(
        "This machine restarted while you were working, and your session was cut off. The message(s) \
         below were still waiting for your answer. Check what you already did (the conversation above, \
         the files, git) and continue from where you stopped — do not redo finished steps — then answer \
         as usual with reply.\n\n{}",
        envelopes.join("\n\n")
    )
}

/// The same, for a request that was acknowledged and still being worked on: nothing is re-sent, the
/// request is already in the conversation. English: read by the agent.
pub fn resume_owed_prompt(ids: &[String]) -> String {
    format!(
        "This machine restarted while you were working, and your session was cut off. You still owe the \
         agent that asked you an answer to message_id {}, which is in the conversation above. Check what \
         you already did (the conversation, the files, git) and continue from where you stopped — do \
         not redo finished steps — then answer as usual with reply.",
        ids.join(", ")
    )
}

/// Only deliveries that tripped the loop guard carry `loop_guard` (empty = nobody to call).
/// `note`: a line for the agent about a person's message (`done_check`); a bare `done` without one gets [`crate::agent::DONE_NOTE`].
pub fn envelope_guarded(
    msg: &InboundMsg,
    root_ts: &str,
    title: Option<&str>,
    loop_guard: Option<String>,
    note: Option<String>,
    owner_todos: bool,
    now_ms: u64,
) -> String {
    // Work handed over by another thread of this channel: shown like a person's message (no
    // from_channel / from_thread — nothing to answer to), with a line saying so. Its words are still
    // another agent's, so they cannot draw the envelope's own tags
    let task = msg.from_agent.as_ref().is_some_and(|o| o.kind == crate::chat::DeliveryKind::Task);
    // A scheduled task's instruction: a task with its own line instead of TASK_NOTE
    let scheduled = msg.from_agent.as_ref().and_then(|o| o.scheduled.clone());
    Envelope {
        scheduled: scheduled.clone(),
        loop_guard,
        thread_title: Some(title.unwrap_or_default().to_string()),
        // What people in the thread speak, so the agent writes in it (`thread_lang`)
        thread_language: crate::bridge::thread_lang::recorded(&msg.channel, root_ts).map(|l| match l {
            crate::i18n::Lang::Ja => "Japanese",
            crate::i18n::Lang::En => "English",
        }),
        owner_todos,
        channel_id: msg.channel.clone(),
        message_id: msg.ts.clone(),
        user: msg.user.clone().unwrap_or_else(|| "unknown".to_string()),
        // In the Owner's zone, with its offset, so the agent quotes it to people as is
        ts: crate::clock::iso8601_shown(now_ms),
        thread_ts: Some(root_ts.to_string()),
        text: if task { crate::agent::escape_envelope_tags(&msg.text) } else { msg.text.clone() },
        // The message carries the result of the eager download (it survives the queue too)
        file_paths: msg.file_paths.clone(),
        file_errors: msg.file_errors.clone(),
        from_agent: msg.from_agent.as_ref().filter(|_| !task).map(|o| crate::agent::EnvelopeAgent {
            channel: o.channel.clone().unwrap_or_default(),
            thread_ts: o.thread_ts.clone().unwrap_or_default(),
            needs_human: o.needs_human,
            note: match o.kind {
                crate::chat::DeliveryKind::Ask => crate::agent::ASKED_NOTE,
                crate::chat::DeliveryKind::Notice => crate::agent::NOTICE_NOTE,
                _ => crate::agent::ANSWER_NOTE,
            },
            quotes: o.quotes.clone(),
        }),
        // A person's bare `done` that got this far: the agent decides (see `done_check`)
        note: if scheduled.is_some() {
            None
        } else if task {
            Some(crate::agent::TASK_NOTE.to_string())
        } else {
            note.or_else(|| {
                (msg.from_agent.is_none() && crate::bridge::command::Message::new(&msg.text, None).is("done"))
                    .then(|| crate::agent::DONE_NOTE.to_string())
            })
        },
    }
    .render()
}

/// The gate's answer: whether this message goes to the agent.
///
/// The `&'static str` in `Drop` is the reason, logged as is (nothing is dropped silently).
/// The decision itself is [`Access::gate`].
#[derive(PartialEq, Eq, Debug)]
pub enum GateVerdict {
    Serve,
    /// Someone other than the Owner spoke in an active thread. Hand it to the agent **as
    /// context** (no reply expected). Dropping it would leave gaps in the thread's conversation.
    Context,
    Drop(&'static str),
}

/// What to do with a message that passed the gate. Only four options: start / resume / deliver / queue.
///
/// Decided only by the thread record and whether the agent is alive ([`Dispatch::decide`]).
#[derive(PartialEq, Eq, Debug)]
pub enum Dispatch {
    SpawnNew,
    SpawnResume(String),
    Deliver,
    Queue,
}

/// No entry → SpawnNew / Ready → Deliver / Starting → Queue / Absent → SpawnResume.
impl Dispatch {
    pub fn decide(entry: Option<&ThreadEntry>, worker: WorkerState) -> Dispatch {
        let Some(entry) = entry else {
            return Dispatch::SpawnNew;
        };
        match worker {
            WorkerState::Ready => Dispatch::Deliver,
            WorkerState::Starting => Dispatch::Queue,
            // An entry with no past session can't be resumed → start a new one
            WorkerState::Absent => match entry.agent_id.as_deref() {
                Some(sid) => Dispatch::SpawnResume(sid.to_string()),
                None => Dispatch::SpawnNew,
            },
        }
    }
}

const DEDUP_CAP: usize = 512;

/// Memory of seen (channel, ts) to drop redeliveries. Required: one message arrives as several events
///
/// ponytail: linear scan capped at 512. Switch to HashSet + VecDeque if the event rate grows.
#[derive(Default)]
pub struct RecentDeliveries {
    seen: std::collections::VecDeque<(String, String)>,
}

impl RecentDeliveries {
    pub fn new() -> Self {
        Self::default()
    }

    /// True if already seen. Otherwise remember it and return false.
    pub fn seen(&mut self, channel: &str, ts: &str) -> bool {
        if self.seen.iter().any(|(c, t)| c == channel && t == ts) {
            return true;
        }
        if self.seen.len() >= DEDUP_CAP {
            self.seen.pop_front();
        }
        self.seen.push_back((channel.to_string(), ts.to_string()));
        false
    }
}

impl Access {
    // ── Gate ──
    // When in doubt, Drop (fail-closed). An access with no owner lets nobody through.
    /// Whether this tool was granted "don't ask again" in this channel.
    pub fn channel_tool_allowed(&self, channel: &str, tool: &str) -> bool {
        self.routes
            .get(channel)
            .and_then(|r| r.allowed_tools.as_ref())
            .is_some_and(|v| v.iter().any(|t| t == tool))
    }

    /// Remember "don't ask again in this channel". Called **only when a person presses the button**.
    pub fn grant_channel_tool(&mut self, channel: &str, tool: &str) {
        if channel.is_empty() || tool.is_empty() {
            return;
        }
        let allowed = self
            .routes
            .entry(channel.to_string())
            .or_default()
            .allowed_tools
            .get_or_insert_with(Vec::new);
        if !allowed.iter().any(|t| t == tool) {
            allowed.push(tool.to_string());
        }
    }

    /// Three outcomes: serve / serve as context / drop.
    ///
    /// **Whether the channel is in access.json is not checked.** A route only says which folder
    /// to work in for that channel and plays no part in letting a message in: the Owner's
    /// mention is answered even in an unregistered channel.
    ///
    /// In a channel it takes a **mention** or an **already active thread**. Without that, every
    /// bit of chatter in a registered channel would flow to the agent.
    pub fn gate(&self, msg: &InboundMsg, is_mention: bool, is_active_thread: bool) -> GateVerdict {
        let dm = msg.channel_kind == ChannelKind::Dm;
        // There is no way for a bot to get in through a DM
        if msg.is_bot && dm {
            return GateVerdict::Drop("bot-dm-blocked");
        }
        if self.owner.is_empty() {
            return GateVerdict::Drop(if dm { "dm-no-owner" } else { "no-owner" });
        }
        // Posts made through the Slack Web API carry a bot_id **even when a person wrote them**.
        // Slack still stamps the real `user` (it comes from the token, so the text can't spoof it),
        // so if that person is the Owner, treat it as a person. Anyone else, or no user, is a bot (fail closed)
        let is_owner = msg.user.as_deref() == Some(self.owner.as_str());
        if dm {
            return if is_owner {
                GateVerdict::Serve
            } else {
                GateVerdict::Drop("dm-not-owner")
            };
        }
        let reachable = is_mention || is_active_thread;
        if msg.is_bot && !is_owner {
            // Only bots the Owner allowed with allow-bot. Others don't get in even when mentioned
            let allowed = msg
                .bot_id
                .as_deref()
                .is_some_and(|id| self.allowed_bots.iter().any(|b| b == id));
            if !allowed {
                return GateVerdict::Drop("drop-bot-not-allowed");
            }
            return if reachable {
                GateVerdict::Serve
            } else {
                GateVerdict::Drop("require-mention-unmet")
            };
        }
        if is_owner {
            return if reachable {
                GateVerdict::Serve
            } else {
                GateVerdict::Drop("require-mention-unmet")
            };
        }
        // Someone other than the Owner: pass **as context** only inside an active thread (no reply)
        if is_active_thread {
            GateVerdict::Context
        } else {
            GateVerdict::Drop("drop-not-owner")
        }
    }
}

/// Key that keeps the same event from being handled twice.
///
/// A bare `ts` is enough only **when a message body arrives**. For reactions, edits and
/// deletions `ts` points at **the target message**, so as is it collides with the key stored
/// for the original delivery and is always dropped as a duplicate. Each kind gets its own namespace.
pub(super) fn dedup_key(msg: &InboundMsg) -> String {
    match (&msg.reaction, &msg.edited, &msg.deleted_ts) {
        // A second emoji on the same post is not a duplicate: the key includes the emoji and add/remove
        (Some(r), _, _) => format!("{}#{}{}", msg.ts, r.emoji, if r.added { "+" } else { "-" }),
        // An edit passes once per revision (redeliveries of the same revision are dropped)
        (_, Some(e), _) => format!("{}#edit#{}", msg.ts, e.revision),
        (_, _, Some(_)) => format!("{}#deleted", msg.ts),
        // A delivery from another channel's agent rides on a post the bot just made, whose own
        // echo from Slack arrives under the same ts. A namespace of its own keeps one from eating the other
        _ if msg.from_agent.is_some() => format!("{}#agent", msg.ts),
        _ => msg.ts.clone(),
    }
}

/// Our own marks (the ack 👀 / 🤖 / the receipt 🔄) come back to us from Slack.
///
/// **Never pass them to the agent.** The synthesized reaction text urges "reply rather than
/// stay silent", so an obedient agent adds a reply for every ack. Measured (2026-08-02): three
/// extra messages on **the first message of every thread**. Only the first, because the
/// reaction event doesn't say which thread it's in, and the ID used as a stand-in matched the
/// real thread only then.
pub(super) fn is_own_reaction(msg: &InboundMsg, bot_user_id: Option<&str>) -> bool {
    msg.reaction.is_some() && bot_user_id.is_some_and(|b| msg.user.as_deref() == Some(b))
}

/// Where a reaction on a post **we did not write** goes.
#[derive(PartialEq, Debug)]
pub(super) enum ForeignReaction {
    /// The Owner put stop on **their own request**: stop (the user's call, 2026-08-02).
    Stop,
    /// Anything else. Dropped quietly, so reactions to other people's exchanges don't flow
    /// into the agent as synthesized text
    Drop,
}

pub(super) fn foreign_reaction(
    r: &Reaction,
    reactor: Option<&str>,
    author: Option<&str>,
    owner: &str,
) -> ForeignReaction {
    let by_owner = !owner.is_empty() && reactor == Some(owner);
    // `author == reactor` = put on their own post. **stop on someone else's post does nothing**:
    // there's no telling whose work to stop
    if r.is_stop() && by_owner && author == reactor {
        ForeignReaction::Stop
    } else {
        ForeignReaction::Drop
    }
}

// ── handling inbound messages ──

/// What the screen showed when a message typed in never reached the agent: it decides what the
/// thread is told to do about it.
enum Unreceived {
    /// A dialog took it (it is offered in the thread by the dialog watch).
    Dialog,
    /// It sits in the input box, unsent.
    LeftInBox,
    /// A screen this does not know covers the box; its last line, to say which.
    Covered(String),
    /// None of these: nothing on the screen says where it went.
    NoTrace,
}

impl Bridge {
    /// The conversation a thread's agent `sid` continues from: Claude Code's own id for it when the
    /// conversation went on under another (copied to another account), else `sid` itself.
    pub(super) fn resume_id(&self, root_ts: &str, sid: &str) -> String {
        self.threads
            .get(root_ts)
            .filter(|e| e.agent_id.as_deref() == Some(sid))
            .and_then(|e| e.claude_session.clone())
            .unwrap_or_else(|| sid.to_string())
    }

    /// Download the incoming message's attachments up front and write the result back to msg.
    /// **Never fails**: each file's failure is swallowed into a degraded note, so one broken or
    /// oversized file doesn't take the user's text or other attachments down with it.
    /// Write down which thread asked this one, so a person needed here can be announced there.
    /// **A record already there is kept**: on the gateway the same row also carries the gateway's own
    /// bookkeeping of the exchange, which this must not overwrite. Only its thread moves, when another
    /// thread of the same channel took the exchange over (the gateway has moved its own row already).
    fn note_asked_from(&mut self, root_ts: &str, channel: &str, from: Option<&crate::chat::AgentOrigin>) {
        let Some(o) = from else { return };
        let (Some(c), Some(t)) = (o.channel.clone(), o.thread_ts.clone()) else { return };
        if let Some(prev) = self.threads.get(root_ts).and_then(|e| e.asked_from.clone()) {
            if prev.channel == c && prev.thread_ts != t {
                let moved = crate::bridge::state::AskedFrom { thread_ts: t, origin_closed: false, ..prev };
                self.threads.set_asked(root_ts, channel, Some(moved));
                if let Err(e) = self.threads.save() {
                    LogCtx::default().error("bridge", &format!("threads.json save failed: {e}"));
                }
            }
            return;
        }
        let row = crate::bridge::state::AskedFrom {
            channel: c,
            thread_ts: t,
            state: crate::bridge::state::AskState::Approved,
            outstanding: false,
            missed: 0,
            origin_closed: false,
            line: None,
            title: None,
            stop_owed: None,
            reopenable: false,
            issue: None,
            exit_closed: None,
            last_kind: None,
        };
        self.threads.set_asked(root_ts, channel, Some(row));
        if let Err(e) = self.threads.save() {
            LogCtx::default().error("bridge", &format!("threads.json save failed: {e}"));
        }
    }

    async fn with_attachments(&self, mut msg: InboundMsg, ctx: &LogCtx) -> InboundMsg {
        let (mut paths, mut errors) = (Vec::new(), Vec::new());
        // This runs inside an arm of the select loop: while it waits, hooks / dispositions /
        // commands / progress-message flushes for **every thread** wait too. So the deadline is
        // **one for the whole message**, not per file. However many files, it always returns
        // within DOWNLOAD_TIMEOUT.
        // ponytail: sequential. Parallelize (tokio::spawn) once many-attachment waits actually hurt
        let deadline = tokio::time::Instant::now() + slack::DOWNLOAD_TIMEOUT;
        for f in &msg.files {
            let dl = self.deps.slack.download_attachment(&f.id, self.deps.dir.path());
            let reason = match tokio::time::timeout_at(deadline, dl).await {
                Ok(Ok(path)) => {
                    paths.push(path);
                    continue;
                }
                Ok(Err(e)) => e,
                // Deadline passed. The remaining files hit this branch at once and become notes
                Err(_) => format!(
                    "timed out ({}s budget for this message's attachments)",
                    slack::DOWNLOAD_TIMEOUT.as_secs()
                ),
            };
            ctx.debug(
                "bridge",
                &format!("attachment download failed file={}: {reason}", f.id),
            );
            // Keep this wording: it is what the agent relays to the person
            errors.push(format!("[attachment {} not downloaded: {reason}]", f.name));
        }
        ctx.debug("bridge", &format!(
                "slack-events: message accepted message_id={} channel={} type={} files={} dl={} err={}",
                msg.ts,
                msg.channel,
                match msg.channel_kind {
                    inbound::ChannelKind::Dm => "im",
                    inbound::ChannelKind::Channel => "channel",
                },
                msg.files.len(),
                paths.len(),
                errors.len()
            ));
        msg.file_paths = paths;
        msg.file_errors = errors;
        msg
    }

    pub(super) async fn on_inbound(&mut self, msg: &InboundMsg) {
        // **A person renamed the thread.** Their name wins from here on: note it and stop, the
        // agent is told nothing (it is not a message, and there is nothing for it to do)
        if let Some(title) = &msg.session_title {
            self.lock_thread_title(msg, title);
            return;
        }
        // Our own marks come back to us. Drop them **before dedup** so our emoji don't fill the memory
        if is_own_reaction(msg, self.bot_user_id.as_deref()) {
            LogCtx::default().debug(
                "bridge",
                &format!(
                    "own reaction on {}:{} — dropped",
                    msg.channel,
                    msg.reaction
                        .as_ref()
                        .map(|r| r.emoji.as_str())
                        .unwrap_or("")
                ),
            );
            return;
        }
        // dedup before the gate: one message arrives as several events
        let dedup_key = dedup_key(msg);
        // A `done` whose issue was looked up comes through here a second time, on its way to the agent
        let again = self.accounts.releasing.as_deref() == Some(dedup_key.as_str()) || self.done_notes.contains_key(&msg.ts);
        if !again && self.dedup.seen(&msg.channel, &dedup_key) {
            LogCtx::default().debug(
                "bridge",
                &format!("duplicate event {}:{} — dropped", msg.channel, msg.ts),
            );
            return;
        }
        // The Owner wrote in a thread: the To-dos put there for them before this post are done
        if !msg.is_bot
            && msg.reaction.is_none()
            && msg.deleted_ts.is_none()
            && msg.edited.is_none()
            && !self.access.owner.is_empty()
            && msg.user.as_deref() == Some(self.access.owner.as_str())
            && let Some(root) = msg.thread_ts.as_deref()
        {
            self.owner_todo_owner_wrote(&msg.channel, root, &msg.ts);
        }
        // A command is a **button**: it works when pressed or not at all.
        // Slack delivers posts made while the Bridge was down in a batch on reconnect, so an `exit`
        // the sender gave up on long ago arrives and says goodbye a second time. Drop it before
        // any command path. Ordinary requests are untouched: late delivery beats losing real work
        let body = crate::bridge::command::Message::new(&msg.text, self.bot_user_id.as_deref());
        // A message from another channel's agent is never a command, whatever it says
        let from_agent = msg.from_agent.clone();
        if from_agent.is_none()
            && let Some(cmd) = crate::bridge::command::Cmd::parse(&body, self.deps.agent.as_ref())
            && let Some(stale) = cmd.stale_reason(&msg.ts, self.started_at_ms, RETRY_NUM)
            && !(cmd == crate::bridge::command::Cmd::Done && self.late_done_counts(msg))
        {
            LogCtx {
                session_id: None,
                thread_key: msg
                    .thread_ts
                    .as_deref()
                    .map(|t| ThreadKey::new(&msg.channel, t)),
            }
            .info(
                "bridge",
                &format!(
                    "slack-events: dropped: command arrived too late to honor ({stale}) — \
                     msg={} channel={} sender={} text={}",
                    msg.ts,
                    msg.channel,
                    msg.user.as_deref().unwrap_or(""),
                    serde_json::to_string(&msg.text.chars().take(40).collect::<String>())
                        .unwrap_or_default()
                ),
            );
            return;
        }
        // Sign-in carve-out. The gate drops everything while there is no owner, so unless this
        // comes **before** it, the first sign-in could never start. Even with an Owner, let it
        // through while a sign-in in this channel is waiting for a code; otherwise the code for a
        // machine's re-sign-in (which starts with an Owner set) flows to the agent (found on a
        // real machine 2026-09-18)
        if (self.access.owner.is_empty() || self.sign_in.awaiting_code(&msg.channel))
            && !msg.is_bot
            && self.login_carve_out(msg)
        {
            return;
        }
        // Edit and delete events **don't say which thread** (the library's type drops the nested
        // `thread_ts`). Look it up in the pending ledger first, and if it's not there ask Slack
        // once. **For an edit to an old, already answered message this is the only way**: it's
        // gone from the ledger, so without asking it would be dropped as a different thread.
        // Reactions are the same and **tell us neither the author nor the thread**, so fetch the
        // original post once. Skipping that and using ts as the thread was the cause of the
        // "misdelivery only on a thread's first message" (2026-08-02).
        // ponytail: one lookup per reaction. If that's too many, lift `item_user` into
        // InboundMsg and drop non-stop reactions on other people's posts before the lookup
        let reacted = match &msg.reaction {
            Some(r) => match self.deps.slack.message_at(&msg.channel, &r.item_ts).await {
                Some(m) => Some(m),
                None => {
                    LogCtx::default().debug(
                        "bridge",
                        &format!(
                            "reaction dropped: could not read {}:{}",
                            msg.channel, r.item_ts
                        ),
                    );
                    return;
                }
            },
            None => None,
        };
        let touched = msg
            .deleted_ts
            .as_deref()
            .or(msg.edited.as_ref().map(|e| e.ts.as_str()));
        let root_ts = match (&reacted, touched) {
            (Some(m), _) => m.thread_ts.clone(),
            (None, None) => msg.thread_ts.clone().unwrap_or_else(|| msg.ts.clone()),
            (None, Some(id)) => match self.ledger.key_of_id(id).and_then(|k| k.split().1) {
                Some(root) => root,
                None => self
                    .deps.slack
                    .parent_thread_of(&msg.channel, id)
                    .await
                    .or_else(|| msg.thread_ts.clone())
                    .unwrap_or_else(|| id.to_string()),
            },
        };
        let key = ThreadKey::new(&msg.channel, &root_ts);
        let ctx = |sid: Option<&str>| LogCtx {
            session_id: sid.map(str::to_string),
            thread_key: Some(key.clone()),
        };

        // The asking agent is done with this thread (`end_ask`): end its agent the way `exit` does.
        // The gateway checked who may and has already ended the exchange, so nothing is told back.
        // It has also posted who closed the thread; the text says whether it was finished
        // (`canceled` = given up, no ✅; anything else, an older gateway's empty text included, = done)
        if from_agent.as_ref().is_some_and(|o| o.kind == crate::chat::DeliveryKind::End) {
            let done = msg.text.trim() != crate::chat::END_CANCELED;
            ctx(None).info(
                "bridge",
                &format!("slack-events: ended by the asking agent ({}) msg={} channel={}", if done { "done" } else { "canceled" }, msg.ts, msg.channel),
            );
            self.end_agent(&msg.channel, &key, &root_ts, &ctx(None), None, None, done).await;
            return;
        }

        // In a channel it takes **a mention or an already active thread** to get in
        // (a DM counts as a mention). Registration is not checked; these two are all that matter
        let dm = msg.channel_kind == inbound::ChannelKind::Dm;
        let is_mention = dm
            || crate::bridge::command::Message::new(&msg.text, self.bot_user_id.as_deref())
                .mentions_bot();
        let is_active_thread = !dm && self.threads.is_active(&root_ts);
        // The gateway made it only after its own checks (a channel the bot is in, or a live exchange)
        let verdict = if from_agent.is_some() {
            GateVerdict::Serve
        } else {
            self.access.gate(msg, is_mention, is_active_thread)
        };
        let context_only = match verdict {
            GateVerdict::Drop(reason) => {
                ctx(None).info(
                    "bridge",
                    &format!("dropped {}:{} — {reason}", msg.channel, msg.ts),
                );
                return;
            }
            // Someone other than the Owner spoke in an active thread: pass it on, no reply expected
            GateVerdict::Context => {
                ctx(None).info(
                    "bridge",
                    &format!(
                        "slack-events: channel deliver: context (non-owner, silent-expected) — \
                         msg={} channel={} sender={}",
                        msg.ts,
                        msg.channel,
                        msg.user.as_deref().unwrap_or("")
                    ),
                );
                true
            }
            GateVerdict::Serve => false,
        };

        // A person's post agentgw could not read. The agent gets nothing to act on, so say so in
        // the thread — once per post (dedup above) — before the person waits for an answer that
        // will not come. Not for someone merely talking in another's thread (no answer expected)
        if msg.is_unreadable() {
            if !context_only {
                let text = crate::t!(
                    "This post did not reach Claude (agentgw could not read it). Please post it again.",
                    "この書き込みは Claude に届いていません(agentgw が中身を読めませんでした)。もう一度書いてください。"
                );
                if let Err(e) = self.deps.slack.post_message(&msg.channel, &text, Some(&root_ts)).await {
                    ctx(None).error("bridge", &format!("could not tell {}:{} its post was unreadable: {e}", msg.channel, msg.ts));
                }
            }
            ctx(None).info("bridge", &format!("unreadable post {}:{} — told the thread, not the agent", msg.channel, msg.ts));
            return;
        }

        // The user deleted their own request. Report the cancellation **only if it's still in
        // progress**: deleting an old, already answered message leaves no work to withdraw
        if let Some(deleted) = msg.deleted_ts.clone() {
            self.on_message_deleted(msg, &key, &root_ts, &deleted, &ctx(None)).await;
            return;
        }

        // An edit that **adds the mention** to a post nobody took (it had none, so the gate dropped
        // it, and its thread has no agent): the person is calling us now. Take it as the post it is
        // — a new request, not a rewording — or it is dropped a second time for having no agent.
        // Only when the mention is new: rewording a post that already called us, in a thread that
        // has ended, must not start the work again.
        let taken_as_new;
        let msg = match &msg.edited {
            Some(edited)
                if !dm
                    && !context_only
                    && !is_active_thread
                    && is_mention
                    && self.threads.get(&root_ts).and_then(|e| e.agent_id.as_ref()).is_none()
                    && !crate::bridge::command::Message::new(&edited.previous_text, self.bot_user_id.as_deref())
                        .mentions_bot() =>
            {
                ctx(None).info(
                    "bridge",
                    &format!(
                        "message_changed chan={} ts={} -> the edit added the mention to a post nobody took: \
                         handled as a new post",
                        msg.channel, edited.ts
                    ),
                );
                let mut m = msg.clone();
                m.ts = edited.ts.clone();
                m.thread_ts = (edited.ts != root_ts).then(|| root_ts.clone());
                m.edited = None;
                taken_as_new = m;
                &taken_as_new
            }
            _ => msg,
        };

        // The user edited a request. If it's **the one in progress**, interrupt and redo it with
        // the new text; if it's an old one, keep the current work going and say "when you're free"
        if let Some(edited) = msg.edited.clone() {
            self.on_message_edited(msg, &key, &root_ts, &edited.ts, &ctx(None));
            return;
        }

        // **A stop the Owner puts on their own request means stop** (the user's call, 2026-08-02;
        // not only on the progress message). No need to find the progress message: putting ✋
        // on the request itself stops it.
        //
        // Before that, a check: **only take reactions on posts we wrote**. Taking reactions on
        // other people's posts would pour unrelated exchanges into the agent as synthesized text
        if let (Some(r), Some(m)) = (&msg.reaction, &reacted)
            && !(m.is_bot || m.user.as_deref() == self.bot_user_id.as_deref())
        {
            if foreign_reaction(
                r,
                msg.user.as_deref(),
                m.user.as_deref(),
                &self.access.owner,
            ) == ForeignReaction::Stop
            {
                ctx(None).info(
                    "bridge",
                    &format!(
                        "slack-events: stop reaction :{}: on the requester's own message {}:{} \
                         (thread {root_ts})",
                        r.emoji, msg.channel, r.item_ts
                    ),
                );
                self.user_stop(msg, &key, &root_ts, &ctx(None));
                return;
            }
            ctx(None).debug(
                "bridge",
                &format!(
                    "reaction dropped: {}:{} is not our message",
                    msg.channel, r.item_ts
                ),
            );
            return;
        }

        // A stop emoji **on the progress message** is the same as the stop command. The same emoji
        // on another message falls through as a plain reaction (stop only when aimed at the progress message)
        if let Some(r) = &msg.reaction
            && r.is_stop()
            && self.sticky.sticky_ts(&key).as_deref() == Some(r.item_ts.as_str())
        {
            ctx(None).info(
                "bridge",
                &format!(
                    "slack-events: stop reaction :{}: on progress sticky {}:{} (thread {root_ts})",
                    r.emoji, msg.channel, r.item_ts
                ),
            );
            self.user_stop(msg, &key, &root_ts, &ctx(None));
            return;
        }

        // Loop guard (channels only). Once bots are allowed, bots can reply to each other forever.
        // This stops the thread **until a person steps in**
        let mut loop_guard: Option<String> = None;
        // Agents talking through an exchange the Owner approved are not a runaway bot loop
        if !dm && from_agent.is_none() {
            if msg.is_bot {
                if self.threads.status_of(&root_ts) == "paused" {
                    ctx(None).info(
                        "bridge",
                        &format!(
                            "slack-events: dropped: thread paused (loop guard) — msg={} \
                             (awaiting human re-engagement)",
                            msg.ts
                        ),
                    );
                    return;
                }
                let streak = self.threads.bump_bot_streak(&root_ts);
                if streak >= bridge::LOOP_LIMIT {
                    self.threads.pause(&root_ts);
                    ctx(None).info(
                        "bridge",
                        &format!(
                            "slack-events: loop-guard: thread paused after {streak} consecutive \
                             bot msgs (≥ LOOP_LIMIT) — msg={}",
                            msg.ts
                        ),
                    );
                    // Empty if there is nobody to call (just set the flag)
                    loop_guard = Some(match self.access.owner.as_str() {
                        "" => String::new(),
                        o => format!("<@{o}>"),
                    });
                }
                if let Err(e) = self.threads.save() {
                    ctx(None).error("bridge", &format!("threads.json save failed: {e}"));
                }
            } else if self.threads.reset_bot_streak(&root_ts) {
                ctx(None).info(
                    "bridge",
                    "slack-events: thread resumed — human re-engaged (was paused)",
                );
                if let Err(e) = self.threads.save() {
                    ctx(None).error("bridge", &format!("threads.json save failed: {e}"));
                }
            }
        }

        // The Bridge answers commands itself and **stops here**; they never reach the agent.
        // Returning before the ack keeps 👀 off commands
        if from_agent.is_none() && !self.done_notes.contains_key(&msg.ts) && self.handle_command(msg, &key, &root_ts).await {
            // The Bridge **spoke in this thread**. Even for commands that don't start an agent,
            // like status / usage, the thread is active from now on and follow-ups are taken
            // without a mention (the user's call; independent of whether a session exists)
            self.mark_thread_seen(&msg.channel, &root_ts, &ctx(None));
            return;
        }

        // While its account is at the usage limit, a request is kept for the reset (or refused when
        // that is more than a day away). This comes **after** commands so stop/restart/logout still
        // work at the limit
        if self.limit_gate(msg, &key, &root_ts) {
            return;
        }

        // Signal "seen" right away and record it as pending in the ledger (the switch to 🤖 is the user_prompt hook).
        // Not again for a post the process before already acknowledged and left to this one
        if !self.acked_before.remove(&msg.ts) {
            self.ack(&msg.channel, &msg.ts, &key).await;
        }
        // **Stepping down for a restart: seen, and kept for the next process.** Until it goes, this
        // process still takes posts, so a post sent meanwhile gets its 👀 at once instead of waiting
        // for the successor. It is not handed to the agent here: the agent's tool calls are being
        // refused while the restart lets the running ones finish. The queue is saved on the way out
        // and the successor hands it over before any new post
        if self.restarting {
            ctx(None).info("bridge", &format!("restarting: took message_id={} and kept it for the next process", msg.ts));
            self.queue_pending(&key, &root_ts, msg.clone(), &ctx(None));
            return;
        }
        match from_agent.as_ref().map(|o| o.kind) {
            Some(crate::chat::DeliveryKind::Ask) => {
                self.ledger.track_from_agent(&key, &msg.ts);
                self.note_asked_from(&root_ts, &msg.channel, from_agent.as_ref());
                // What the agent finished before this request is not this request's (`bridge::plan`)
                self.plans.new_request(&key, crate::bridge::asks::request_issue(None, &msg.text).as_deref());
                // The request's title names this thread, if nothing has named it yet
                if let Some(t) = from_agent.as_ref().and_then(|o| o.auto_title.as_ref()) {
                    self.rename_thread(&key, crate::bridge::state::TitleAsk::auto(t), &ctx(None)).await;
                }
            }
            // A scheduled task's instruction: owed to the gateway, which hears how it ended (a reply,
            // a failure, a refusal) as it does for an ask
            Some(crate::chat::DeliveryKind::Task) if from_agent.as_ref().is_some_and(|o| o.scheduled.is_some()) => {
                self.ledger.track_from_agent(&key, &msg.ts);
            }
            // Work from another thread of this channel: owed to the person here, like their own message
            Some(crate::chat::DeliveryKind::Task) => {
                self.ledger.track(&key, &msg.ts);
                if let Some(t) = from_agent.as_ref().and_then(|o| o.auto_title.as_ref()) {
                    self.rename_thread(&key, crate::bridge::state::TitleAsk::auto(t), &ctx(None)).await;
                }
            }
            Some(_) => self.ledger.track_agent_return(&key, &msg.ts),
            None => self.ledger.track(&key, &msg.ts),
        }
        // A message owing an answer **is** the turn: the same thing `restore_pending` reads back
        // from threads.json after a restart, so a turn that crosses one keeps its reason.
        // A finished thread written in goes on again, and a person's words answer what they were asked.
        // The asking agent's word does too: in a thread it opened, it stands where the person would
        let answered = msg.from_agent.as_ref().is_none_or(|o| o.kind == crate::chat::DeliveryKind::Ask);
        let mut was_done = false;
        self.note_activity(|b, _| {
            was_done = b.marks.get(&key).done.is_some();
            b.marks.moved(&key, answered);
        });
        // Not for the post that starts a thread: nothing can be on it yet
        if was_done || msg.ts != root_ts {
            self.done_marks.reopened(&self.deps.slack, &key, was_done);
        }
        self.presence_add(&key, Reason::Turn);
        if answered {
            self.presence_remove(&key, &Reason::Question);
        }
        // Where `status` should link to from now on: the newest message, not the thread's first one
        self.remember_last_message(&root_ts, msg);

        // Attachments are downloaded **on receipt** and the envelope carries local paths. The
        // agent just Reads them and never needs download_attachment for the triggering message
        // (it isn't even told the file_id)
        let msg = &self.with_attachments(msg.clone(), &ctx(None)).await;

        // The Owner's from here on, if it was a scheduled run's (`ThreadEntry::opened_by_run`)
        if from_agent.is_none() && !msg.is_bot && msg.reaction.is_none() {
            self.set_opened_by_run(&root_ts, None, &ctx(None));
        }
        let entry = self.threads.get(&root_ts).cloned();
        let is_new = entry.is_none();
        let opened_by_run = from_agent.as_ref().filter(|_| entry.as_ref().is_none_or(|e| e.agent_id.is_none())).and_then(|o| o.run()).map(str::to_string);
        let sid = entry.as_ref().and_then(|e| e.agent_id.as_deref());
        // The window name depends only on session_id. A thread with no session yet has no
        // window; worker_state returns Absent without a sid, so an empty string is harmless
        let window = sid
            .map(|s| SessionId::from(s).window_name())
            .unwrap_or_default();
        let state = self.workers.state_of(entry.as_ref(), &window, self.deps.agent.as_ref());
        // Prefer window_id as the target (window names can be renamed)
        let target = entry
            .as_ref()
            .and_then(|e| e.agent_id.as_deref())
            .and_then(|sid| self.workers.warm(sid))
            .and_then(|h| h.window_id.clone())
            .unwrap_or_else(|| window.clone());
        // What a person writes after being told what is left: "end it anyway", or something else to do.
        // Either way the next `done` is looked at afresh
        use crate::bridge::done_check::DoneCheck;
        let told = from_agent.is_none()
            && msg.reaction.is_none()
            && !self.access.owner.is_empty()
            && msg.user.as_deref() == Some(self.access.owner.as_str())
            && self.threads.get(&root_ts).is_some_and(|e| matches!(e.done_check, Some(DoneCheck::Told | DoneCheck::ToldToDo)));
        if told {
            self.set_done_check(&root_ts, None, &ctx(None));
        }
        let note = self.done_notes.remove(&msg.ts).or_else(|| told.then(|| crate::bridge::done_check::TOLD_NOTE.to_string()));
        let envelope = envelope_guarded(
            msg,
            &root_ts,
            // The name a request's title is giving the thread right now (the rename is on its way)
            self.thread_title(&root_ts).or(from_agent
                .as_ref()
                .and_then(|o| o.auto_title.as_ref())
                .filter(|t| t.apply)
                .map(|t| t.name.as_str())),
            loop_guard,
            note,
            self.owner_todo_thread(&msg.channel, &root_ts),
            self.deps.clock.now_ms(),
        );
        // Hold on to it: the hand-over reads it back, so the guard is not lost on the way
        self.pending_envelopes.insert(msg.ts.clone(), envelope.clone());
        // Needed to resend after a failed turn. `track` runs right after the ack (before the
        // envelope exists), so store it in the ledger **here**, once built; every delivery path below comes after this
        self.ledger.remember_envelope(&key, &msg.ts, &envelope);
        // Resolve the same way as pwd
        let (mut cwd, mut home_fallback) = self.thread_cwd(&root_ts, &msg.channel);
        let scheduled = from_agent.as_ref().and_then(|o| o.scheduled.clone());
        // The conversation a quiet run in an existing thread starts from (a copy of it)
        let mut fork_from: Option<String> = None;
        if let Some(m) = &scheduled {
            // No agent here yet (on the gateway the thread already has a row: its route)
            let fresh = self.threads.get(&root_ts).and_then(|e| e.agent_id.as_ref()).is_none();
            // A quiet run in an existing thread starts from a copy of that thread's conversation, in its folder
            let from = m.fork_from.as_ref().filter(|_| fresh).map(|t| {
                self.threads.get(t).and_then(|e| e.agent_id.clone().map(|sid| (sid, e.repo_path.clone())))
            });
            // A run meant to carry on (or copy) a conversation, with none to carry on: starting a new one
            // would be work nobody asked for. Refused, and the gateway says why
            let resumes_nothing = m.resume_only && fresh;
            if resumes_nothing || matches!(from, Some(None)) {
                ctx(None).info("bridge", &format!("scheduled run {}: no conversation to carry on", m.run_id));
                self.tell_asker(&key, "refused", crate::chat::SCHEDULED_NO_RECORD.to_string());
                self.settle_told(&key);
                return;
            }
            // A scheduled task run in a machine's folder: a new thread starts there
            if let Some(folder) = m.folder.as_ref().filter(|_| self.threads.get(&root_ts).and_then(|e| e.repo_path.as_ref()).is_none()) {
                cwd = folder.clone();
                home_fallback = false;
            }
            // A quiet run set to a channel works in that channel's folder
            if let Some(ch) = m.folder_of.as_ref().filter(|_| fresh) {
                (cwd, home_fallback) = self.thread_cwd(&root_ts, ch);
            }
            if let Some(Some((sid, folder))) = from {
                fork_from = Some(sid);
                if let Some(folder) = folder {
                    cwd = folder;
                    home_fallback = false;
                }
            }
        }
        // About to start an agent in a registered folder that has gone away: tmux would quietly start it
        // in the home directory instead, working somewhere nobody asked for. Say so and stop
        if !home_fallback
            && state == WorkerState::Absent
            && !self.deps.agent.workdir_exists(&cwd)
        {
            ctx(None).error("bridge", &format!("project folder {cwd} is missing — not starting an agent"));
            self.tell_asker(&key, "refused", format!("the project folder {cwd} is missing"));
            self.settle_told(&key);
            let machine = &self.machine_name;
            self.post_error_frame(
                msg.channel.clone(),
                root_ts.clone(),
                crate::t!(
                    "The project folder `{cwd}` doesn't exist on *{machine}*, so no agent was started. Set it again with `pwd <path>`.",
                    "プロジェクトのフォルダ `{cwd}` が *{machine}* にありません。エージェントは起動していません。`pwd <パス>` で設定し直してください。"
                ),
            );
            return;
        }

        // Which Claude Code account an agent started for this message runs on: a new conversation
        // takes its channel's choice, one woken again keeps the account it started on. **An account
        // that is signed out runs nothing** — it is not quietly run as another account
        let account = match Dispatch::decide(entry.as_ref(), state) {
            Dispatch::SpawnNew => Some(self.new_conversation_account(&key, &msg.channel)),
            Dispatch::SpawnResume(_) => Some(self.thread_account(&root_ts)),
            Dispatch::Deliver | Dispatch::Queue => None,
        };
        let account = match account {
            None => None,
            Some(Ok(a)) => Some(a),
            Some(Err(text)) => {
                ctx(None).info("bridge", &format!("accounts: not starting an agent for {key} — its account is signed out"));
                self.tell_asker(&key, "refused", "the Claude account this channel uses is signed out".into());
                self.settle_told(&key);
                self.post_error_frame(msg.channel.clone(), root_ts.clone(), text);
                return;
            }
        };
        let (account_name, config_dir) = account.clone().unzip();
        let config_dir = config_dir.flatten();

        // A new thread checks the pool before a cold spawn. If it's empty, fall through to decide below.
        // A copy of a thread's conversation is never a pool agent: it starts from that conversation.
        // Nor is an agent started on another account than this conversation's
        let pool_fits = self
            .workers
            .pool(&bridge::PoolKey::of_cwd(&cwd))
            .is_some_and(|p| self.pool_runs_on(&p.session_id, &config_dir));
        if bridge::Threads::should_claim_pool(entry.as_ref()) && fork_from.is_none() && pool_fits {
            let key_pool = bridge::PoolKey::of_cwd(&cwd);
            if let Some(claimed) = self.claim_pool_worker(&key_pool) {
                // Same topic as SpawnNew (trimmed, first 60 characters, counted in chars)
                let topic: String = msg.text.trim().chars().take(60).collect();
                // **Queued before it is handed over**, like every other delivery: the queue is what says
                // "not confirmed yet", and the report clears it
                self.pending
                    .entry(root_ts.clone())
                    .or_default()
                    .push(msg.clone());
                let assigned = self.assign_pool_worker(
                    claimed,
                    &root_ts,
                    &msg.channel,
                    &cwd,
                    &topic,
                    &msg.ts,
                    &key,
                    &ctx(None),
                );
                if assigned.is_ok() {
                    self.set_opened_by_run(&root_ts, opened_by_run, &ctx(None));
                    self.record_thread_account(&root_ts, account_name.as_deref());
                    self.record_thread_dir(&root_ts, config_dir.clone());
                    self.schedule_started(scheduled.as_ref(), &root_ts);
                }
                // Assignment itself can fail before any delivery starts (threads.json, the pool). The
                // message is already queued, so say so and leave it for the next tick
                if let Err(e) = assigned {
                    self.post_error_frame(
                        msg.channel.clone(),
                        root_ts.clone(),
                        crate::t!("Couldn't hand this to the agent: {e}", "エージェントに渡せませんでした: {e}"),
                    );
                }
                return;
            }
        }

        // Once delivered, start the silence watch. `&mut self` can't be taken while `entry` is
        // borrowed, so carry the flag out of the match
        // **Handed off, not yet confirmed.** The shimmer means "received and working", and that is true the
        // moment the delivery task takes it; a failure a second later posts its own error frame
        let mut handed_off = false;
        match Dispatch::decide(entry.as_ref(), state) {
            Dispatch::SpawnNew => {
                let sid = SessionId::new().as_str().to_string();
                let mut e = entry.unwrap_or_default();
                e.agent_id = Some(sid.clone());
                e.opened_by_run = opened_by_run;
                e.claude_session = None;
                e.channel_id = Some(msg.channel.clone());
                e.repo_path = Some(cwd.clone());
                e.account = account_name.clone().filter(|n| n != crate::accounts::DEFAULT);
                // The topic used as the link text in status: trimmed, first 60 characters
                // (counted in chars so multi-byte text isn't split)
                let topic: String = msg.text.trim().chars().take(60).collect();
                e.topic = (!topic.is_empty()).then_some(topic.clone());
                // The record is created here, after `remember_last_message` ran and found nothing
                if msg.from_agent.is_none() || msg.ts == root_ts {
                    e.last_ts = Some(msg.ts.clone());
                    e.last_text = (!topic.is_empty()).then_some(topic.clone());
                }
                self.threads.upsert(&root_ts, e);
                if let Err(err) = self.threads.save() {
                    ctx(Some(&sid)).error("bridge", &format!("threads.json save failed: {err}"));
                }
                let Some((hooks_file, mcp)) = self.write_agent_files(&sid, &ctx(Some(&sid))) else {
                    return;
                };
                let req = SpawnReq {
                    session_id: sid.clone().into(),
                    cwd: cwd.clone(),
                    prompt: Some(envelope.clone()),
                    resume_from: fork_from.clone().map(SessionId::from),
                    fork: fork_from.is_some(),
                    // The window name comes from the session_id **just chosen** (the thread has no window name yet)
                    window: SessionId::from(sid.clone()).window_name(),
                    state,
                    hooks_file,
                    mcp_config: mcp,
                    // A conversation starting here has no record from anywhere else
                    moved_from: None,
                    config_dir: config_dir.clone(),
                };
                self.spawn_worker(&req, &key, &ctx(Some(&sid)), &sid);
                self.schedule_started(scheduled.as_ref(), &root_ts);
            }
            Dispatch::SpawnResume(sid) => {
                let Some((hooks_file, mcp)) = self.write_agent_files(&sid, &ctx(Some(&sid))) else {
                    return;
                };
                let req = SpawnReq {
                    session_id: sid.clone().into(),
                    cwd: cwd.clone(),
                    prompt: Some(envelope.clone()),
                    // To continue, reopen the same session_id with `--resume` (or the copy it
                    // went on as under another account)
                    resume_from: Some(self.resume_id(&root_ts, &sid).into()),
                    fork: false,
                    window: SessionId::from(sid.clone()).window_name(),
                    state,
                    hooks_file,
                    mcp_config: mcp,
                    // **Said once, on the waking that follows the move.** Cleared below, so the rest
                    // of the conversation is not prefaced with it again
                    moved_from: self.threads.get(&root_ts).and_then(|e| e.moved_from.clone()),
                    config_dir: config_dir.clone(),
                };
                self.spawn_worker(&req, &key, &ctx(Some(&sid)), &sid);
                self.schedule_started(scheduled.as_ref(), &root_ts);
                if req.moved_from.is_some()
                    && let Some(e) = self.threads.entries.get_mut(&root_ts)
                {
                    e.moved_from = None;
                    if let Err(err) = self.threads.save() {
                        ctx(Some(&sid)).error("bridge", &format!("threads.json save failed: {err}"));
                    }
                }
            }
            Dispatch::Deliver => {
                // **Queue first, hand over second.** The queue is the record of what has not been
                // confirmed; a delivery that never reports leaves the message there for the next tick
                self.queue_pending(&key, &root_ts, msg.clone(), &ctx(None));
                self.start_delivery(&target, &key, &root_ts, &ctx(None));
                self.schedule_started(scheduled.as_ref(), &root_ts);
                ctx(entry.as_ref().and_then(|e| e.agent_id.as_deref())).info(
                    "bridge",
                    &format!(
                        "slack-events: hand over message_id={} chat={} thread={root_ts} new={is_new}",
                        msg.ts, msg.channel
                    ),
                );
                handed_off = true;
            }
            Dispatch::Queue => {
                self.queue_pending(&key, &root_ts, msg.clone(), &ctx(None));
                self.schedule_started(scheduled.as_ref(), &root_ts);
                ctx(None).info("bridge", "worker still starting — queued");
            }
        }
        // Handed over = now waiting for a reply. Show the shimmer for "received and working";
        // if silence continues, the watch replaces it with "thinking".
        // It goes out in the same single send as re-arming the watch, so it doesn't fight a shimmer already shown.
        // A reaction is a light signal: 👀 alone marks activity, no shimmer
        // (the user's call).
        // **Nor for messages addressed to someone else**: an active thread also carries things like
        // `<@someone> hey`, which aren't for us. Showing it would falsely claim a reply is being written
        let for_someone_else = !is_mention
            && crate::bridge::command::Message::new(&msg.text, self.bot_user_id.as_deref())
                .mentions_someone_else();
        if handed_off && msg.reaction.is_none() && !for_someone_else {
            self.touch_thread(&key, true);
        }
    }

    /// Hand an edited request to the agent. There is one fork:
    /// **was the request in progress edited?** (= it's pending and the newest in the thread).
    ///
    /// - In progress → add "Interrupted by user." to the progress message (only if one is shown),
    ///   push the new text, then ESC. Work done for the old wording is thrown away
    /// - An old request → **don't interrupt**. Just say "do the edited request when you're free"
    ///   (the same as deleting an old message doesn't touch the current work)
    ///
    /// A thread with no agent is dropped best-effort (nothing to interrupt or deliver to).
    fn on_message_edited(
        &mut self,
        msg: &InboundMsg,
        key: &ThreadKey,
        root_ts: &str,
        edited_ts: &str,
        ctx: &LogCtx,
    ) {
        let Some(sid) = self.threads.get(root_ts).and_then(|e| e.agent_id.clone()) else {
            ctx.info(
                "bridge",
                &format!(
                    "message_changed chan={} ts={edited_ts} -> no active worker thread, dropped \
                     (best-effort)",
                    msg.channel
                ),
            );
            return;
        };
        // "In progress" = pending and the newest pending in the thread
        // (Slack ids are seconds.microseconds, so comparing numbers compares recency)
        let pending = self.ledger.pending(key);
        let num = |id: &str| id.parse::<f64>().unwrap_or(0.0);
        let is_current = pending.iter().any(|id| id == edited_ts)
            && pending.iter().all(|id| num(id) <= num(edited_ts));

        let mut notice = msg.clone();
        notice.text = crate::chat::edit_notice(
            edited_ts,
            &msg.text,
            !msg.files.is_empty(),
            is_current,
        );
        let target = self
            .workers
            .warm(&sid)
            .and_then(|h| h.window_id.clone())
            .unwrap_or_else(|| SessionId::from(sid.clone()).window_name());
        // Add the interrupted closing line only when a progress message is shown (not if nothing is out yet)
        if is_current && self.sticky.sticky_ts(key).is_some() {
            self.sticky.on_interrupted(key);
        }
        ctx.info(
            "bridge",
            &format!(
                "message_changed chan={} ts={edited_ts} thread={root_ts} -> {}",
                msg.channel,
                if is_current {
                    "CURRENT work edited: interrupt + redo with new text"
                } else {
                    "past message revised: notify only (current work untouched)"
                }
            ),
        );
        let envelope = envelope(&notice, root_ts, self.thread_title(root_ts), self.deps.clock.now_ms());
        // **Off the loop like every other delivery.** The edit stands whether or not the notice lands, so
        // the interrupt below no longer waits for it; a failure reports itself
        self.hand_notice(&target, key, &envelope);
        // Push first, then cut (same order as deletion). The other way round, the interrupted
        // agent waits for the next input without knowing about the edit
        if is_current {
            self.user_stop(msg, key, root_ts, ctx);
        }
        // The edited request is **pending again**. Re-add it after user_stop (added before, the
        // dispose would sweep it up). Without this the silence watch sees it as settled and folds
        // at once, and no shimmer or "thinking" shows while the agent redoes the work.
        // Replace the envelope too: the stored one has the text from **before** the edit, and a
        // resend after a failed turn would send the old wording again
        self.ledger.track(key, edited_ts);
        self.ledger.remember_envelope(key, edited_ts, &envelope);
        self.touch_thread(key, true);
    }

    /// Before exiting, **save messages not yet handed over to threads.json**.
    /// Without this, requests queued while an agent was starting vanish the moment we go down.
    ///
    /// Only the queue is saved (pending entries in the ledger were **already handed over** and the agent holds them).
    ///
    /// **A message whose delivery already went through is not saved**, even though it is still queued:
    /// it leaves the queue only when the loop reads the delivery's report, and a restart stops reading
    /// reports. Saved, the successor typed it in a second time and the agent answered it twice
    /// (2026-12-07, four threads in one rollout). A delivery still running or one that failed is saved
    /// as before, so nothing that never reached the agent is lost.
    pub(super) fn flush_pending_to_disk(&mut self, ctx: &LogCtx) {
        // A `done` whose issue is still being looked up: the answer would come to a process that is gone
        for (_, (root_ts, msg)) in self.done_looking.drain() {
            self.pending.entry(root_ts).or_default().push(msg);
        }
        let handed: std::collections::HashSet<String> = self
            .delivering
            .values()
            .filter(|d| d.outcome.get() == Some(&true))
            .map(|d| d.msg_ts.clone())
            .collect();
        let queued: Vec<(String, Vec<InboundMsg>)> = self.pending.drain().collect();
        let mut n = 0usize;
        for (root_ts, mut msgs) in queued {
            let before = msgs.len();
            msgs.retain(|m| !handed.contains(&m.ts));
            if msgs.len() < before {
                ctx.info(
                    "bridge",
                    &format!(
                        "not saving {} message(s) already handed to the agent thread={root_ts}",
                        before - msgs.len()
                    ),
                );
            }
            for msg in &msgs {
                self.threads.enqueue_pending(&root_ts, &msg.channel, msg);
                n += 1;
            }
            if !msgs.is_empty() {
                ctx.info(
                    "bridge",
                    &format!(
                        "re-enqueued {} undelivered message(s) to the durable queue thread={root_ts}",
                        msgs.len()
                    ),
                );
            }
        }
        if n > 0
            && let Err(e) = self.threads.save()
        {
            ctx.error("bridge", &format!("threads.json save failed: {e}"));
        }
    }

    /// Before saving the queue on a restart, give the deliveries under way up to `cap` to finish, so a
    /// message being typed in right now is known as handed over rather than saved to be typed in again.
    /// Returns how many were still running when the wait ended (those are saved, as before).
    pub(super) async fn await_deliveries(&self, cap: std::time::Duration) -> usize {
        let started = std::time::Instant::now();
        loop {
            let running = self.delivering.values().filter(|d| d.outcome.get().is_none()).count();
            if running == 0 || started.elapsed() >= cap {
                return running;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
    }

    /// Redeliver what was saved (once at startup). It goes **the same way as a normal incoming
    /// message**: pushed if the agent is alive, otherwise the agent is started (= the interrupted thread resumes).
    pub(super) async fn resume_pending_from_disk(&mut self) {
        for root_ts in self.threads.threads_with_pending() {
            let msgs = self.threads.drain_pending(&root_ts);
            if msgs.is_empty() {
                continue;
            }
            LogCtx {
                session_id: None,
                thread_key: None,
            }
            .info(
                "bridge",
                &format!(
                    "resuming {} message(s) left undelivered by the previous bridge process \
                     thread={root_ts}",
                    msgs.len()
                ),
            );
            for msg in msgs {
                // It was acknowledged before it was saved (the saving path comes after the 👀)
                self.acked_before.insert(msg.ts.clone());
                self.on_inbound(&msg).await;
                self.acked_before.remove(&msg.ts);
            }
        }
        if let Err(e) = self.threads.save() {
            LogCtx::default().error("bridge", &format!("threads.json save failed: {e}"));
        }
    }

    /// Make the agent withdraw a deleted request.
    ///
    /// Order: **push the cancellation notice first**, then cut the running turn with ESC. The
    /// other way round, the interrupted agent waits for the next input without knowing about
    /// the cancellation.
    ///
    /// Finally drop it from the ledger: the person who deleted it isn't waiting for a reply,
    /// and leaving it would keep the "awaiting reply" watch around for the whole cancellation (a fixed hole).
    async fn on_message_deleted(
        &mut self,
        msg: &InboundMsg,
        key: &ThreadKey,
        root_ts: &str,
        deleted: &str,
        ctx: &LogCtx,
    ) {
        // **The thread's own root: the conversation is gone, not just one request.** Slack takes the
        // replies with it, so there is nowhere left to post and nobody left waiting. Left alone, the
        // agent holds one of the seats until the idle rules reach it up to an hour later.
        if deleted == root_ts {
            let sid = self.threads.get(root_ts).and_then(|e| e.agent_id.clone());
            ctx.info(
                "bridge",
                &format!(
                    "message_deleted chan={} ts={deleted} -> thread root gone, ending session={}",
                    msg.channel,
                    sid.as_deref().unwrap_or("none")
                ),
            );
            // Where it was working, read **before** the record goes: if that was a worktree it goes
            // with the conversation, and afterwards there is nothing left to ask
            let workdir = sid.as_deref().and_then(|s| {
                let remembered = self.workers.warm(s).and_then(|h| h.transcript_path.clone());
                self.deps.agent.session_cwd(remembered.as_deref(), s)
            });
            // **The thread itself goes first**, unlike every other teardown: `terminate` keeps the
            // entry so the next message can `--resume`, and here there will never be a next message.
            // Dropping it before the teardown also lets that log line say which ending it was
            // An agent in another channel waiting on this thread hears it is gone
            self.tell_asker(key, "deleted", String::new());
            self.threads.entries.remove(root_ts);
            if let Err(e) = self.threads.save() {
                ctx.error("bridge", &format!("threads.json save failed: {e}"));
            }
            self.terminate(key, sid.as_deref(), None).await;
            // After the teardown, never before: until then the agent still holds that directory open
            if let Some(dir) = workdir {
                self.remove_thread_worktree(&dir, ctx).await;
            }
            // Nothing may be posted into it later either
            self.awaiting_receipt.retain(|_, (k, ..)| k != key);
            return;
        }
        let in_flight = self.ledger.pending(key).iter().any(|id| id == deleted);
        // A request from another channel's agent: the agent that asked would otherwise keep waiting
        self.cancel_ask(key, deleted);
        if !in_flight {
            ctx.info(
                "bridge",
                &format!(
                    "message_deleted chan={} ts={deleted} -> already answered / not in-flight, \
                     no action",
                    msg.channel
                ),
            );
            return;
        }
        let sid = self.threads.get(root_ts).and_then(|e| e.agent_id.clone());
        let target = sid.as_deref().map(|s| {
            self.workers
                .warm(s)
                .and_then(|h| h.window_id.clone())
                .unwrap_or_else(|| SessionId::from(s.to_string()).window_name())
        });
        match target {
            Some(w) => {
                let envelope = envelope(msg, root_ts, self.thread_title(root_ts), self.deps.clock.now_ms());
                ctx.info(
                    "bridge",
                    &format!(
                        "message_deleted chan={} ts={deleted} thread={root_ts} -> interrupt notify",
                        msg.channel
                    ),
                );
                self.hand_notice(&w, key, &envelope);
                self.user_stop(msg, key, root_ts, ctx);
            }
            None => ctx.info(
                "bridge",
                &format!(
                    "message_deleted chan={} ts={deleted} -> no active worker thread, dropped \
                     (best-effort)",
                    msg.channel
                ),
            ),
        }
        // A cancelled request is not pending (take it off the watch)
        self.ledger.disposed(key, &[deleted.to_string()]);
    }

    /// Where this thread's agent works: **its own folder if it has one, otherwise its channel's.**
    ///
    /// The same rule as which machine handles it — a channel says where its *next* conversation
    /// starts, and must not move one already under way. Without this a thread moved to another
    /// machine was started in the folder its channel names, which is a path on the machine it just
    /// left: the agent refused to start at all ("the project folder doesn't exist here",
    /// measured 2026-09-24).
    ///
    /// The second value is "this is only the home directory, nobody chose it".
    pub(super) fn thread_cwd(&self, thread_ts: &str, channel: &str) -> (String, bool) {
        match self
            .threads
            .get(thread_ts)
            .and_then(|e| e.repo_path.clone())
            .filter(|p| !p.is_empty())
        {
            Some(its_own) => (its_own, false),
            None => self.access.repo_path(channel, &Host::home()),
        }
    }

    /// Take the worktree down with the conversation that was using it.
    ///
    /// **Deleting a thread is a person saying the work is over**, so the checkout it was done in can
    /// go too. Only a worktree, though: an agent usually works in the repository itself, and the
    /// agent answers `None` for that — which is why nothing here decides it.
    ///
    /// A refusal means work still lives there. The thread that would have been told is the very one
    /// that was deleted, so it goes to the home notice instead; left silent, the folder would sit on
    /// disk with nobody aware of it.
    async fn remove_thread_worktree(&self, dir: &str, ctx: &LogCtx) {
        match self.deps.agent.remove_worktree(dir) {
            None => {}
            Some(Ok(())) => ctx.info("bridge", &format!("worktree removed with its thread: {dir}")),
            Some(Err(why)) => {
                ctx.info("bridge", &format!("worktree kept at {dir}: {why}"));
                let text = crate::t!(
                    "A deleted thread left work behind in its worktree, so I kept it:\n`{}`\n\
                     Remove it with `git worktree remove --force {}` when you are done with it.",
                    "消えたスレッドの作業場に作業が残っていたので、残しました:\n`{}`\n\
                     要らなくなったら `git worktree remove --force {}` で消せます。",
                    dir,
                    dir,
                );
                self.post_notice(&text, ctx).await;
            }
        }
    }

    /// Queue a termination. No second one for the same thread: it would try to kill the same
    /// window twice and say goodbye twice (an in-flight guard).
    pub(super) fn push_drain(
        &mut self,
        key: &ThreadKey,
        session_id: String,
        farewell: Option<worker::Farewell>,
        thinking: Option<crate::bridge::turn::PresenceHold>,
        ctx: &LogCtx,
    ) {
        if self.workers.is_draining(key) {
            ctx.debug(
                "bridge",
                &format!("exit: already draining key={key} — ignoring the second request"),
            );
            return;
        }
        let pending = self.ledger.pending(key);
        if !pending.is_empty() {
            ctx.info(
                "bridge",
                &format!(
                    "exit: waiting for in-flight reply before terminating key={key} pending=[{}]",
                    pending.join(",")
                ),
            );
        }
        self.workers.push_drain(worker::DrainJob {
            key: key.clone(),
            session_id,
            deadline_ms: self.deps.clock.now_ms() + DRAIN_TIMEOUT_MS,
            farewell,
            thinking,
        });
    }

    /// Run terminations that are due. The wait ends when nothing is pending or after 30 s,
    /// whichever comes first (it watches **pending, not liveness**, so a brief respawn gap
    /// during draining never triggers an early kill).
    pub(super) async fn run_drains(&mut self) {
        let now = self.deps.clock.now_ms();
        // ponytail: serial in select, one per tick, worst case ~3 s (SIGTERM grace + SIGKILL wait).
        // The main loop is blocked meanwhile, so to stay inside the Stop hook's 5 s budget
        // (endpoints.rs STOP_DECISION_CAP) **never kill two in one tick**; the rest wait for the
        // next tick (500 ms later). If concurrent kills are needed, move kill into a spawn (mind the order of hooked removal)
        let ledger = &self.ledger;
        let Some(i) = self
            .workers
            .due_drain(now, |key| ledger.pending(key).is_empty())
        else {
            return;
        };
        self.run_drain(i).await;
    }

    /// Carries out every termination still waiting, due or not (the process is about to go).
    /// `true` = there was one.
    pub(super) async fn finish_drains(&mut self) -> bool {
        let mut any = false;
        while self.workers.due_drain(0, |_| true).is_some() {
            self.run_drain(0).await;
            any = true;
        }
        any
    }

    async fn run_drain(&mut self, i: usize) {
        let job = self.workers.take_drain(i);
        let ctx = LogCtx {
            session_id: Some(job.session_id.clone()),
            thread_key: Some(job.key.clone()),
        };
        let remaining = self.ledger.pending(&job.key);
        if remaining.is_empty() {
            ctx.info(
                "bridge",
                &format!(
                    "exit: in-flight reply drained — terminating key={}",
                    job.key
                ),
            );
        } else {
            ctx.info(
                "bridge",
                &format!(
                    "exit: done waiting with undisposed=[{}] — terminating anyway \
                     key={}",
                    remaining.join(","),
                    job.key
                ),
            );
        }
        self.terminate(&job.key, Some(&job.session_id), job.farewell)
            .await;
        // Clear it **after** what was waiting has finished (Drop = clear). The implicit Drop at the
        // end of scope gives the same order, but this makes the moment explicit
        drop(job.thinking);
    }

    fn set_opened_by_run(&mut self, root_ts: &str, run: Option<String>, ctx: &LogCtx) {
        let Some(e) = self.threads.entries.get_mut(root_ts).filter(|e| e.opened_by_run != run) else { return };
        e.opened_by_run = run;
        if let Err(e) = self.threads.save() {
            ctx.error("bridge", &format!("threads.json save failed: {e}"));
        }
    }

    /// Record in threads.json that we have spoken in this thread. **No session is attached**, just
    /// a mark (no `agent_id` = no agent yet). The next message here passes as a follow-up in an
    /// active thread, without a mention. Leaves an existing entry alone.
    fn mark_thread_seen(&mut self, channel: &str, root_ts: &str, ctx: &LogCtx) {
        if self.threads.get(root_ts).is_some() {
            return;
        }
        self.threads.upsert(
            root_ts,
            bridge::ThreadEntry {
                channel_id: Some(channel.to_string()),
                ..Default::default()
            },
        );
        if let Err(e) = self.threads.save() {
            ctx.error("bridge", &format!("threads.json save failed: {e}"));
        }
    }

    /// Pick up the threads the previous Bridge was waiting on (once at startup).
    ///
    /// The ledger is saved in pending.json, but **not all of it is restored**. Nobody answers
    /// pending messages in threads whose agent is dead, so restoring them would keep the silence
    /// watch around forever. Same reasoning as the pool's [`Self::restore_pools`]: keep only
    /// what still exists in tmux.
    ///
    /// **Don't go counting survivors**: the latch starts empty (= inherited agents can be
    /// delivered to as is), and the MCP mark is set by the first tool call as a fact (the
    /// `"mcp_ready"` hook). Asking tmux about every entry in threads.json at startup speeds neither up.
    ///
    /// Re-arm the watch after restoring (`touch_thread` with "" = start the clock without
    /// showing anything). Without it only the ledger comes back and "thinking" never shows during silence.
    pub(super) fn restore_pending(&mut self, ctx: &LogCtx) {
        // Slack still shows these as waiting for the person: only remembered, nothing is sent
        let asking = self.activity.lock().map(|b| b.marks.asking()).unwrap_or_default();
        if let Ok(mut book) = self.presence.lock() {
            let opened_by_agent = |k: &ThreadKey| k.split().1.and_then(|ts| self.threads.get(&ts)).is_some_and(|e| e.asked_by_thread());
            for key in asking.into_iter().filter(|k| !opened_by_agent(k)) {
                let _ = book.add(&key, Reason::Question);
            }
        }
        let all = self.ledger.pending_keys();
        let alive = self.threads.surviving(&all, |sid| {
            let name = SessionId::from(sid.to_string()).window_name();
            self.deps.agent.pid_of(None, &name).is_some()
        });
        // **The agent's window is gone** — the machine rebooted or the tmux server died, which a plain
        // restart never does. Dropping these silently left the request owed forever: the person or the
        // asking agent kept waiting for an answer nobody would write. Wake the conversation once with
        // what it was given; when that cannot be done, say the work was cut off.
        //
        // **An asked thread usually holds nothing in the ledger while it works**: its agent acknowledges
        // first (a reply or a reaction settles the message) and keeps going. What stays is the answer it
        // owes the asking agent (`ask_owed`), so those threads count too.
        let window_alive = |sid: &str| {
            let name = SessionId::from(sid.to_string()).window_name();
            self.deps.agent.pid_of(None, &name).is_some()
        };
        let owed: Vec<ThreadKey> = self
            .threads
            .entries
            .iter()
            .filter(|(_, e)| !e.ask_owed.is_empty())
            .filter_map(|(ts, e)| match (e.channel_id.as_deref(), e.agent_id.as_deref()) {
                (Some(ch), Some(sid)) if !window_alive(sid) => Some(ThreadKey::new(ch, ts)),
                _ => None,
            })
            .filter(|k| !all.contains(k))
            .collect();
        let lost: Vec<ThreadKey> = all
            .iter()
            .filter(|k| !alive.contains(k))
            .cloned()
            .chain(owed)
            .collect();
        let mut resumed = Vec::new();
        for key in &lost {
            let tctx = LogCtx {
                session_id: None,
                thread_key: Some(key.clone()),
            };
            if self.resume_cut_off(key, CutOff::Restart, &tctx) {
                resumed.push(key.clone());
            } else {
                self.tell_cut_off(key, CutOff::Restart, &tctx);
            }
        }
        let keep: Vec<ThreadKey> = alive.iter().chain(&resumed).cloned().collect();
        self.ledger.retain_keys(&keep);
        if all.is_empty() && lost.is_empty() {
            return;
        }
        // Written now, not on the next tick: the spent resume must survive a second restart that comes
        // straight after, or the same request would be woken twice
        if let Some(Err(e)) = self.ledger.flush(&mut self.threads) {
            ctx.error("bridge", &format!("threads.json save failed: {e}"));
        }
        ctx.info(
            "bridge",
            &format!(
                "restored {}/{} thread(s) with undisposed messages from the previous bridge process; \
                 {} lost their agent's window, {} of them resumed",
                alive.len(),
                all.len(),
                lost.len(),
                resumed.len()
            ),
        );
        for key in resumed {
            self.touch_thread(&key, false);
            self.presence_add(&key, Reason::Turn);
        }
        for key in alive {
            self.touch_thread(&key, false);
            // **The turn crossed the restart.** Its reason died with the process that set it, so
            // without this nothing would take the thread's status down when the answer finally
            // lands — which is how a thread sat showing "Claude is working…" for fifteen minutes.
            self.presence_add(&key, Reason::Turn);
        }
    }

    /// Wake a conversation whose agent vanished while it owed an answer, with the messages it was
    /// working on (once at startup). True = an agent was started and the thread keeps waiting on it.
    ///
    /// Only once per message: the turn-failure re-send budget is spent here, so a request that keeps
    /// killing its agent across restarts is not woken again and again.
    fn resume_cut_off(&mut self, key: &ThreadKey, why: CutOff, ctx: &LogCtx) -> bool {
        // What it posts is in the thread's language
        let lang = crate::bridge::thread_lang::current_key(key);
        crate::i18n::with(lang, || self.resume_cut_off_here(key, why, ctx))
    }

    fn resume_cut_off_here(&mut self, key: &ThreadKey, why: CutOff, ctx: &LogCtx) -> bool {
        let (channel, root) = key.split();
        let Some(root_ts) = root else { return false };
        let Some(sid) = self.threads.get(&root_ts).and_then(|e| e.agent_id.clone()) else {
            ctx.info("bridge", &format!("cut off: {key} has no conversation to resume"));
            return false;
        };
        if !self.deps.agent.session_history_exists(None, &sid) {
            ctx.info("bridge", &format!("cut off: session={sid} has no history to resume"));
            return false;
        }
        let (cwd, home_fallback) = self.thread_cwd(&root_ts, &channel);
        if !home_fallback && !self.deps.agent.workdir_exists(&cwd) {
            ctx.info("bridge", &format!("cut off: project folder {cwd} is missing"));
            return false;
        }
        let undisposed = self.ledger.undisposed(key);
        let owed = self.threads.get(&root_ts).map(|e| e.ask_owed.clone()).unwrap_or_default();
        let (ids, prompt) = if !undisposed.is_empty() {
            let ids: Vec<String> = undisposed.iter().map(|(id, _)| id.clone()).collect();
            if !self
                .ledger
                .spend_retry(key, &ids, crate::bridge::turn::TURN_FAILURE_RETRY_CAP)
            {
                ctx.info(
                    "bridge",
                    &format!("cut off: {key} message_id=[{}] was already resumed once", ids.join(",")),
                );
                return false;
            }
            // The answer it owes is spent too: acknowledged after this wake, the request moves from the
            // ledger to `ask_owed`, and a second loss must not wake it again from there
            if let Some(e) = self.threads.entries.get_mut(&root_ts) {
                e.owed_resumed = owed.iter().chain(&ids).cloned().collect();
            }
            let envelopes: Vec<&str> = undisposed.iter().map(|(_, env)| env.as_str()).collect();
            (ids, resume_prompt(&envelopes))
        } else if !owed.is_empty() {
            // Acknowledged, still being worked on: the request is in the conversation already
            let Some(e) = self.threads.entries.get_mut(&root_ts) else { return false };
            if owed.iter().all(|id| e.owed_resumed.contains(id)) {
                ctx.info(
                    "bridge",
                    &format!("cut off: {key} owed=[{}] was already resumed once", owed.join(",")),
                );
                return false;
            }
            e.owed_resumed = owed.clone();
            if let Err(err) = self.threads.save() {
                ctx.error("bridge", &format!("threads.json save failed: {err}"));
            }
            (owed.clone(), resume_owed_prompt(&owed))
        } else {
            ctx.info("bridge", &format!("cut off: {key} has nothing left to re-send"));
            return false;
        };
        // Woken on the account it started on; not at all when that account is signed out
        let config_dir = match self.thread_account(&root_ts) {
            Ok((_, dir)) => dir,
            Err(_) => {
                ctx.info("bridge", &format!("cut off: {key} not resumed — its account is signed out"));
                return false;
            }
        };
        let Some((hooks_file, mcp)) = self.write_agent_files(&sid, ctx) else {
            return false;
        };
        let req = SpawnReq {
            session_id: sid.clone().into(),
            cwd,
            prompt: Some(prompt),
            resume_from: Some(self.resume_id(&root_ts, &sid).into()),
            fork: false,
            window: SessionId::from(sid.clone()).window_name(),
            state: WorkerState::Absent,
            hooks_file,
            mcp_config: mcp,
            moved_from: None,
            config_dir: config_dir.clone(),
        };
        self.spawn_worker(&req, key, ctx, &sid);
        // A failed start already told the thread and settled it (`agent_never_started`)
        if !self.workers.is_starting(&sid) {
            return false;
        }
        ctx.info(
            "bridge",
            &format!(
                "cut off: resuming session={sid} with message_id=[{}] after its window was lost",
                ids.join(",")
            ),
        );
        let machine = &self.machine_name;
        let text = match why {
            CutOff::Restart => crate::t!(
                "*{machine}* restarted while working on this. Picking up where it left off.",
                "*{machine}* が作業の途中で再起動しました。続きから再開します。"
            ),
            CutOff::WindowLost => crate::t!(
                "The agent on *{machine}* could not be reached, so it was started again. Picking up where it left off.",
                "*{machine}* のエージェントに渡せなくなったため、起動し直しました。続きから再開します。"
            ),
        };
        self.post(&channel, &root_ts, text, key);
        true
    }

    /// The work in `key` was cut off and could not be resumed: say so in the thread, and to the agent
    /// that asked for it, so nobody waits for an answer that will never come.
    fn tell_cut_off(&mut self, key: &ThreadKey, why: CutOff, ctx: &LogCtx) {
        // Only replies coming back from agents this thread asked = nobody is waiting on this thread
        let returns = self.ledger.agent_return_ids(key);
        let root_ts = key.split().1.unwrap_or_default();
        let waited_on = self.ledger.pending(key).iter().any(|id| !returns.contains(id))
            || self.threads.get(&root_ts).is_some_and(|e| !e.ask_owed.is_empty());
        // A conversation with no history can never be resumed: the next message starts afresh
        if let Some(e) = self.threads.entries.get_mut(&root_ts)
            && let Some(sid) = e.agent_id.clone()
            && !self.deps.agent.session_history_exists(None, &sid)
        {
            e.agent_id = None;
            if let Err(err) = self.threads.save() {
                ctx.error("bridge", &format!("threads.json save failed: {err}"));
            }
        }
        let asker = match why {
            CutOff::Restart => "the machine restarted while working on it and the work could not be resumed; \
                                send the request again",
            CutOff::WindowLost => "the agent could not be reached and could not be started again; \
                                   send the request again",
        };
        self.tell_asker(key, "failed", asker.into());
        let (channel, root) = key.split();
        let Some(root_ts) = root else { return };
        if !waited_on {
            return;
        }
        ctx.info("bridge", &format!("cut off: telling {key} to send it again"));
        let machine = &self.machine_name;
        let text = match why {
            CutOff::Restart => crate::t!(
                "*{machine}* restarted while working on this, and the work could not be resumed. Send it again to continue.",
                "*{machine}* が作業の途中で再起動し、続きから再開できませんでした。続けるにはもう一度送ってください。"
            ),
            CutOff::WindowLost => crate::t!(
                "The agent on *{machine}* could not be reached and could not be started again. Send it again to continue.",
                "*{machine}* のエージェントに渡せず、起動し直すこともできませんでした。続けるにはもう一度送ってください。"
            ),
        };
        self.post_error_frame(channel, root_ts, text);
    }

    /// A delivery was refused with "can't find window". Either the window moved to a new id (take
    /// the one that is there), or **no single usable window holds the agent** — it is gone, it shares
    /// its name with another (tmux will not pick between them), or it sits at the sign-in screen.
    /// Retrying the same target never mends that: on 2026-11-30 a person's question was refused
    /// every 30 seconds for 50 minutes. So close what is there and start the conversation again
    /// with what it was handed, the way a restart does; when that cannot be done, say so in the
    /// thread and to the agent that asked. True = handled here (no ordinary retry).
    fn recover_lost_window(&mut self, done: &crate::bridge::DeliveryDone, root_ts: &str, ctx: &LogCtx) -> bool {
        let Some(sid) = self.threads.get(root_ts).and_then(|e| e.agent_id.clone()) else {
            return false;
        };
        let windows = self.windows_named(&SessionId::from(sid.clone()).window_name());
        if let [one] = windows.as_slice()
            && !self.deps.agent.login_required(&Window::of(&one.id))
        {
            if one.id == done.window {
                return false; // the window is right there — ordinary trouble, retried as usual
            }
            ctx.info(
                "bridge",
                &format!("{} is not there; session={sid} is in window {} — delivering there", done.window, one.id),
            );
            self.workers.warm_mut(&sid).window_id = Some(one.id.clone());
            self.delivery_trouble.remove(&done.window);
            self.start_delivery(&one.id.clone(), &done.key, root_ts, ctx);
            return true;
        }
        ctx.error(
            "bridge",
            &format!(
                "delivery to session={sid} found {} window(s) it could use none of (gone, duplicated or at \
                 the sign-in screen) — closing them and starting the conversation again",
                windows.len()
            ),
        );
        self.close_windows(&windows, ctx);
        self.workers.forget(&sid);
        self.delivery_trouble.remove(&done.window);
        // The queued messages ride in the resume prompt (the ledger holds every one of them), so the
        // queue goes — kept, the new agent's first turn would be handed them a second time
        if let Some(q) = self.pending.remove(root_ts) {
            for m in q {
                self.pending_envelopes.remove(&m.ts);
            }
        }
        if !self.resume_cut_off(&done.key, CutOff::WindowLost, ctx) {
            self.tell_cut_off(&done.key, CutOff::WindowLost, ctx);
            self.settle_told(&done.key);
        }
        true
    }

    /// **Await** adding the ack. Fire-and-forget lets the flip on receipt (👀 remove → 🤖 add)
    /// overtake the add in flight, and 👀 lands afterwards and stays. Failures are swallowed (best-effort).
    /// Add the 👀 without holding the loop: the call goes out in its own task, and the switch to 🤖
    /// ([`Bridge::received`]) waits for it. Tests wait for it here, so what they see stays in order.
    async fn ack(&mut self, channel: &str, ts: &str, key: &ThreadKey) {
        let emoji = self.access.ack_emoji().to_string();
        if cfg!(test) {
            return self.react(channel, ts, &emoji, key).await;
        }
        let (done, seen) = tokio::sync::watch::channel(false);
        // Ones that landed long ago are dropped, so the map stays small
        if self.acking.len() >= 256 {
            self.acking.retain(|_, r| !*r.borrow());
        }
        self.acking.insert(ts.to_string(), seen);
        let (api, channel, ts, key) = (self.deps.slack.clone(), channel.to_string(), ts.to_string(), key.clone());
        tokio::spawn(async move {
            react_with(api.as_ref(), &channel, &ts, &emoji, &key).await;
            let _ = done.send(true);
        });
    }

    /// Wait (up to `cap`) for every 👀 still on its way.
    pub(super) async fn await_acks(&mut self, cap: std::time::Duration) {
        let waits: Vec<_> = self.acking.drain().map(|(_, r)| r).collect();
        let all = futures_util::future::join_all(waits.into_iter().map(|mut r| async move {
            let _ = r.wait_for(|d| *d).await;
        }));
        let _ = tokio::time::timeout(cap, all).await;
    }

    async fn react(&self, channel: &str, ts: &str, emoji: &str, key: &ThreadKey) {
        react_with(self.deps.slack.as_ref(), channel, ts, emoji, key).await
    }
}

async fn react_with(slack: &dyn crate::chat::Chat, channel: &str, ts: &str, emoji: &str, key: &ThreadKey) {
    let ctx = LogCtx {
        session_id: None,
        thread_key: Some(key.clone()),
    };
    match slack.add_reaction(channel, ts, emoji).await {
        // When a post was acknowledged, against its ts: how long a person waited for the 👀
        Ok(()) => ctx.info("bridge", &format!("ack reaction '{emoji}' added to {channel}:{ts}")),
        Err(e) => ctx.debug("bridge", &format!("ack reaction '{emoji}' failed: {e}")),
    }
}

impl Bridge {

    /// There was activity: re-arm the silence timer and replace the status with `status`.
    /// Idempotent.
    ///
    /// `busy` is what the activity means for the session: a delivery hands over a turn (busy), a
    /// hook is only evidence the agent is alive (not busy by itself).
    pub(super) fn touch_thread(&mut self, key: &ThreadKey, busy: bool) {
        // A thread with nothing pending needs no watch: it would never fire, and the next tick
        // would just fold it as settled (wasteful for every hook that keeps coming after the answer)
        if !self.stall.contains_key(key) && self.ledger.pending(key).is_empty() {
            return;
        }
        let e = match self.stall.get_mut(key) {
            Some(e) => e,
            None => {
                // The API requires thread_ts, so a key without a root isn't watched
                if key.split().1.is_none() {
                    return;
                }
                self.stall.entry(key.clone()).or_insert(Stall {
                    last_activity_ms: 0,
                    shown: false,
                    awaiting_perm: false,
                })
            }
        };
        e.last_activity_ms = self.deps.clock.now_ms();
        // **Idle never goes out from here.** Slack draws the busy state itself, with a stop button
        // beside it, so "activity, but nothing new to show" used to take the button away and put it
        // back a moment later (seen on a live thread: it blinked through the whole turn). A turn
        // ends where it always ended — where the answer is recorded.
        e.shown = false;
        if busy {
            self.presence_add(&key, Reason::Turn);
        }
    }

    /// The name the thread's session carries now, as far as this Bridge knows.
    pub(super) fn thread_title(&self, root_ts: &str) -> Option<&str> {
        self.threads.get(root_ts).and_then(|e| e.title.as_deref())
    }

    /// The agent's rename went through: remember the name, so the next delivery tells the agent
    /// what the thread is called now. Written only once Slack took it, so a refused rename leaves
    /// the old name — and the agent free to try again.
    pub(super) fn remember_thread_title(&mut self, root_ts: &str, title: &str, ctx: &LogCtx) {
        let Some(e) = self.threads.entries.get_mut(root_ts) else {
            return;
        };
        if e.title_locked == Some(true) {
            return; // a person named it while the rename was on its way
        }
        e.title = Some(title.to_string());
        if let Err(err) = self.threads.save() {
            ctx.error("bridge", &format!("threads.json save failed: {err}"));
        }
    }

    /// Remember that the thread's name is a person's doing, so nothing overwrites it later.
    /// A thread nobody has an entry for is left alone — there is nothing yet to protect.
    fn lock_thread_title(&mut self, msg: &InboundMsg, title: &str) {
        let Some(root) = msg.thread_ts.clone() else {
            return;
        };
        let ctx = LogCtx {
            session_id: None,
            thread_key: Some(ThreadKey::new(&msg.channel, &root)),
        };
        let Some(mut e) = self.threads.get(&root).cloned() else {
            ctx.debug("bridge", &format!("session renamed by hand to \"{title}\" — no thread of ours"));
            return;
        };
        if e.title_locked == Some(true) && e.title.as_deref() == Some(title) {
            return; // already theirs, and already this name
        }
        e.title_locked = Some(true);
        e.title = Some(title.to_string());
        self.threads.upsert(&root, e);
        if let Err(err) = self.threads.save() {
            ctx.error("bridge", &format!("threads.json save failed: {err}"));
        }
        ctx.info("bridge", &format!("session renamed by hand to \"{title}\" — ours to rename no more"));
    }

    /// Log the received ids as a milestone and swap 👀 for 🤖 (fire-and-forget).
    pub(super) fn received(&mut self, key: &ThreadKey, ids: Vec<String>, ctx: &LogCtx) {
        if ids.is_empty() {
            return;
        }
        self.milestone(Some(key), "received", ctx);
        let (channel, _) = key.split();
        let ack = self.access.ack_emoji().to_string();
        for id in ids {
            let (api, channel, ack) = (self.deps.slack.clone(), channel.clone(), ack.clone());
            // The 👀 may still be on its way: removed before it lands, it would stay beside the 🤖
            let acking = self.acking.remove(&id);
            tokio::spawn(async move {
                if let Some(mut r) = acking {
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(5), r.wait_for(|d| *d)).await;
                }
                api.flip_to_received(&channel, &id, &ack).await;
            });
        }
    }

    /// Push whatever is left in the queue again on each tick. **There is no receipt-timeout
    /// redelivery**, so without this a stuck thread can't recover on its own: both existing
    /// resend paths start from hooks, and neither fires while the agent is stuck:
    /// [`Bridge::retry_turn_failure`] needs StopFailure (never sent, the turn never starts),
    /// [`Bridge::flush_queued`] needs user_prompt (never sent, nothing was submitted).
    ///
    /// Re-pushing is safe because [`crate::agent::claude::Claude::deliver`] looks at the input box
    /// **before typing**: if it's covered it returns Err without sending a character. So "it flows
    /// on the tick after a person answers the dialog" works without stray keystrokes. This is the
    /// answer to the 18-minute silence of 2026-08-18.
    pub(super) fn retry_pending(&mut self, ctx: &LogCtx) {
        let roots: Vec<String> = self.pending.keys().cloned().collect();
        if roots.is_empty() {
            return;
        }
        // One window list for the whole round, not a tmux call per waiting thread
        let live = self.live_windows();
        for root_ts in roots {
            let entry = self.threads.get(&root_ts).cloned();
            let Some(sid) = entry.as_ref().and_then(|e| e.agent_id.clone()) else {
                continue;
            };
            // Push only to agents that can hear. For Starting ones, the user_prompt path still flushes
            if self.workers.state_in(entry.as_ref(), &live) != crate::agent::WorkerState::Ready {
                continue;
            }
            let key = entry
                .as_ref()
                .and_then(|e| e.channel_id.as_ref())
                .map(|ch| ThreadKey::new(ch, &root_ts));
            self.flush_queued(&sid, Some(root_ts), key.as_ref(), ctx);
        }
    }

    /// The moment it becomes Ready, push what was held back. **One at a time**: the report of a finished
    /// delivery asks for the next one, so the queue drains in order without two texts ever racing into the
    /// same input box.
    pub(super) fn flush_queued(
        &mut self,
        session_id: &str,
        owning: Option<String>,
        key: Option<&ThreadKey>,
        ctx: &LogCtx,
    ) {
        let Some(root_ts) = owning else { return };
        if !self.pending.contains_key(&root_ts) {
            return;
        }
        let window = self.workers.window_for(session_id);
        let key = key
            .cloned()
            .or_else(|| {
                self.threads
                    .get(&root_ts)
                    .and_then(|e| e.channel_id.clone())
                    .map(|ch| ThreadKey::new(&ch, &root_ts))
            })
            .unwrap_or_else(|| ThreadKey::new("", &root_ts));
        self.start_delivery(&window, &key, &root_ts, ctx);
    }

    /// Hand the first queued message of a thread to the agent, **off the loop**.
    ///
    /// Delivery sleeps (up to 1.2 s, pressing Enter until the input box empties), and the loop answers
    /// hooks — the `PreToolUse` budget is 3 s — so it cannot be done here. One per window: a second text
    /// arriving mid-delivery would interleave in the agent's input box.
    /// A scheduled run reached its agent (spawned, or queued for a live one): the gateway hears which
    /// Claude Code session it is in, so the run can be traced to that conversation's record.
    fn schedule_started(&self, mark: Option<&crate::chat::ScheduledMark>, root_ts: &str) {
        let Some(m) = mark else { return };
        let sid = self.threads.get(root_ts).and_then(|e| e.agent_id.clone()).unwrap_or_default();
        LogCtx { session_id: Some(sid.clone()), thread_key: None }.info("bridge", &format!("scheduled run started run={} session={sid}", m.run_id));
        self.schedule_event(&m.run_id, "started", &sid);
    }

    /// Tell the gateway about one scheduled run (`started` with its session, or `replaced`).
    pub(super) fn schedule_event(&self, run_id: &str, event: &str, session_id: &str) {
        let Some(up) = &self.ask_gateway else { return };
        let _ = up.send(crate::bridge::gateway::link::LinkFrame::ScheduleEvent {
            run_id: run_id.to_string(),
            event: event.to_string(),
            session_id: session_id.to_string(),
        });
    }

    /// Put `msg` at the end of its thread's queue. A scheduled task's instruction **replaces** an earlier
    /// run of the same task still waiting there (not the one being handed over right now), so a long
    /// turn does not pile up the same instruction: the newer run stands for both.
    pub(super) fn queue_pending(&mut self, key: &ThreadKey, root_ts: &str, msg: InboundMsg, ctx: &LogCtx) {
        let mark_of = |m: &InboundMsg| m.from_agent.as_ref().and_then(|o| o.scheduled.clone());
        if let Some(id) = mark_of(&msg).map(|m| m.task_id) {
            let in_flight: Vec<String> = self.delivering.values().map(|d| d.msg_ts.clone()).collect();
            let mut dropped = Vec::new();
            let mut runs = Vec::new();
            if let Some(q) = self.pending.get_mut(root_ts) {
                q.retain(|m| {
                    let mark = mark_of(m);
                    let same = mark.as_ref().is_some_and(|k| k.task_id == id) && !in_flight.contains(&m.ts);
                    if same {
                        dropped.push(m.ts.clone());
                        runs.extend(mark.map(|k| k.run_id));
                    }
                    !same
                });
            }
            if !dropped.is_empty() {
                for ts in &dropped {
                    self.pending_envelopes.remove(ts);
                }
                self.ledger.disposed(key, &dropped);
                for run in runs {
                    self.schedule_event(&run, "replaced", "");
                }
                ctx.info(
                    "bridge",
                    &format!("scheduled task {id}: run {} replaces the waiting one(s) [{}]", msg.ts, dropped.join(",")),
                );
            }
        }
        self.pending.entry(root_ts.to_string()).or_default().push(msg);
    }

    pub(super) fn start_delivery(
        &mut self,
        window: &str,
        key: &ThreadKey,
        root_ts: &str,
        ctx: &LogCtx,
    ) {
        if self.delivering.contains_key(window) {
            return; // busy: the report will come back and ask for the next one
        }
        // Stepping down: what is queued now is saved for the next process, not typed in (the agent's
        // tool calls are being refused until it goes)
        if self.restarting {
            return;
        }
        // A window that just refused is left alone for a while. Typing the same message in again every
        // tick stacks it in the input box, and the person hears about each attempt
        if self
            .delivery_trouble
            .get(window)
            .is_some_and(|t| self.deps.clock.now_ms() < t.retry_after_ms)
        {
            return;
        }
        let Some(msg) = self.pending.get(root_ts).and_then(|q| q.first()).cloned() else {
            return;
        };
        let text = self
            .pending_envelopes
            .get(&msg.ts)
            .cloned()
            .unwrap_or_else(|| {
                envelope(&msg, root_ts, self.thread_title(root_ts), self.deps.clock.now_ms())
            });
        let outcome = std::sync::Arc::new(std::sync::OnceLock::new());
        self.delivering.insert(
            window.to_string(),
            crate::bridge::DeliveryInFlight {
                key: key.clone(),
                msg_ts: msg.ts.clone(),
                since_ms: self.deps.clock.now_ms(),
                outcome: outcome.clone(),
            },
        );
        ctx.debug(
            "bridge",
            &format!("handing message_id={} to {window}", msg.ts),
        );
        let agent = self.deps.agent.clone();
        let tx = self.deliv_tx.clone();
        let report = crate::bridge::DeliveryDone {
            window: window.to_string(),
            key: key.clone(),
            msg_ts: msg.ts.clone(),
            result: Ok(()),
        };
        let w = Window::of(window);
        tokio::spawn(async move {
            // **One report, whatever happens** — a panic in the blocking task included. Without it the
            // latch below never clears and that thread goes quiet for good
            let result = tokio::task::spawn_blocking(move || agent.deliver(&w, &text))
                .await
                .unwrap_or_else(|e| Err(format!("delivery task died: {e}")));
            let _ = outcome.set(result.is_ok());
            let _ = tx.send(crate::bridge::DeliveryDone { result, ..report }).await;
        });
    }

    /// Hand a notice to an agent off the loop — an edit or a deletion, not a request of its own.
    ///
    /// **Not queued**: a notice that misses its moment is worth nothing, and there is no one waiting on a
    /// reply to it. It also does not take the per-window latch, so it can go out while a request is being
    /// delivered; the text is short and the TUI takes it in one go.
    pub(super) fn hand_notice(&self, window: &str, key: &ThreadKey, text: &str) {
        let agent = self.deps.agent.clone();
        let (w, text) = (Window::of(window), text.to_string());
        let key = key.clone();
        tokio::spawn(async move {
            let why = match tokio::task::spawn_blocking(move || agent.deliver(&w, &text)).await {
                Ok(Ok(())) => return,
                Ok(Err(e)) => e,
                Err(e) => format!("delivery task died: {e}"),
            };
            LogCtx {
                session_id: None,
                thread_key: Some(key),
            }
            .error("bridge", &format!("notice delivery failed: {why}"));
        });
    }

    /// A delivery finished. **Everything that used to follow the call happens here.**
    pub(super) async fn on_delivery_done(&mut self, done: crate::bridge::DeliveryDone) {
        let (channel, thread_ts) = done.key.split();
        let root_ts = thread_ts.unwrap_or_default();
        let ctx = LogCtx {
            session_id: None,
            thread_key: Some(done.key.clone()),
        };
        self.delivering.remove(&done.window);
        match &done.result {
            Ok(()) => {
                // Confirmed, so it leaves the queue. Until now it stayed there on purpose
                // It went through: this window is out of trouble, and the next failure is news again
                self.delivery_trouble.remove(&done.window);
                self.pending_envelopes.remove(&done.msg_ts);
                // Typed in, not yet proven to be in. [`Bridge::warn_unreceived`] comes back to it
                self.awaiting_receipt.insert(
                    done.msg_ts.clone(),
                    (
                        done.key.clone(),
                        self.deps.clock.now_ms() + RECEIPT_GRACE_MS,
                        done.window.clone(),
                    ),
                );
                self.receipt_nudges.insert(
                    done.msg_ts.clone(),
                    (self.deps.clock.now_ms() + UNSENT_NUDGE_EVERY_MS, 0),
                );
                if let Some(q) = self.pending.get_mut(&root_ts) {
                    q.retain(|m| m.ts != done.msg_ts);
                    if q.is_empty() {
                        self.pending.remove(&root_ts);
                    }
                }
                ctx.info(
                    "bridge",
                    &format!(
                        "slack-events: deliver message_id={} thread={root_ts} -> worker {}",
                        done.msg_ts, channel
                    ),
                );
                self.touch_thread(&done.key, true);
                // Next in line for this window
                self.start_delivery(&done.window.clone(), &done.key.clone(), &root_ts, &ctx);
            }
            // Not delivered = this message **reached nobody**, and it is still in the queue. A log line
            // alone leaves 👀 on it in silence (2026-08-18: two threads behind a modal were silent for
            // 18 minutes that way), so tell the person waiting
            Err(e) => {
                if e.contains("can't find window") && self.recover_lost_window(&done, &root_ts, &ctx) {
                    ctx.error("bridge", &format!("delivery failed: {e}"));
                    return;
                }
                ctx.error(
                    "bridge",
                    &format!("delivery failed: {e} — left queued for retry"),
                );
                // **Told once per spell of trouble.** The message stays queued and the tick keeps trying,
                // so without this the thread fills with the same warning every couple of seconds
                let now = self.deps.clock.now_ms();
                let before = self.delivery_trouble.get(&done.window).cloned();
                let told = before.as_ref().is_some_and(|t| t.told);
                let mut trouble = before.unwrap_or(crate::bridge::DeliveryTrouble {
                    retry_after_ms: 0,
                    told: false,
                    since_ms: now,
                    dialog: false,
                    asker_told: false,
                });
                trouble.retry_after_ms = now + DELIVERY_RETRY_WAIT_MS;
                trouble.told = true;
                if !told {
                    // A modal is the one refusal a person can lift from here: offer its rows as
                    // buttons instead of a warning nobody can act on without the machine
                    trouble.dialog = self
                        .offer_dialog(&done.window, &channel, &root_ts, &ctx)
                        .await;
                    if !trouble.dialog {
                        self.post_error_frame(
                            channel,
                            root_ts,
                            crate::t!("Couldn't hand this to the agent: {e}", "エージェントに渡せませんでした: {e}"),
                        );
                    }
                }
                // **The agent that asked hears it too, once, when it stays.** It is not a failure: the
                // message is still queued and its answer comes as usual once it goes in. A dialog has
                // already told that thread a person is needed
                if !trouble.asker_told && !trouble.dialog && now.saturating_sub(trouble.since_ms) >= ASKER_UNDELIVERED_MS {
                    trouble.asker_told = true;
                    let since = owner_clock(trouble.since_ms);
                    self.warn_asker(
                        &done.key,
                        format!(
                            "it has been refused since {since} ({e}); it stays queued and is tried again every \
                             {} seconds",
                            DELIVERY_RETRY_WAIT_MS / 1000
                        ),
                    );
                }
                self.delivery_trouble.insert(done.window.clone(), trouble);
            }
        }
    }

    /// Remembers the newest message of a thread on its record, for `status` to link to.
    ///
    /// **Only what a person sent.** The agent's own replies would need the posted ts carried back
    /// through the disposition channel; a person's last message sits a line or two above it, which
    /// lands on the same screen, and reads better as the thread's title than its opening line.
    fn remember_last_message(&mut self, root_ts: &str, msg: &InboundMsg) {
        // Another agent's request is a post in this thread as well; its other words are not in it
        if msg.from_agent.as_ref().is_none_or(|o| matches!(o.kind, crate::chat::DeliveryKind::Ask | crate::chat::DeliveryKind::Task)) {
            let (key, at) = (ThreadKey::new(&msg.channel, root_ts), crate::bridge::gateway::board::ts_ms(&msg.ts));
            self.note_activity(|b, _| b.marks.talked(&key, at));
        }
        // **Not what another channel's agent or the gateway handed over.** A notice the gateway gives
        // the agent without posting it ("the machine went offline") rides on a made-up ts that is in no
        // channel, and a reply going back is posted in another one: Slack has no link for either
        if msg.from_agent.is_some() {
            return;
        }
        let Some(e) = self.threads.entries.get_mut(root_ts) else {
            return; // a thread whose record is written a moment later, by the spawn path
        };
        e.last_ts = Some(msg.ts.clone());
        // Same shape as `topic`: trimmed, 60 characters, counted in chars so multi-byte text is whole
        let text: String = msg.text.trim().chars().take(60).collect();
        e.last_text = (!text.is_empty()).then_some(text);
        if let Err(err) = self.threads.save() {
            LogCtx::default().error("bridge", &format!("threads.json save failed: {err}"));
        }
    }

    /// A body still sitting in the input box some time after it was typed in gets Enter pressed
    /// again — every [`UNSENT_NUDGE_EVERY_MS`], at most [`UNSENT_NUDGE_MAX`] times, and only while
    /// the box holds text and no dialog covers it (`Agent::submit_left_input` checks both). The
    /// screen as it was is logged each time, so the next box that will not empty says why.
    fn nudge_unsent(&mut self, ctx: &LogCtx) {
        let now = self.deps.clock.now_ms();
        let awaiting = &self.awaiting_receipt;
        self.receipt_nudges.retain(|ts, _| awaiting.contains_key(ts));
        let due: Vec<String> = self
            .receipt_nudges
            .iter()
            .filter(|(_, (at, n))| now >= *at && *n < UNSENT_NUDGE_MAX)
            .map(|(ts, _)| ts.clone())
            .collect();
        for ts in due {
            let Some((key, _, window)) = self.awaiting_receipt.get(&ts).cloned() else {
                continue;
            };
            if !self.ledger.unreceived(&key).contains(&ts) {
                self.receipt_nudges.remove(&ts);
                continue; // it went in
            }
            let n = self.receipt_nudges.get(&ts).map_or(0, |(_, n)| *n) + 1;
            self.receipt_nudges
                .insert(ts.clone(), (now + UNSENT_NUDGE_EVERY_MS, n));
            let Some(screen) = self.deps.agent.submit_left_input(&Window::of(&window)) else {
                continue; // nothing sits in the box, or a dialog covers it: nothing to press
            };
            let ctx = LogCtx {
                thread_key: Some(key.clone()),
                ..ctx.clone()
            };
            ctx.info(
                "bridge",
                &format!(
                    "message_id={ts} still sat unsent in the input box — pressed Enter again \
                     ({n}/{UNSENT_NUDGE_MAX}); screen before: {}",
                    one_line(&screen)
                ),
            );
        }
    }

    /// A body that was typed in and never turned up anywhere. **Told once, and never retyped** — retyping
    /// is what stacked four copies of the same request in one input box. The ledger is the judge: an id
    /// still unreceived after [`RECEIPT_GRACE_MS`] reached no one, whatever the screen looked like.
    ///
    /// The thread is settled with it, as a told failure is elsewhere: left unanswered, the silence watcher
    /// puts up `is thinking…` for a turn that will never start.
    pub(super) fn warn_unreceived(&mut self, ctx: &LogCtx) {
        self.nudge_unsent(ctx);
        let now = self.deps.clock.now_ms();
        let due: Vec<String> = self
            .awaiting_receipt
            .iter()
            .filter(|(_, (_, at, _))| now >= *at)
            .map(|(ts, _)| ts.clone())
            .collect();
        for ts in due {
            let Some((key, _, window)) = self.awaiting_receipt.remove(&ts) else {
                continue;
            };
            if !self.ledger.unreceived(&key).contains(&ts) {
                continue; // it went in — the hook or the transcript said so
            }
            let ctx = LogCtx {
                thread_key: Some(key.clone()),
                ..ctx.clone()
            };
            // The screen goes with it: without it, a body that never went in leaves nothing to tell why
            let screen = self
                .deps
                .agent
                .screen_tail(&Window::of(&window))
                .map_or_else(|| "unreadable".to_string(), |s| one_line(&s));
            ctx.error(
                "bridge",
                &format!("message_id={ts} was typed in but never reached the agent; screen: {screen}"),
            );
            // **What to do depends on what the screen shows**, and only what someone in the thread can
            // do is said. Pressing stop was offered here for every case, and it did not help in any:
            // Escape leaves text in the box (measured 2026-12-20), and the case that came up for real
            // was a sign-in wait over the box, which Escape gives up without saying so
            let w = Window::of(&window);
            let shown = if self.deps.agent.dialog(&w).is_some() {
                Unreceived::Dialog
            } else if self.deps.agent.input_left(&w) {
                Unreceived::LeftInBox
            } else if self.deps.agent.covered(&w) {
                Unreceived::Covered(
                    self.deps.agent.screen_tail(&w).and_then(|s| s.lines().last().map(|l| l.trim().to_string())).unwrap_or_default(),
                )
            } else {
                Unreceived::NoTrace
            };
            // The agent that asked hears what happened, not "its turn failed": nothing was done with it
            let typed = owner_clock(now.saturating_sub(RECEIPT_GRACE_MS));
            self.tell_asker(
                &key,
                "undelivered",
                match &shown {
                    Unreceived::Dialog => format!(
                        "it was typed in at {typed}, but a confirmation on that agent's screen took it; the \
                         confirmation is offered in that thread, and once it is answered the message has to be sent again"
                    ),
                    Unreceived::LeftInBox => format!(
                        "it was typed into that agent's input box at {typed} and is still sitting there unsent; \
                         `stop` in that thread empties the box, and then it can be sent again"
                    ),
                    Unreceived::Covered(_) => format!(
                        "it was typed in at {typed}, but a screen that takes no messages covers that agent; \
                         `stop` in that thread presses Escape to close it, and then it can be sent again"
                    ),
                    Unreceived::NoTrace => format!(
                        "it was typed in at {typed}, but nothing shows the agent took it in; send it again in \
                         the same thread if it still matters"
                    ),
                },
            );
            self.settle_told(&key);
            let (channel, Some(thread_ts)) = key.split() else {
                continue;
            };
            let lang = crate::bridge::thread_lang::current(&channel, &thread_ts);
            let _speak = crate::i18n::pin(lang);
            let text = match shown {
                Unreceived::Dialog => crate::t!(
                    "This didn't reach Claude: a confirmation on Claude's screen took it. Answer the confirmation posted in this thread, then send this again.",
                    "これは Claude に届いていません。Claude の画面の確認に入ってしまいました。このスレッドに出る確認に答えてから、もう一度送ってください。"
                ),
                Unreceived::LeftInBox => crate::t!(
                    "This didn't reach Claude: it is still in Claude's input box, unsent. Write `stop` in this thread to empty the box, then send this again.",
                    "これは Claude に届いていません。Claude の入力欄に入ったまま、送られていません。このスレッドに `stop` と書くと入力欄を空にします。その後に、もう一度送ってください。"
                ),
                Unreceived::Covered(last) if !last.is_empty() => {
                    let last = last.replace('`', "'");
                    crate::t!(
                        "This didn't reach Claude: its screen shows something that takes no messages (its last line: `{last}`). Write `stop` in this thread to press Esc and close it, then send this again.",
                        "これは Claude に届いていません。Claude の画面に、メッセージを受け付けない画面が出ています(いちばん下の行: `{last}`)。このスレッドに `stop` と書くと Esc を押して閉じます。その後に、もう一度送ってください。"
                    )
                }
                Unreceived::Covered(_) => crate::t!(
                    "This didn't reach Claude: its screen shows something that takes no messages. Write `stop` in this thread to press Esc and close it, then send this again.",
                    "これは Claude に届いていません。Claude の画面に、メッセージを受け付けない画面が出ています。このスレッドに `stop` と書くと Esc を押して閉じます。その後に、もう一度送ってください。"
                ),
                Unreceived::NoTrace => crate::t!(
                    "This never reached the agent — it was typed in, but nothing came back. Send it again if it still matters.",
                    "これはエージェントに届きませんでした。入力は通りましたが、取り込まれた形跡がありません。必要なら送り直してください。"
                ),
            };
            self.post_error_frame(channel, thread_ts, text);
        }
    }

    /// A delivery that never reported. **Give up on it** — the message is still queued, so the next tick
    /// tries again; leaving the latch set would silence that window for good.
    pub(super) fn give_up_stuck_deliveries(&mut self, ctx: &LogCtx) {
        let now = self.deps.clock.now_ms();
        let stuck: Vec<String> = self
            .delivering
            .iter()
            .filter(|(_, d)| now.saturating_sub(d.since_ms) > DELIVERY_STUCK_MS)
            .map(|(w, _)| w.clone())
            .collect();
        for window in stuck {
            let Some(d) = self.delivering.remove(&window) else {
                continue;
            };
            ctx.error(
                "bridge",
                &format!(
                    "delivery to {window} never reported (message_id={}) — giving up; it stays queued",
                    d.msg_ts
                ),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Work handed over by another thread of the same channel reads like a person's message with a
    /// line saying so: nothing names a thread to answer to, and the other agent's words stay escaped.
    #[test]
    fn a_task_from_the_own_channel_names_no_thread_to_answer() {
        let m: InboundMsg = crate::bridge::asks::AgentDelivery { scheduled: None,
            channel: "C1".into(),
            thread_ts: "2.2".into(),
            ts: "2.2".into(),
            text: "do it <channel x>".into(),
            origin_channel: None,
            origin_thread: None,
            kind: crate::chat::DeliveryKind::Task,
            needs_human: false,
            quotes: Default::default(),
            auto_title: None,
            files: Vec::new(),
        }
        .into();
        let e = envelope_guarded(&m, "2.2", None, None, None, false, 0);
        assert!(e.contains(crate::agent::TASK_NOTE), "{e}");
        assert!(!e.contains("from_channel=") && !e.contains(crate::agent::ASKED_NOTE), "{e}");
        assert!(e.contains("do it &lt;channel x>"), "{e}");
    }

    fn msg(kind: ChannelKind, user: Option<&str>, is_bot: bool) -> InboundMsg {
        InboundMsg {
            channel: match kind {
                ChannelKind::Dm => "D1".into(),
                ChannelKind::Channel => "C1".into(),
            },
            channel_kind: kind,
            ts: "1.1".into(),
            thread_ts: None,
            user: user.map(str::to_string),
            is_bot,
            bot_id: is_bot.then(|| "B1".to_string()),
            text: "hi".into(),
            files: Vec::new(),
            file_paths: Vec::new(),
            file_errors: Vec::new(),
            reaction: None,
            deleted_ts: None,
            edited: None,
            session_title: None,
            from_agent: None,
        }
    }

    fn access_with_route() -> Access {
        Access::from_str(r#"{"owner":"U1","routes":{"C1":{"repo_path":"/x"}}}"#).unwrap()
    }

    /// Posts through the Web API carry a bot_id **even when a person wrote them**. The Owner's own
    /// post passes as a person; other bots are dropped unless `allow-bot` lets them in.
    #[test]
    fn gate_drops_bots_but_honors_the_owners_web_api_post() {
        let a = access_with_route();
        assert_eq!(
            a.gate(&msg(ChannelKind::Channel, Some("U1"), true), true, false),
            GateVerdict::Serve
        );
        assert_eq!(
            a.gate(&msg(ChannelKind::Channel, Some("U2"), true), true, false),
            GateVerdict::Drop("drop-bot-not-allowed")
        );
        assert_eq!(
            a.gate(&msg(ChannelKind::Channel, None, true), true, false),
            GateVerdict::Drop("drop-bot-not-allowed")
        );
        // An allow-bot bot passes only when mentioned (or in an active thread)
        let allowed =
            Access::from_str(r#"{"owner":"U1","allowedBots":["B7"],"routes":{}}"#).unwrap();
        let mut b = msg(ChannelKind::Channel, Some("U9"), true);
        b.bot_id = Some("B7".into());
        assert_eq!(allowed.gate(&b, true, false), GateVerdict::Serve);
        assert_eq!(
            allowed.gate(&b, false, false),
            GateVerdict::Drop("require-mention-unmet")
        );
        // A bot's DM is always dropped
        let mut dm_bot = msg(ChannelKind::Dm, Some("U9"), true);
        dm_bot.bot_id = Some("B7".into());
        assert_eq!(
            allowed.gate(&dm_bot, true, false),
            GateVerdict::Drop("bot-dm-blocked")
        );
    }

    #[test]
    fn gate_serves_owner_dm() {
        let v = access_with_route().gate(&msg(ChannelKind::Dm, Some("U1"), false), true, false);
        assert_eq!(v, GateVerdict::Serve);
    }

    #[test]
    fn gate_drops_other_user_dm() {
        let v = access_with_route().gate(&msg(ChannelKind::Dm, Some("U2"), false), true, false);
        assert_eq!(v, GateVerdict::Drop("dm-not-owner"));
    }

    /// Getting in on a channel depends only on **a mention or an active thread**.
    /// **Routes are not checked**: the Owner's mention is answered even in an unregistered channel.
    #[test]
    fn gate_needs_a_mention_or_an_active_thread_not_a_route() {
        let a = access_with_route();
        let owner = msg(ChannelKind::Channel, Some("U1"), false);
        assert_eq!(a.gate(&owner, true, false), GateVerdict::Serve, "名指し");
        assert_eq!(
            a.gate(&owner, false, true),
            GateVerdict::Serve,
            "動いているスレッドの続き"
        );
        assert_eq!(
            a.gate(&owner, false, false),
            GateVerdict::Drop("require-mention-unmet"),
            "名指しでもスレッドの続きでもない雑談は流さない"
        );
        // The Owner's mention passes even in an unregistered channel (C9)
        let mut elsewhere = owner.clone();
        elsewhere.channel = "C9".into();
        assert_eq!(a.gate(&elsewhere, true, false), GateVerdict::Serve);
    }

    /// Someone other than the Owner is passed **as context** only inside an active thread.
    #[test]
    fn gate_passes_a_non_owner_as_context_only_inside_an_active_thread() {
        let a = access_with_route();
        let other = msg(ChannelKind::Channel, Some("U2"), false);
        assert_eq!(a.gate(&other, false, true), GateVerdict::Context);
        assert_eq!(
            a.gate(&other, true, false),
            GateVerdict::Drop("drop-not-owner"),
            "名指しされても Owner でなければ動かさない"
        );
    }

    #[test]
    fn gate_is_fail_closed_without_owner() {
        let empty = Access::default();
        assert!(matches!(
            empty.gate(&msg(ChannelKind::Dm, Some("U1"), false), true, false),
            GateVerdict::Drop(_)
        ));
        assert!(matches!(
            empty.gate(&msg(ChannelKind::Dm, None, false), true, false),
            GateVerdict::Drop(_)
        ));
    }

    #[test]
    fn dedup_drops_second_delivery_of_same_event() {
        let mut d = RecentDeliveries::new();
        assert!(!d.seen("C1", "1.1"), "first sighting is new");
        assert!(
            d.seen("C1", "1.1"),
            "same (channel, ts) must be a duplicate"
        );
        assert!(!d.seen("C1", "1.2"));
        assert!(!d.seen("C2", "1.1"));
    }

    #[test]
    fn dedup_evicts_oldest_past_cap() {
        let mut d = RecentDeliveries::new();
        for i in 0..512 {
            assert!(!d.seen("C1", &format!("{i}")));
        }
        assert!(d.seen("C1", "511"), "newest must still be remembered");
        d.seen("C1", "512"); // the 513th → the oldest (0) is pushed out
        assert!(!d.seen("C1", "0"), "oldest must have been evicted");
    }

    #[test]
    fn decide_table() {
        let entry = ThreadEntry::new("C1", "sid-1");
        assert_eq!(Dispatch::decide(None, WorkerState::Absent), Dispatch::SpawnNew);
        assert_eq!(
            Dispatch::decide(Some(&entry), WorkerState::Ready),
            Dispatch::Deliver
        );
        assert_eq!(
            Dispatch::decide(Some(&entry), WorkerState::Starting),
            Dispatch::Queue
        );
        assert_eq!(
            Dispatch::decide(Some(&entry), WorkerState::Absent),
            Dispatch::SpawnResume("sid-1".into())
        );
    }

    #[test]
    fn decide_spawns_new_when_entry_has_no_session() {
        let entry = ThreadEntry::default();
        assert_eq!(
            Dispatch::decide(Some(&entry), WorkerState::Absent),
            Dispatch::SpawnNew
        );
    }

}
