//! Talking to the chat platform. [`Chat`] is what the core asks of it; `chat::slack` implements
//! it. Another platform would sit next to `slack` as `chat::<name>`.
//! The shape of what arrives ([`InboundMsg`] and friends) lives here; `chat::slack` parses into it.

use std::path::Path;
use std::sync::Arc;

pub mod quiet;
pub mod slack;

use async_trait::async_trait;

// ── what arrives from the chat ──

/// Where an incoming message came from.
///
/// DMs and channels **differ in wording and in defaults** (`pwd` is refused in a DM /
/// channels differ in whether a mention is required), so the origin is carried as a type.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, serde::Serialize, serde::Deserialize)]
pub enum ChannelKind {
    Dm,
    #[default]
    Channel,
}

/// One attachment on an incoming message. The input to the prefetch download.
///
/// `name` is the display name shown in the degradation note — the id itself when Slack gives no name.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct InboundFile {
    pub id: String,
    pub name: String,
}

/// The Bridge's vocabulary. Built by slack.rs, also read by worker/endpoints.
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
pub struct InboundMsg {
    pub channel: String,
    pub channel_kind: ChannelKind,
    pub ts: String,
    pub thread_ts: Option<String>,
    pub user: Option<String>,
    pub is_bot: bool,
    /// The bot id Slack attaches. Needed to check whether the sender was allowed with `allow-bot`.
    pub bot_id: Option<String>,
    pub text: String,
    /// Slack's `files[]` (filled in by slack.rs).
    pub files: Vec<InboundFile>,
    /// Result of the prefetch download — local paths that succeeded, and degradation notes for failures.
    /// Filled in by the receive path (main.rs) right before delivery. Queued messages carry it along.
    pub file_paths: Vec<String>,
    pub file_errors: Vec<String>,
    /// Set when this message came from a reaction. The agent gets it as synthesized text (in `text`),
    /// but **a stop emoji on a progress message** is not delivered — it is used to stop the turn.
    pub reaction: Option<Reaction>,
    /// The ts of a message the user **deleted**. When set, this is a deletion signal and
    /// `text` is the instruction to take it back (`deletion_notice`).
    pub deleted_ts: Option<String>,
    /// The ts of a message the user **edited**, and its revision id (for dedup).
    /// When set, `text` is **the new body itself** — the Bridge builds the instruction
    /// (the wording depends on "is this the one being worked on now", which only the Bridge knows).
    pub edited: Option<Edited>,
    /// Set when **a person renamed this thread's session** in Slack. Nothing is delivered to the
    /// agent — the Bridge notes that the name is theirs now and stops renaming it.
    pub session_title: Option<String>,
    /// Set when this came from **an agent in another channel**, not from Slack. The gateway only
    /// makes one after its own checks (a new ask into a channel the bot is in, a follow-up or `end_ask` from
    /// the thread that asked, or a reply going back), so it is not gated, not counted by the loop guard, and never a command.
    pub from_agent: Option<AgentOrigin>,
}

/// The text a person's post is given when it could not be read at all. A marker in the text (not a field)
/// so it survives the gateway handing the event to a machine as Slack's own JSON.
pub const UNREADABLE_POST: &str = "\u{2063}agentgw:unreadable-post";

impl InboundMsg {
    /// A person's post whose words agentgw could not read: the thread is told, the agent is not.
    pub fn is_unreadable(&self) -> bool {
        self.text == UNREADABLE_POST
    }
}

impl AgentOrigin {
    /// The scheduled run this comes from: its own instruction, or what it asks of a thread.
    pub fn run(&self) -> Option<&str> {
        match (&self.scheduled, self.kind) {
            (Some(m), _) => Some(&m.run_id),
            (None, DeliveryKind::Ask | DeliveryKind::Task) => quiet_run(self.channel.as_deref()?),
            _ => None,
        }
    }
}

/// The other end of an exchange between agents.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentOrigin {
    pub channel: Option<String>,
    pub thread_ts: Option<String>,
    pub kind: DeliveryKind,
    pub needs_human: bool,
    /// The Owner's own posts the request linked to, as the gateway fetched them from Slack.
    pub quotes: OwnerQuotes,
    /// The name the gateway gives the asked thread from the request's title, when that is on.
    pub auto_title: Option<AutoTitle>,
    /// Set when a scheduled task sent this (its kind is then [`DeliveryKind::Task`]).
    pub scheduled: Option<ScheduledMark>,
}

/// Which scheduled task sent a delivery, and for which run. Lets the agent tell it from a person's
/// answer, and lets the machine keep only the newest run of a task waiting in a thread's queue.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ScheduledMark {
    /// The task's ID, `S12`.
    pub task_id: String,
    /// The run's ID, `S12-R5`.
    pub run_id: String,
    pub name: String,
    /// The run's due time, as an ISO 8601 moment.
    pub due: String,
    /// Carry on the thread's conversation only: refused (with [`SCHEDULED_NO_RECORD`]) when the
    /// machine has none to carry on.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub resume_only: bool,
    /// The folder a new thread starts in (a task set to run in a machine's folder).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// For a quiet run ([`is_quiet`]) in an existing thread: that thread's `thread_ts`, whose
    /// conversation the run starts from as a copy (`--fork-session`), leaving the thread's own session alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_from: Option<String>,
    /// For a quiet run set to a channel: that channel, whose folder the run works in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder_of: Option<String>,
}

/// Why a scheduled task's run in a thread was refused: no conversation there to carry on.
pub const SCHEDULED_NO_RECORD: &str = "no conversation record in this thread";
/// Why a quiet run failed: the agent's turn ended without writing the result.
pub const SCHEDULED_NO_RESULT: &str = "the run ended without a result";
/// Why a quiet run failed: it stopped at a permission prompt nobody can see.
pub const SCHEDULED_PERMISSION: &str = "stopped at a permission prompt";

/// The channel a quiet run (a scheduled task's run with no Slack thread) is keyed under: `Q` and the
/// run's ID. Slack's own IDs never contain `-`, so this can never be a real conversation.
pub fn quiet_channel(run_id: &str) -> String {
    format!("Q{run_id}")
}

/// A timestamp shaped like Slack's for something that was never posted (a quiet run's thread and
/// posts), unique within this process: the time, and a counter in the fraction.
pub fn made_up_ts(now_ms: u64) -> String {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % 1_000_000;
    format!("{}.{n:06}", now_ms / 1000)
}

/// Whether `channel` is a quiet run's ([`quiet_channel`]): nothing for it goes to Slack.
pub fn is_quiet(channel: &str) -> bool {
    channel.starts_with('Q') && channel.contains('-')
}

/// The run ID behind a quiet run's channel ([`quiet_channel`]), or `None` for a real conversation.
pub fn quiet_run(channel: &str) -> Option<&str> {
    channel.strip_prefix('Q').filter(|_| is_quiet(channel))
}

/// A thread name the gateway made from a request's title (`ask_channel`), for the machine to give
/// the thread **only if it has no name yet** and no person named it. `apply: false` is the
/// "observe" setting: the machine only logs the name it would have given.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AutoTitle {
    pub name: String,
    pub apply: bool,
}

/// The Owner's posts a request between agents linked to, fetched from Slack and author-checked by
/// the gateway. **Only the gateway makes these** — never from the asking agent's words — so the
/// agent that receives the request can tell the Owner's own words from another Claude's.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OwnerQuotes {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verified: Vec<OwnerQuote>,
    /// Links that could not be confirmed as the Owner's (someone else's post, or not found).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unverified: Vec<String>,
}

impl OwnerQuotes {
    pub fn is_empty(&self) -> bool {
        self.verified.is_empty() && self.unverified.is_empty()
    }
}

/// One post by the Owner, with the post just before it in its thread (a short "go ahead" names
/// what it agrees to only through what it answers).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OwnerQuote {
    pub user: String,
    pub channel: String,
    pub ts: String,
    pub permalink: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<QuotedPost>,
}

/// A post shown as context only: whoever wrote it, its words are not the Owner's consent.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct QuotedPost {
    pub user: String,
    pub ts: String,
    pub text: String,
}

/// What one delivery between agents is: a request to the asked thread, or something going back to
/// the asking thread (its reply, or a notice that no reply is coming), or the asking agent ending
/// the asked thread (`end_ask`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryKind {
    Ask,
    Reply,
    Notice,
    /// The asking agent is done with this thread: end its agent the way `exit` does. Its text is
    /// empty when the request was finished (✅), [`END_CANCELED`] when it was given up.
    End,
    /// Work handed to another thread of **the same channel** (a split, `ask_channel` into the asking
    /// agent's own channel). Nothing links the two threads: no reply, notice or close goes back, and
    /// the agent there takes it like a person's message, as a task of its own.
    Task,
}

/// The text of an [`DeliveryKind::End`] delivery whose request was given up, not finished.
/// Carried as text so an older machine still reads the frame (it ends the agent either way).
pub const END_CANCELED: &str = "canceled";

/// One edit. `revision` is Slack's `edited.ts` (marks the same edit being redelivered).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Edited {
    pub ts: String,
    pub revision: String,
    /// The post's text before this edit — to tell an edit that **adds** the mention to a post that
    /// was never taken (it is taken now, as a new post) from one that only rewords it.
    #[serde(default)]
    pub previous_text: String,
}

/// One reaction.
///
/// `item_ts` is the ts of **the message it was put on** — that is how we tell a progress message
/// (a stop emoji on anything else is just a reaction).
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Reaction {
    pub emoji: String,
    pub item_ts: String,
    pub added: bool,
}

/// Reaction names treated as stop (six). `hand` and `raised_hand` are aliases of the same ✋,
/// so either one works. **No colons** — Slack sends reaction names in the form
/// `red_circle` (not the `:red_circle:` of message text).
const STOP_REACTION_NAMES: [&str; 6] = [
    "red_circle",
    "octagonal_sign",
    "black_square_for_stop",
    "hand",
    "raised_hand",
    "x",
];

impl Reaction {
    pub fn is_stop(&self) -> bool {
        self.added && STOP_REACTION_NAMES.contains(&self.emoji.as_str())
    }

    /// Synthesized text handed to the agent. A reaction is a light signal, so a sentence is added
    /// reminding the agent **not to stay silent** (only when added).
    pub fn synthetic_text(&self, reactor: &str, item_text: &str) -> String {
        let truncated: String = if item_text.chars().count() > 280 {
            item_text.chars().take(280).chain(['…']).collect()
        } else {
            item_text.to_string()
        };
        let kind = if self.added { "added" } else { "removed" };
        let verb = if self.added {
            "reacted with"
        } else {
            "removed reaction"
        };
        let hint = if self.added {
            " Do not stay silent: at minimum call the `react` tool to acknowledge (e.g. mirror \
             the emoji, or use 👍/🙏/🤔 as appropriate). Reply with text only if the reaction \
             calls for a substantive response."
        } else {
            ""
        };
        format!(
            "[reaction {kind}] <@{reactor}> {verb} :{}: on your message: {truncated}{hint}",
            self.emoji
        )
    }
}

/// Text telling the agent about an edit.
/// `is_current` = the request being worked on now was rewritten (drop it and do the new one) / otherwise
/// a past request was revised (keep the current work going, handle it once free).
pub fn edit_notice(edited_ts: &str, new_text: &str, had_files: bool, is_current: bool) -> String {
    const SNIPPET_MAX: usize = 1000;
    let trimmed = new_text.trim();
    let content_desc = if trimmed.is_empty() {
        if had_files {
            "It now has no text (a file/attachment only).".to_string()
        } else {
            "Its new text is unavailable.".to_string()
        }
    } else if trimmed.chars().count() > SNIPPET_MAX {
        let head: String = trimmed.chars().take(SNIPPET_MAX).collect();
        format!("The new content is:\n\"\"\"\n{head}… (truncated)\n\"\"\"")
    } else {
        format!("The new content is:\n\"\"\"\n{trimmed}\n\"\"\"")
    };
    let lead = if is_current {
        format!(
            "[message_edited] The user EDITED the message you are CURRENTLY working on \
             (id {edited_ts}) — they changed the request, so your in-progress turn was \
             interrupted. Throw away the work you were doing for the OLD wording and handle the \
             NEW content instead. {content_desc}"
        )
    } else {
        format!(
            "[message_edited] The user EDITED an earlier message (id {edited_ts}) that you had \
             already moved past — they revised that request. Do NOT abandon your current work; \
             once you are free, handle the revised request. {content_desc}"
        )
    };
    format!(
        "{lead}\n\nRespond to the now-edited request as you normally would; if the edit changes \
         nothing you need to do, call no_reply."
    )
}

/// Text telling the agent about a deletion.
/// **Don't let it just reply "it was deleted"** — make it decide: throw away work not yet
/// visible outside, and explain only when side effects have already gone out.
pub fn deletion_notice(deleted_ts: &str, text: &str, had_files: bool) -> String {
    const SNIPPET_MAX: usize = 1000;
    let trimmed = text.trim();
    let content_desc = if trimmed.is_empty() {
        if had_files {
            "It had no text (it was a file/attachment upload).".to_string()
        } else {
            "Its text is unavailable.".to_string()
        }
    } else if trimmed.chars().count() > SNIPPET_MAX {
        let head: String = trimmed.chars().take(SNIPPET_MAX).collect();
        format!("Its content was:\n\"\"\"\n{head}… (truncated)\n\"\"\"")
    } else {
        format!("Its content was:\n\"\"\"\n{trimmed}\n\"\"\"")
    };
    format!(
        "[message_deleted] The user DELETED their own message (id {deleted_ts}). They removed \
         that request from the conversation — handle it as if the message had never been sent. \
         {content_desc}\n\nDecide based on what you have ACTUALLY done for it so far:\n\
         • If you have NOT yet performed any external/irreversible action for it — including the \
         case where you only prepared, computed, or were about to send an answer — then DISCARD \
         that work: call no_reply and output nothing. A not-yet-sent answer is NOT a side-effect; \
         throw it away.\n\
         • Only reply if you ALREADY performed a real external side-effect that the user must know \
         about or that needs reverting (e.g. created/edited a file, ran a command with lasting \
         effects, or already posted a message), in which case briefly explain and/or undo it.\n\
         Never output any text merely stating that the message was deleted."
    )
}

// ── what reads return ──

/// A workspace member as far as deciding whether an agent may invite them: an app or bot, or a person.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct UserBrief {
    pub id: String,
    /// The handle or display name, for saying who it is.
    pub name: String,
    pub is_bot: bool,
    pub deleted: bool,
    /// The zone set in their Slack profile (`Asia/Tokyo`). `None` when Slack did not say.
    pub tz: Option<String>,
}

/// Only what **the event doesn't tell us** about an existing message.
/// Returned by [`Chat::message_at`].
pub struct MessageAt {
    /// The author (may be missing on bot posts).
    pub user: Option<String>,
    /// Posted by a bot.
    pub is_bot: bool,
    /// Root of the thread it belongs to. Its own ts if it is not a reply.
    pub thread_ts: String,
}

/// One line of history/replies.
#[derive(Clone)]
pub struct FetchedMsg {
    pub ts: String,
    pub user: String,
    pub text: String,
    /// Thread root. The parent's ts for a reply, its own ts for a root, None outside a thread.
    pub thread_ts: Option<String>,
}

impl FetchedMsg {
    /// `[ts] user: text`, oldest first.
    pub fn render_all(msgs: &[FetchedMsg]) -> String {
        let mut rows: Vec<&FetchedMsg> = msgs.iter().collect();
        rows.sort_by(|a, b| a.ts.cmp(&b.ts));
        rows.iter()
            .map(|m| format!("[{}] {}: {}", m.ts, m.user, m.text))
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// What the core asks of the chat platform: post, edit, react, read. Implemented by
/// `chat::slack::Api`; the methods still speak Slack's terms (`ts`, `thread_ts`).
/// What a thread's agent session shows in Slack.
///
/// **Waiting is its own state, not a kind of busy.** A thread held at a question or a tool
/// approval is not working — it cannot move until a person does something — and Slack has a
/// state for exactly that (`suspended`: "the agent needs user clarification or a tool
/// approval"). It shows as an attention mark in the sidebar, so the threads waiting on someone
/// can be found without opening each channel; left as busy they spun like every working thread.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Presence {
    Idle,
    Working,
    Waiting,
    /// The agent ended (`exit`, `done`, `end_ask`, `end_session`): "the agent has closed the session
    /// and will no longer respond on it" (Slack's reference). A later message in the thread starts
    /// a new agent, whose first turn sets the session busy again.
    Closed,
}

impl Presence {
    /// For the log line.
    pub fn word(self) -> &'static str {
        match self {
            Presence::Idle => "idle",
            Presence::Working => "busy",
            Presence::Waiting => "waiting",
            Presence::Closed => "closed",
        }
    }
}

/// What Slack says a channel is now ([`Chat::channel_state`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelState {
    Open { private: bool },
    Archived,
    /// Deleted: Slack answers `channel_not_found`.
    Gone,
    /// The read failed (network, token): says nothing about the channel.
    Unknown,
}

#[async_trait]
pub trait Chat: Send + Sync + 'static {
    async fn post_message(
        &self,
        channel: &str,
        text: &str,
        thread_ts: Option<&str>,
    ) -> Result<String, String>;
    async fn post_message_no_unfurl(
        &self,
        channel: &str,
        text: &str,
        thread_ts: Option<&str>,
    ) -> Result<String, String>;
    async fn post_markdown(
        &self,
        channel: &str,
        text: &str,
        thread_ts: Option<&str>,
    ) -> Result<String, String>;
    /// Post a body the caller has already laid out as blocks. `text` is the notification
    /// fallback — a blocks-only post gives an empty notification, so it is never dropped.
    async fn post_blocks(
        &self,
        channel: &str,
        text: &str,
        blocks: serde_json::Value,
        thread_ts: Option<&str>,
    ) -> Result<String, String>;
    async fn update_message(&self, channel: &str, ts: &str, text: &str) -> Result<(), String>;
    async fn update_markdown(&self, channel: &str, ts: &str, text: &str) -> Result<(), String>;
    async fn update_blocks(
        &self,
        channel: &str,
        ts: &str,
        text: &str,
        blocks: serde_json::Value,
    ) -> Result<(), String>;
    async fn delete_message(&self, channel: &str, ts: &str) -> Result<(), String>;
    async fn add_reaction(&self, channel: &str, ts: &str, emoji: &str) -> Result<(), String>;
    async fn remove_reaction(&self, channel: &str, ts: &str, emoji: &str) -> Result<(), String>;
    /// Marks a delivered message as received: drops the ack and ⟳, adds 🤖. Best-effort.
    async fn flip_to_received(&self, channel: &str, message_ts: &str, ack: &str);
    async fn post_perm_prompt(
        &self,
        channel: &str,
        thread_ts: &str,
        req_id: &str,
        tool_name: &str,
        tool_input: &serde_json::Value,
    ) -> Result<String, String>;
    /// The question tool's questions as a form: radio buttons or checkboxes per question, a
    /// text box for their own words, and one Submit. Returns the post's ts.
    async fn post_questions(
        &self,
        channel: &str,
        thread_ts: &str,
        req_id: &str,
        questions: &[crate::agent::Question],
    ) -> Result<String, String>;
    /// An MCP server's confirmation as a form: its fields, and buttons to send, decline or cancel.
    /// Returns the post's ts.
    async fn post_confirmation(
        &self,
        channel: &str,
        thread_ts: &str,
        req_id: &str,
        c: &crate::agent::confirmation::Confirmation,
    ) -> Result<String, String>;
    /// Block Kit prompt offering a modal's rows as buttons, so the dialog holding the agent can
    /// be answered from the thread. Returns the post's ts.
    async fn post_dialog_prompt(
        &self,
        channel: &str,
        thread_ts: &str,
        req_id: &str,
        dialog: &crate::agent::Dialog,
    ) -> Result<String, String>;
    async fn open_dm(&self, user_id: &str) -> Result<String, String>;
    async fn history(&self, channel: &str, limit: u16) -> Result<Vec<FetchedMsg>, String>;
    async fn replies(
        &self,
        channel: &str,
        thread_ts: &str,
        limit: u16,
    ) -> Result<Vec<FetchedMsg>, String>;
    /// How many posts in the thread `thread_ts` came after the one at `after_ts` (counted up to `limit`).
    async fn newer_in_thread(&self, channel: &str, thread_ts: &str, after_ts: &str, limit: u16) -> Result<usize, String>;
    /// Every post of a thread, oldest first, to its end (one page of 1000 unless the chat pages further).
    async fn thread_posts(&self, channel: &str, thread_ts: &str) -> Result<Vec<FetchedMsg>, String> {
        self.replies(channel, thread_ts, 1000).await
    }
    async fn parent_thread_of(&self, channel: &str, ts: &str) -> Option<String>;
    async fn message_at(&self, channel: &str, ts: &str) -> Option<MessageAt>;
    async fn thread_root_gone(&self, channel: &str, thread_ts: &str) -> bool;
    async fn get_permalink(&self, channel: &str, ts: &str) -> Result<String, String>;
    /// Whether there is a message at `ts` that a link can open. Never from memory. `None` = could not tell.
    async fn has_message(&self, channel: &str, ts: &str) -> Option<bool>;
    /// Show `view` (`{type: home, blocks, …}`) to `user` as the bot's Home.
    async fn publish_home(&self, user: &str, view: serde_json::Value) -> Result<(), String>;
    async fn channel_display_name(&self, channel: &str) -> Option<String>;
    /// A channel's (name, topic, purpose), for agents choosing where to ask.
    async fn channel_info(&self, channel: &str) -> Result<(String, String, String), String>;
    /// What Slack says a channel is now: open (and whether private), archived, or gone (deleted).
    async fn channel_state(&self, channel: &str) -> ChannelState;
    /// Whether `user` is in the channel. `None` = could not tell.
    async fn channel_has_member(&self, channel: &str, user: &str) -> Option<bool>;
    /// Replace a channel's topic (`conversations.setTopic`). An empty string clears it.
    async fn set_channel_topic(&self, channel: &str, topic: &str) -> Result<(), String>;
    /// Replace a channel's purpose, Slack's "description" (`conversations.setPurpose`). An empty string clears it.
    async fn set_channel_purpose(&self, channel: &str, purpose: &str) -> Result<(), String>;
    /// Delete the bot's own "set the channel topic / description" lines among a channel's newest few
    /// messages — Slack posts one for every change. Returns how many went.
    async fn delete_change_notices(&self, channel: &str) -> Result<usize, String>;
    /// Create a public channel (`conversations.create`); the bot that creates it is in it. Returns its ID.
    async fn create_channel(&self, name: &str) -> Result<String, String>;
    /// Put the bot into a public channel (`conversations.join`). Joining one it is already in is fine.
    async fn join_channel(&self, channel: &str) -> Result<(), String>;
    /// Add one member to a channel the bot is in (`conversations.invite`).
    async fn invite_to_channel(&self, channel: &str, user: &str) -> Result<(), String>;
    /// One member by ID (`users.info`).
    async fn user_brief(&self, user: &str) -> Result<UserBrief, String>;
    /// The members (not deleted) whose handle, display name or real name is `name`, ignoring case (`users.list`).
    async fn find_users(&self, name: &str) -> Result<Vec<UserBrief>, String>;
    /// Every channel the bot is a member of, as (id, name). The gateway needs it for `status`: a channel
    /// nobody was assigned is **its own**, and until someone types in it there is nothing else to learn it from.
    async fn bot_channels(&self) -> Result<Vec<(String, String)>, String>;
    /// Whether the bot is a member of `channel` (one `conversations.info`, not the whole list).
    async fn is_member(&self, channel: &str) -> Result<bool, String>;
    /// Whether Slack says `channel` is **gone** (`channel_not_found`: deleted, or a private channel the bot
    /// was taken out of). An archived channel is still there, and an error that is not this answer —
    /// the network, a token — is not proof of anything, so both are `false`.
    async fn channel_gone(&self, channel: &str) -> bool;
    async fn user_display_name(&self, user: &str) -> Option<String>;
    async fn auth_test(&self) -> Result<(String, Option<String>), String>;
    async fn resolve_bot_id(&self, user_id: &str) -> Result<Option<String>, String>;
    async fn file_info(&self, file_id: &str) -> Result<(String, String, u64), String>;
    async fn download_to(&self, url: &str, dest: &Path) -> Result<(), String>;
    /// file_id → the local path it was saved to under `state_dir/inbox`.
    async fn download_attachment(&self, file_id: &str, state_dir: &Path)
    -> Result<String, String>;
    /// Returns the uploaded file's id.
    async fn upload_file(
        &self,
        channel: &str,
        thread_ts: Option<&str>,
        path: &Path,
    ) -> Result<String, String>;
    /// What the thread's session shows: working, waiting on a person, or idle. Slack draws it —
    /// a working line and a stop button, an attention mark in the sidebar, or nothing.
    async fn set_presence(
        &self,
        channel: &str,
        thread_ts: &str,
        presence: Presence,
    ) -> Result<(), String>;
    /// Name a thread's session — what the `Agents & tools` sidebar lists. Only the agent names a
    /// thread: it knows what the conversation is about, and when that moves on.
    async fn rename_session(
        &self,
        channel: &str,
        thread_ts: &str,
        title: &str,
    ) -> Result<(), String>;
}

pub type ChatRef = Arc<dyn Chat>;

/// `{channel}:{thread_ts}`.
///
/// **Not used as a log directory name as-is** — dropping `:` and `.` is
/// [`LogCtx::sanitized_key`](crate::log::LogCtx::sanitized_key)'s job.
#[derive(
    Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, serde::Serialize, serde::Deserialize,
)]
pub struct ThreadKey(String);

impl ThreadKey {
    pub fn new(channel: &str, thread_ts: &str) -> Self {
        ThreadKey(format!("{channel}:{thread_ts}"))
    }

    /// From an existing string (from threads.json / logs / hook payloads).
    pub fn parse(raw: &str) -> Self {
        ThreadKey(raw.to_string())
    }

    /// Splits at the first `:`. With no `:`, it is a channel-only key.
    pub fn split(&self) -> (String, Option<String>) {
        match self.0.split_once(':') {
            Some((ch, ts)) => (ch.to_string(), Some(ts.to_string())),
            None => (self.0.clone(), None),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for ThreadKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// Compare against a literal (reads better in log lines and tests).
impl PartialEq<&str> for ThreadKey {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    /// Every Slack call, in order: `"post C1 1.0 hello"` / `"react C1 1.1 eyes"` / ...
    ///
    /// Markdown goes on record as `post_md` / `update_md` so a test can tell it from mrkdwn.
    #[derive(Default)]
    pub struct FakeChat {
        pub calls: Mutex<Vec<String>>,
        next_ts: AtomicU64,
        /// What `history` and `replies` answer.
        pub msgs: Vec<FetchedMsg>,
        /// Every recorded call fails (after being recorded).
        pub fail: bool,
        /// Only `replies` fails.
        pub replies_fail: bool,
        /// Message ts Slack has no link for (`get_permalink` answers `message_not_found`).
        pub no_link: Mutex<Vec<String>>,
        /// The size `file_info` reports.
        pub file_size: u64,
        /// What `bot_channels` answers: (id, name).
        pub channels: Vec<(String, String)>,
        /// How long `channel_info` takes.
        pub info_delay_ms: u64,
        /// How long `update_message` takes (it is recorded when it is done).
        pub update_delay_ms: u64,
        /// Topics and purposes set through the fake: channel → (topic, purpose). `channel_info` answers these.
        pub set_info: Mutex<std::collections::HashMap<String, (Option<String>, Option<String>)>>,
        /// Channels `channel_gone` says are gone.
        pub gone: Vec<String>,
        /// Channels `channel_state` says are archived.
        pub archived: Vec<String>,
        /// Channels `channel_state` says are private.
        pub private: Vec<String>,
        /// Channels `channel_has_member` says nobody but the bot is in.
        pub no_members: Vec<String>,
        /// Thread roots `thread_root_gone` says were deleted.
        pub gone_roots: Mutex<Vec<String>>,
        /// The workspace's members, for `user_brief` and `find_users`.
        pub users: Vec<UserBrief>,
        /// No thread has a session yet: `rename_session` answers `not_authorized` until a status
        /// is set (that is what makes a session in Slack).
        pub sessionless: std::sync::atomic::AtomicBool,
        /// `rename_session` answers `invalid_name`.
        pub rename_refused: std::sync::atomic::AtomicBool,
    }

    impl FakeChat {
        /// A fake that answers `bot_channels` with these (id, name) pairs.
        pub fn in_channels(pairs: &[(&str, &str)]) -> FakeChat {
            FakeChat {
                channels: pairs
                    .iter()
                    .map(|(id, name)| (id.to_string(), name.to_string()))
                    .collect(),
                ..Default::default()
            }
        }


        /// A fake whose thread root is **alive** (the normal state, where replies are not suppressed).
        pub fn with_live_root() -> FakeChat {
            let mut api = FakeChat::default();
            api.msgs = vec![FetchedMsg {
                ts: "1.0".into(),
                user: "U1".into(),
                text: "root".into(),
                thread_ts: None,
            }];
            api
        }

        /// A fake where every call returns Err.
        pub fn failing() -> FakeChat {
            let mut api = FakeChat::default();
            api.fail = true;
            api
        }

        pub fn calls(&self) -> Vec<String> {
            self.calls.lock().unwrap().clone()
        }
        fn record(&self, s: String) -> Result<(), String> {
            self.calls.lock().unwrap().push(s);
            if self.fail {
                Err("slack said no".into())
            } else {
                Ok(())
            }
        }
        fn ts(&self) -> String {
            format!("9.{}", self.next_ts.fetch_add(1, Ordering::SeqCst))
        }
    }

    #[async_trait]
    impl Chat for FakeChat {
        async fn post_message(&self, c: &str, t: &str, th: Option<&str>) -> Result<String, String> {
            self.record(format!("post {c} {} {t}", th.unwrap_or("-")))?;
            Ok(self.ts())
        }
        async fn post_message_no_unfurl(
            &self,
            c: &str,
            t: &str,
            th: Option<&str>,
        ) -> Result<String, String> {
            self.post_message(c, t, th).await
        }
        async fn post_markdown(&self, c: &str, t: &str, th: Option<&str>) -> Result<String, String> {
            self.record(format!("post_md {c} {} {t}", th.unwrap_or("-")))?;
            Ok(self.ts())
        }
        async fn post_blocks(
            &self,
            c: &str,
            t: &str,
            blocks: serde_json::Value,
            th: Option<&str>,
        ) -> Result<String, String> {
            self.record(format!("post_blocks {c} {} {t} {blocks}", th.unwrap_or("-")))?;
            Ok(self.ts())
        }
        async fn update_message(&self, c: &str, ts: &str, t: &str) -> Result<(), String> {
            if self.update_delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(self.update_delay_ms)).await;
            }
            self.record(format!("update {c} {ts} {t}"))
        }
        async fn update_markdown(&self, c: &str, ts: &str, t: &str) -> Result<(), String> {
            self.record(format!("update_md {c} {ts} {t}"))
        }
        async fn update_blocks(
            &self,
            c: &str,
            ts: &str,
            t: &str,
            blocks: serde_json::Value,
        ) -> Result<(), String> {
            self.record(format!("update_blocks {c} {ts} {t} {blocks}"))
        }
        async fn delete_message(&self, c: &str, ts: &str) -> Result<(), String> {
            self.record(format!("delete {c} {ts}"))
        }
        async fn add_reaction(&self, c: &str, ts: &str, e: &str) -> Result<(), String> {
            self.record(format!("react {c} {ts} {e}"))
        }
        async fn remove_reaction(&self, c: &str, ts: &str, e: &str) -> Result<(), String> {
            self.record(format!("unreact {c} {ts} {e}"))
        }
        async fn flip_to_received(&self, c: &str, ts: &str, _ack: &str) {
            let _ = self.record(format!("received {c} {ts}"));
        }
        async fn post_perm_prompt(
            &self,
            c: &str,
            th: &str,
            id: &str,
            tool: &str,
            _i: &serde_json::Value,
        ) -> Result<String, String> {
            self.record(format!("perm {c} {th} {id} {tool}"))?;
            Ok(self.ts())
        }
        async fn post_questions(
            &self,
            c: &str,
            th: &str,
            id: &str,
            qs: &[crate::agent::Question],
        ) -> Result<String, String> {
            let titles: Vec<&str> = qs.iter().map(|q| q.title.as_str()).collect();
            self.record(format!("questions {c} {th} {id} [{}]", titles.join(" | ")))?;
            Ok(self.ts())
        }
        async fn post_confirmation(
            &self,
            c: &str,
            th: &str,
            id: &str,
            f: &crate::agent::confirmation::Confirmation,
        ) -> Result<String, String> {
            let keys: Vec<&str> = f.fields.iter().map(|f| f.key.as_str()).collect();
            let call = f.call.as_ref().map(|(t, g)| format!(" {t} {g}")).unwrap_or_default();
            self.record(format!("confirm {c} {th} {id} {} [{}]{call}", f.server, keys.join(" | ")))?;
            Ok(self.ts())
        }
        async fn post_dialog_prompt(
            &self,
            c: &str,
            th: &str,
            id: &str,
            d: &crate::agent::Dialog,
        ) -> Result<String, String> {
            // What the rows say under them, when anything (a test reads the account note here)
            let notes: Vec<&str> = d.details.iter().map(String::as_str).filter(|x| !x.is_empty()).collect();
            let notes = if notes.is_empty() { String::new() } else { format!(" notes: {}", notes.join(" | ")) };
            self.record(format!("dialog {c} {th} {id} {} [{}]{notes}", d.title, d.options.join(" | ")))?;
            Ok(self.ts())
        }
        async fn open_dm(&self, u: &str) -> Result<String, String> {
            Ok(format!("D-{u}"))
        }
        async fn history(&self, _c: &str, _l: u16) -> Result<Vec<FetchedMsg>, String> {
            if self.fail {
                return Err("slack said no".into());
            }
            Ok(self.msgs.clone())
        }
        async fn replies(&self, _c: &str, _t: &str, _l: u16) -> Result<Vec<FetchedMsg>, String> {
            if self.fail || self.replies_fail {
                return Err("channel_not_found".into());
            }
            Ok(self.msgs.clone())
        }
        async fn newer_in_thread(&self, c: &str, t: &str, after: &str, _l: u16) -> Result<usize, String> {
            self.record(format!("newer {c} {t} {after}"))?;
            let after: f64 = after.parse().unwrap_or(0.0);
            Ok(self.msgs.iter().filter(|m| m.ts.parse::<f64>().unwrap_or(0.0) > after).count())
        }
        async fn parent_thread_of(&self, _c: &str, _t: &str) -> Option<String> {
            None
        }
        async fn message_at(&self, _c: &str, _t: &str) -> Option<MessageAt> {
            None
        }
        async fn thread_root_gone(&self, c: &str, t: &str) -> bool {
            let gone = self.gone_roots.lock().unwrap().iter().any(|g| g == t);
            if gone {
                let _ = self.record(format!("thread_root_gone {c} {t}"));
            }
            gone
        }
        async fn bot_channels(&self) -> Result<Vec<(String, String)>, String> {
            self.record("bot_channels".to_string())?;
            Ok(self.channels.clone())
        }
        async fn publish_home(&self, user: &str, view: serde_json::Value) -> Result<(), String> {
            self.record(format!("home {user} {view}"))
        }
        async fn get_permalink(&self, c: &str, ts: &str) -> Result<String, String> {
            self.record(format!("permalink {c} {ts}"))?;
            if self.no_link.lock().unwrap().iter().any(|t| t == ts) {
                return Err("Slack API error: message_not_found".into());
            }
            Ok(format!("https://slack/{c}/{ts}"))
        }
        async fn has_message(&self, c: &str, ts: &str) -> Option<bool> {
            self.record(format!("has_message {c} {ts}")).ok()?;
            Some(!self.no_link.lock().unwrap().iter().any(|t| t == ts))
        }
        async fn is_member(&self, c: &str) -> Result<bool, String> {
            self.record(format!("is_member {c}"))?;
            Ok(self.channels.iter().any(|(id, _)| id == c))
        }
        async fn channel_gone(&self, c: &str) -> bool {
            let _ = self.record(format!("channel_gone {c}"));
            self.gone.iter().any(|g| g == c)
        }
        async fn channel_info(&self, c: &str) -> Result<(String, String, String), String> {
            if self.info_delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(self.info_delay_ms)).await;
            }
            let name = self.channels.iter().find(|(id, _)| id == c).map(|(_, n)| n.clone()).unwrap_or_default();
            let (topic, purpose) = self.set_info.lock().unwrap().get(c).cloned().unwrap_or_default();
            Ok((
                name,
                topic.unwrap_or_else(|| format!("topic of {c}")),
                purpose.unwrap_or_else(|| format!("purpose of {c}")),
            ))
        }
        async fn channel_state(&self, c: &str) -> super::ChannelState {
            if self.gone.iter().any(|g| g == c) {
                super::ChannelState::Gone
            } else if self.archived.iter().any(|a| a == c) {
                super::ChannelState::Archived
            } else {
                super::ChannelState::Open { private: self.private.iter().any(|p| p == c) }
            }
        }
        async fn channel_has_member(&self, c: &str, _user: &str) -> Option<bool> {
            Some(!self.no_members.iter().any(|n| n == c))
        }
        async fn set_channel_topic(&self, c: &str, topic: &str) -> Result<(), String> {
            self.record(format!("set_topic {c} {topic}"))?;
            self.set_info.lock().unwrap().entry(c.to_string()).or_default().0 = Some(topic.to_string());
            Ok(())
        }
        async fn set_channel_purpose(&self, c: &str, purpose: &str) -> Result<(), String> {
            self.record(format!("set_purpose {c} {purpose}"))?;
            self.set_info.lock().unwrap().entry(c.to_string()).or_default().1 = Some(purpose.to_string());
            Ok(())
        }
        async fn delete_change_notices(&self, c: &str) -> Result<usize, String> {
            self.record(format!("delete_change_notices {c}"))?;
            Ok(1)
        }
        async fn create_channel(&self, name: &str) -> Result<String, String> {
            self.record(format!("create_channel {name}"))?;
            Ok(format!("CNEW_{name}"))
        }
        async fn join_channel(&self, c: &str) -> Result<(), String> {
            self.record(format!("join_channel {c}"))?;
            Ok(())
        }
        async fn invite_to_channel(&self, c: &str, u: &str) -> Result<(), String> {
            self.record(format!("invite {c} {u}"))?;
            Ok(())
        }
        async fn user_brief(&self, u: &str) -> Result<UserBrief, String> {
            self.users.iter().find(|b| b.id == u).cloned().ok_or_else(|| "user_not_found".to_string())
        }
        async fn find_users(&self, name: &str) -> Result<Vec<UserBrief>, String> {
            Ok(self.users.iter().filter(|b| !b.deleted && b.name.eq_ignore_ascii_case(name)).cloned().collect())
        }
        async fn channel_display_name(&self, c: &str) -> Option<String> {
            self.record(format!("channel_name {c}")).ok()?;
            Some(format!("#{c}"))
        }
        async fn user_display_name(&self, u: &str) -> Option<String> {
            Some(u.to_string())
        }
        async fn auth_test(&self) -> Result<(String, Option<String>), String> {
            Ok(("U_BOT".into(), Some("agentgw".into())))
        }
        /// `UB…` is a bot (→ `B…`); anyone else is a person.
        async fn resolve_bot_id(&self, u: &str) -> Result<Option<String>, String> {
            self.record(format!("bot_id {u}"))?;
            Ok(u.strip_prefix("UB").map(|rest| format!("B{rest}")))
        }
        async fn file_info(&self, _f: &str) -> Result<(String, String, u64), String> {
            Ok(("https://slack/f".into(), "shot.png".into(), self.file_size))
        }
        async fn download_to(&self, _u: &str, _d: &Path) -> Result<(), String> {
            Err("no files in fake".into())
        }
        async fn download_attachment(&self, _f: &str, _d: &Path) -> Result<String, String> {
            Err("no files in fake".into())
        }
        /// Fails like the real one when the file can't be read.
        async fn upload_file(&self, c: &str, th: Option<&str>, p: &Path) -> Result<String, String> {
            std::fs::metadata(p).map_err(|e| format!("read {}: {e}", p.display()))?;
            self.record(format!("upload {c} {} {}", th.unwrap_or("-"), p.display()))?;
            Ok(format!("F_{}", p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()))
        }
        async fn set_presence(&self, c: &str, th: &str, p: Presence) -> Result<(), String> {
            self.sessionless.store(false, Ordering::SeqCst);
            self.record(format!("status {c} {th} {}", p.word()))
        }
        async fn rename_session(&self, c: &str, th: &str, title: &str) -> Result<(), String> {
            self.record(format!("rename {c} {th} {title}"))?;
            if self.sessionless.load(Ordering::SeqCst) {
                return Err("Slack API error: not_authorized".into());
            }
            if self.rename_refused.load(Ordering::SeqCst) {
                return Err("Slack API error: invalid_name\nBody: '{}'".into());
            }
            Ok(())
        }
    }

}

#[cfg(test)]
mod tests {
    use super::*;

    /// Only an **added** stop emoji means stop. The synthesized text keeps its original wording.
    #[test]
    fn a_stop_reaction_is_only_a_stop_when_added() {
        let r = |emoji: &str, added: bool| Reaction {
            emoji: emoji.into(),
            item_ts: "1.1".into(),
            added,
        };
        assert!(r("red_circle", true).is_stop());
        assert!(r("raised_hand", true).is_stop(), "hand の別名も通す");
        assert!(!r("red_circle", false).is_stop(), "外したのは停止ではない");
        assert!(!r("eyes", true).is_stop());

        let added = r("tada", true).synthetic_text("U1", "done");
        assert!(
            added.starts_with("[reaction added] <@U1> reacted with :tada: on your message: done"),
            "{added}"
        );
        assert!(added.contains("Do not stay silent"));
        let removed = r("tada", false).synthetic_text("U1", "done");
        assert!(
            removed.starts_with(
                "[reaction removed] <@U1> removed reaction :tada: on your message: done"
            ),
            "{removed}"
        );
        assert!(
            !removed.contains("Do not stay silent"),
            "外した側は促さない"
        );
        // Long bodies are cut at 280 characters
        let long = r("eyes", true).synthetic_text("U1", &"あ".repeat(400));
        assert!(long.contains(&format!("{}…", "あ".repeat(280))));
    }

    /// The edit text depends on "is it being worked on now". If so, drop the old work;
    /// if it is a past request, keep doing the current work.
    #[test]
    fn an_edit_tells_the_worker_to_redo_only_when_it_is_the_current_work() {
        let now = edit_notice("1.2", "こっちでお願い", false, true);
        assert!(now.contains("the message you are CURRENTLY working on (id 1.2)"));
        assert!(now.contains("Throw away the work you were doing for the OLD wording"));
        assert!(now.contains("The new content is:\n\"\"\"\nこっちでお願い\n\"\"\""));

        let past = edit_notice("1.2", "こっちでお願い", false, false);
        assert!(past.contains("EDITED an earlier message (id 1.2)"));
        assert!(past.contains("Do NOT abandon your current work"));
        // Both end the same way — stay silent if nothing changes
        for n in [&now, &past] {
            assert!(n.ends_with("if the edit changes nothing you need to do, call no_reply."));
        }
        // An edit that empties the body is worded differently for attachments-only vs unreadable
        assert!(edit_notice("1.2", "", true, true).contains("a file/attachment only"));
        assert!(edit_notice("1.2", "", false, true).contains("Its new text is unavailable."));
        assert!(edit_notice("1.2", &"あ".repeat(1500), false, true).contains("… (truncated)"));
    }

    #[test]
    fn thread_key_roundtrip() {
        assert_eq!(ThreadKey::new("C0AAA", "123.456").as_str(), "C0AAA:123.456");
        assert_eq!(
            ThreadKey::parse("C0AAA:123.456").split(),
            ("C0AAA".into(), Some("123.456".into()))
        );
        assert_eq!(ThreadKey::parse("C0AAA").split(), ("C0AAA".into(), None));
        assert_eq!(
            ThreadKey::parse("C0AAA:1:2").split(),
            ("C0AAA".into(), Some("1:2".into()))
        ); // split at the first ':'
    }
}
