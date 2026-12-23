//! The MCP server agents use to talk to Slack. **Shared by all agents** —
//! it's not a claude-only tool, so it doesn't live under `agent/`.
//!
//! **Must be stateless** — rmcp streamable http's `stateful_mode` defaults to true, and its
//! session table lives in memory, so a Bridge restart kills MCP for every surviving agent
//! ("can hear but can't speak").
//!
//! The six tools' names, schemas and descriptions are kept **identical** to the original connector.
//! The anti-narration wording is a behavior contract: don't shorten or paraphrase it.

use crate::agent::HookEvent;
use crate::log::LogCtx;
use crate::state_dir::StateDir;
use axum::{Router, http::StatusCode};
use rmcp::{
    ErrorData as McpError, RoleServer, ServerHandler,
    model::{
        CallToolRequestParam, CallToolResult, Content, InitializeRequestParam, InitializeResult,
        ListToolsResult, PaginatedRequestParam, ServerCapabilities, ServerInfo, Tool,
    },
    service::RequestContext,
    transport::streamable_http_server::{
        StreamableHttpServerConfig, StreamableHttpService, session::local::LocalSessionManager,
    },
};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::mpsc;

/// Executes agents' MCP tool calls. The real implementation is `slack::ToolExec`.
pub trait ToolExecutor: Send + Sync + 'static {
    fn execute(
        &self,
        session_id: String,
        tool: String,
        args: serde_json::Value,
    ) -> std::pin::Pin<Box<dyn Future<Output = Result<String, String>> + Send>>;
}

/// `reply`'s `owner_todo`.
pub const OWNER_TODO_DESCRIPTION: &str = "Set true when this post leaves the Owner something to do: to answer a question, make a decision or a choice, check something (finished work they should look at included), or do something themselves (an operation, a setting, pasting something in). Not for progress or news that needs nothing from the Owner. The post itself then goes into the Owner's Slack To-do list, and is checked off when the Owner writes in this thread after it, or the thread ends. A thread keeps only one To-do: when this post goes in, the earlier To-dos agentgw added in this thread are checked off. So start this post with every request to the Owner in this thread that is still open, not only the new one. needs_human alone does not put it there: when the Owner must answer or act, pass both. Not for Claude Code's own permission checks (the ones with buttons). Works only in the channels where Owner To-dos are on, and only in a thread no other channel's Claude asked for: in an asked thread, report what the Owner must do to the Claude that asked (needs_human), and that thread adds the To-do. The result says whether the post went in: when it did not, the Owner has not been reminded.";

/// The MCP endpoint: tool definitions, and writing the config file handed to agents.
pub struct Mcp;

impl Mcp {
    /// The MCP tool definitions. The first six are ported faithfully from the original connector (names,
    /// schemas and descriptions). The anti-narration wording is a behavior contract — don't shorten or paraphrase it.
    pub fn tool_definitions() -> Vec<serde_json::Value> {
        vec![
            serde_json::json!({
                "name": "reply",
                "description": "Reply on Slack. Pass channel_id (the conversation from the inbound event). Use thread_ts for threading. Pass files (absolute paths) for attachments. `text` is standard Markdown by default — write **bold**, lists and ```lang code fences normally. Do not write tables on Slack unless the person asked for one: compare things under bold headings with bullet lists. Do NOT narrate this tool: never write \"I should use reply\" / \"I have reply\" / \"I will reply\" / \"I replied\" or any similar preamble. Do NOT output any text after calling reply — the tool call is the entire turn.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "channel_id": { "type": "string", "description": "Channel or DM ID (C.../D.../G...)" },
                        "text": { "type": "string", "description": "Message text. Standard Markdown by default — see `markdown`." },
                        "markdown": { "type": "boolean", "description": "Defaults to TRUE: `text` is read as standard Markdown, so headings (##), task lists and fenced code blocks with language all render (tables do too, but write one only when the person asked for a table). Slack mentions (<@U…>), channel links (<#C…>) and :emoji: still work. Set FALSE only to fall back to Slack mrkdwn — the legacy dialect where bold is *single asterisks* and there is no table syntax." },
                        "thread_ts": { "type": "string", "description": "Thread timestamp for threaded replies" },
                        "needs_human": { "type": "boolean", "description": "Set true when a person must decide or act before the work can continue. The thread that asked you is notified." },
                        "kind": { "type": "string", "enum": ["progress", "question", "done"], "description": "For a reply to a request from another channel's Claude: what this reply is. progress = work under way, nothing for that Claude to do (it is posted in its thread but may not wake it); question = that Claude must answer before you can go on; done = the result (the default when left out). needs_human always reaches it. In a thread with a person, pass question when you need their words to go on: Slack then marks the thread as waiting for them." },
                        "owner_todo": { "type": "boolean", "description": OWNER_TODO_DESCRIPTION },
                        "holds_done": { "type": "string", "enum": ["ends", "did_it"], "description": "Only for the reply to a person's \"done\" that says what is left instead of ending the thread. did_it: something left is theirs to do, so their next \"done\" means they did it and comes to you. ends: nothing left is theirs to do, so their next \"done\" ends the thread as it is. agentgw adds a line under the reply that tells them." },
                        "files": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Absolute file paths to upload as attachments (max 50MB each)"
                        },
                        "message_ids": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "ALWAYS pass the inbound message_id(s) this reply answers — used for correlation/audit (and to annotate if the user deletes the message). Internal only — does not change where the reply is posted."
                        },
                    },
                    "required": ["channel_id", "text"],
                },
            }),
            serde_json::json!({
                "name": "react",
                "description": "Add an emoji reaction to a Slack message. Do NOT narrate this tool: never write \"I should use react\" / \"I have react\" / \"I will react\" / \"I reacted\" or any similar preamble. Do NOT output any text after calling react — the tool call is the entire turn.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "channel_id": { "type": "string", "description": "Channel or DM ID (C.../D.../G...) the message lives in." },
                        "message_ts": { "type": "string", "description": "Timestamp of the message to react to" },
                        "emoji": { "type": "string", "description": "Emoji name without colons (e.g. \"thumbsup\")" },
                    },
                    "required": ["channel_id", "message_ts", "emoji"],
                },
            }),
            serde_json::json!({
                "name": "no_reply",
                "description": "Record that you are INTENTIONALLY not replying to one or more delivered Slack messages (e.g. a message aimed at someone else, small talk, or already-handled). Posts nothing to Slack — it tells the bridge your silence is deliberate (not a failure). Pass the message_id(s) you are choosing not to answer. Do NOT narrate this tool: never write \"I should use no_reply\" / \"I have no_reply\" / \"I will not reply\" or any similar preamble. Do NOT output any text after calling no_reply — the tool call is the entire turn (any trailing text leaks into Slack as a stray message).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "channel_id": { "type": "string", "description": "Channel or DM ID" },
                        "message_ids": { "type": "array", "items": { "type": "string" }, "description": "The inbound message_id(s) you are intentionally not answering (coverage range — a single no_reply may cover several)." },
                        "reason": { "type": "string", "description": "Optional short reason (e.g. \"aimed at another user\")." },
                        "thread_ts": { "type": "string", "description": "Optional thread timestamp (to clear the thinking indicator)." },
                    },
                    "required": ["channel_id", "message_ids"],
                },
            }),
            serde_json::json!({
                "name": "edit_message",
                "description": "Edit a message the bot previously sent (message_ts). Use for progress updates, OR to deliver your final answer by editing an earlier message instead of posting a new reply. Like reply, `text` is standard Markdown by default.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "channel_id": { "type": "string", "description": "Channel or DM ID (C.../D.../G...) the message to edit lives in." },
                        "message_ts": { "type": "string", "description": "Timestamp of the bot message to edit." },
                        "markdown": { "type": "boolean", "description": "Defaults to TRUE (standard Markdown). Set FALSE for legacy Slack mrkdwn." },
                        "text": { "type": "string", "description": "The message's new full text (it REPLACES the old text, not appended). Standard Markdown by default — see `markdown`." },
                        "thread_ts": { "type": "string", "description": "Thread root timestamp. Pass it together with message_ids when this edit is your answer (marks the message(s) answered and clears the thinking indicator)." },
                        "needs_human": { "type": "boolean", "description": "Set true when a person must decide or act before the work can continue. The thread that asked you is notified." },
                        "kind": { "type": "string", "enum": ["progress", "question", "done"], "description": "For a reply to a request from another channel's Claude: what this reply is. progress = work under way, nothing for that Claude to do (it is posted in its thread but may not wake it); question = that Claude must answer before you can go on; done = the result (the default when left out). needs_human always reaches it. In a thread with a person, pass question when you need their words to go on: Slack then marks the thread as waiting for them." },
                        "message_ids": { "type": "array", "items": { "type": "string" }, "description": "If this edit IS your answer to one or more inbound messages, pass their message_id(s) — marks them answered (correlation/audit, and so they are not re-delivered after a worker reconnect). OMIT for a mere progress-update edit (the turn is not done yet)." },
                    },
                    "required": ["channel_id", "message_ts", "text"],
                },
            }),
            serde_json::json!({
                "name": "download_attachment",
                "description": "Download a Slack file to the local inbox. Returns the file path for Claude to Read.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "file_id": { "type": "string", "description": "Slack file ID from the inbound message meta" },
                    },
                    "required": ["file_id"],
                },
            }),
            serde_json::json!({
                "name": "fetch_messages",
                "description": "Fetch recent messages from a Slack channel or thread. Returns oldest-first with timestamps.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "channel": { "type": "string", "description": "Channel ID" },
                        "limit": { "type": "number", "description": "Max messages (default 20, max 100)" },
                        "thread_ts": { "type": "string", "description": "If provided, fetch thread replies instead of channel history" },
                    },
                    "required": ["channel"],
                },
            }),
            serde_json::json!({
                "name": "set_thread_title",
                "description": "Rename this thread's session so it can be found again by what it is about. Each delivered message carries the thread's current name as `thread_title` (empty = no name yet). Name it once the topic is clear, and again when the topic has clearly moved on from that name — not for every message. Keep it short, a few words, in the language of the conversation. channel_id and thread_ts default to your own thread. The result says whether the name took: \"renamed …\", \"not renamed: a person named this thread by hand\" (theirs stands — do not tell anyone the thread was renamed), or an error with Slack's reason (fix the title and call again). Do NOT narrate this tool: never write \"I should use set_thread_title\" / \"I will rename this thread\" or any similar preamble.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "channel_id": { "type": "string", "description": "Channel or DM ID (C.../D.../G...) of the thread. Your own thread's channel when left out." },
                        "thread_ts": { "type": "string", "description": "Thread root timestamp — the thread being renamed. Your own thread when left out." },
                        "title": { "type": "string", "description": "The new name, a few words (at most 200 characters). Slack rejects the whole title if it contains any character outside this set: letters and digits of any script (Japanese, full-width and emoji included), plain spaces, and the ASCII marks - _ . , ! ? ( ) & ' \" = |. Every other mark is refused — Japanese punctuation (、 。 「 」 ・ ： ／ ！ and the full-width space), dashes and arrows (– — → …), and ASCII : / @ # + * ~ % $ < > [ ] { } ; ` ^ \\. Write titles that need none of them: \"スレッド名が付かない件の調査\", not \"スレッド名、調査\"." },
                    },
                    "required": ["title"],
                },
            }),
            serde_json::json!({
                "name": "ask_channel",
                "description": "Ask the Claude in another Slack channel to do something, in a new thread there (or a follow-up in a thread you asked before, with thread_ts). A follow-up may come from any thread of this channel, not only the one that asked: a thread that sends one takes the exchange over, and replies come to it from then on. It starts at once. Its reply arrives later as a message in your thread; do not poll or wait. Use list_channels to find the right channel. When the exchange is done, close that thread with end_ask. Into your own channel it is not an ask: the new thread (or the thread given) gets the work as a task of its own, with no link to yours — no reply comes back, end_ask does not apply, and closing either thread does not touch the other.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "channel_id": { "type": "string", "description": "The channel to ask (C...), as list_channels or a <#C...> link gives it." },
                        "text": { "type": "string", "description": "The request, standard Markdown. The other Claude does not see your conversation. For a task tracked in an issue (e.g. Linear), write a short summary and the issue's link and ID; the details and background belong in the issue, which the other Claude reads. For a question or a check with no issue, write the question itself, with what the other Claude needs to answer it." },
                        "title": { "type": "string", "description": "A few words naming the request, shown on top of it in Slack so people can tell what each thread is about." },
                        "thread_ts": { "type": "string", "description": "Only for a follow-up: the thread_ts of a thread this channel asked before (from the earlier result, the reply's from_thread, or the 📤 line in the thread that asked; a permalink's p… number works too). A thread that was closed may open again on it (see end_ask). Where the gateway allows direct asks, it may also be a thread further down: one a thread you asked asked in turn (thread_activity lists them as `asked`). That goes straight there, without waking the threads in between; its answer still goes to the thread that asked it." },
                        "message_ids": { "type": "array", "items": { "type": "string" }, "description": "The inbound message_id(s) this call answers, as with reply — marks them answered once the ask is posted." },
                        "new_thread": { "type": "boolean", "description": "Only for a new ask: start a new thread even though this channel already has one in that channel for the same issue (the issue ID at the head of text or in title). Without it the gateway may refuse the ask and give that thread's thread_ts to send a follow-up to instead. Use it only when a fresh session is really wanted." },
                    },
                    "required": ["channel_id", "text"],
                },
            }),
            serde_json::json!({
                "name": "end_ask",
                "description": "Close a thread this channel asked with ask_channel, once you are done with it (the request is finished, or no longer wanted). Its agent is stopped at once, even in the middle of its work (only a reply it is already sending goes out first), and a line there says it was closed and whether it was completed. Any threads it asked in turn are closed with it, all the way down, and their late replies are not passed back. Any thread of this channel can close it; closed from a thread other than the one the exchange belongs to, a follow-up (ask_channel with that thread_ts) opens it again. Where the gateway reopens closed asks, any close does: carry on in the same thread with a follow-up rather than asking again in a new one (its agent picks up where it stopped). Where it does not, the follow-up is refused and says so.\n\nTo clean up old asks in bulk, give idle_days instead of thread_ts: every thread this channel asked (from any of its threads) that owes no reply — nor anything it asked in turn — and has not moved for that many days is closed, quietly (nothing is posted there and no agent is woken). channel_id then narrows it to asks into that channel. The result lists what was closed and counts what was left open and why. Each one opens again on a follow-up.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "channel_id": { "type": "string", "description": "The channel you asked (C...). With idle_days: optional, only the asks into that channel." },
                        "thread_ts": { "type": "string", "description": "The thread_ts of the thread you asked (from ask_channel's result or the reply's from_thread). Leave out with idle_days." },
                        "idle_days": { "type": "number", "description": "Close in bulk instead of one thread: the asks of this channel that owe no reply and have not moved for this many days (fractions allowed, above 0)." },
                        "outcome": { "type": "string", "enum": ["done", "canceled"], "description": "done: the request was completed — the thread is marked done with ✅ (the default for one thread). canceled: it is no longer wanted — closed without the mark (the default with idle_days)." },
                    },
                    "required": [],
                },
            }),
            serde_json::json!({
                "name": "end_session",
                "description": "End your own session in this thread, as the last call of your turn (reply first). outcome done marks the thread done (✅ on its first post); ended only ends it. Call it only when the person told you the work in this thread is finished — in any words (\"done\", \"that's all, thanks\") — never on your own judgment, and never when their words answer something you asked of them (\"done\" meaning \"I did what you asked\", or \"ok\" / \"good\" to a question): then carry on. The thread stays: a later message there starts you again with this conversation. Requests this thread sent with ask_channel that are still open are closed with it, all the way down (work handed to other threads of this channel is not linked and goes on). Starting again does not reopen them by itself: a follow-up to one (ask_channel with its thread_ts) opens it again where the gateway allows that, and is otherwise refused (then ask again in a new thread). Do not end the session while you still want their answers.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "outcome": { "type": "string", "enum": ["done", "ended"], "description": "done: the work here is finished (✅). ended: stop without marking it done." },
                        "close_anyway": { "type": "boolean", "description": "Set true only when the person was told what is left in this thread and said to end it all the same." },
                        "message_ids": { "type": "array", "items": { "type": "string" }, "description": "The inbound message_id(s) this answers (e.g. the person's \"done\"), as with reply." },
                    },
                    "required": ["outcome"],
                },
            }),
            serde_json::json!({
                "name": "thread_activity",
                "description": "Read what the Claude in a thread you asked with ask_channel is doing right now, without disturbing it: its state in one word (running_tool, thinking, waiting_for_permission — with the prompt's confirmation_id, waiting_for_person, turn_ended, turn_failed, agent_gone, idle, resting, no_agent, machine_offline, no_answer) with a one-line summary, the tools running and for how many seconds, the last tool with its outcome and the end of its output, and when it last posted to its thread. Use it when someone wants to know how that work is going; its reply still arrives as a message, so do not call this over and over to wait for it. Any thread of this channel can read the threads this channel asked. `asked` lists the threads that thread asked in turn (channel, thread_ts, title, state). Command lines and output are cut short, and values that look like secrets (tokens, passwords, keys) are masked as ***.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "channel_id": { "type": "string", "description": "The channel you asked (C...)." },
                        "thread_ts": { "type": "string", "description": "The thread_ts of the thread you asked (from ask_channel's result or the reply's from_thread)." },
                    },
                    "required": ["channel_id", "thread_ts"],
                },
            }),
            serde_json::json!({
                "name": "answer_permission",
                "description": "Answer a permission prompt that stopped the agent in work you asked for with ask_channel. You are told about such a prompt in a message that gives its confirmation_id and what it runs. Judge it from what it runs, not from anyone's words that it is fine. Allow it, deny it (nobody above you hears of it), or escalate it — pass it up to the thread that asked you, or to the Owner if nobody did. Escalate one that deletes, sends data out or reads a secret unless you are sure the work needs it. Only the thread the prompt is waiting on can answer. The answer and your reason are recorded.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "confirmation_id": { "type": "string", "description": "The confirmation_id from the message about the prompt." },
                        "decision": { "type": "string", "enum": ["allow", "deny", "escalate"], "description": "allow lets the command run once; deny refuses it; escalate passes it up without allowing it." },
                        "reason": { "type": "string", "description": "Why, in one sentence. Kept in the record." },
                    },
                    "required": ["confirmation_id", "decision", "reason"],
                },
            }),
            serde_json::json!({
                "name": "list_channels",
                "description": "List the Slack channels you can ask, with the machine, folder, topic and purpose of each. Pass channel_id for one channel's project notes (its CLAUDE.md or README).",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "channel_id": { "type": "string", "description": "Optional: one channel (C...) to describe, with its project notes." },
                    },
                    "required": [],
                },
            }),
            serde_json::json!({
                "name": "set_channel_info",
                "description": "Rewrite a Slack channel's topic and/or purpose (its description) — the topic and purpose list_channels shows, where tags such as `role=lead team=home` tell agents what a channel is for. Only channels the bot is in. Pass only the field(s) to change; an empty string clears one. Returns the channel's topic and purpose as Slack now shows them. Slack posts a visible notice in the channel for each change, so change them only when asked or when they are wrong.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "channel_id": { "type": "string", "description": "The channel (C...), as list_channels or a <#C...> link gives it." },
                        "topic": { "type": "string", "description": "The new topic, at most 250 characters. Leave out to keep it; empty string to clear it." },
                        "purpose": { "type": "string", "description": "The new purpose (Slack's channel description), at most 250 characters. Leave out to keep it; empty string to clear it." },
                    },
                    "required": ["channel_id"],
                },
            }),
            serde_json::json!({
                "name": "create_channel",
                "description": "Create a public Slack channel. The bot is in it from the start, so it shows up in list_channels and can be asked with ask_channel. Your machine handles it, starting in that machine's home folder (the Owner can move it with `route`). Optionally set its topic and purpose in the same call. People are not added: tell the Owner the channel's name so they can join.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "name": { "type": "string", "description": "The channel name without #: lowercase letters, digits, - and _, at most 80 characters (Slack's rule)." },
                        "topic": { "type": "string", "description": "Optional topic, at most 250 characters." },
                        "purpose": { "type": "string", "description": "Optional purpose (Slack's channel description), at most 250 characters." },
                    },
                    "required": ["name"],
                },
            }),
            serde_json::json!({
                "name": "join_channel",
                "description": "Put the bot into an existing public Slack channel, so it shows up in list_channels and can be asked with ask_channel. If this brings the bot in and the channel has no machine yet, your machine handles it, starting in that machine's home folder. Private channels need a person to invite the bot.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "channel_id": { "type": "string", "description": "The channel (C...), as a <#C...> link gives it." },
                    },
                    "required": ["channel_id"],
                },
            }),
            serde_json::json!({
                "name": "invite_to_channel",
                "description": "Add apps or bots (such as Linear) to a Slack channel the bot is in, e.g. so Linear can sync a thread there. Give each by user ID (U...) or by name (an app's name as Slack shows it, e.g. \"Linear\"); a name must match exactly one member, or the error lists the matches with their IDs. Only apps, bots and the Owner can be added: a person is refused (ask the Owner to invite people), and if any one is refused nobody is invited. Returns who was invited and who was already in.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "channel_id": { "type": "string", "description": "The channel (C...), as list_channels or a <#C...> link gives it." },
                        "users": { "type": "array", "items": { "type": "string" }, "description": "Who to add, at most 10: user IDs (U...) or names." },
                    },
                    "required": ["channel_id", "users"],
                },
            }),
            serde_json::json!({
                "name": "schedule_add",
                "description": "Register a scheduled task: an instruction agentgw gives to a Claude at set times (given times and/or repeating ones), in one place. Returns its task ID (S12) and name. NAME IT: when the person gave no name, read the instruction and pass a short name for what it does, in the instruction's language, 1-40 characters, one line, no time in it (the list shows the times), no Slack markup, no 「」, not shaped like an ID (S12, S12-R5). A name that breaks these rules, or one another task has, is refused with the reason: fix it and call again. Every time is a wall clock in time_zone (default Asia/Tokyo). Each run gets a run ID (S12-R5) shown in its posts; schedule_runs reads how runs went. Runs that start a Claude count toward a per-machine limit (default 3); a run over it waits until the task's next run, then is skipped.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "prompt": { "type": "string", "description": "The instruction given to the Claude at each run." },
                        "name": { "type": "string", "description": "Short name (rules above). Leave out only if you cannot name it: one is then made up from the times and the instruction's start." },
                        "machine": { "type": "string", "description": "Place, option 1 (with folder): a machine registered with agentgw." },
                        "folder": { "type": "string", "description": "Place, option 1 (with machine): the folder on that machine the Claude works in." },
                        "channel": { "type": "string", "description": "Place, option 2: a channel or DM (C.../D...) — runs with its machine and folder. Option 3 with thread_ts: an existing thread." },
                        "thread_ts": { "type": "string", "description": "Place, option 3 (with channel): an existing thread. mode thread carries on its own conversation (queued behind its current work); modes result and none run a copy of its conversation alongside it." },
                        "when": { "type": "object", "description": "When it runs. {\"at\": [\"2026-12-05 09:00\", ...] (given times, each runs once, seconds optional), \"every\": [{\"time\": \"09:00\"}, {\"time\": \"09:00\", \"weekdays\": [\"mon\",\"fri\"]}, {\"time\": \"12:00\", \"month_days\": [1,15]}, {\"minutes\": 30, \"from\": \"09:00\", \"to\": \"18:00\"}, {\"seconds\": 90}] (interval at least 1 minute), \"except_weekdays\": [\"sat\",\"sun\"], \"except_dates\": [\"2026-12-31\"], \"except_times\": [{\"from\": \"12:00\", \"to\": \"13:00\"}, {\"from\": \"22:00\", \"to\": \"02:00\", \"weekdays\": [\"sat\"]}] (time-of-day spans, both ends included; to before from runs into the next day; weekdays = the day the span starts), \"except_at\": [\"2026-12-24 18:00\", {\"from\": \"2026-12-24 18:00\", \"to\": \"2026-12-24 23:00\"}], \"time_zone\": \"Europe/London\"}. Exceptions apply to repeating times only; given times always run." },
                        "mode": { "type": "string", "enum": ["thread", "result", "none"], "description": "How a run shows. thread (default): a new thread with the work (or the existing thread carried on). result: one post with the result (the Claude runs out of sight and writes its result with one reply). none: nothing posted; the result is kept for schedule_runs. Failures are always said." },
                        "post_to": { "type": "object", "description": "Optional: where posts go instead of the place's own. {\"channel\": \"C...\"} for a channel or DM, or {\"channel\": \"C...\", \"thread_ts\": \"...\"} for a given thread (mode result only). Not with mode none, nor with mode thread in an existing thread.", "properties": { "channel": { "type": "string" }, "thread_ts": { "type": "string" } } },
                        "labels": { "type": "array", "items": { "type": "string" }, "description": "Up to 2 labels to group tasks by in the list: one word each (letters, digits, - and _, 1-20 characters), not shaped like an ID. Case does not matter." },
                        "late": { "type": "string", "enum": ["once", "skip"], "description": "Runs missed while agentgw was stopped: once (default) runs them once together; skip does not run them." },
                        "enabled": { "type": "boolean", "description": "Default true." },
                        "check": { "type": "object", "description": "Optional: a program run first at each time, on the task's machine in its folder; the Claude is started only when it reports something new, so a time with nothing new uses no tokens and posts nothing. {\"command\": [\"python3\", \"tools/find_new.py\"] (the program then each argument; no shell, so no |, && or $VAR; a relative path with a / is found from the folder), \"timeout_seconds\": 60 (1-300)}. The program writes one JSON object to standard output: exit code 0 with {\"items\": [{\"id\": \"rec_123\", \"title\": \"…\"}, …]} when there is something new (id required, at most 200 characters, never changing; title optional, shown in Slack, at most 100 characters; other fields are passed on), exit code 0 with {\"items\": []} when there is nothing new; anything else is a failure (to say why, exit non-zero with {\"error\": \"…\"}). Return every item not yet handled: agentgw keeps the IDs it handed to a Claude and never hands one twice; it hands an item again (up to 3 more times) when the run fails. The items reach the Claude after the instruction, at most 20 per run. Repeating times only (when.every, no when.at); a channel or machine with folder as the place (not an existing thread); no late. The task does not run until the Owner presses Allow on the post that asks (once for this command in this place; asked again if the place changes). Add it from a new thread so you have this description." },
                    },
                    "required": ["prompt", "when"],
                },
            }),
            serde_json::json!({
                "name": "schedule_remove",
                "description": "Remove a scheduled task. Its ID is never used again.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "task": { "type": "string", "description": "The task's ID (S12, preferred) or its name." } },
                    "required": ["task"],
                },
            }),
            serde_json::json!({
                "name": "schedule_enable",
                "description": "Turn a scheduled task on or off. Turned back on, the runs that came due while it was off do not run.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "task": { "type": "string", "description": "The task's ID (S12, preferred) or its name." },
                        "enabled": { "type": "boolean", "description": "true = on, false = off." },
                    },
                    "required": ["task", "enabled"],
                },
            }),
            serde_json::json!({
                "name": "schedule_update",
                "description": "Rename a scheduled task or change its labels. The instruction, times, place and mode cannot be changed: remove the task and add it again for that.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "task": { "type": "string", "description": "The task's ID (S12, preferred) or its name." },
                        "name": { "type": "string", "description": "The new name (same rules as schedule_add)." },
                        "labels": { "type": "array", "items": { "type": "string" }, "description": "All its labels, replacing the old ones: up to 2, [] removes them." },
                    },
                    "required": ["task"],
                },
            }),
            serde_json::json!({
                "name": "schedule_list",
                "description": "List the scheduled tasks: ID, name, labels, times, mode, on/off, next run and the latest run's ID and state.",
                "inputSchema": {
                    "type": "object",
                    "properties": { "label": { "type": "string", "description": "Optional: only the tasks with this label." } },
                },
            }),
            serde_json::json!({
                "name": "schedule_runs",
                "description": "How a scheduled task's runs went. With task: its latest 20 runs (run ID, due time, state, where the result is). With run: that run in full — due time, start and end, machine, folder, Claude Code session ID, state and reason, the result the Claude wrote, the result post or the thread with links. transcript: true adds an excerpt of the run's conversation record, read from its machine (the latest 50 entries, no tool output). Runs are kept 90 days.",
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "task": { "type": "string", "description": "A task's ID (S12) or name: lists its latest runs." },
                        "run": { "type": "string", "description": "A run ID (S12-R5): that run in full." },
                        "transcript": { "type": "boolean", "description": "With run: add the conversation record's excerpt." },
                    },
                },
            }),
        ]
    }

    /// The contents of `--mcp-config` handed to agents.
    ///
    /// **The server name is `agentgw`, same as the binary.** Agents see tool names like
    /// `mcp__agentgw__reply`, and `is_denied_tool` in `slack.rs` and
    /// `OWN_MCP_PREFIX` in `command.rs` match on this prefix too.
    ///
    /// **If you rename it, running agents can't reply until they reconnect with `/mcp`** —
    /// they hold the tool definitions from session start and keep calling the old name.
    pub fn config_json(mcp_port: u16, session_id: &str, mcp_token: &str) -> serde_json::Value {
        serde_json::json!({ "mcpServers": { "agentgw": {
            "type": "http",
            "url": format!("http://127.0.0.1:{mcp_port}/mcp"),
            "headers": {
                "Authorization": format!("Bearer {mcp_token}"),
                "X-Agentgw-Session": session_id,
            },
        }}})
    }

    pub fn write_config(
        dir: &StateDir,
        mcp_port: u16,
        session_id: &str,
        mcp_token: &str,
    ) -> std::io::Result<PathBuf> {
        // Generated, so it goes to the runtime area, not state ([`StateDir::runtime_dir`])
        dir.write_runtime_json(
            &format!("mcp/{session_id}.json"),
            &Self::config_json(mcp_port, session_id, mcp_token),
        )
    }

    /// Start the MCP endpoint and return (port, token).
    pub async fn serve(
        state_dir: &StateDir,
        executor: Arc<dyn ToolExecutor>,
        hook_tx: mpsc::UnboundedSender<HookEvent>,
    ) -> std::io::Result<(u16, String)> {
        let port = state_dir.remembered_port("mcp", StateDir::free_port);
        let token = state_dir.remembered_token("mcp");
        let expected = format!("Bearer {token}");
        let service = StreamableHttpService::new(
            move || {
                Ok(McpServer {
                    exec: executor.clone(),
                    hooks: hook_tx.clone(),
                })
            },
            LocalSessionManager::default().into(),
            // stateless — the MCP session table lives only in the Bridge's memory; when a restart
            // wipes it, inherited agents' stale Mcp-Session-Id gets 401 and every tool fails (E2E).
            // We identify the agent ourselves via the X-Agentgw-Session header, so the table isn't needed.
            StreamableHttpServerConfig {
                stateful_mode: false,
                ..Default::default()
            },
        );
        let app = Router::new()
            .nest_service("/mcp", service)
            .layer(axum::middleware::from_fn(
                move |req: axum::extract::Request, next: axum::middleware::Next| {
                    let expected = expected.clone();
                    async move {
                        let auth = req
                            .headers()
                            .get("authorization")
                            .and_then(|v| v.to_str().ok());
                        if auth != Some(expected.as_str()) {
                            LogCtx::default().info("mcp", "rejected: bad bearer");
                            return Err(StatusCode::UNAUTHORIZED);
                        }
                        Ok(next.run(req).await)
                    }
                },
            ));
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
        tokio::spawn(async move {
            // Agents bake this endpoint into their config, so a server that returns — for any reason —
            // leaves every later tool call refused. Say so and let the service manager start us again
            let why = match axum::serve(listener, app).await {
                Err(e) => format!("mcp endpoint stopped: {e}"),
                Ok(()) => "mcp endpoint stopped".to_string(),
            };
            LogCtx::default().error("mcp", &why);
            std::process::exit(1);
        });
        LogCtx::default().info("mcp", &format!("mcp endpoint on 127.0.0.1:{port}/mcp"));
        Ok((port, token))
    }
}

/// What every agent reads first. **MCP tools load deferred**: an agent sees only their names until
/// it searches for them, so anything it must know to reach for a tool is said here.
pub fn server_instructions() -> String {
    "Slack bridge — reply to the Slack thread with these tools. \
     Events: <channel source=\"slack\" channel_id=... message_id=...>; attachments \
     are pre-downloaded (`file_paths` = local files to Read, `file_errors` = \
     failures). Use `download_attachment` only for a file from another \
     message/thread. `thread_title` is the thread's current name (empty = none \
     yet): name it with `set_thread_title` once its topic is clear, and again \
     whenever the topic moves on. `thread_language` is the language people in the thread use: write \
     everything shown there in it, the words you write between steps included. \
     To get work done by the Claude in another channel, use ask_channel (find the channel with \
     list_channels); its reply comes back as a message, so end your turn instead of waiting. \
     For a task tracked in an issue, the ask is a short summary with the issue's link (details live \
     in the issue); a question or a check needs no issue. Close the thread you asked with end_ask \
     once you are done with it. To see how a thread you asked is getting on (what it is running and \
     for how long), call thread_activity instead of asking it. \
     When you are told a permission prompt stopped the agent in a thread you asked, answer it with \
     answer_permission (allow, deny or escalate, judged from what it runs). \
     When the person tells you the work in your thread is finished, reply, then end your session with \
     end_session (outcome done) — but not when their words only answer something you asked of them. \
     To have something done at set times, register a scheduled task with schedule_add, and give it a \
     short name yourself when the person gave none."
        .into()
}

/// The handler plugged into rmcp. Holds tool execution (`exec`) and the hook entry point (`hooks`).
///
/// Holds no session state — streamable http **must be stateless** (with a session table, a Bridge
/// restart kills MCP for every surviving agent).
#[derive(Clone)]
struct McpServer {
    exec: Arc<dyn ToolExecutor>,
    hooks: mpsc::UnboundedSender<HookEvent>,
}

impl McpServer {
    /// Which agent the call came from. The raw HTTP parts are in extensions
    /// (rmcp 0.8.5 injects them on every request, including initialize — tower.rs:334).
    fn session_header(context: &RequestContext<RoleServer>) -> String {
        context
            .extensions
            .get::<axum::http::request::Parts>()
            .and_then(|p| p.headers.get("x-agentgw-session"))
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string()
    }
}

impl ServerHandler for McpServer {
    fn get_info(&self) -> ServerInfo {
        ServerInfo {
            capabilities: ServerCapabilities::builder().enable_tools().build(),
            // The attachment sentence is copied verbatim from the original connector's `RESPONDER`
            // This is the only place that tells the agent what file_paths on the envelope mean
            instructions: Some(server_instructions()),
            ..Default::default()
        }
    }

    /// The moment an agent gets hold of MCP — the only signal that it can call tools.
    async fn initialize(
        &self,
        request: InitializeRequestParam,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, McpError> {
        let session_id = Self::session_header(&context);
        if !session_id.is_empty() {
            let _ = self
                .hooks
                .send(HookEvent {
                    kind: "mcp_initialized".into(),
                    session_id,
                    payload: serde_json::Value::Null,
                    respond: None,
                });
        }
        // The rest is the default implementation as-is (rmcp 0.8.5 handler/server.rs:110)
        if context.peer.peer_info().is_none() {
            context.peer.set_peer_info(request);
        }
        Ok(self.get_info())
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParam>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let tools = Mcp::tool_definitions()
            .into_iter()
            .map(|t| {
                let schema = t["inputSchema"].as_object().cloned().unwrap_or_default();
                Tool::new(
                    t["name"].as_str().unwrap_or_default().to_string(),
                    t["description"].as_str().unwrap_or_default().to_string(),
                    Arc::new(schema),
                )
            })
            .collect();
        Ok(ListToolsResult {
            tools,
            next_cursor: None,
        })
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParam,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResult, McpError> {
        let session_id = Self::session_header(&context);
        let tool = request.name.to_string();
        let mut args = serde_json::Value::Object(request.arguments.unwrap_or_default());
        let ctx = LogCtx {
            session_id: Some(session_id.clone()),
            thread_key: None,
        };
        if let Err(e) = fix_timestamps(&mut args) {
            ctx.info("mcp", &format!("tool {tool} refused: {e}"));
            return Ok(CallToolResult::error(vec![Content::text(e)]));
        }
        if session_id.is_empty() {
            ctx.error("mcp", &format!("{tool} call without session header"));
            return Ok(CallToolResult::error(vec![Content::text(
                "no session — the bridge cannot tell which thread this is",
            )]));
        }
        ctx.info("mcp", &format!("tool {tool}"));
        // **Calling a tool = holding MCP.** After a Bridge restart `initialize` never comes
        // again (the agent's claude doesn't reconnect), so for inherited agents this is the
        // only evidence. Without the mark, stop stays fail-open forever and can't stop a turn
        // that ends without replying. Idempotent, so sending it every time is fine (no milestone —
        // it's a plain fact, not a turning point)
        let _ = self
            .hooks
            .send(HookEvent {
                kind: "mcp_ready".into(),
                session_id: session_id.clone(),
                payload: serde_json::Value::Null,
                respond: None,
            });
        let Some(_running) = GATE.enter() else {
            ctx.info("mcp", &format!("tool {tool} refused: restarting"));
            return Ok(CallToolResult::error(vec![Content::text(RESTARTING)]));
        };
        match self.exec.execute(session_id, tool.clone(), args).await {
            Ok(out) => Ok(CallToolResult::success(vec![Content::text(out)])),
            Err(e) => {
                ctx.error("mcp", &format!("tool {tool} failed: {e}"));
                Ok(CallToolResult::error(vec![Content::text(e)]))
            }
        }
    }
}

/// What a tool call gets while agentgw steps down for a restart: it was not run, so it is safe to call
/// again. Said plainly, because the agent cannot tell otherwise (a call cut off by the restart reads as
/// "never answered, the outcome is unknown").
pub const RESTARTING: &str = "agentgw is restarting (an update or a restart). This call was not run, and nothing was done. Call it again in about 15 seconds.";

/// Tool calls running now, and whether agentgw is stepping down. **A restart waits for the calls under
/// way before it goes** ([`drain`]): on 2026-12-07 an update restarted the gateway 0.4 s into an agent's
/// `ask_channel`, the request was never posted, and the agent was told "never answered tool
/// ask_channel. The outcome is unknown" — it had to read the thread to find out, then send it again.
struct Gate {
    running: std::sync::atomic::AtomicUsize,
    stepping_down: std::sync::atomic::AtomicBool,
}

static GATE: Gate = Gate::new();

/// One tool call counted in its [`Gate`] while it lives.
struct InFlight(&'static Gate);

impl Gate {
    const fn new() -> Self {
        Gate { running: std::sync::atomic::AtomicUsize::new(0), stepping_down: std::sync::atomic::AtomicBool::new(false) }
    }

    /// Counts the call in, unless agentgw is stepping down. Counted **before** the check, so a call that
    /// gets past it is always waited for.
    fn enter(&'static self) -> Option<InFlight> {
        use std::sync::atomic::Ordering::SeqCst;
        self.running.fetch_add(1, SeqCst);
        if self.stepping_down.load(SeqCst) {
            self.running.fetch_sub(1, SeqCst);
            return None;
        }
        Some(InFlight(self))
    }

    async fn drain(&'static self, budget: std::time::Duration) -> usize {
        use std::sync::atomic::Ordering::SeqCst;
        self.stepping_down.store(true, SeqCst);
        let until = tokio::time::Instant::now() + budget;
        loop {
            let n = self.running.load(SeqCst);
            if n == 0 || tokio::time::Instant::now() >= until {
                return n;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.running.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}

/// Stop taking tool calls (each new one is told [`RESTARTING`]) and wait for the ones under way, at most
/// `budget`. Returns how many were still running when the wait ended (0 = all finished).
pub async fn drain(budget: std::time::Duration) -> usize {
    GATE.drain(budget).await
}

/// The message timestamps a tool is given (`thread_ts`, `message_ts`), set right before any tool
/// sees them: a dot-less one copied from a link is put back in shape, and one that is no timestamp
/// at all is refused here, saying so — Slack would answer it as "not found", which read as
/// "the thread was deleted". An empty or missing one is left as it is.
fn fix_timestamps(args: &mut serde_json::Value) -> Result<(), String> {
    for key in ["thread_ts", "message_ts"] {
        let Some(v) = args.get_mut(key) else { continue };
        let Some(given) = v.as_str().filter(|s| !s.trim().is_empty()) else { continue };
        let fixed = crate::chat::slack::SlackId::message_ts(given, key == "thread_ts").map_err(|e| format!("{key}: {e}"))?;
        *v = serde_json::Value::String(fixed);
    }
    Ok(())
}

#[cfg(test)]
mod tests {

    /// A restart waits for the tool calls under way, and refuses new ones saying nothing was done.
    #[tokio::test]
    async fn a_restart_waits_for_the_calls_under_way_and_refuses_new_ones() {
        static G: Gate = Gate::new();
        let call = G.enter().expect("taken before the restart");
        let finish = tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            drop(call);
        });
        let started = std::time::Instant::now();
        let draining = tokio::spawn(G.drain(std::time::Duration::from_secs(5)));
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        assert!(G.enter().is_none(), "a new call during the restart is refused");
        assert_eq!(draining.await.unwrap(), 0, "the call under way finished");
        assert!(started.elapsed() >= std::time::Duration::from_millis(150), "it waited for it");
        finish.await.unwrap();
        assert!(RESTARTING.contains("was not run"));
    }

    #[tokio::test]
    async fn a_call_that_never_ends_does_not_hold_the_restart_past_its_budget() {
        static G: Gate = Gate::new();
        let _stuck = G.enter().unwrap();
        assert_eq!(G.drain(std::time::Duration::from_millis(100)).await, 1);
    }
    use super::*;
    use axum::http::header::CONTENT_TYPE;

    #[test]
    fn tool_timestamps_are_put_in_shape_or_refused() {
        let mut a = serde_json::json!({"thread_ts": "1795667446465899", "message_ts": "1.2", "text": "hi"});
        fix_timestamps(&mut a).unwrap();
        assert_eq!(a["thread_ts"], "1795667446.465899");
        assert_eq!(a["message_ts"], "1.2");
        assert_eq!(a["text"], "hi");
        let mut none = serde_json::json!({"thread_ts": "", "text": "hi"});
        fix_timestamps(&mut none).unwrap();
        assert_eq!(none["thread_ts"], "");
        // A link to a reply: the thread it is in for thread_ts, the reply itself for message_ts
        let link = "https://x.slack.com/archives/C1/p1795667157981069?thread_ts=1795667076.418239&cid=C1";
        let mut both = serde_json::json!({"thread_ts": link, "message_ts": link});
        fix_timestamps(&mut both).unwrap();
        assert_eq!((both["thread_ts"].as_str(), both["message_ts"].as_str()), (Some("1795667076.418239"), Some("1795667157.981069")));
        let mut bad = serde_json::json!({"thread_ts": "yesterday"});
        let e = fix_timestamps(&mut bad).unwrap_err();
        assert!(e.starts_with("thread_ts: ") && e.contains("1795667446.465899"), "{e}");
    }

    struct FakeExec;
    impl ToolExecutor for FakeExec {
        fn execute(
            &self,
            session_id: String,
            tool: String,
            args: serde_json::Value,
        ) -> std::pin::Pin<Box<dyn Future<Output = Result<String, String>> + Send>> {
            Box::pin(async move {
                Ok(format!(
                    "{session_id}:{tool}:{}",
                    args["text"].as_str().unwrap_or("")
                ))
            })
        }
    }

    /// E2E: restarting the Bridge wiped the MCP session table (memory only), so the
    /// Mcp-Session-Id baked into inherited agents became an "unknown session" and every tool call failed.
    /// Stateless doesn't look the table up, so it passes — pinned together with the repro against stateful.
    #[tokio::test]
    async fn stale_mcp_session_id_survives_a_bridge_restart() {
        async fn status(stateful_mode: bool) -> u16 {
            let (tx, _rx) = mpsc::unbounded_channel();
            let svc = StreamableHttpService::new(
                move || {
                    Ok(McpServer {
                        exec: Arc::new(FakeExec),
                        hooks: tx.clone(),
                    })
                },
                LocalSessionManager::default().into(),
                StreamableHttpServerConfig {
                    stateful_mode,
                    ..Default::default()
                },
            );
            let req = axum::http::Request::post("/mcp")
                .header(CONTENT_TYPE, "application/json")
                .header("accept", "application/json, text/event-stream")
                .header("mcp-session-id", "baked-in-before-the-restart")
                .body(axum::body::Body::from(
                    r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#,
                ))
                .unwrap();
            svc.handle(req).await.status().as_u16()
        }
        assert_eq!(
            status(false).await,
            200,
            "stateless: 旧セッション ID は無視して通す"
        );
        assert_eq!(
            status(true).await,
            401,
            "stateful だと弾かれる(以前踏んだ不具合の再現)"
        );
    }

    #[test]
    fn mcp_config_shape() {
        let v = Mcp::config_json(8790, "sid-1", "secret");
        let s = &v["mcpServers"]["agentgw"];
        assert_eq!(s["type"], "http");
        assert_eq!(s["url"], "http://127.0.0.1:8790/mcp");
        assert_eq!(s["headers"]["Authorization"], "Bearer secret");
        assert_eq!(s["headers"]["X-Agentgw-Session"], "sid-1");
    }

    #[test]
    fn every_tool_is_defined() {
        let tools = Mcp::tool_definitions();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            vec![
                "reply",
                "react",
                "no_reply",
                "edit_message",
                "download_attachment",
                "fetch_messages",
                "set_thread_title",
                "ask_channel",
                "end_ask",
                "end_session",
                "thread_activity",
                "answer_permission",
                "list_channels",
                "set_channel_info",
                "create_channel",
                "join_channel",
                "invite_to_channel",
                "schedule_add",
                "schedule_remove",
                "schedule_enable",
                "schedule_update",
                "schedule_list",
                "schedule_runs"
            ]
        );
        for t in &tools {
            assert!(t["inputSchema"]["properties"].is_object(), "{t}");
            assert!(t["description"].as_str().unwrap().len() > 20, "{t}");
        }
    }

    #[test]
    fn anti_narration_wording_is_verbatim() {
        let tools = Mcp::tool_definitions();
        let by = |n: &str| -> String {
            tools.iter().find(|t| t["name"] == n).unwrap()["description"]
                .as_str()
                .unwrap()
                .to_string()
        };
        // Behavior contract — don't shorten or paraphrase (original connector wording)
        assert!(by("reply").contains(
            r#"Do NOT narrate this tool: never write "I should use reply" / "I have reply" / "I will reply" / "I replied" or any similar preamble. Do NOT output any text after calling reply — the tool call is the entire turn."#
        ));
        assert!(by("react").contains(
            r#"Do NOT narrate this tool: never write "I should use react" / "I have react" / "I will react" / "I reacted" or any similar preamble."#
        ));
        assert!(
            by("no_reply").contains(r#"any trailing text leaks into Slack as a stray message"#)
        );
    }

    /// **Every argument gets a description.** The writer (the LLM) reads the argument descriptions,
    /// and when they disagree with the tool's description it trusts the argument and gets it wrong
    /// (`text` actually kept saying "supports Slack mrkdwn" and went on lying
    /// after the default switched to Markdown).
    #[test]
    fn every_tool_argument_explains_itself() {
        for t in Mcp::tool_definitions() {
            let name = t["name"].as_str().unwrap();
            let props = t["inputSchema"]["properties"].as_object().unwrap();
            assert!(!props.is_empty(), "{name}: 引数が1つも無い");
            for (arg, spec) in props {
                // `items` is the array's element type, not an argument
                if arg == "items" {
                    continue;
                }
                let d = spec["description"].as_str().unwrap_or("");
                assert!(
                    d.len() >= 10,
                    "{name}.{arg}: 説明が無い(または短すぎる): {d:?}"
                );
            }
        }
    }

    #[test]
    fn required_fields_match_the_current_connector() {
        let tools = Mcp::tool_definitions();
        let req = |n: &str| -> Vec<String> {
            tools.iter().find(|t| t["name"] == n).unwrap()["inputSchema"]["required"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect()
        };
        assert_eq!(req("reply"), ["channel_id", "text"]);
        assert_eq!(req("react"), ["channel_id", "message_ts", "emoji"]);
        assert_eq!(req("no_reply"), ["channel_id", "message_ids"]);
        assert_eq!(req("edit_message"), ["channel_id", "message_ts", "text"]);
        assert_eq!(req("download_attachment"), ["file_id"]);
        assert_eq!(req("fetch_messages"), ["channel"]);
        assert_eq!(req("set_thread_title"), ["title"]);
        assert_eq!(req("ask_channel"), ["channel_id", "text"]);
        assert!(req("end_ask").is_empty(), "thread_ts or idle_days");
        assert_eq!(req("end_session"), ["outcome"]);
        assert_eq!(req("thread_activity"), ["channel_id", "thread_ts"]);
        assert!(req("list_channels").is_empty());
        assert_eq!(req("set_channel_info"), ["channel_id"]);
        assert_eq!(req("create_channel"), ["name"]);
        assert_eq!(req("join_channel"), ["channel_id"]);
        assert_eq!(req("invite_to_channel"), ["channel_id", "users"]);
    }

    #[test]
    fn reply_and_edit_take_needs_human() {
        for n in ["reply", "edit_message"] {
            let t = Mcp::tool_definitions().into_iter().find(|t| t["name"] == n).unwrap();
            assert!(t["inputSchema"]["properties"]["needs_human"].is_object(), "{n}");
        }
    }

    /// Only `reply` puts a post into the Owner's To-dos, and the agent is told it is not `needs_human`.
    #[test]
    fn reply_takes_owner_todo() {
        let reply = Mcp::tool_definitions().into_iter().find(|t| t["name"] == "reply").unwrap();
        let d = reply["inputSchema"]["properties"]["owner_todo"]["description"].as_str().unwrap();
        assert!(d.contains("needs_human alone does not put it there"), "{d}");
        // Questions the Owner answers go in too; Claude Code's own permission checks do not
        assert!(d.contains("answer a question") && d.contains("make a decision") && d.contains("finished work they should look at") && d.contains("Not for progress") && d.contains("permission checks"), "{d}");
        assert!(!d.contains("Not for an approval or a decision"), "{d}");
        let edit = Mcp::tool_definitions().into_iter().find(|t| t["name"] == "edit_message").unwrap();
        assert!(edit["inputSchema"]["properties"]["owner_todo"].is_null());
    }

    #[test]
    fn instructions_tell_the_agent_not_to_wait_for_an_ask() {
        let i = server_instructions();
        assert!(i.contains("ask_channel") && i.contains("end your turn instead of waiting"), "{i}");
        assert!(i.contains("end_ask") && i.contains("needs no issue"), "{i}");
        assert!(i.contains("thread_activity"), "{i}");
        assert!(i.contains("end_session"), "{i}");
        assert!(i.starts_with("Slack bridge — reply to the Slack thread"), "the existing words stay first");
    }
}
