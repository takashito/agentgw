//! How each thread here stands with the person: when it was finished (`done`), when its agent was
//! ended without that (`exit`), and whether its Claude asked the person something in words and still
//! waits for the answer. The bot's Home in Slack (`gateway::home`) reads it, and so does the status
//! Slack shows for a thread (`Reason::Question`).
//!
//! Kept in `thread-marks.json`, written at each change (they are rare). The first start with this
//! module reads the finish times of older threads back from their logs, once ([`backfill`]).

use crate::chat::ThreadKey;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const FILE: &str = "thread-marks.json";

/// All times are epoch milliseconds.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Mark {
    /// Marked done, and not written in since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done: Option<u64>,
    /// Ended without being marked done (`exit`), and not written in since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended: Option<u64>,
    /// The Claude asked the person something, and no one has written since.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked: Option<u64>,
}

/// What the Home needs of an ended thread once its record is dropped: `threads.json` forgets a thread
/// when Claude Code has deleted the conversation, and the day it was finished must not go with it.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Kept {
    #[serde(default)]
    pub title: String,
    /// The thread that asked for it (channel, thread ts).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked_by: Option<(String, String)>,
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub struct Marks {
    #[serde(default)]
    rows: BTreeMap<String, Mark>,
    #[serde(default)]
    kept: BTreeMap<String, Kept>,
    /// When each thread was last written in (ms): by a person, or by its Claude with a reply, a question
    /// or a permission prompt. Not by agentgw's own notices, nor by the progress of a turn.
    #[serde(default)]
    talked: BTreeMap<String, u64>,
    /// Whether the replies of older threads were read back into `talked` ([`backfill_talk`]).
    #[serde(default)]
    talk_read: bool,
    /// Which reading of the older threads' logs was done ([`BACKFILL`]).
    #[serde(default)]
    logs_read: u32,
    #[serde(skip)]
    path: Option<PathBuf>,
    /// Goes up with every change.
    #[serde(skip)]
    pub changes: u64,
}

impl Marks {
    pub fn load(dir: &crate::state_dir::StateDir) -> Marks {
        let path = dir.join(FILE);
        let mut m: Marks = std::fs::read_to_string(&path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
        m.path = Some(path);
        m
    }

    pub fn get(&self, key: &ThreadKey) -> Mark {
        self.rows.get(&key.to_string()).copied().unwrap_or_default()
    }

    /// The threads whose question to the person is still open.
    pub fn asking(&self) -> Vec<ThreadKey> {
        self.rows.iter().filter(|(_, m)| m.asked.is_some()).filter_map(|(k, _)| k.split_once(':').map(|(c, t)| ThreadKey::new(c, t))).collect()
    }

    /// The thread's agent was ended on purpose. `exit` in a thread already done, with nothing written
    /// since, leaves it done.
    pub fn ended(&mut self, key: &ThreadKey, done: bool, now: u64) {
        if !done && self.get(key).done.is_some() {
            return;
        }
        self.set(key, if done { Mark { done: Some(now), ..Default::default() } } else { Mark { ended: Some(now), ..Default::default() } });
    }

    /// The Claude's reply asks the person something.
    pub fn asked(&mut self, key: &ThreadKey, now: u64) {
        let m = self.get(key);
        self.set(key, Mark { asked: Some(now), ..m });
    }

    /// Something reached the thread: it is going again. Only a person's words (`answered`) settle
    /// what the Claude asked them.
    pub fn moved(&mut self, key: &ThreadKey, answered: bool) {
        let m = self.get(key);
        self.set(key, Mark { asked: m.asked.filter(|_| !answered), ..Default::default() });
    }

    /// A post of the thread's conversation was made at `at` (ms).
    pub fn talked(&mut self, key: &ThreadKey, at: u64) {
        if self.talked_at(key).is_none_or(|t| t < at) {
            self.talked.insert(key.to_string(), at);
            self.save();
        }
    }

    pub fn talked_at(&self, key: &ThreadKey) -> Option<u64> {
        self.talked.get(&key.to_string()).copied()
    }

    /// These threads' records are being dropped: hold on to what the Home shows of the ended ones.
    pub fn keep(&mut self, dropped: Vec<(ThreadKey, Kept)>) {
        for (key, k) in dropped {
            if self.rows.contains_key(&key.to_string()) {
                self.kept.insert(key.to_string(), k);
            } else {
                self.talked.remove(&key.to_string());
            }
        }
        self.save();
    }

    /// The ended threads whose records were dropped.
    pub fn kept(&self) -> impl Iterator<Item = (ThreadKey, &Kept)> {
        self.kept.iter().filter(|(k, _)| self.rows.contains_key(*k)).filter_map(|(k, v)| k.split_once(':').map(|(c, t)| (ThreadKey::new(c, t), v)))
    }

    fn unask(&mut self, key: &ThreadKey) {
        let m = self.get(key);
        self.set(key, Mark { asked: None, ..m });
    }

    fn set(&mut self, key: &ThreadKey, m: Mark) {
        if self.get(key) == m {
            return;
        }
        if m == Mark::default() {
            self.rows.remove(&key.to_string());
        } else {
            self.rows.insert(key.to_string(), m);
        }
        self.save();
    }

    fn save(&mut self) {
        self.changes += 1;
        let Some(path) = &self.path else { return };
        if let Ok(text) = serde_json::to_string(self)
            && let Err(e) = crate::state_dir::write_atomic_at(path, &text)
        {
            crate::log::LogCtx::default().error("bridge", &format!("{FILE} save failed: {e}"));
        }
    }

    /// Take in what the logs said, leaving alone every thread already on record.
    fn fill(&mut self, found: BTreeMap<String, Mark>, kept: BTreeMap<String, Kept>) {
        for (k, m) in found {
            self.rows.entry(k).or_insert(m);
        }
        for (k, v) in kept {
            self.kept.entry(k).or_insert(v);
        }
        self.logs_read = BACKFILL;
        self.save();
    }
}

/// Until agentgw told `exit` from `done` (2026-11-18), ending a thread was the one way to finish it.
const DONE_KNOWN_FROM_MS: u64 = 1_794_985_893_000;

/// Raised when the logs are read for something new, so they are read once more.
const BACKFILL: u32 = 4;

/// Read back when older threads were finished, from the log each thread has under `logs/by-thread`,
/// and which of the others wait for a person, from their conversations.
/// Once per state directory; slow with many logs, so it is run off the loop.
pub fn backfill(dir: &crate::state_dir::StateDir, agent: &crate::agent::AgentRef, book: &crate::bridge::activity::ActivityRef) {
    if book.lock().map(|b| b.marks.logs_read >= BACKFILL).unwrap_or(true) {
        return;
    }
    let threads = crate::bridge::state::Threads::load(dir);
    let logs: &Path = &dir.join("logs");
    let (mut found, mut kept, mut lost) = (BTreeMap::new(), BTreeMap::new(), 0);
    for e in std::fs::read_dir(logs.join("by-thread")).into_iter().flatten().flatten() {
        let Ok(raw) = std::fs::read(e.path().join("bridge.log")) else { continue };
        let log = String::from_utf8_lossy(&raw);
        let Some((k, m)) = from_log(&log) else { continue };
        let on_record = k.split_once(':').is_some_and(|(_, ts)| threads.entries.contains_key(ts));
        if !on_record {
            // Which thread asked is not in the log, and it would read as one the person started
            if asked_by_an_agent(&log, &k) {
                lost += 1;
            } else {
                kept.insert(k.clone(), Kept { title: title_in(&log), asked_by: None });
            }
        }
        found.insert(k, m);
    }
    let mut waiting = 0;
    for (ts, e) in &threads.entries {
        let (Some(sid), Some(ch)) = (&e.agent_id, &e.channel_id) else { continue };
        let key = ThreadKey::new(ch, ts);
        // Ended, or known from its own replies already
        if e.asked_by_thread() {
            // Marked before this was so
            if let Ok(mut b) = book.lock() {
                b.marks.unask(&key);
            }
            continue;
        }
        if found.contains_key(&key.to_string()) || crate::chat::is_quiet(ch) || book.lock().is_ok_and(|b| b.marks.get(&key) != Mark::default()) {
            continue;
        }
        // A conversation copied to another account goes on in a record of its own
        let records: Vec<String> = [Some(sid), e.claude_session.as_ref()].into_iter().flatten().filter_map(|s| agent.read_session(s)).collect();
        if let Some(t) = asked_in(&records, &key) {
            found.insert(key.to_string(), Mark { asked: Some(t), ..Default::default() });
            waiting += 1;
        }
    }
    let (n, back) = (found.len(), kept.len());
    if let Ok(mut b) = book.lock() {
        b.marks.fill(found, kept);
    }
    crate::log::LogCtx::default().info("bridge", &format!("read back how {n} older thread(s) stand; {back} no longer on record are kept, {lost} asked for by a thread unknown now are left out; {waiting} wait for a person"));
}

/// Read back, once, when the Claude of each older thread last replied in it: `threads.json` only has when
/// a person last wrote. Slow like [`backfill`], and run off the loop with it.
pub fn backfill_talk(dir: &crate::state_dir::StateDir, agent: &crate::agent::AgentRef, book: &crate::bridge::activity::ActivityRef) {
    if book.lock().map(|b| b.marks.talk_read).unwrap_or(true) {
        return;
    }
    let mut found: BTreeMap<String, u64> = BTreeMap::new();
    for (ts, e) in &crate::bridge::state::Threads::load(dir).entries {
        let (Some(sid), Some(ch)) = (&e.agent_id, &e.channel_id) else { continue };
        if crate::chat::is_quiet(ch) {
            continue;
        }
        let key = ThreadKey::new(ch, ts);
        let last = [Some(sid), e.claude_session.as_ref()].into_iter().flatten().filter_map(|s| agent.read_session(s)).filter_map(|r| last_reply(&r, &key)).max();
        if let Some(t) = last {
            found.insert(key.to_string(), t);
        }
    }
    let n = found.len();
    if let Ok(mut b) = book.lock() {
        for (k, t) in found {
            let at = b.marks.talked.entry(k).or_default();
            *at = t.max(*at);
        }
        b.marks.talk_read = true;
        b.marks.save();
    }
    crate::log::LogCtx::default().info("bridge", &format!("read back the last reply of {n} older thread(s)"));
}

/// When the newest reply posted in the thread went up, from the record of its conversation.
fn last_reply(record: &str, key: &ThreadKey) -> Option<u64> {
    let (channel, thread) = key.split();
    let mut calls = std::collections::HashSet::new();
    let mut last = None;
    for l in record.lines() {
        let (call, answer) = (l.contains("mcp__agentgw__reply"), l.contains("posted ts="));
        if !call && !answer {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(l) else { continue };
        for c in v["message"]["content"].as_array().into_iter().flatten() {
            if c["type"] == "tool_use" && c["name"] == "mcp__agentgw__reply" {
                let input = &c["input"];
                if input["channel_id"].as_str().is_none_or(|c| c == channel) && input["thread_ts"].as_str() == thread.as_deref() {
                    calls.extend(c["id"].as_str().map(String::from));
                }
            } else if c["type"] == "tool_result" && c["tool_use_id"].as_str().is_some_and(|id| calls.contains(id)) {
                // What `reply` answers with: the post it made
                let said = words_of(&c["content"]);
                let ts = said.split_once("posted ts=").map(|(_, t)| t.split(|c: char| !c.is_ascii_digit() && c != '.').next().unwrap_or_default().trim_end_matches('.'));
                last = last.max(ts.map(crate::bridge::gateway::board::ts_ms).filter(|t| *t > 0));
            }
        }
    }
    last
}

/// When a thread was last asked something nobody has answered, from the records of its conversation.
fn asked_in(records: &[String], key: &ThreadKey) -> Option<u64> {
    let (channel, thread) = key.split();
    let mut rows: Vec<(u64, serde_json::Value)> = records
        .iter()
        .flat_map(|r| r.lines())
        // The records are long, and nearly all of it is neither
        .filter(|l| l.contains("mcp__agentgw__reply") || l.contains("<channel source="))
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .filter_map(|v| Some((crate::clock::WallClock::parse_iso8601_ms(v["timestamp"].as_str()?)?, v)))
        .collect();
    rows.sort_by_key(|(t, _)| *t);
    let mut asked = None;
    for (t, v) in rows {
        let content = &v["message"]["content"];
        match v["type"].as_str() {
            Some("assistant") => {
                for c in content.as_array().into_iter().flatten().filter(|c| c["type"] == "tool_use" && c["name"] == "mcp__agentgw__reply") {
                    let input = &c["input"];
                    let here = input["channel_id"].as_str().is_none_or(|c| c == channel) && input["thread_ts"].as_str() == thread.as_deref();
                    let yes = |k: &str| input[k].as_bool().unwrap_or(input[k] == "true");
                    let kind = input["kind"].as_str().unwrap_or_default();
                    if here && reply_waits(input["text"].as_str().unwrap_or_default(), kind, yes("needs_human") || yes("owner_todo"), false) {
                        asked = Some(t);
                    }
                }
            }
            // Given between turns, or while one was running
            Some("user") if answers(&words_of(content)) => asked = None,
            Some("attachment") if v["attachment"]["type"] == "queued_command" && answers(&words_of(&v["attachment"]["prompt"])) => asked = None,
            _ => {}
        }
    }
    asked
}

fn words_of(content: &serde_json::Value) -> String {
    match content {
        serde_json::Value::String(s) => s.clone(),
        v => v.as_array().into_iter().flatten().filter_map(|c| c["text"].as_str()).collect::<Vec<_>>().join("\n"),
    }
}

/// Whether what was handed to the agent holds a person's message, which settles its question.
fn answers(text: &str) -> bool {
    text.lines().filter(|l| l.trim_start().starts_with("<channel source=")).any(|l| !l.contains(" from_channel="))
}

/// Whether a reply leaves the thread it is read in waiting for a person. `marked`: for a person, or
/// for their To-do list. A thread another agent opened never waits this way: what it needs of a person
/// goes to that agent, which asks them in its own thread.
pub fn reply_waits(text: &str, kind: &str, marked: bool, opened_by_agent: bool) -> bool {
    !opened_by_agent
        && (marked
            || match kind {
                "question" => true,
                "progress" => false,
                _ => asks_person(text),
            })
}

/// Whether the thread was opened by a request from another channel's agent: its first message is then
/// the bot's own post, which the log says was passed over.
fn asked_by_an_agent(log: &str, key: &str) -> bool {
    log.contains(&format!("dropped {key} — drop-bot-not-allowed"))
}

/// The last name the thread was given.
fn title_in(log: &str) -> String {
    log.lines().rev().find_map(|l| l.split_once("session renamed \"")).map(|(_, t)| t.trim_end_matches('"').to_string()).unwrap_or_default()
}

/// What one thread's log says of its last ending: `None` when it never ended, or went on after.
fn from_log(log: &str) -> Option<(String, Mark)> {
    const DONE: &str = "slack-events: session ended and thread marked done for ";
    const ENDED: &str = "slack-events: session ended for ";
    let mut last = None;
    for line in log.lines() {
        let at = || line.split(' ').next().and_then(crate::clock::WallClock::parse_iso8601_ms);
        if let Some((_, key)) = line.split_once(DONE) {
            last = at().map(|t| (key.trim().to_string(), Mark { done: Some(t), ..Default::default() }));
        } else if let Some((_, key)) = line.split_once(ENDED) {
            last = at().map(|t| {
                let m = if t < DONE_KNOWN_FROM_MS { Mark { done: Some(t), ..Default::default() } } else { Mark { ended: Some(t), ..Default::default() } };
                (key.trim().to_string(), m)
            });
        } else if line.contains(" disposition=") || line.contains(" user_prompt ") {
            last = None;
        }
    }
    last
}

/// Whether a reply to a person asks them something: its last words are a question, or ask them to
/// answer. Code and quotes are not its own words.
pub fn asks_person(text: &str) -> bool {
    let mut fenced = false;
    let lines: Vec<&str> = text
        .lines()
        .map(str::trim)
        .filter(|l| {
            if l.starts_with("```") {
                fenced = !fenced;
                return false;
            }
            !fenced && !l.is_empty() && !l.starts_with('>')
        })
        .collect();
    let from = lines.len().saturating_sub(3);
    lines[from..].iter().any(|l| {
        let l = l.trim_end_matches(|c: char| c.is_whitespace() || "*_~`)）」』\"'".contains(c));
        l.ends_with(['?', '？'])
            || ["ますか。", "ですか。", "でしょうか。", "ませんか。"].iter().any(|w| l.ends_with(w))
            || ["教えてください", "選んでください", "決めてください", "お知らせください", "返事をください"]
                .iter()
                .any(|w| l.trim_end_matches('。').ends_with(w))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_question_is_known_by_its_last_words() {
        for t in [
            "2つあります。\n\nこの2つを進めてよいですか?",
            "どちらにしますか？",
            "**A か B か、選んでください。**",
            "Shall I go on?",
            "進めてよいですか?\n\n(返事が無ければ待ちます)",
        ] {
            assert!(asks_person(t), "{t}");
        }
        for t in [
            "直しました。",
            "なぜ落ちたか? 鍵が切れていました。\n直しました。\n試験も通りました。\n入れました。",
            "Owner の原文:\n> これは何?\n直しました。",
            "```\nReally?\n```\nDone.",
            "",
        ] {
            assert!(!asks_person(t), "{t}");
        }
    }

    #[test]
    fn exit_in_a_thread_already_done_leaves_it_done() {
        let (mut m, k) = (Marks::default(), ThreadKey::new("C1", "1.0"));
        m.ended(&k, true, 5);
        m.ended(&k, false, 9);
        assert_eq!(m.get(&k), Mark { done: Some(5), ..Default::default() });
        m.moved(&k, true);
        m.ended(&k, false, 12);
        assert_eq!(m.get(&k), Mark { ended: Some(12), ..Default::default() }, "written in since: ended, not done");
    }

    #[test]
    fn only_a_persons_words_settle_a_question() {
        let (mut m, k) = (Marks::default(), ThreadKey::new("C1", "1.0"));
        m.asked(&k, 5);
        m.moved(&k, false);
        assert_eq!(m.get(&k).asked, Some(5), "an answer from another channel is not the person's");
        assert_eq!(m.asking(), [k.clone()]);
        m.moved(&k, true);
        assert_eq!(m.get(&k), Mark::default());
    }

    #[test]
    fn finishing_settles_everything_and_going_on_opens_it_again() {
        let (mut m, k) = (Marks::default(), ThreadKey::new("C1", "1.0"));
        m.asked(&k, 5);
        m.ended(&k, true, 9);
        assert_eq!(m.get(&k), Mark { done: Some(9), ..Default::default() });
        m.moved(&k, false);
        assert_eq!(m.get(&k), Mark::default());
        m.ended(&k, false, 12);
        assert_eq!(m.get(&k), Mark { ended: Some(12), ..Default::default() });
    }

    #[test]
    fn a_log_says_when_its_thread_was_finished() {
        let done = "2026-12-01T00:00:00.000Z info bridge pid=1 session=x slack-events: session ended and thread marked done for C1:1.5";
        let (k, m) = from_log(&format!("junk\n{done}\n2026-12-01T00:00:01.000Z info bridge pid=1 session=- later")).unwrap();
        assert_eq!((k.as_str(), m), ("C1:1.5", Mark { done: Some(1_796_083_200_000), ..Default::default() }));
        // Written in again after
        assert!(from_log(&format!("{done}\n2026-12-02T00:00:00.000Z info bridge pid=1 session=x disposition=reply thread=1.5")).is_none());
        // `exit`: the way to finish a thread before there was `done`
        let ended = |day: &str| from_log(&format!("{day}T00:00:00.000Z info bridge pid=1 session=x slack-events: session ended for C1:1.5")).unwrap().1;
        assert!(ended("2026-11-10").done.is_some());
        assert!(ended("2026-12-10").ended.is_some());
    }

    /// Threads that were asked something before this was kept: their conversations still say so.
    #[test]
    fn a_conversation_says_whether_its_person_was_asked_and_answered() {
        let key = ThreadKey::new("C1", "1.5");
        let reply = |sec: u32, input: serde_json::Value| {
            let mut input = input;
            input["channel_id"] = "C1".into();
            input["thread_ts"] = "1.5".into();
            serde_json::json!({"type": "assistant", "timestamp": format!("2026-12-01T00:00:{sec:02}.000Z"),
                "message": {"content": [{"type": "tool_use", "name": "mcp__agentgw__reply", "input": input}]}}).to_string()
        };
        let told = |sec: u32, kind: &str, more: &str| {
            let text = format!("intro\n<channel source=\"plugin:agentgw:agentgw\" channel_id=\"C1\"{more}>\nhi\n</channel>");
            let at = format!("2026-12-01T00:00:{sec:02}.000Z");
            match kind {
                "user" => serde_json::json!({"type": "user", "timestamp": at, "message": {"content": text}}),
                _ => serde_json::json!({"type": "attachment", "timestamp": at, "attachment": {"type": "queued_command", "prompt": text}}),
            }
            .to_string()
        };
        let at = |lines: &[String]| asked_in(&[lines.join("\n")], &key).map(|t| (t - 1_796_083_200_000) / 1000);
        let please = reply(2, serde_json::json!({"text": "Please send the mail.", "owner_todo": true}));
        let from_agent = " from_channel=\"C2\"";
        assert_eq!(at(&[told(1, "user", ""), please.clone()]), Some(2));
        assert_eq!(at(&[please.clone(), told(3, "user", from_agent), reply(4, serde_json::json!({"text": "Noted."}))]), Some(2), "another channel's answer is not the person's");
        assert_eq!(at(&[please.clone(), told(3, "user", "")]), None);
        assert_eq!(at(&[please.clone(), told(3, "attachment", "")]), None, "written while it was working");
        assert_eq!(at(&[told(3, "user", ""), please.clone()]), None, "in the order of time, whatever the order in the files");
        assert_eq!(at(&[reply(2, serde_json::json!({"text": "Shall I go on?"}))]), Some(2));
        let elsewhere = please.replace("1.5", "7.7");
        assert_eq!(at(&[elsewhere]), None, "a post in another thread");
    }

    #[test]
    fn a_thread_was_last_written_in_at_its_newest_post() {
        let (mut m, k) = (Marks::default(), ThreadKey::new("C1", "1.0"));
        assert_eq!(m.talked_at(&k), None);
        m.talked(&k, 9);
        m.talked(&k, 5);
        assert_eq!(m.talked_at(&k), Some(9));
        m.moved(&k, true);
        assert_eq!(m.talked_at(&k), Some(9), "how the thread stands has no part in it");
        m.keep(vec![(k.clone(), Kept::default())]);
        assert_eq!(m.talked_at(&k), None, "nothing is shown of a dropped thread that never ended");
    }

    /// The post's own time, and only of a reply that was posted in this thread.
    #[test]
    fn a_conversation_says_when_its_claude_last_replied() {
        let key = ThreadKey::new("C1", "1.5");
        let call = |id: &str, thread: &str| {
            serde_json::json!({"type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": "mcp__agentgw__reply",
                "input": {"channel_id": "C1", "thread_ts": thread, "text": "x"}}]}}).to_string()
        };
        let answer = |id: &str, said: &str| {
            serde_json::json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": [{"type": "text", "text": said}]}]}}).to_string()
        };
        let lines = [
            call("a", "1.5"),
            answer("a", "posted ts=1796083200.000100"),
            call("b", "1.5"),
            answer("b", "posted ts=1796083260.500000. It is in the To-do list."),
            call("c", "7.7"),
            answer("c", "posted ts=1796083999.000000"),
            call("d", "1.5"),
            answer("d", "text posted but attachment upload failed"),
        ];
        assert_eq!(last_reply(&lines.join("\n"), &key), Some(1_796_083_260_500));
        assert_eq!(last_reply(&lines[4..].join("\n"), &key), None);
    }

    /// Claude Code deletes old conversations, and the thread's record goes with it. The day it was
    /// finished stays, with its name.
    #[test]
    fn a_finished_thread_outlives_its_record() {
        let (mut m, k, open) = (Marks::default(), ThreadKey::new("C1", "1.0"), ThreadKey::new("C1", "2.0"));
        m.ended(&k, true, 9);
        let kept = Kept { title: "report".into(), asked_by: Some(("C2".into(), "0.5".into())) };
        m.keep(vec![(k.clone(), kept.clone()), (open, Kept::default())]);
        assert_eq!(m.kept().collect::<Vec<_>>(), [(k.clone(), &kept)], "one that never ended has no day to show");
        m.moved(&k, true);
        assert_eq!(m.kept().count(), 0, "written in again: it has a record again");
    }

    #[test]
    fn a_dropped_threads_log_gives_its_name_and_who_opened_it() {
        let log = "x info bridge session renamed \"first\"\nx info bridge session renamed \"ABC-1 the \"report\" page\"\n";
        assert_eq!(title_in(log), "ABC-1 the \"report\" page");
        assert_eq!(title_in(""), "");
        let own = "x info bridge dropped C1:1.5 — drop-bot-not-allowed";
        assert!(asked_by_an_agent(own, "C1:1.5"));
        assert!(!asked_by_an_agent(own, "C1:1.4"), "a later post of the bot's is not the first message");
    }

    #[test]
    fn the_logs_are_read_once_and_what_is_on_record_wins() {
        let root = std::env::temp_dir().join("marks-backfill");
        let dir = crate::state_dir::StateDir::at(&root);
        for (name, line) in [("C1-1-5", "C1:1.5"), ("C1-2-5", "C1:2.5")] {
            let d = root.join("logs/by-thread").join(name);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("bridge.log"), format!("2026-12-01T00:00:00.000Z info bridge pid=1 session=x slack-events: session ended and thread marked done for {line}\n")).unwrap();
        }
        let book = crate::bridge::activity::ActivityRef::default();
        book.lock().unwrap().marks = Marks::load(&dir);
        book.lock().unwrap().marks.ended(&ThreadKey::new("C1", "2.5"), true, 7);
        let agent: crate::agent::AgentRef = std::sync::Arc::new(crate::agent::fake::FakeAgent::default());
        backfill(&dir, &agent, &book);
        let again = Marks::load(&dir);
        assert_eq!(again.logs_read, BACKFILL);
        assert_eq!(again.get(&ThreadKey::new("C1", "1.5")).done, Some(1_796_083_200_000));
        assert_eq!(again.get(&ThreadKey::new("C1", "2.5")).done, Some(7));
    }
}
