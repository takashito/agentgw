//! Asks between channels: an agent in one thread asks the agent in another channel for something.
//!
//! The gateway decides everything (whether a follow-up may go through, who to tell when a person is
//! needed); this module holds those decisions as pure functions so they test without Slack or links.

pub use crate::bridge::state::{AskState, AskedFrom};

pub use crate::chat::DeliveryKind;

/// One message from an agent for an agent, as the gateway hands it to the machine that runs the thread.
///
/// `channel` / `thread_ts` / `ts` are where it lands and the real Slack post it was shown as, so the
/// ledger and dedup work on it as on any message. `origin_*` is the other end of the exchange.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AgentDelivery {
    pub channel: String,
    pub thread_ts: String,
    pub ts: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_channel: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_thread: Option<String>,
    pub kind: DeliveryKind,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub needs_human: bool,
    /// The Owner's posts the request linked to, fetched and author-checked by the gateway ([`owner_links`]).
    #[serde(default, skip_serializing_if = "crate::chat::OwnerQuotes::is_empty")]
    pub quotes: crate::chat::OwnerQuotes,
    /// The name for the thread, from the request's title. Unknown to an older machine, which skips it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_title: Option<crate::chat::AutoTitle>,
    /// The scheduled task that sent it. Unknown to an older machine, which takes it as a plain task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scheduled: Option<crate::chat::ScheduledMark>,
    /// The files that came with it (an answer's attachments): downloaded on arrival like a person's.
    /// Unknown to an older machine, which delivers the text alone.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<crate::chat::InboundFile>,
}

impl From<AgentDelivery> for crate::chat::InboundMsg {
    fn from(d: AgentDelivery) -> Self {
        crate::chat::InboundMsg {
            channel: d.channel,
            channel_kind: crate::chat::ChannelKind::Channel,
            ts: d.ts,
            thread_ts: Some(d.thread_ts),
            user: None,
            is_bot: false,
            bot_id: None,
            text: d.text,
            files: d.files,
            file_paths: Vec::new(),
            file_errors: Vec::new(),
            reaction: None,
            deleted_ts: None,
            edited: None,
            session_title: None,
            from_agent: Some(crate::chat::AgentOrigin {
                channel: d.origin_channel,
                thread_ts: d.origin_thread,
                kind: d.kind,
                needs_human: d.needs_human,
                quotes: d.quotes,
                auto_title: d.auto_title,
                scheduled: d.scheduled,
            }),
        }
    }
}

/// Whether a follow-up from `from_channel`/`from_thread` may go into the asked thread whose record is
/// `row`. Any thread of the **channel that asked** may send one, not only the thread that asked: a
/// request left hanging there can be picked up from another thread of the same channel (which then
/// takes the exchange over — see [`takes_over`]). Other channels may not. The refusals are for the
/// asking agent (a tool error), not shown to people.
pub fn check_follow_up(
    row: Option<&AskedFrom>,
    from_channel: &str,
    _from_thread: &str,
    target_online: bool,
) -> Result<(), String> {
    let Some(row) = row.filter(|r| r.channel == from_channel) else {
        return Err("that thread was not asked from this channel; you can only follow up threads this channel asked".into());
    };
    match row.state {
        AskState::Ended => Err("this exchange has ended; ask again in a new thread".into()),
        AskState::Approved if !target_online => Err("the machine for that channel is offline".into()),
        AskState::Approved => Ok(()),
    }
}

/// Whether `from_channel`/`from_thread` may end the asked thread whose record is `row` (`end_ask`):
/// any thread of the channel that asked it — the same threads that may follow it up.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EndCheck {
    /// It has ended already: nothing more to do.
    pub ended: bool,
    /// The exchange belongs to another thread of the channel: a close from here is marked, so a
    /// follow-up opens it again.
    pub aside: bool,
}

pub fn check_end(row: Option<&AskedFrom>, from_channel: &str, from_thread: &str) -> Result<EndCheck, String> {
    let Some(row) = row.filter(|r| r.channel == from_channel) else {
        return Err("that thread was not asked from this channel; you can only end threads this channel asked".into());
    };
    Ok(EndCheck { ended: row.state == AskState::Ended, aside: row.thread_ts != from_thread })
}

/// Open a closed exchange again on a follow-up, whoever closed it (`AGENTGW_REOPEN_ASKS` in the
/// gateway's `.env`): `off` (only a close made from afar opens again, as before), `observe` (the same,
/// and a refused follow-up says where the closed thread is and is logged), `on`.
pub const REOPEN_ASKS_KEY: &str = "AGENTGW_REOPEN_ASKS";

/// Whether a follow-up from `from_channel` opens the closed exchange `row` again: it comes from the
/// channel that asked it, and the exchange was closed from afar (in bulk, or by another thread) — or
/// in any way at all once `mode` is on (`end_ask` by the thread that asked, an `exit` above it).
pub fn reopens(row: Option<&AskedFrom>, from_channel: &str, mode: Switch) -> bool {
    row.is_some_and(|r| {
        r.state == AskState::Ended && r.channel == from_channel && (r.reopenable || mode == Switch::On)
    })
}

/// When a thread a person typed `exit` in is written in again, open the exchanges that `exit` closed
/// (`AGENTGW_RESUME_AFTER_EXIT` in the gateway's `.env`): `off` (they stay closed), `observe` (list
/// them in that thread, still closed), `on` (open them, the top of the tree first).
pub const RESUME_AFTER_EXIT_KEY: &str = "AGENTGW_RESUME_AFTER_EXIT";

/// What an agent whose exchange is opened again after an `exit` above it is handed. Read by the agent,
/// so English only.
pub const RESUME_NOTE: &str = "agentgw: the thread that asked you was ended with `exit` (which stopped you and closed this \
    request) and has now been resumed, so this request is open again. Carry on with it from where you stopped; your reply \
    goes to that thread as before.";

/// The exchanges an `exit` in `channel`/`thread` closed, in the order to open them again: the thread
/// itself (when it was an asked one) at depth 0, then what it asked (depth 1), then what those asked,
/// and so on — each after the one that asked it. `rows` is (channel, ts, record); a row whose asking
/// thread is not in the tree (taken over meanwhile) comes last, at depth 1.
pub fn top_down(channel: &str, thread: &str, rows: &[(String, String, AskedFrom)]) -> Vec<(usize, (String, String, AskedFrom))> {
    let mut out: Vec<(usize, (String, String, AskedFrom))> = Vec::new();
    let mut left: Vec<&(String, String, AskedFrom)> = rows.iter().collect();
    if let Some(i) = left.iter().position(|(c, t, _)| c == channel && t == thread) {
        out.push((0, left.remove(i).clone()));
    }
    let mut level: Vec<(String, String)> = vec![(channel.to_string(), thread.to_string())];
    let mut depth = 1;
    while !level.is_empty() && !left.is_empty() {
        let (this, rest): (Vec<_>, Vec<_>) = left.into_iter().partition(|(_, _, r)| level.iter().any(|(c, t)| *c == r.channel && *t == r.thread_ts));
        left = rest;
        level = this.iter().map(|(c, t, _)| (c.clone(), t.clone())).collect();
        out.extend(this.into_iter().map(|x| (depth, x.clone())));
        depth += 1;
    }
    out.extend(left.into_iter().map(|x| (1, x.clone())));
    out
}

/// Whether `reopens` refuses `row` only because the setting is not on: what `observe` writes down.
pub fn would_reopen(row: Option<&AskedFrom>, from_channel: &str, mode: Switch) -> bool {
    mode != Switch::On && !reopens(row, from_channel, mode) && reopens(row, from_channel, Switch::On)
}

/// A thread's ts as Slack's API takes it. Agents often pass the number from a permalink
/// (`p1795388813123456`, or the same digits without the `p`): that is the ts without its dot.
/// Anything else is returned as given.
pub fn plain_ts(ts: &str) -> String {
    let t = ts.trim();
    let digits = t.strip_prefix('p').unwrap_or(t);
    if digits.len() == 16 && digits.bytes().all(|b| b.is_ascii_digit()) {
        format!("{}.{}", &digits[..10], &digits[10..])
    } else {
        t.to_string()
    }
}

/// Why an open ask is left alone by a bulk close (`end_ask` with `idle_days`), or `None` to close it.
/// `made_ms` is when it was asked, `quiet_ms` how long its agent has been still (`None`: not known —
/// then the ask's own age decides), `owed_below` whether an exchange open below it still owes a reply.
pub fn bulk_skip(row: &AskedFrom, made_ms: u64, quiet_ms: Option<u64>, owed_below: bool, idle_ms: u64, now: u64) -> Option<&'static str> {
    if row.state == AskState::Ended {
        return Some("ended");
    }
    if row.outstanding || owed_below {
        return Some("owes a reply");
    }
    if now.saturating_sub(made_ms) < idle_ms || quiet_ms.is_some_and(|q| q < idle_ms) {
        return Some("moved lately");
    }
    None
}

/// What closing `channel`/`thread_ts` closes with it: every exchange still open that was asked from
/// that thread, then everything those asked in turn, down the whole chain. Pairs of (channel, thread)
/// of the asked threads, parents before their children. A thread is listed once even if a broken
/// record loops back to it, and the closed thread itself is never listed.
///
/// The walk **goes on through exchanges that are already closed**, listing only the open ones:
/// a middle closed before closes cascaded (or whose stop never got through) can still have
/// open asks below it, and those must not be out of reach.
///
/// `rows` maps an asked thread's ts to (its channel, its record).
pub fn open_asks_below(
    rows: &std::collections::HashMap<String, (String, AskedFrom)>,
    channel: &str,
    thread_ts: &str,
) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    let mut seen = std::collections::HashSet::from([(channel.to_string(), thread_ts.to_string())]);
    let mut queue = std::collections::VecDeque::from([(channel.to_string(), thread_ts.to_string())]);
    while let Some((ch, th)) = queue.pop_front() {
        let mut below: Vec<(String, String, bool)> = rows
            .iter()
            .filter(|(_, (_, r))| r.channel == ch && r.thread_ts == th)
            .map(|(ts, (c, r))| (c.clone(), ts.clone(), r.state != AskState::Ended))
            .collect();
        // Slack ts sort by time: the oldest ask closes first, and the order is the same every run
        below.sort_by(|a, b| a.1.cmp(&b.1).then(a.0.cmp(&b.0)));
        for (c, ts, open) in below {
            let pair = (c, ts);
            if seen.insert(pair.clone()) {
                if open {
                    out.push(pair.clone());
                }
                queue.push_back(pair);
            }
        }
    }
    out
}

/// Whether `from_channel`/`from_thread` may read what the agent in the asked thread whose record is
/// `row` is doing (`thread_activity`): any thread of the channel that asked it — the same threads that
/// may follow it up. An exchange that ended can still be read. `Ok(true)` = that exchange has ended.
pub fn check_read(row: Option<&AskedFrom>, from_channel: &str, _from_thread: &str) -> Result<bool, String> {
    let Some(row) = row.filter(|r| r.channel == from_channel) else {
        return Err("that thread was not asked from this channel; you can only read threads this channel asked with ask_channel".into());
    };
    Ok(row.state == AskState::Ended)
}

/// A follow-up from `from_thread` takes the exchange over when another thread of the same channel
/// asked it: replies, "a person is needed" notices and `end_ask` move to the thread that sent it.
/// Left with the thread that asked first, the answer would go back to a thread that may have stopped
/// or been closed — the very request the follow-up was sent to pick up.
pub fn takes_over(row: &AskedFrom, from_channel: &str, from_thread: &str) -> bool {
    row.channel == from_channel && row.thread_ts != from_thread
}

/// Whether a new ask may go to `to_channel`. A new ask always opens a new thread, so it can never
/// land in the thread that asks (a follow-up into it is refused by [`check_follow_up`]: no record).
pub fn check_new(to_channel: &str) -> Result<(), String> {
    if to_channel.starts_with('D') {
        return Err("asks cannot go to a DM".into());
    }
    Ok(())
}

/// Where to post "a person is needed" for the asked thread `thread_ts`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotifyTarget {
    pub channel: String,
    pub thread_ts: String,
    pub mention_owner: bool,
}

/// The thread that asked, and the top of the chain (where a person gave the first instruction).
/// One target when they are the same. Only the top mentions the Owner.
///
/// `rows` maps an asked thread's ts to (its channel, its record).
pub fn notify_targets(
    rows: &std::collections::HashMap<String, (String, AskedFrom)>,
    channel: &str,
    thread_ts: &str,
) -> Vec<NotifyTarget> {
    notify_targets_in(rows, channel, thread_ts, false)
}

/// [`notify_targets`] that also follows exchanges that were closed: for an agent stuck where
/// nobody in its own thread is looking. A thread woken after its asker closed it (a late reply
/// to one of its own asks) can stop at a screen nobody answers -- with the closed links skipped,
/// the prompt reached no one and the agent sat there for 73 hours.
pub fn notify_targets_closed_too(
    rows: &std::collections::HashMap<String, (String, AskedFrom)>,
    channel: &str,
    thread_ts: &str,
) -> Vec<NotifyTarget> {
    notify_targets_in(rows, channel, thread_ts, true)
}

fn notify_targets_in(
    rows: &std::collections::HashMap<String, (String, AskedFrom)>,
    channel: &str,
    thread_ts: &str,
    closed_too: bool,
) -> Vec<NotifyTarget> {
    // A ts is only unique within a channel: a record kept for another channel is not this thread's
    let live = |ch: &str, ts: &str| {
        rows.get(ts)
            .filter(|(c, r)| c == ch && (closed_too || (r.state != AskState::Ended && !r.origin_closed)))
            .map(|(_, r)| r)
    };
    // An exchange that ended (Reject, `exit` on either side) has nobody waiting on it any more
    let Some(first) = live(channel, thread_ts) else {
        return Vec::new();
    };
    let asker = (first.channel.clone(), first.thread_ts.clone());
    // Each thread's record is written once, when it is asked, so the chain cannot loop; the visited
    // set only keeps a broken record from spinning. It stops below a link that ended: above it,
    // nobody is following this work any more
    let mut top = asker.clone();
    let mut seen = std::collections::HashSet::from([thread_ts.to_string()]);
    while let Some(up) = live(&top.0, &top.1) {
        if !seen.insert(top.1.clone()) {
            break;
        }
        top = (up.channel.clone(), up.thread_ts.clone());
    }
    let mut out = Vec::new();
    if asker != top {
        out.push(NotifyTarget {
            channel: asker.0,
            thread_ts: asker.1,
            mention_owner: false,
        });
    }
    out.push(NotifyTarget {
        channel: top.0,
        thread_ts: top.1,
        mention_owner: true,
    });
    out
}

/// What the asking agent is told when the asked machine drops mid-request.
pub const OFFLINE_LINE: &str = "The machine for that channel went offline while working on your request.";

/// What the asking agent is told when the machine of a thread it asked has been away for
/// [`crate::bridge::gateway::ASK_OFFLINE_GRACE_MS`]. Names the machine and the thread. English: read by the agent.
pub fn offline_line(machine: &str, channel: &str, thread: &str) -> String {
    format!(
        "The machine {machine} has been offline for 2 minutes, so the thread you asked (channel {channel}, \
         thread {thread}) has stopped. Wait for it, ask another channel, or tell your person. You will be told \
         when the machine is back."
    )
}

/// What the asking agent is told when that machine is back.
pub fn back_line(machine: &str, channel: &str, thread: &str) -> String {
    format!(
        "The machine {machine} is back online. The thread you asked (channel {channel}, thread {thread}) can \
         go on; its answer comes to you as usual."
    )
}

/// How long the gateway holds a request for a machine that is offline before giving it up, by default.
pub const HOLD_MS: u64 = 24 * 3_600_000;

/// Hours to hold a request for an offline machine (the gateway's `.env`). Unset or unreadable: [`HOLD_MS`].
pub const HOLD_HOURS_KEY: &str = "AGENTGW_HOLD_HOURS";

/// The hold from the setting's value (whole or fractional hours above 0).
pub fn hold_ms(setting: Option<&str>) -> u64 {
    match setting.and_then(|v| v.trim().parse::<f64>().ok()).filter(|h| *h > 0.0) {
        Some(h) => (h * 3_600_000.0) as u64,
        None => HOLD_MS,
    }
}

/// The `note` of an `ask_channel` result whose request is held: its machine is offline. `until` is
/// when it is given up, as shown to people (the Owner's zone).
pub fn held_note(machine: &str, until: &str) -> String {
    format!(
        "The machine {machine} is offline. The gateway holds this request and hands it over when {machine} is \
         back online, until {until}; you are told when it does, or when it gives the request up. Do not ask \
         again (that would send it twice)."
    )
}

/// What the asking agent is told when the requests held for a thread it asked were handed over.
pub fn handed_line(machine: &str, channel: &str, thread: &str, n: usize) -> String {
    let (what, was) = if n == 1 { ("the request".to_string(), "was") } else { (format!("the {n} requests"), "were") };
    format!(
        "The machine {machine} is back online, and {what} held for the thread you asked (channel {channel}, \
         thread {thread}) {was} handed over. Its answer comes to you as usual."
    )
}

/// What the asking agent is told when the requests held for a thread it asked were given up: the
/// machine stayed offline for `hold_ms`.
pub fn expired_line(machine: &str, channel: &str, thread: &str, n: usize, hold_ms: u64) -> String {
    let (what, was) = if n == 1 { ("the request".to_string(), "was") } else { (format!("the {n} requests"), "were") };
    let hours = format!("{}", hold_ms as f64 / 3_600_000.0);
    format!(
        "The machine {machine} stayed offline for {hours} hours, so {what} held for the thread you asked \
         (channel {channel}, thread {thread}) {was} given up and not handed over. Ask again once {machine} is back."
    )
}

/// What the asking agent is told when the reply in a thread it asked was cut off by its machine
/// going offline. `resumed`: agentgw asked the agent there to carry on.
pub fn cut_off_line(machine: &str, channel: &str, thread: &str, resumed: bool) -> String {
    let head = format!(
        "The reply in the thread you asked (channel {channel}, thread {thread}) was cut off while its machine \
         {machine} was offline."
    );
    if resumed {
        format!("{head} agentgw asked the agent there to carry on; its answer comes to you as usual.")
    } else {
        format!(
            "{head} agentgw could not ask the agent there to carry on. Send your request again with ask_channel \
             and thread_ts {thread}."
        )
    }
}

/// What the asking agent is told when its request ended without a reply. English: read by the agent.
pub fn dead_end_line(outcome: &str, detail: &str) -> String {
    let detail = if detail.is_empty() { "no reason given" } else { detail };
    match outcome {
        "no_reply" => format!("The other agent chose not to reply ({detail})."),
        "failed" => format!("The other agent's turn failed ({detail})."),
        "stopped" => "A person stopped the other agent. You can still ask again in the same thread.".into(),
        // `detail` is what ended it, as the machine says (empty from an older one: a person's `exit`)
        "exited" if detail == "end_session" => {
            "The other thread's Claude ended its session, which ended this exchange. Ask in a new thread if you need more.".into()
        }
        "exited" => "A person ended this exchange. Ask in a new thread if you need more.".into(),
        "refused" => format!("The other agent could not take the request ({detail})."),
        "deleted" => "The other thread was deleted.".into(),
        "cancelled" => "A person deleted your request in the other thread, so it was cancelled. \
                        You can still ask again in the same thread."
            .into(),
        "closed" => "The other thread was closed before it answered.".into(),
        "offline" => OFFLINE_LINE.into(),
        "delayed" => format!(
            "Your message has not reached the other agent yet: {detail}. Nothing is lost and its answer comes \
             as usual once it goes in; do not send it again (it would arrive twice)."
        ),
        "undelivered" => format!(
            "Your message never reached the other agent: {detail}. Nothing was done with it."
        ),
        other => format!("The other agent ended without a reply ({other})."),
    }
}

/// How much of a project's notes `list_channels` shows.
pub const PROJECT_NOTES_BYTES: usize = 4096;

/// The project notes of a folder: its `CLAUDE.md`, else its `README.md`, cut to
/// [`PROJECT_NOTES_BYTES`] on a character boundary. Empty when there are none.
pub fn read_project(dir: &std::path::Path) -> String {
    ["CLAUDE.md", "README.md"]
        .iter()
        .find_map(|f| read_notes(dir, f))
        .unwrap_or_default()
}

/// The first [`PROJECT_NOTES_BYTES`] of `dir/name`. A link is followed only while it stays inside
/// `dir` (a repo may keep its notes in a folder of its own); one leading out is not read.
fn read_notes(dir: &std::path::Path, name: &str) -> Option<String> {
    use std::io::Read;
    let path = dir.join(name);
    let real = path.canonicalize().ok()?;
    if !real.starts_with(dir.canonicalize().ok()?) || !real.is_file() {
        return None;
    }
    let mut bytes = Vec::with_capacity(PROJECT_NOTES_BYTES);
    std::fs::File::open(&real)
        .ok()?
        .take(PROJECT_NOTES_BYTES as u64)
        .read_to_end(&mut bytes)
        .ok()?;
    // Cut on a character boundary: drop the tail of a character the limit split
    Some(match String::from_utf8(bytes) {
        Ok(text) => text,
        Err(e) => {
            let ok = e.utf8_error().valid_up_to();
            let mut bytes = e.into_bytes();
            bytes.truncate(ok);
            String::from_utf8(bytes).unwrap_or_default()
        }
    })
}

/// A few words naming a request: the title the agent gave, or else the first line of the request
/// without its Markdown marks, cut to 60 characters.
pub fn request_title(title: Option<&str>, text: &str) -> String {
    let raw = title
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| {
            let first = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
            first
                .trim_start_matches(['#', '>', '-', ' '])
                .replace(['*', '`', '_'], "")
                .trim()
                .to_string()
        });
    // Before cutting it short: a link cut in half could not be turned back into its words
    let raw = link_text(&raw);
    if raw.chars().count() <= 60 {
        return raw;
    }
    raw.chars().take(59).chain(['…']).collect()
}

/// The setting that names both threads of a new request from its title (`AGENTGW_AUTO_TITLES` in
/// the gateway's `.env`): `off`, `observe` (only log the name), `on`. Unset or anything else is off.
pub const AUTO_TITLES_KEY: &str = "AGENTGW_AUTO_TITLES";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TitleMode {
    Off,
    Observe,
    On,
}

impl TitleMode {
    pub fn of(v: Option<&str>) -> Self {
        match v.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("on") => Self::On,
            Some("observe") => Self::Observe,
            _ => Self::Off,
        }
    }

    /// What the machines are handed for a request named `name`: nothing when off.
    pub fn title(self, name: &str) -> Option<crate::chat::AutoTitle> {
        (self != Self::Off && !name.is_empty())
            .then(|| crate::chat::AutoTitle { name: name.to_string(), apply: self == Self::On })
    }
}

/// The name both threads of a request get: [`request_title`] without the cut's `…`, and led by the
/// issue the request starts with (`OPS-29 …`, `[OPS-29](https://…) …`) when the title leaves it out —
/// so the two threads can be found by the issue. What Slack refuses is dropped later, at the rename.
pub fn auto_title(title: Option<&str>, text: &str) -> String {
    let name = request_title(title, text);
    let name = name.trim_end_matches('…').trim().to_string();
    let first = text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or_default();
    match leading_issue(&link_text(first)) {
        Some(id) if !name.contains(&id) => format!("{id} {name}").trim().to_string(),
        _ => name,
    }
}

/// An issue identifier (`OPS-29`, `WORK-322`: capital letters, a dash, digits) at the start of
/// `line`, after any Markdown marks.
pub(super) fn leading_issue(line: &str) -> Option<String> {
    let line = line.trim_start_matches(['#', '>', '-', '*', '_', '`', ' ']);
    let word: String = line.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '-').collect();
    let (team, num) = word.split_once('-')?;
    let ok = team.chars().next().is_some_and(|c| c.is_ascii_uppercase())
        && team.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit())
        && !num.is_empty()
        && num.chars().all(|c| c.is_ascii_digit());
    ok.then_some(word)
}

/// `text` made safe as link text: Markdown links `[words](url)` and Slack links `<url|words>` become
/// their words, and stray brackets go.
pub fn link_text(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(c) = rest.chars().next() {
        if c == '[' {
            if let Some(close) = rest.find("](") {
                if let Some(end) = rest[close..].find(')') {
                    out.push_str(&rest[1..close]);
                    rest = &rest[close + end + 1..];
                    continue;
                }
            }
        } else if c == '<' {
            if let Some(end) = rest.find('>') {
                let inner = &rest[1..end];
                out.push_str(inner.split_once('|').map_or(inner, |(_, words)| words));
                rest = &rest[end + 1..];
                continue;
            }
        }
        if c != '[' && c != ']' {
            out.push(c);
        }
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// How many linked posts one request may have checked (each costs a Slack call).
pub const OWNER_LINKS_MAX: usize = 3;

/// Starts each line the gateway adds to a posted request naming an Owner's post it checked
/// ([`owner_post_lines`]). The next hop looks only at these lines of a request it answers.
pub const OWNER_POST_MARK: &str = ":bust_in_silhouette:";

/// Starts every request the gateway posts into an asked thread (the heading's emoji, in any language).
pub const REQUEST_MARK: &str = ":robot_face:";

/// The lines naming the Owner's posts `quotes` holds, for the posted request (empty when none).
pub fn owner_post_lines(quotes: &crate::chat::OwnerQuotes) -> String {
    quotes
        .verified
        .iter()
        .filter(|q| !q.permalink.is_empty())
        .map(|q| {
            let link = &q.permalink;
            format!(
                "\n{OWNER_POST_MARK} {}",
                crate::t!("Owner's post, checked by agentgw: {link}", "agentgw が確かめた Owner の投稿: {link}")
            )
        })
        .collect()
}

/// A Slack message link found in a request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageLink {
    /// The link as written (up to the end of its query string).
    pub url: String,
    pub channel: String,
    pub ts: String,
    /// The thread it is in: `thread_ts` from the query, else the message itself.
    pub thread_ts: String,
}

/// The Slack message links in `text` (`https://<ws>.slack.com/archives/<C>/p<16 digits>[?…]`), first
/// [`OWNER_LINKS_MAX`] distinct ones. Also finds them inside `<…|…>` and Markdown links.
pub fn owner_links(text: &str) -> Vec<MessageLink> {
    let mut out: Vec<MessageLink> = Vec::new();
    let mut rest = text;
    while let Some(at) = rest.find("https://") {
        let tail = &rest[at..];
        let end = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '>' | '|' | ')' | '<' | '"' | '\'' | ']'))
            .unwrap_or(tail.len());
        let url = &tail[..end];
        rest = &tail[end.max(1)..];
        let Some(link) = parse_message_link(url) else { continue };
        if !out.iter().any(|l| l.channel == link.channel && l.ts == link.ts) {
            out.push(link);
        }
        if out.len() == OWNER_LINKS_MAX {
            break;
        }
    }
    out
}

/// Every post the gateway checks for one ask, first [`OWNER_LINKS_MAX`] distinct, in this order:
/// 1. the links in the request `text`;
/// 2. the posts the ask answers (`covers`, its `message_ids`), looked up in the asking thread
///    (`thread`, as Slack returned it) — the Owner's own post becomes a candidate with an empty `url`
///    (the gateway asks Slack for its permalink);
/// 3. one step on: in an answered post that is **not** the Owner's (a request another Claude passed
///    on), the link right after each [`OWNER_POST_MARK`] — the gateway's lines naming the Owner's posts.
///    Nothing stands in when the ask answers nothing: which request it is about only the ask can say.
///
/// Only places to look: whatever comes out is checked against Slack's author before it counts. An ts
/// not in the asking thread is ignored, so an ask cannot point at another thread through `covers`.
pub fn owner_candidates(
    text: &str,
    from_channel: &str,
    from_thread: &str,
    covers: &[String],
    thread: &[crate::chat::FetchedMsg],
    owner: &str,
) -> Vec<MessageLink> {
    let mut out: Vec<MessageLink> = Vec::new();
    let add = |out: &mut Vec<MessageLink>, l: MessageLink| {
        if out.len() < OWNER_LINKS_MAX && !out.iter().any(|o| o.channel == l.channel && o.ts == l.ts) {
            out.push(l);
        }
    };
    for l in owner_links(text) {
        add(&mut out, l);
    }
    let is_owners = |m: &crate::chat::FetchedMsg| !owner.is_empty() && m.user == owner;
    // Only what the ask answers. **Never "the newest request" when nothing is named**: a thread that
    // works on several requests holds the Owner's posts for other work, and one of those rode along on
    // an unrelated follow-up as if the Owner had approved it
    let answered: Vec<&crate::chat::FetchedMsg> =
        covers.iter().filter_map(|id| thread.iter().find(|m| &m.ts == id)).collect();
    for m in &answered {
        if is_owners(m) {
            let l = MessageLink {
                url: String::new(),
                channel: from_channel.to_string(),
                ts: m.ts.clone(),
                thread_ts: from_thread.to_string(),
            };
            add(&mut out, l);
        }
    }
    for m in &answered {
        if !is_owners(m) {
            for l in marked_links(&m.text) {
                add(&mut out, l);
            }
        }
    }
    out
}

/// The link right after each [`OWNER_POST_MARK`] in `text`. **Not by line**: Slack gives a Markdown
/// post's text back with its line breaks gone, so the mark sits mid-text.
fn marked_links(text: &str) -> Vec<MessageLink> {
    text.split(OWNER_POST_MARK)
        .skip(1)
        .filter_map(|after| owner_links(after).into_iter().next())
        .collect()
}

/// How many posts one ask may pick up on its own ([`auto_owner_candidates`]), on top of the ones it names.
pub const OWNER_AUTO_MAX: usize = 3;

/// Why a post was picked up without being named.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AutoKind {
    /// The Owner's post that started the asking thread.
    Root,
    /// An Owner's post the request that started the asking thread carried (one hop down).
    Passed,
}

impl AutoKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Root => "root",
            Self::Passed => "passed",
        }
    }
}

/// Where the gateway reads an off / observe / on setting from (`.env`, then the environment).
/// Attach the Owner's posts an ask does not name ([`auto_owner_candidates`]).
pub const OWNER_QUOTES_KEY: &str = "AGENTGW_OWNER_QUOTES";
/// Let a follow-up go straight to a thread further down the chain of asks ([`direct_path`]).
pub const DIRECT_ASKS_KEY: &str = "AGENTGW_DIRECT_ASKS";
/// Point a new ask at the thread this channel already asked there for the same issue
/// ([`same_issue_thread`]): `observe` tells the asker and lets the ask through, `on` refuses it.
pub const SAME_ISSUE_ASKS_KEY: &str = "AGENTGW_SAME_ISSUE_ASKS";

/// The issue a request is about: the first issue identifier (`OPS-41`, `WORK-322`) in the head of the
/// request (its first line, at most 120 characters), else in its title.
pub fn request_issue(title: Option<&str>, text: &str) -> Option<String> {
    let first = text.trim().lines().next().unwrap_or_default();
    let head: String = first.chars().take(120).collect();
    first_issue(&head).or_else(|| title.and_then(first_issue))
}

/// The first issue identifier in `s`: capital letters (two or more, digits allowed after the first),
/// a dash and 1–5 digits, not part of a longer word.
fn first_issue(s: &str) -> Option<String> {
    let c: Vec<char> = s.chars().collect();
    let word = |x: char| x.is_ascii_alphanumeric();
    let mut i = 0;
    while i < c.len() {
        if c[i].is_ascii_uppercase() && (i == 0 || !word(c[i - 1])) {
            let mut j = i;
            while j < c.len() && (c[j].is_ascii_uppercase() || c[j].is_ascii_digit()) {
                j += 1;
            }
            let mut k = j + 1;
            while k < c.len() && c[k].is_ascii_digit() {
                k += 1;
            }
            let digits = k - (j + 1);
            if j - i >= 2 && j < c.len() && c[j] == '-' && (1..=5).contains(&digits) && (k == c.len() || !word(c[k])) {
                return Some(c[i..k].iter().collect());
            }
            i = j.max(i + 1);
        } else {
            i += 1;
        }
    }
    None
}

/// The thread `from_channel` already asked in `to_channel` for `issue`, the newest one when there are
/// several. Only one a follow-up can still go to: open, or closed in a way a follow-up opens again
/// ([`reopens`] — any close once `reopen` is on). A thread closed for good is left out. Records from
/// before the issue was kept are matched by their title.
///
/// `rows` maps an asked thread's ts to (its channel, its record).
pub fn same_issue_thread(
    rows: &std::collections::HashMap<String, (String, AskedFrom)>,
    to_channel: &str,
    from_channel: &str,
    issue: &str,
    reopen: Switch,
) -> Option<String> {
    rows.iter()
        .filter(|(_, (ch, r))| ch == to_channel && r.channel == from_channel)
        .filter(|(_, (_, r))| r.state == AskState::Approved || reopens(Some(r), from_channel, reopen))
        .filter(|(_, (_, r))| {
            let kept = r.issue.clone().or_else(|| r.title.as_deref().and_then(first_issue));
            kept.as_deref() == Some(issue)
        })
        .max_by(|a, b| {
            let ts = |s: &str| s.parse::<f64>().unwrap_or(0.0);
            ts(a.0).partial_cmp(&ts(b.0)).unwrap_or(std::cmp::Ordering::Equal)
        })
        .map(|(ts, _)| ts.clone())
}

/// A feature that is switched on in steps: `off` (as before), `observe` (do the safe half and write
/// down the rest), `on`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Switch {
    Off,
    Observe,
    On,
}

impl Switch {
    pub fn of(v: Option<&str>) -> Self {
        match v.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("on") => Self::On,
            Some("observe") => Self::Observe,
            _ => Self::Off,
        }
    }
}

/// The line in front of a follow-up that came straight from a thread higher up the chain. Read by the
/// agent, so English only.
pub const DIRECT_NOTE: &str = "agentgw: this follow-up was sent straight to you from a thread above the one \
    that asked you (from_channel/from_thread). Your reply still goes to the thread that asked you, as before.";

/// How deep [`direct_path`] looks before it gives up (a chain of asks is a handful of hops).
const CHAIN_MAX: usize = 16;

/// When `to_channel`/`to_thread` lies **below** a thread `from_channel` asked — asked by a thread that
/// was itself asked, on up to one of `from_channel`'s asks — the threads in between, top first. `None`
/// when it is not (and when `from_channel` asked it directly: that is a plain follow-up).
///
/// `rows` maps an asked thread's ts to (its channel, its record).
pub fn direct_path(
    rows: &std::collections::HashMap<String, (String, AskedFrom)>,
    to_channel: &str,
    to_thread: &str,
    from_channel: &str,
) -> Option<Vec<(String, String)>> {
    let mut middles: Vec<(String, String)> = Vec::new();
    let (mut ch, mut th) = (to_channel.to_string(), to_thread.to_string());
    for _ in 0..CHAIN_MAX {
        let (_, row) = rows.get(&th).filter(|(c, _)| *c == ch)?;
        if row.channel == from_channel {
            middles.reverse();
            return (!middles.is_empty()).then_some(middles);
        }
        let up = (row.channel.clone(), row.thread_ts.clone());
        if middles.contains(&up) || (up.0 == to_channel && up.1 == to_thread) {
            return None;
        }
        middles.push(up.clone());
        (ch, th) = up;
    }
    None
}

/// The threads `channel`/`thread_ts` asked (its own asks, one level down), oldest first, as
/// (channel, thread ts, record).
pub fn asked_by(
    rows: &std::collections::HashMap<String, (String, AskedFrom)>,
    channel: &str,
    thread_ts: &str,
) -> Vec<(String, String, AskedFrom)> {
    let mut out: Vec<(String, String, AskedFrom)> = rows
        .iter()
        .filter(|(_, (_, r))| r.channel == channel && r.thread_ts == thread_ts)
        .map(|(ts, (ch, r))| (ch.clone(), ts.clone(), r.clone()))
        .collect();
    out.sort_by(|a, b| a.1.cmp(&b.1));
    out
}

/// The Owner's posts an ask from `from_channel`/`from_thread` carries **without naming them**, from the
/// asking thread (`thread`, as Slack returned it), first [`OWNER_AUTO_MAX`]:
/// 1. the post that started the thread, when the Owner wrote it;
/// 2. when the thread was started by a request the gateway posted (another Claude asked this one),
///    the Owner's posts that request carried ([`OWNER_POST_MARK`]) — so the Owner's words go on down
///    the chain without anyone naming them again.
///
/// **Only what started the thread** — never "the Owner's newest post": a thread holds the Owner's
/// words about other work too, and a newest post that answers something else would read as approval
/// of this ask. A later post counts only when the ask names it (`message_ids`, a link).
///
/// Like [`owner_candidates`], only places to look: each one is checked against Slack's author before it
/// counts. Nothing when no Owner is set.
pub fn auto_owner_candidates(
    from_channel: &str,
    from_thread: &str,
    thread: &[crate::chat::FetchedMsg],
    owner: &str,
) -> Vec<(AutoKind, MessageLink)> {
    if owner.is_empty() {
        return Vec::new();
    }
    let here = |ts: &str| MessageLink {
        url: String::new(),
        channel: from_channel.to_string(),
        ts: ts.to_string(),
        thread_ts: from_thread.to_string(),
    };
    let mut out: Vec<(AutoKind, MessageLink)> = Vec::new();
    let root = thread.iter().find(|m| m.ts == from_thread);
    if let Some(r) = root {
        if r.user == owner {
            out.push((AutoKind::Root, here(&r.ts)));
        }
    }
    if let Some(r) = root.filter(|r| r.user != owner && r.text.starts_with(REQUEST_MARK)) {
        for l in marked_links(&r.text) {
            if !out.iter().any(|(_, o)| o.channel == l.channel && o.ts == l.ts) {
                out.push((AutoKind::Passed, l));
            }
        }
    }
    out.truncate(OWNER_AUTO_MAX);
    out
}

/// Why the posts [`auto_owner_candidates`] finds are **not** picked up for this ask, or `None` to pick
/// them up. What started the asking thread is about the thread's own work, and a long thread asks for
/// other work too:
/// - the ask names the Owner's posts it is about (`named`: `message_ids` or links) — only those go;
/// - the issue at the head of the request is not the one in the asking thread's title — other work.
///
/// When neither tells (nothing named, an issue missing on either side), they are picked up as before.
pub fn skip_auto_owner(named: bool, request_issue: Option<&str>, thread_issue: Option<&str>) -> Option<String> {
    if named {
        return Some("the ask names its own posts".into());
    }
    match (request_issue, thread_issue) {
        (Some(r), Some(t)) if r != t => Some(format!("the ask is for {r}, the thread for {t}")),
        _ => None,
    }
}

/// The issue in a thread's name ([`request_issue`]'s rule, on the name alone).
pub fn title_issue(title: &str) -> Option<String> {
    first_issue(title)
}

/// The Owner's posts the requests already posted in `thread` (an asked thread, as Slack returned it)
/// carried, as (channel, ts): a follow-up does not attach the same post again unless it names it.
pub fn carried_posts(thread: &[crate::chat::FetchedMsg]) -> Vec<(String, String)> {
    thread
        .iter()
        .filter(|m| m.text.starts_with(REQUEST_MARK))
        .flat_map(|m| marked_links(&m.text))
        .map(|l| (l.channel, l.ts))
        .collect()
}

fn parse_message_link(url: &str) -> Option<MessageLink> {
    let after = url.strip_prefix("https://")?;
    let (host, path) = after.split_once('/')?;
    if !host.ends_with(".slack.com") {
        return None;
    }
    let (path, query) = path.split_once('?').unwrap_or((path, ""));
    let mut parts = path.trim_end_matches('/').split('/');
    if parts.next()? != "archives" {
        return None;
    }
    let channel = parts.next()?;
    let p = parts.next()?.strip_prefix('p')?;
    if parts.next().is_some()
        || channel.is_empty()
        || !channel.chars().all(|c| c.is_ascii_alphanumeric())
        || p.len() != 16
        || !p.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    let ts = format!("{}.{}", &p[..10], &p[10..]);
    // `&amp;` when the link was copied out of Slack's own escaped text. **A `thread_ts` without its dot
    // is put back in shape**: agents write links by hand that way (`thread_ts=1796574856772659`), Slack
    // answered that thread as nothing, and every Owner post linked so was refused as "Slack did not
    // return it" (2026-12-07, 12 times in one evening)
    let thread_ts = query
        .replace("&amp;", "&")
        .split('&')
        .find_map(|kv| kv.strip_prefix("thread_ts=").map(str::to_string))
        .and_then(|t| crate::chat::slack::SlackId::message_ts(&t, true).ok())
        .unwrap_or_else(|| ts.clone());
    Some(MessageLink { url: url.to_string(), channel: channel.to_string(), ts, thread_ts })
}

/// Longest stretch of a quoted post handed on (a long post would crowd out the request).
const QUOTE_MAX_CHARS: usize = 2000;

/// The Owner's post at `link` among `thread` (its thread, as Slack returned it), or why it is not one.
/// Only a post **written by `owner`** counts; the post before it comes along as context.
pub fn pick_owner_post(
    thread: &[crate::chat::FetchedMsg],
    link: &MessageLink,
    owner: &str,
) -> Result<crate::chat::OwnerQuote, &'static str> {
    if owner.is_empty() {
        return Err("no Owner is set");
    }
    let mut rows: Vec<&crate::chat::FetchedMsg> = thread.iter().collect();
    rows.sort_by(|a, b| a.ts.cmp(&b.ts));
    let at = rows.iter().position(|m| m.ts == link.ts).ok_or("the post was not found")?;
    let m = rows[at];
    if m.user != owner {
        return Err("the post is not the Owner's");
    }
    let cut = |t: &str| crate::text::truncate_chars(t, QUOTE_MAX_CHARS);
    Ok(crate::chat::OwnerQuote {
        user: m.user.clone(),
        channel: link.channel.clone(),
        ts: m.ts.clone(),
        permalink: link.url.clone(),
        text: cut(&m.text),
        // The nearest post before it that a person or an agent wrote: the gateway's own notices say
        // nothing about what the Owner answered
        before: rows[..at].iter().rev().find(|p| !is_gateway_notice(&p.text)).map(|p| crate::chat::QuotedPost {
            user: p.user.clone(),
            ts: p.ts.clone(),
            text: cut(&p.text),
        }),
    })
}

/// One of the gateway's own notices in a thread (a progress copy, the ask board, the line saying an ask
/// went out, the line saying a thread ended), in either language. Never taken as the post before an
/// Owner's post ([`pick_owner_post`]).
pub fn is_gateway_notice(text: &str) -> bool {
    const STARTS: &[&str] = &[
        ":outbox_tray:",
        ":clipboard: *Asks from this thread*",
        ":clipboard: *このスレッドからの依頼*",
        ":clipboard: *このスレッドから出した依頼",
        ":white_check_mark: *Progress in ",
        ":black_square_for_stop: *Progress in ",
        ":hourglass_flowing_sand: *Progress in ",
        "✅ Progress in the asked thread",
        "⏹ Progress in the asked thread",
        "⏳ Progress in the asked thread",
        "✅ 依頼先のスレッドの途中経過",
        "⏹ 依頼先のスレッドの途中経過",
        "⏳ 依頼先のスレッドの途中経過",
        "Thread done and session exited",
        ":clipboard: Progress of the work in ",
    ];
    const HAS: &[&str] = &[
        "の途中経過*",
        "がこのスレッドを完了にして、セッションを終えました",
        "so the Claude here has stopped",
        "ここの Claude の作業",
        "の作業の進み具合",
    ];
    let t = text.trim_start();
    STARTS.iter().any(|p| t.starts_with(p)) || HAS.iter().any(|h| t.contains(h))
}

/// [`notify_targets`] for a thread that is about to ask: itself, and the top of its chain.
/// One target when it is the top. Only the top mentions the Owner.
pub fn notify_targets_from(
    rows: &std::collections::HashMap<String, (String, AskedFrom)>,
    channel: &str,
    thread_ts: &str,
) -> Vec<NotifyTarget> {
    let mut up = notify_targets(rows, channel, thread_ts);
    let me = NotifyTarget {
        channel: channel.to_string(),
        thread_ts: thread_ts.to_string(),
        mention_owner: up.is_empty(),
    };
    match up.pop() {
        None => vec![me],
        Some(top) => vec![me, top],
    }
}

#[cfg(test)]
mod same_issue_tests {
    use super::*;

    #[test]
    fn the_issue_is_read_from_the_head_of_the_request_then_the_title() {
        assert_eq!(request_issue(None, "[OPS-41](https://l/OPS-41) do it").as_deref(), Some("OPS-41"));
        assert_eq!(request_issue(None, "**WORK-322** plan\nmore").as_deref(), Some("WORK-322"));
        assert_eq!(request_issue(None, "Please look at OPS-7 today").as_deref(), Some("OPS-7"));
        assert_eq!(request_issue(Some("HOME-3 fix"), "no issue up here\nOPS-9 below").as_deref(), Some("HOME-3"));
        assert_eq!(request_issue(None, "no issue up here\nOPS-9 below"), None, "only the first line");
        assert_eq!(request_issue(None, "xOPS-1 OPS-123456 A-1 ops-2"), None);
        let far = format!("{} OPS-5", "x".repeat(130));
        assert_eq!(request_issue(None, &far), None, "past the head");
    }

    fn row(ch: &str, title: &str, issue: Option<&str>, state: AskState, reopenable: bool) -> AskedFrom {
        AskedFrom {
            channel: ch.into(),
            thread_ts: "1.1".into(),
            state,
            outstanding: false,
            missed: 0,
            origin_closed: false,
            line: None,
            title: Some(title.into()),
            stop_owed: None,
            reopenable,
            issue: issue.map(str::to_string),
            exit_closed: None,
            last_kind: None,
        }
    }

    #[test]
    fn the_newest_open_thread_for_the_issue_is_found() {
        use AskState::*;
        let rows: std::collections::HashMap<String, (String, AskedFrom)> = [
            ("10.1", "C2", row("C1", "x", Some("OPS-41"), Approved, false)),
            ("30.1", "C2", row("C1", "OPS-41 old record", None, Approved, false)),
            ("20.1", "C2", row("C1", "x", Some("OPS-41"), Ended, true)),
            ("40.1", "C2", row("C1", "x", Some("OPS-41"), Ended, false)),
            ("50.1", "C3", row("C1", "x", Some("OPS-41"), Approved, false)),
            ("60.1", "C2", row("C9", "x", Some("OPS-41"), Approved, false)),
            ("70.1", "C2", row("C1", "x", Some("OPS-42"), Approved, false)),
        ]
        .into_iter()
        .map(|(ts, ch, r)| (ts.to_string(), (ch.to_string(), r)))
        .collect();
        let off = Switch::Off;
        assert_eq!(same_issue_thread(&rows, "C2", "C1", "OPS-41", off).as_deref(), Some("30.1"));
        let mut rows = rows;
        rows.remove("30.1");
        assert_eq!(same_issue_thread(&rows, "C2", "C1", "OPS-41", off).as_deref(), Some("20.1"), "closed from afar still counts");
        // Once any close opens again on a follow-up, a thread closed for good counts too
        assert_eq!(same_issue_thread(&rows, "C2", "C1", "OPS-41", Switch::On).as_deref(), Some("40.1"));
        assert_eq!(same_issue_thread(&rows, "C2", "C1", "OPS-99", off), None);
    }
}

#[cfg(test)]
mod frame_tests {
    use crate::bridge::gateway::link::{decode, encode, LinkFrame};

    #[test]
    fn ask_frames_roundtrip() {
        for f in [
            LinkFrame::AskChannel {
                req_id: "r1".into(),
                from_channel: "C1".into(),
                from_thread: "1.1".into(),
                to_channel: "C2".into(),
                to_thread: None,
                text: "exit".into(),
                title: Some("Check the sandbox".into()),
                covers: vec!["1.2".into()],
                new_thread: true,
                from_title: Some("OPS-1 a job".into()),
            },
            LinkFrame::AskAnswer { req_id: "r1".into(), result: Err("no".into()) },
            LinkFrame::AgentReply {
                channel: "C2".into(),
                thread_ts: "2.2".into(),
                ts: "2.3".into(),
                text: "done".into(),
                needs_human: true,
                outcome: "reply".into(),
                posted_in_asker: true,
                kind: "progress".into(),
                covers: vec!["2.1".into()],
                files: vec![crate::chat::InboundFile { id: "F1".into(), name: "log.txt".into() }],
            },
        ] {
            assert_eq!(decode(&encode(&f)), Some(f));
        }
    }

    /// A machine too old to send `covers` still asks: the gateway reads its frame as covering nothing.
    #[test]
    fn an_older_machines_ask_has_no_covers() {
        let old = r#"{"t":"ask_channel","req_id":"r","from_channel":"C1","from_thread":"1.1","to_channel":"C2","text":"x"}"#;
        match decode(old) {
            Some(LinkFrame::AskChannel { covers, .. }) => assert!(covers.is_empty()),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_machine_never_takes_a_frame_meant_for_the_gateway() {
        let f = LinkFrame::NeedsHuman { channel: "C".into(), thread_ts: "1".into(), ts: "2".into(), closed_too: false, what: String::new(), todo: String::new() };
        assert!(crate::bridge::machine::FromRelay::of(f).is_none());
    }

    #[test]
    fn an_agent_message_reaches_the_machine_as_a_delivery() {
        let d = super::AgentDelivery { scheduled: None,
            channel: "C2".into(),
            thread_ts: "2.1".into(),
            ts: "2.1".into(),
            text: "hi".into(),
            origin_channel: Some("C1".into()),
            origin_thread: Some("1.1".into()),
            kind: super::DeliveryKind::Ask,
            needs_human: false,
            quotes: Default::default(),
            auto_title: None,
            files: Vec::new(),
        };
        let f = LinkFrame::AgentMessage { msg: serde_json::to_value(&d).unwrap() };
        match crate::bridge::machine::FromRelay::of(f) {
            Some(crate::bridge::machine::FromRelay::AgentMessage(got)) => assert_eq!(got, d),
            _ => panic!("not delivered as an agent message"),
        }
    }
}

#[cfg(test)]
mod decision_tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn a_thread_further_down_the_chain_is_found_with_the_threads_in_between() {
        // #top asked #lead (L1); L1 asked #repo (R1); R1 asked #deep (D1). #lead also asked #repo (R2) from L9
        let mut rows: HashMap<String, (String, AskedFrom)> = HashMap::new();
        rows.insert("L1".into(), ("C_LEAD".into(), row("C_TOP", "T1", AskState::Approved)));
        rows.insert("R1".into(), ("C_REPO".into(), row("C_LEAD", "L1", AskState::Approved)));
        rows.insert("D1".into(), ("C_DEEP".into(), row("C_REPO", "R1", AskState::Approved)));
        rows.insert("R2".into(), ("C_REPO".into(), row("C_LEAD", "L9", AskState::Approved)));
        let p = |c: &str, t: &str| (c.to_string(), t.to_string());
        assert_eq!(direct_path(&rows, "C_REPO", "R1", "C_TOP"), Some(vec![p("C_LEAD", "L1")]));
        assert_eq!(direct_path(&rows, "C_DEEP", "D1", "C_TOP"), Some(vec![p("C_LEAD", "L1"), p("C_REPO", "R1")]), "top first");
        // Its own ask is a plain follow-up, not a direct one
        assert_eq!(direct_path(&rows, "C_LEAD", "L1", "C_TOP"), None);
        // Not under any of #top's asks: L9 was never asked by #top
        assert_eq!(direct_path(&rows, "C_REPO", "R2", "C_TOP"), None);
        // A ts in another channel does not count, nor a thread nobody asked
        assert_eq!(direct_path(&rows, "C_OTHER", "R1", "C_TOP"), None);
        assert_eq!(direct_path(&rows, "C_REPO", "R9", "C_TOP"), None);
        // A broken record that loops back ends the walk
        rows.insert("X1".into(), ("C_X".into(), row("C_Y", "Y1", AskState::Approved)));
        rows.insert("Y1".into(), ("C_Y".into(), row("C_X", "X1", AskState::Approved)));
        assert_eq!(direct_path(&rows, "C_X", "X1", "C_TOP"), None);

        let below: Vec<(String, String)> = asked_by(&rows, "C_LEAD", "L1").into_iter().map(|(c, t, _)| (c, t)).collect();
        assert_eq!(below, vec![p("C_REPO", "R1")]);
        assert!(asked_by(&rows, "C_DEEP", "D1").is_empty());
    }

    fn row(ch: &str, th: &str, s: AskState) -> AskedFrom {
        AskedFrom {
            channel: ch.into(),
            thread_ts: th.into(),
            state: s,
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
        }
    }

    #[test]
    fn follow_ups_need_an_approved_link_from_the_same_channel() {
        let ok = row("C1", "1.1", AskState::Approved);
        assert!(check_follow_up(Some(&ok), "C1", "1.1", true).is_ok());
        assert!(check_follow_up(None, "C1", "1.1", true).is_err());
        assert!(check_follow_up(Some(&ok), "C1", "9.9", true).is_ok(), "another thread of the channel that asked");
        assert!(check_follow_up(Some(&ok), "C9", "1.1", true).unwrap_err().contains("this channel"), "another channel");
        let ended = row("C1", "1.1", AskState::Ended);
        assert!(check_follow_up(Some(&ended), "C1", "1.1", true).unwrap_err().contains("new thread"));
        assert!(check_follow_up(Some(&ended), "C1", "9.9", true).unwrap_err().contains("new thread"), "closed stays closed");
        assert!(check_follow_up(Some(&ok), "C1", "1.1", false).unwrap_err().contains("offline"));
    }

    #[test]
    fn reads_are_open_to_the_channel_that_asked() {
        let ok = row("C1", "1.1", AskState::Approved);
        assert_eq!(check_read(Some(&ok), "C1", "1.1"), Ok(false));
        assert_eq!(check_read(Some(&ok), "C1", "9.9"), Ok(false), "another thread of the channel");
        assert!(check_read(Some(&ok), "C9", "1.1").is_err(), "another channel");
        assert!(check_read(None, "C1", "1.1").is_err(), "a thread nobody asked");
        assert_eq!(check_read(Some(&row("C1", "1.1", AskState::Ended)), "C1", "9.9"), Ok(true), "an ended exchange is still readable");
    }

    #[test]
    fn a_follow_up_from_another_thread_takes_the_exchange_over() {
        let ok = row("C1", "1.1", AskState::Approved);
        assert!(!takes_over(&ok, "C1", "1.1"));
        assert!(takes_over(&ok, "C1", "9.9"));
        assert!(!takes_over(&ok, "C9", "9.9"));
    }

    #[test]
    fn closing_a_thread_lists_every_open_ask_below_it_parents_first() {
        // Top(C0/0.1) → Middle(C1/1.1) → two leaves (C2/2.1, C3/3.1); C2 asked C4/4.1 in turn.
        // C5/5.1 was asked from the middle but has ended (not listed); C6/6.1 hangs off another thread.
        let mut rows = HashMap::new();
        rows.insert("1.1".to_string(), ("C1".to_string(), row("C0", "0.1", AskState::Approved)));
        rows.insert("2.1".to_string(), ("C2".to_string(), row("C1", "1.1", AskState::Approved)));
        rows.insert("3.1".to_string(), ("C3".to_string(), row("C1", "1.1", AskState::Approved)));
        rows.insert("4.1".to_string(), ("C4".to_string(), row("C2", "2.1", AskState::Approved)));
        rows.insert("5.1".to_string(), ("C5".to_string(), row("C1", "1.1", AskState::Ended)));
        rows.insert("6.1".to_string(), ("C6".to_string(), row("C9", "9.1", AskState::Approved)));
        // C5 ended earlier but its own ask C8/8.1 is still open: reached through it
        rows.insert("8.1".to_string(), ("C8".to_string(), row("C5", "5.1", AskState::Approved)));
        let pair = |c: &str, t: &str| (c.to_string(), t.to_string());
        assert_eq!(
            open_asks_below(&rows, "C1", "1.1"),
            vec![pair("C2", "2.1"), pair("C3", "3.1"), pair("C4", "4.1"), pair("C8", "8.1")]
        );
        assert_eq!(open_asks_below(&rows, "C0", "0.1")[0], pair("C1", "1.1"), "from the top, the middle first");
        assert!(open_asks_below(&rows, "C4", "4.1").is_empty(), "a leaf asked nobody");
        // Same ts, another channel: not the closed thread's ask
        assert!(open_asks_below(&rows, "C7", "1.1").is_empty());
    }

    #[test]
    fn closing_a_looped_record_still_ends() {
        let mut rows = HashMap::new();
        rows.insert("1.1".to_string(), ("C1".to_string(), row("C2", "2.1", AskState::Approved)));
        rows.insert("2.1".to_string(), ("C2".to_string(), row("C1", "1.1", AskState::Approved)));
        assert_eq!(open_asks_below(&rows, "C1", "1.1"), vec![("C2".to_string(), "2.1".to_string())]);
    }

    #[test]
    fn new_asks_refuse_dms() {
        assert!(check_new("D1").is_err());
        assert!(check_new("C2").is_ok());
    }

    #[test]
    fn a_three_level_chain_tells_the_asker_and_the_top_and_mentions_only_the_top() {
        // Top(C0/0.1) → Middle(C1/1.1) → project(C2/2.1)
        let mut rows = HashMap::new();
        rows.insert("1.1".to_string(), ("C1".to_string(), row("C0", "0.1", AskState::Approved)));
        rows.insert("2.1".to_string(), ("C2".to_string(), row("C1", "1.1", AskState::Approved)));
        assert_eq!(
            notify_targets(&rows, "C2", "2.1"),
            vec![
                NotifyTarget { channel: "C1".into(), thread_ts: "1.1".into(), mention_owner: false },
                NotifyTarget { channel: "C0".into(), thread_ts: "0.1".into(), mention_owner: true },
            ]
        );
    }

    #[test]
    fn one_level_sends_one_notice_with_the_mention() {
        let mut rows = HashMap::new();
        rows.insert("1.1".to_string(), ("C1".to_string(), row("C0", "0.1", AskState::Approved)));
        assert_eq!(
            notify_targets(&rows, "C1", "1.1"),
            vec![NotifyTarget { channel: "C0".into(), thread_ts: "0.1".into(), mention_owner: true }]
        );
    }

    #[test]
    fn a_thread_nobody_asked_has_nobody_to_tell() {
        assert!(notify_targets(&HashMap::new(), "C1", "1.1").is_empty());
    }

    #[test]
    fn a_broken_record_that_loops_still_ends() {
        let mut rows = HashMap::new();
        rows.insert("1.1".to_string(), ("C1".to_string(), row("C2", "2.1", AskState::Approved)));
        rows.insert("2.1".to_string(), ("C2".to_string(), row("C1", "1.1", AskState::Approved)));
        assert!(notify_targets(&rows, "C1", "1.1").len() <= 2);
    }

    #[test]
    fn an_ended_exchange_tells_nobody_that_a_person_is_needed() {
        let mut rows = HashMap::new();
        rows.insert("1.1".to_string(), ("C1".to_string(), row("C0", "0.1", AskState::Ended)));
        assert!(notify_targets(&rows, "C1", "1.1").is_empty());
        let mut closed = row("C0", "0.1", AskState::Approved);
        closed.origin_closed = true;
        rows.insert("1.1".to_string(), ("C1".to_string(), closed));
        assert!(notify_targets(&rows, "C1", "1.1").is_empty());
    }

    #[test]
    fn a_stuck_agent_reaches_the_asker_of_a_closed_exchange() {
        // The real case: the asker (C0/0.1) closed the thread it asked (C1/1.1), and a late reply
        // woke that thread's agent into a screen nobody answered
        let mut rows = HashMap::new();
        let mut closed = row("C0", "0.1", AskState::Ended);
        closed.origin_closed = true;
        rows.insert("1.1".to_string(), ("C1".to_string(), closed));
        assert!(notify_targets(&rows, "C1", "1.1").is_empty());
        assert_eq!(
            notify_targets_closed_too(&rows, "C1", "1.1"),
            vec![NotifyTarget { channel: "C0".into(), thread_ts: "0.1".into(), mention_owner: true }]
        );
        assert!(notify_targets_closed_too(&HashMap::new(), "C1", "1.1").is_empty());
    }

    #[test]
    fn the_chain_stops_below_an_ended_link() {
        // Top(C0/0.1) → Middle(C1/1.1) ended; Middle → project(C2/2.1) still on: the middle is the top now
        let mut rows = HashMap::new();
        rows.insert("1.1".to_string(), ("C1".to_string(), row("C0", "0.1", AskState::Ended)));
        rows.insert("2.1".to_string(), ("C2".to_string(), row("C1", "1.1", AskState::Approved)));
        assert_eq!(
            notify_targets(&rows, "C2", "2.1"),
            vec![NotifyTarget { channel: "C1".into(), thread_ts: "1.1".into(), mention_owner: true }]
        );
    }

    #[test]
    fn a_record_in_another_channel_with_the_same_ts_is_not_the_one() {
        let mut rows = HashMap::new();
        rows.insert("1.1".to_string(), ("C9".to_string(), row("C0", "0.1", AskState::Approved)));
        assert!(notify_targets(&rows, "C1", "1.1").is_empty());
        // …nor a link up the chain
        rows.insert("2.1".to_string(), ("C2".to_string(), row("C1", "1.1", AskState::Approved)));
        assert_eq!(
            notify_targets(&rows, "C2", "2.1"),
            vec![NotifyTarget { channel: "C1".into(), thread_ts: "1.1".into(), mention_owner: true }]
        );
    }

    #[test]
    fn any_thread_of_the_asking_channel_may_end_an_ask() {
        let ok = row("C1", "1.1", AskState::Approved);
        assert_eq!(check_end(Some(&ok), "C1", "1.1"), Ok(EndCheck { ended: false, aside: false }));
        assert_eq!(check_end(Some(&ok), "C1", "9.9"), Ok(EndCheck { ended: false, aside: true }), "another thread: marked");
        assert!(check_end(Some(&ok), "C9", "1.1").is_err(), "another channel");
        assert!(check_end(None, "C1", "1.1").is_err(), "a thread nobody asked");
        let ended = row("C1", "1.1", AskState::Ended);
        assert_eq!(check_end(Some(&ended), "C1", "1.1"), Ok(EndCheck { ended: true, aside: false }), "ending twice is fine");
    }

    #[test]
    fn a_follow_up_reopens_only_a_marked_close_from_the_asking_channel() {
        let off = Switch::Off;
        let mut r = row("C1", "1.1", AskState::Ended);
        assert!(!reopens(Some(&r), "C1", off), "closed by its own thread: stays closed");
        r.reopenable = true;
        assert!(reopens(Some(&r), "C1", off));
        assert!(!reopens(Some(&r), "C9", off), "another channel");
        r.state = AskState::Approved;
        assert!(!reopens(Some(&r), "C1", off), "open already");
        assert!(!reopens(None, "C1", off));
    }

    #[test]
    fn with_reopen_on_any_close_opens_again_from_the_asking_channel() {
        let r = row("C1", "1.1", AskState::Ended); // closed by its own thread, or by an exit above
        assert!(reopens(Some(&r), "C1", Switch::On));
        assert!(!reopens(Some(&r), "C9", Switch::On), "another channel still may not");
        assert!(!reopens(Some(&row("C1", "1.1", AskState::Approved)), "C1", Switch::On), "open already");
        // observe: refused as before, and known to be one that on would open
        assert!(!reopens(Some(&r), "C1", Switch::Observe));
        assert!(would_reopen(Some(&r), "C1", Switch::Observe));
        assert!(!would_reopen(Some(&r), "C1", Switch::On), "on opens it: nothing to write down");
        assert!(!would_reopen(Some(&r), "C9", Switch::Observe));
    }

    #[test]
    fn a_permalink_number_is_read_as_the_ts() {
        assert_eq!(plain_ts("p1795388813123456"), "1795388813.123456");
        assert_eq!(plain_ts("1795388813123456"), "1795388813.123456");
        assert_eq!(plain_ts(" 1795388813.123456 "), "1795388813.123456");
        assert_eq!(plain_ts("p12345"), "p12345", "not a permalink number: as given");
    }

    #[test]
    fn a_bulk_close_leaves_owed_and_moving_asks() {
        const DAY: u64 = 86_400_000;
        let now = 10 * DAY;
        let open = row("C1", "1.1", AskState::Approved);
        assert_eq!(bulk_skip(&open, 0, None, false, DAY, now), None, "old, still, owes nothing");
        assert_eq!(bulk_skip(&open, 0, Some(2 * DAY), false, DAY, now), None);
        assert_eq!(bulk_skip(&open, 0, Some(DAY / 2), false, DAY, now), Some("moved lately"), "its agent moved");
        assert_eq!(bulk_skip(&open, now - DAY / 2, None, false, DAY, now), Some("moved lately"), "asked lately");
        assert_eq!(bulk_skip(&open, 0, None, true, DAY, now), Some("owes a reply"), "below it owes");
        let owed = AskedFrom { outstanding: true, ..open.clone() };
        assert_eq!(bulk_skip(&owed, 0, None, false, DAY, now), Some("owes a reply"));
        let ended = row("C1", "1.1", AskState::Ended);
        assert_eq!(bulk_skip(&ended, 0, None, false, DAY, now), Some("ended"));
    }
}

#[cfg(test)]
mod project_tests {
    use super::read_project;

    fn dir_with(name: &str, file: &str, body: &str) -> std::path::PathBuf {
        let d = std::env::temp_dir().join(format!("agentgw-project-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        if !file.is_empty() {
            std::fs::write(d.join(file), body).unwrap();
        }
        d
    }

    #[test]
    fn project_text_is_cut_at_4096_bytes_on_a_char_boundary() {
        let d = dir_with("cut", "CLAUDE.md", &"あ".repeat(3000)); // 9000 bytes
        let t = read_project(&d);
        assert!(t.len() <= 4096 && t.len() > 4000, "{}", t.len());
        assert!(t.chars().all(|c| c == 'あ'));
    }

    #[test]
    fn readme_is_read_when_there_is_no_claude_md() {
        let d = dir_with("readme", "README.md", "# hello");
        assert_eq!(read_project(&d), "# hello");
    }

    #[test]
    fn a_link_to_a_file_outside_the_folder_is_not_read() {
        let outside = dir_with("outside", "secret.txt", "do not show");
        let d = dir_with("linkout", "", "");
        std::os::unix::fs::symlink(outside.join("secret.txt"), d.join("CLAUDE.md")).unwrap();
        assert_eq!(read_project(&d), "");
    }

    #[test]
    fn a_link_that_stays_inside_the_folder_is_read() {
        // This repo's own CLAUDE.md is a link into a folder inside it
        let d = dir_with("linkin", "", "");
        std::fs::create_dir_all(d.join(".private")).unwrap();
        std::fs::write(d.join(".private/CLAUDE.md"), "# notes").unwrap();
        std::os::unix::fs::symlink(d.join(".private/CLAUDE.md"), d.join("CLAUDE.md")).unwrap();
        assert_eq!(read_project(&d), "# notes");
    }

    #[test]
    fn a_folder_without_notes_reads_empty() {
        assert_eq!(read_project(&dir_with("none", "", "")), "");
    }
}

#[cfg(test)]
mod title_tests {
    use super::{TitleMode, auto_title, request_title};

    #[test]
    fn the_auto_title_is_led_by_the_issue_the_request_starts_with() {
        // The request as #agentops writes it: a linked issue, then what to do
        let text = "[OPS-29](https://linear.app/x/issue/OPS-29) A7: name both threads\nmore";
        assert_eq!(auto_title(Some("Auto titles"), text), "OPS-29 Auto titles");
        // The title already carries it: not twice
        assert_eq!(auto_title(Some("OPS-29 Auto titles"), text), "OPS-29 Auto titles");
        // No title: the first line, whose words start with the issue already
        assert_eq!(auto_title(None, text), "OPS-29 A7: name both threads");
        // A bare id leading the text counts too; a word with a dash that is not an issue does not
        assert_eq!(auto_title(Some("x"), "WORK-322 plan"), "WORK-322 x");
        assert_eq!(auto_title(Some("x"), "re-run the tests"), "x");
        assert_eq!(auto_title(Some("x"), "Ops-1 lower case"), "x");
    }

    #[test]
    fn the_auto_title_drops_the_cut_mark() {
        let t = auto_title(None, &"あ".repeat(100));
        assert_eq!(t.chars().count(), 59);
        assert!(!t.ends_with('…'));
    }

    #[test]
    fn the_setting_reads_off_observe_on() {
        assert_eq!(TitleMode::of(None), TitleMode::Off);
        assert_eq!(TitleMode::of(Some("bogus")), TitleMode::Off);
        assert_eq!(TitleMode::of(Some(" ON ")), TitleMode::On);
        assert_eq!(TitleMode::of(Some("observe")), TitleMode::Observe);
        assert_eq!(TitleMode::Off.title("x"), None);
        assert_eq!(TitleMode::Observe.title("x").map(|t| t.apply), Some(false));
        assert_eq!(TitleMode::On.title("x").map(|t| t.apply), Some(true));
        assert_eq!(TitleMode::On.title(""), None);
    }

    #[test]
    fn a_given_title_is_used_trimmed() {
        assert_eq!(request_title(Some("  Fix the sandbox "), "body"), "Fix the sandbox");
    }

    #[test]
    fn without_a_title_the_first_line_names_the_request() {
        assert_eq!(request_title(None, "\n## **Fix** the `bwrap` sandbox\nmore detail"), "Fix the bwrap sandbox");
        assert_eq!(request_title(Some(""), "first\nsecond"), "first");
    }

    #[test]
    fn a_long_title_is_cut_to_60_characters() {
        let t = request_title(None, &"あ".repeat(100));
        assert_eq!(t.chars().count(), 60);
        assert!(t.ends_with('…'));
    }

    #[test]
    fn a_link_in_the_title_becomes_its_words_before_the_cut() {
        let long = format!("ABC-1 [Check the notice](https://tracker.example/team/issue/ABC-1/{})", "x".repeat(80));
        assert_eq!(request_title(Some(&long), "body"), "ABC-1 Check the notice");
        assert_eq!(request_title(None, "ABC-2 <https://tracker.example/ABC-2|Fix it>\nmore"), "ABC-2 Fix it");
    }
}

#[cfg(test)]
mod owner_link_tests {
    use super::*;
    use crate::chat::FetchedMsg;

    fn post(ts: &str, user: &str, text: &str) -> FetchedMsg {
        FetchedMsg { ts: ts.into(), user: user.into(), text: text.into(), thread_ts: Some("1700000001.000100".into()) }
    }

    #[test]
    fn finds_message_links_in_any_wrapping() {
        let text = "OK: https://ws.slack.com/archives/C0AAAAAAAAA/p1700000003000300?thread_ts=1700000001.000100&cid=C0AAAAAAAAA\n\
                    and <https://ws.slack.com/archives/C0BBBBBBBBB/p1700000000000900|the thread> \
                    and [this](https://ws.slack.com/archives/C1/p1700000005000500?thread_ts=1700000001.000100&amp;cid=C1) \
                    again https://ws.slack.com/archives/C0AAAAAAAAA/p1700000003000300 \
                    not https://evil.example.com/archives/C1/p1700000005000500 nor https://ws.slack.com/archives/C1/p123 \
                    a fourth https://ws.slack.com/archives/C2/p1700000005000500";
        let got = owner_links(text);
        let ids: Vec<(&str, &str, &str)> =
            got.iter().map(|l| (l.channel.as_str(), l.ts.as_str(), l.thread_ts.as_str())).collect();
        assert_eq!(
            ids,
            vec![
                ("C0AAAAAAAAA", "1700000003.000300", "1700000001.000100"),
                ("C0BBBBBBBBB", "1700000000.000900", "1700000000.000900"),
                ("C1", "1700000005.000500", "1700000001.000100"),
            ],
            "duplicates, other hosts and short ids are skipped; at most {OWNER_LINKS_MAX}"
        );
        assert_eq!(got[1].url, "https://ws.slack.com/archives/C0BBBBBBBBB/p1700000000000900");
    }

    /// 2026-12-07: an agent wrote the link by hand with the thread's ts without its dot, and the Owner's
    /// post was refused as "Slack did not return it".
    #[test]
    fn a_thread_ts_written_without_its_dot_is_put_back_in_shape() {
        let link = owner_links("https://ws.slack.com/archives/C0COS/p1796576562957539?thread_ts=1796574856772659&cid=C0COS").remove(0);
        assert_eq!(link.ts, "1796576562.957539");
        assert_eq!(link.thread_ts, "1796574856.772659");
        let odd = owner_links("https://ws.slack.com/archives/C0COS/p1796576562957539?thread_ts=17965&cid=C0COS").remove(0);
        assert_eq!(odd.thread_ts, "1796576562.957539", "no timestamp at all: the post itself");
    }

    #[test]
    fn only_the_owners_own_post_is_taken() {
        let link = owner_links("https://ws.slack.com/archives/C9/p1700000005000500?thread_ts=1700000001.000100").remove(0);
        let thread = vec![
            post("1700000005.000500", "U_OWNER", "go ahead"),
            post("1700000001.000100", "U_OWNER", "sort this out"),
            post("1700000004.000400", "U_BOT", "may I start?"),
        ];
        let q = pick_owner_post(&thread, &link, "U_OWNER").unwrap();
        assert_eq!((q.user.as_str(), q.ts.as_str(), q.text.as_str()), ("U_OWNER", "1700000005.000500", "go ahead"));
        assert_eq!(q.channel, "C9");
        assert_eq!(q.permalink, link.url);
        // The post just before it (by time, whatever order Slack gave) comes along as context
        let b = q.before.unwrap();
        assert_eq!((b.user.as_str(), b.text.as_str()), ("U_BOT", "may I start?"));

        // Someone else's post, a missing post, or no Owner set: refused
        let bot = owner_links("https://ws.slack.com/archives/C9/p1700000004000400?thread_ts=1700000001.000100").remove(0);
        assert_eq!(pick_owner_post(&thread, &bot, "U_OWNER").unwrap_err(), "the post is not the Owner's");
        let gone = owner_links("https://ws.slack.com/archives/C9/p1700000009000000").remove(0);
        assert_eq!(pick_owner_post(&thread, &gone, "U_OWNER").unwrap_err(), "the post was not found");
        assert_eq!(pick_owner_post(&thread, &link, "").unwrap_err(), "no Owner is set");
        // A root post has nothing before it
        let root = owner_links("https://ws.slack.com/archives/C9/p1700000001000100").remove(0);
        assert!(pick_owner_post(&thread, &root, "U_OWNER").unwrap().before.is_none());
    }

    /// Where the gateway looks for one ask: the request's links, the Owner's posts it answers, and
    /// the gateway's lines on a passed-on request it answers — one step, and only in the asking thread.
    #[test]
    fn candidates_come_from_the_text_the_answered_posts_and_the_gateways_lines() {
        let at = |ts: &str, user: &str, text: &str| FetchedMsg {
            ts: ts.into(),
            user: user.into(),
            text: text.into(),
            thread_ts: Some("1700000010.000100".into()),
        };
        // The middle's thread: the top's request **as Slack gives it back** — line breaks gone, links in
        // `<…>` with `&amp;` (the heading's link to where it was asked, the gateway's mark naming the
        // Owner's post, then the top's words with a link of their own)
        let request = ":robot_face: follow-up from <#C0COS> ([link](<https://ws.slack.com/archives/C0COS/p1700000009000900?thread_ts=1700000001.000100&amp;cid=C0COS>)) \
                       :bust_in_silhouette: Owner's post, checked by agentgw: <https://ws.slack.com/archives/C0COS/p1700000008000800?thread_ts=1700000001.000100&amp;cid=C0COS>  \
                       deploy it; see also https://ws.slack.com/archives/C0OTHER/p1700000007000700";
        let thread = vec![
            at("1700000010.000100", "U_BOT", request),
            at("1700000011.000100", "U_OWNER", "also bump the docs"),
            at("1700000012.000100", "U_BOT", "unrelated"),
        ];
        let ids = |l: Vec<MessageLink>| -> Vec<(String, String, String, bool)> {
            l.into_iter().map(|l| (l.channel, l.ts, l.thread_ts, l.url.is_empty())).collect()
        };
        let own = |c: &str, t: &str, th: &str, no_url: bool| (c.to_string(), t.to_string(), th.to_string(), no_url);

        // The middle answers the request: the Owner's post named on the gateway's line is followed —
        // not the heading's link, and not the link inside the top's own words
        let got = owner_candidates("deploying now", "C0LEAD", "1700000010.000100", &["1700000010.000100".into()], &thread, "U_OWNER");
        assert_eq!(ids(got), vec![own("C0COS", "1700000008.000800", "1700000001.000100", false)]);

        // No message_ids: nothing stands in — not the newest request, which may be about other work
        let older = ":robot_face: request from <#C0COS> :bust_in_silhouette: Owner's post, checked by agentgw: \
                     <https://ws.slack.com/archives/C0COS/p1700000002000200>  an older job";
        let mut with_old = thread.clone();
        with_old.push(at("1700000009.000100", "U_BOT", older));
        assert!(owner_candidates("deploying", "C0LEAD", "1700000010.000100", &[], &with_old, "U_OWNER").is_empty());

        // The Owner's own post in the asking thread, answered: taken as it is (its link is asked of Slack)
        let got = owner_candidates("", "C0LEAD", "1700000010.000100", &["1700000011.000100".into()], &thread, "U_OWNER");
        assert_eq!(ids(got), vec![own("C0LEAD", "1700000011.000100", "1700000010.000100", true)]);

        // Not answered → not looked at, whatever the thread holds (no request here: nothing stands in);
        // a ts from another thread is not found
        assert!(owner_candidates("", "C0LEAD", "1700000010.000100", &[], &thread[1..], "U_OWNER").is_empty());
        assert!(owner_candidates("", "C0LEAD", "1700000010.000100", &["1700000099.000100".into()], &thread, "U_OWNER").is_empty());
        // A post that is not the Owner's and has no gateway line adds nothing
        assert!(owner_candidates("", "C0LEAD", "1700000010.000100", &["1700000012.000100".into()], &thread, "U_OWNER").is_empty());

        // The text's links come first; the total stays at OWNER_LINKS_MAX, without duplicates
        let text = "https://ws.slack.com/archives/C0COS/p1700000008000800 https://ws.slack.com/archives/C1/p1700000001000100 \
                    https://ws.slack.com/archives/C2/p1700000002000200";
        let all = ["1700000010.000100".to_string(), "1700000011.000100".to_string()];
        let got = owner_candidates(text, "C0LEAD", "1700000010.000100", &all, &thread, "U_OWNER");
        assert_eq!(got.len(), OWNER_LINKS_MAX);
        assert_eq!(got.iter().map(|l| l.channel.as_str()).collect::<Vec<_>>(), ["C0COS", "C1", "C2"]);
        // With no Owner set, an answered post is never taken as the Owner's
        let got = owner_candidates("", "C0LEAD", "1700000010.000100", &["1700000011.000100".into()], &thread, "");
        assert!(got.is_empty(), "{got:?}");
    }

    #[test]
    fn what_started_the_thread_is_skipped_when_named_or_for_other_work() {
        assert!(skip_auto_owner(true, Some("OPS-1"), Some("OPS-1")).is_some());
        assert!(skip_auto_owner(false, Some("OPS-56"), Some("WORK-322")).is_some());
        assert_eq!(skip_auto_owner(false, Some("OPS-1"), Some("OPS-1")), None);
        assert_eq!(skip_auto_owner(false, None, Some("OPS-1")), None);
        assert_eq!(skip_auto_owner(false, Some("OPS-1"), None), None);
        assert_eq!(title_issue("WORK-322 agentops redesign").as_deref(), Some("WORK-322"));
        assert_eq!(title_issue("no issue here"), None);
    }

    #[test]
    fn the_post_before_an_owners_post_is_never_a_gateway_notice() {
        let at = |ts: &str, user: &str, text: &str| FetchedMsg { ts: ts.into(), user: user.into(), text: text.into(), thread_ts: Some("1.0".into()) };
        let thread = vec![
            at("1.0", "U_OWNER", "fix the link"),
            at("1.1", "U_BOT", "ready to deploy abc1234?"),
            at("1.2", "U_BOT", "✅ Progress in the asked thread — Fix it — answered\ndone"),
            at("1.3", "U_BOT", ":outbox_tray: **Asked #repo:** Fix it"),
            at("1.4", "U_BOT", "Thread done and session exited. To continue, write here again."),
            at("1.5", "U_OWNER", "deploy it"),
        ];
        let link = MessageLink { url: String::new(), channel: "C1".into(), ts: "1.5".into(), thread_ts: "1.0".into() };
        let q = pick_owner_post(&thread, &link, "U_OWNER").unwrap();
        assert_eq!(q.before.map(|b| b.ts), Some("1.1".to_string()));
        for t in [
            ":clipboard: *このスレッドからの依頼*(22:00 更新)",
            ":hourglass_flowing_sand: *<https://x|依頼先のスレッド>の途中経過* — x",
            "<#C1> がこのスレッドを完了にして、セッションを終えました。",
        ] {
            assert!(is_gateway_notice(t), "{t}");
        }
        assert!(!is_gateway_notice("shall I also bump the docs?"));
        // Only notices before it: no post before
        let only = vec![at("1.4", "U_BOT", "Thread done and session exited."), at("1.5", "U_OWNER", "deploy it")];
        assert!(pick_owner_post(&only, &link, "U_OWNER").unwrap().before.is_none());
    }

    #[test]
    fn the_owners_posts_in_the_asking_thread_are_picked_up_without_being_named() {
        let at = |ts: &str, user: &str, text: &str| FetchedMsg {
            ts: ts.into(),
            user: user.into(),
            text: text.into(),
            thread_ts: Some("1700000001.000100".into()),
        };
        let got = |thread: &[FetchedMsg], owner: &str| -> Vec<(AutoKind, String, String)> {
            auto_owner_candidates("C0COS", "1700000001.000100", thread, owner)
                .into_iter()
                .map(|(k, l)| (k, l.channel, l.ts))
                .collect()
        };
        let k = |kind: AutoKind, c: &str, t: &str| (kind, c.to_string(), t.to_string());

        // The Owner started the thread, a Claude asked a question, the Owner said yes: only the start.
        // The "yes" may answer other work in the same thread; it rides along only when the ask names it
        let cos = vec![
            at("1700000001.000100", "U_OWNER", "please fix the deploy script"),
            at("1700000002.000100", "U_BOT", "shall I also bump the docs?"),
            at("1700000003.000100", "U_OWNER", "yes"),
            at("1700000004.000100", "U_BOT", "asking #agentgw"),
        ];
        assert_eq!(got(&cos, "U_OWNER"), vec![k(AutoKind::Root, "C0COS", "1700000001.000100")]);
        // Its link points into the asking thread; the gateway asks Slack for the permalink
        let links = auto_owner_candidates("C0COS", "1700000001.000100", &cos, "U_OWNER");
        assert!(links.iter().all(|(_, l)| l.url.is_empty() && l.thread_ts == "1700000001.000100"));
        // Someone else started it: nothing, even with the Owner's later post in it
        let mut other = vec![at("1700000001.000100", "U_ALICE", "please fix it"), at("1700000002.000100", "U_BOT", "on it")];
        other.push(at("1700000005.000100", "U_OWNER", "go ahead"));
        assert!(got(&other, "U_OWNER").is_empty());
        // No Owner set: nothing at all
        assert!(got(&cos, "").is_empty());

        // A Lead's thread, started by the gateway's request carrying the Owner's post: passed on down
        let request = ":robot_face: request from <#C0TOP> :bust_in_silhouette: Owner's post, checked by agentgw: \
                       <https://ws.slack.com/archives/C0TOP/p1700000000000500?thread_ts=1700000000.000100&amp;cid=C0TOP>  fix it";
        let lead = vec![at("1700000001.000100", "U_BOT", request), at("1700000002.000100", "U_BOT", "asking the repo")];
        assert_eq!(got(&lead, "U_OWNER"), vec![k(AutoKind::Passed, "C0TOP", "1700000000.000500")]);
        // A plain bot post at the start (not a request) passes nothing on
        let plain = vec![at("1700000001.000100", "U_BOT", "note :bust_in_silhouette: Owner's post, checked by agentgw: <https://ws.slack.com/archives/C0TOP/p1700000000000500>")];
        assert!(got(&plain, "U_OWNER").is_empty());

        // What earlier requests in the asked thread carried
        let asked = vec![
            at("1800000001.000100", "U_BOT", request),
            at("1800000002.000100", "U_BOT", "done :bust_in_silhouette: Owner's post, checked by agentgw: <https://ws.slack.com/archives/C9/p1700000000000900>"),
        ];
        assert_eq!(carried_posts(&asked), vec![("C0TOP".to_string(), "1700000000.000500".to_string())]);
    }

    #[test]
    fn the_auto_quote_setting_reads_off_observe_on() {
        assert_eq!(Switch::of(None), Switch::Off);
        assert_eq!(Switch::of(Some("bogus")), Switch::Off);
        assert_eq!(Switch::of(Some(" Observe ")), Switch::Observe);
        assert_eq!(Switch::of(Some("on")), Switch::On);
    }

    #[test]
    fn quotes_ride_the_wire_and_reach_the_envelope() {
        let d = AgentDelivery { scheduled: None,
            channel: "C2".into(),
            thread_ts: "2.1".into(),
            ts: "2.1".into(),
            text: "deploy".into(),
            origin_channel: Some("C1".into()),
            origin_thread: Some("1.1".into()),
            kind: DeliveryKind::Ask,
            needs_human: false,
            quotes: crate::chat::OwnerQuotes { verified: Vec::new(), unverified: vec!["https://x".into()] },
            auto_title: None,
            files: Vec::new(),
        };
        let back: AgentDelivery = serde_json::from_value(serde_json::to_value(&d).unwrap()).unwrap();
        assert_eq!(back, d);
        // An older gateway's frame (no `quotes`) still reads
        let old = serde_json::json!({"channel":"C2","thread_ts":"2.1","ts":"2.1","text":"x","kind":"ask"});
        assert!(serde_json::from_value::<AgentDelivery>(old).unwrap().quotes.is_empty());
        let msg: crate::chat::InboundMsg = d.into();
        let env = crate::bridge::inbound::envelope(&msg, "2.1", None, 0);
        assert!(env.contains("could not verify this link as the Owner's own post, so it is not one: https://x"), "{env}");
    }
}
