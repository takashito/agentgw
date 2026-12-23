//! A person's bare `done` in a thread that carries an issue: the thread does not end while its issue is
//! open, unless the person says so again.
//!
//! What happens depends on the issue the thread is named after (`WORK-12 …`):
//!
//! - closed, or not an issue at all → the thread ends at once, as without this.
//! - open → the agent is started with the `done` and a note ([`done_note`]). Only it can tell whether
//!   work is left, or whether `done` meant "I did what you asked". Nothing left: it closes the issue
//!   and ends the session. Something left: it says what and marks that reply `holds_done` ([`Holds`]).
//!   The next `done` then ends the thread as it is — unless what is left is something the person was
//!   asked to do: then `done` means they did it, and goes to the agent again.
//! - unreadable or slow → the thread ends, and its last line says the issue could not be checked. A
//!   `done` that does nothing would be worse than an issue to correct by hand.
//!
//! The issue tracker is Linear, read by the gateway alone with the key in the file
//! `AGENTGW_LINEAR_KEY_FILE` names (unset = off). Machines ask the gateway, so no key is copied to them.
//! **Only the state is read here; nothing is written.** Closing the issue is the agent's, with its own tools.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::bridge::state::ThreadEntry;
use crate::chat::{InboundMsg, ThreadKey};

/// The gateway's setting: the file that holds a Linear API key, and nothing else.
pub const KEY_FILE_KEY: &str = "AGENTGW_LINEAR_KEY_FILE";
const API_URL: &str = "https://api.linear.app/graphql";
/// How long Linear has to answer.
const READ_SECS: u64 = 5;
/// How long a machine waits for the gateway's answer (its own wait for Linear included).
const ASK_WAIT: Duration = Duration::from_secs(8);

/// What was found out about an issue.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "found", rename_all = "snake_case")]
pub enum Look {
    /// Not set up here.
    Off,
    /// No such issue: the name only looked like one (`UTF-8 …`).
    Missing,
    /// Completed or canceled.
    Closed,
    /// Anything else, with the name of the state it is in (`In Progress`).
    Open { state: String },
    /// It could not be read. `why` is for the log.
    Unreadable { why: String },
}

/// Where a thread stands after a `done` that did not end it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DoneCheck {
    /// Handed to the agent, which has not answered it yet.
    Asked,
    /// The person was told what is left, and that the next `done` ends the thread.
    Told,
    /// The person was told what is left, some of it theirs to do: the next `done` means they did it.
    ToldToDo,
}

/// What a reply that says what is left makes of the next `done` (`reply`'s `holds_done`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holds {
    /// It ends the thread as it is.
    Ends,
    /// It means they did what the reply asks of them.
    DidIt,
}

impl Holds {
    /// The argument as the tool got it. A plain `true` reads as [`Holds::DidIt`]: taking a "done" for
    /// "I did it" costs one more message, the other way round drops the work that is left.
    pub fn of(v: &serde_json::Value) -> Option<Holds> {
        match v {
            serde_json::Value::Bool(true) => Some(Holds::DidIt),
            serde_json::Value::String(s) => match s.trim().to_ascii_lowercase().as_str() {
                "ends" => Some(Holds::Ends),
                "" | "false" => None,
                _ => Some(Holds::DidIt),
            },
            _ => None,
        }
    }
}

/// The issue an open `done` is about, for the note to the agent.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenIssue {
    pub id: String,
    /// `None` = not looked up (the agent was already running).
    pub state: Option<String>,
}

#[async_trait]
pub trait IssueTracker: Send + Sync {
    async fn look(&self, issue: &str) -> Look;
}

pub type IssueTrackerRef = Arc<dyn IssueTracker>;

/// The gateway (or a Bridge on its own): reads Linear itself. The setting is read every time, so
/// turning it on or off needs no restart.
pub struct Linear {
    pub dir: crate::state_dir::StateDir,
}

/// A machine: asks the gateway.
pub struct ViaGateway(pub crate::bridge::machine::GatewayAsk);

#[async_trait]
impl IssueTracker for Linear {
    async fn look(&self, issue: &str) -> Look {
        let file = self.dir.load_env().ok().unwrap_or_default();
        let path = file
            .iter()
            .find(|(k, _)| k == KEY_FILE_KEY)
            .map(|(_, v)| v.clone())
            .or_else(|| std::env::var(KEY_FILE_KEY).ok())
            .filter(|p| !p.trim().is_empty());
        match path {
            Some(p) => read_linear(Path::new(p.trim()), issue).await,
            None => Look::Off,
        }
    }
}

#[async_trait]
impl IssueTracker for ViaGateway {
    async fn look(&self, issue: &str) -> Look {
        let issue = issue.to_string();
        let make = |req_id| crate::bridge::gateway::link::LinkFrame::LookUpIssue { req_id, issue };
        match self.0.ask_within(make, ASK_WAIT).await {
            Ok(v) => serde_json::from_value(v).unwrap_or_else(|e| Look::Unreadable { why: format!("the gateway's answer: {e}") }),
            Err(_) => Look::Unreadable { why: "the gateway did not answer".into() },
        }
    }
}

/// One read of an issue's state. `curl` gets the key on its standard input, not on its command line
/// (which other users of the machine can read).
async fn read_linear(key_file: &Path, issue: &str) -> Look {
    let unreadable = |why: String| Look::Unreadable { why };
    let key = match std::fs::read_to_string(key_file) {
        Ok(k) if !k.trim().is_empty() && k.trim().lines().count() == 1 => k.trim().to_string(),
        Ok(_) => return unreadable(format!("{KEY_FILE_KEY}: the file does not hold one key")),
        Err(e) => return unreadable(format!("{KEY_FILE_KEY}: {e}")),
    };
    let body = serde_json::json!({
        "query": "query($id: String!) { issue(id: $id) { state { name type } } }",
        "variables": { "id": issue },
    });
    let line = crate::bridge::owner_todos::curl_line;
    let config = line("url", API_URL)
        + &line("header", "Content-Type: application/json")
        + &line("header", &format!("Authorization: {key}"))
        + &line("data", &body.to_string());
    let run = async {
        let mut child = tokio::process::Command::new("curl")
            .args(["-sS", "--max-time", &READ_SECS.to_string(), "-K", "-"])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| format!("curl did not start: {e}"))?;
        if let Some(mut stdin) = child.stdin.take() {
            use tokio::io::AsyncWriteExt;
            stdin.write_all(config.as_bytes()).await.map_err(|e| e.to_string())?;
        }
        let out = child.wait_with_output().await.map_err(|e| e.to_string())?;
        match out.status.success() {
            true => Ok(out.stdout),
            false => Err(format!("curl: {}", String::from_utf8_lossy(&out.stderr).trim())),
        }
    };
    match tokio::time::timeout(Duration::from_secs(READ_SECS + 1), run).await {
        Ok(Ok(out)) => parse(&out),
        Ok(Err(why)) => unreadable(why),
        Err(_) => unreadable("Linear did not answer in time".into()),
    }
}

fn parse(answer: &[u8]) -> Look {
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(answer) else {
        return Look::Unreadable { why: "Linear's answer is not JSON".into() };
    };
    let state = &v["data"]["issue"]["state"];
    if let (Some(kind), Some(name)) = (state["type"].as_str(), state["name"].as_str()) {
        return match kind {
            "completed" | "canceled" | "duplicate" => Look::Closed,
            _ => Look::Open { state: name.to_string() },
        };
    }
    let said = v["errors"][0]["message"].as_str().unwrap_or("no issue in the answer");
    match said.to_ascii_lowercase().contains("not found") {
        true => Look::Missing,
        false => Look::Unreadable { why: format!("Linear: {}", said.chars().take(200).collect::<String>()) },
    }
}

/// The issue a thread carries: the one its name starts with, else the one it was asked about, else
/// the one its opening message starts with. An issue only mentioned further in is not the thread's.
pub fn thread_issue(entry: &ThreadEntry) -> Option<String> {
    use crate::bridge::asks::leading_issue;
    let asked = entry.asked_from.as_ref();
    entry
        .title
        .as_deref()
        .and_then(leading_issue)
        .or_else(|| asked.and_then(|a| a.issue.clone()))
        .or_else(|| asked.and_then(|a| a.title.as_deref()).and_then(leading_issue))
        .or_else(|| entry.topic.as_deref().map(after_mentions).and_then(leading_issue))
}

/// An opening message without the mentions it starts with (`<@U…> OPS-3 …`).
fn after_mentions(text: &str) -> &str {
    let mut rest = text.trim_start();
    while let Some((_, after)) = rest.strip_prefix("<@").and_then(|r| r.split_once('>')) {
        rest = after.trim_start();
    }
    rest
}

/// The line above a `done` in a thread that carries an issue. Read by the agent, so English only.
pub fn done_note(issue: &OpenIssue) -> String {
    let id = &issue.id;
    let state = match &issue.state {
        Some(s) => format!("which is still open (state: {s})"),
        None => "so look up that issue's state first (already closed: nothing holds the thread, call end_session with outcome done)".into(),
    };
    format!(
        "The person wrote only \"done\". This thread is about the issue {id}, {state}. Read the conversation and \
         the issue, then take \"done\" in one of two ways. \
         (1) The last thing you asked of them was to do something (send a mail, change a setting): it means they \
         did it. Take their word: do not ask whether they did, and do not count it as left. Check the result \
         yourself where you can, do the work that was waiting for it, and go on to (2) once that is finished. \
         (2) Otherwise they want to finish this thread. Is any of its work left: a request not carried out, a \
         question or choice of yours they have not answered (\"done\" does not answer one), a result not checked? \
         Nothing left: set the issue to its completed state, reply in one line that nothing is left and the issue \
         is completed, then call end_session with outcome done; do not ask first. (If the issue goes on in another \
         thread, leave it open, say so, and end.) \
         Something left: do not end the session, and do not start on it now. Reply with what is left, in plain \
         words for someone who does not remember the details: one line per item, with what you need from them. \
         Pass holds_done to that reply: \"did_it\" when any item is something they would go and do (then their \
         next \"done\" means they did it, and comes to you), \"ends\" when none is (then their next \"done\" ends the \
         thread as it is). agentgw adds a line telling them how to end the thread anyway, so do not write that \
         yourself."
    )
}

/// The line above what a person writes after being told what is left. Read by the agent, so English only.
pub const TOLD_NOTE: &str = "Before this message you told the person what is left in this thread. If this \
    message says to end it anyway, in any words, do not argue or ask again: reply in one line that the issue \
    stays open, then call end_session with outcome done and close_anyway: true. Otherwise do what the message says.";

/// Added by agentgw under a reply marked `holds_done`.
pub fn how_to_end_line(holds: Holds) -> String {
    match holds {
        Holds::Ends => crate::t!(
            "To end this thread anyway, write `done` again.",
            "残したまま終えるときは、もう一度 `done` と書いてください。"
        ),
        Holds::DidIt => crate::t!(
            "When you have done your part, write `done`. To end this thread anyway, write \"end it anyway\".",
            "頼まれたことが済んだら `done`、残したまま終えるときは「このまま終えて」と書いてください。"
        ),
    }
}

/// Added to the last line of a thread that ended while its issue was open, or could not be read.
fn left_open_line(issue: &str, look: &Look) -> Option<String> {
    match look {
        Look::Open { state } => Some(crate::t!(
            "{issue} is still open in Linear ({state}).",
            "Linear の {issue} は開いたままです({state})。"
        )),
        Look::Unreadable { .. } => Some(crate::t!(
            "Linear could not be read, so {issue} may still be open. Check it in Linear.",
            "Linear を読めなかったので、{issue} は開いたままかもしれません。Linear で確かめてください。"
        )),
        _ => None,
    }
}

/// Posted instead of starting the agent when its account is at the usage limit.
fn limited_line(issue: &str, state: &str) -> String {
    crate::t!(
        "{issue} is still open in Linear ({state}). Claude is at its usage limit, so it cannot check now whether work is left.",
        "Linear の {issue} はまだ開いています({state})。Claude が利用上限に達しているため、仕事が残っているかを今は確かめられません。"
    )
}

impl crate::bridge::Bridge {
    /// A bare `done` from the Owner. `true` = taken here; `false` = it goes to the agent as a message.
    pub(super) async fn on_done(&mut self, msg: &InboundMsg, key: &ThreadKey, root_ts: &str, ctx: &crate::log::LogCtx) -> bool {
        // Going down for a restart: ending a thread takes longer than is left, so the next process does it
        if self.restarting {
            ctx.info("bridge", &format!("restarting: kept done msg={} for the next process", msg.ts));
            self.queue_pending(key, root_ts, msg.clone(), ctx);
            return true;
        }
        if let Some(e) = self.threads.entries.get_mut(root_ts) {
            e.done_seen = Some(msg.ts.clone());
            if let Err(e) = self.threads.save() {
                ctx.error("bridge", &format!("threads.json save failed: {e}"));
            }
        }
        let entry = self.threads.get(root_ts).cloned().unwrap_or_default();
        let (told, running) = (entry.done_check == Some(DoneCheck::Told), self.agent_running(root_ts));
        let issue = thread_issue(&entry);
        // To a running agent it is **its** to read: it may answer something the agent asked the person
        // to do, which only the agent knows
        if running && !told {
            ctx.info("bridge", &format!("slack-events: done to a running agent — delivered for it to decide msg={}", msg.ts));
            if let (Some(id), Some(_)) = (issue, &self.issues) {
                self.done_notes.insert(msg.ts.clone(), done_note(&OpenIssue { id, state: None }));
            }
            return false;
        }
        let (Some(issue), Some(tracker)) = (issue, self.issues.clone()) else {
            self.user_exit(msg, key, root_ts, true, None, ctx).await;
            return true;
        };
        self.done_looking.insert(msg.ts.clone(), (root_ts.to_string(), msg.clone()));
        // Off the loop: Linear is outside, and may be slow
        let (tx, msg, root_ts) = (self.cmd_tx.clone(), msg.clone(), root_ts.to_string());
        tokio::spawn(async move {
            let look = tracker.look(&issue).await;
            let _ = tx.send(crate::bridge::command::CmdFx::DoneLooked { msg: Box::new(msg), root_ts, issue, look }).await;
        });
        true
    }

    /// Whether a `done` posted before this process started listening still counts.
    ///
    /// Other commands do not: they act on the moment they were written. `done` says the thread is
    /// finished, which a restart does not change. It counts when the process before had taken it but
    /// not carried it out, or never got it (written in the seconds nobody listened). It does not when
    /// that process already took it (Slack is read back from a little before the restart), or when the
    /// thread went on or ended after it.
    pub(super) fn late_done_counts(&self, msg: &InboundMsg) -> bool {
        if self.acked_before.contains(&msg.ts) {
            return true; // saved by the process before for this one
        }
        let at = |ts: &str| ts.parse::<f64>().ok();
        let (Some(root), Some(written)) = (msg.thread_ts.as_deref(), at(&msg.ts)) else { return false };
        let Some(e) = self.threads.get(root) else { return false };
        let since = [&e.done_seen, &e.last_ts].into_iter().flatten().filter_map(|t| at(t)).any(|t| t >= written);
        let ended = self
            .activity
            .lock()
            .ok()
            .and_then(|b| b.marks.get(&ThreadKey::new(&msg.channel, root)).done)
            .is_some_and(|ms| ms as f64 / 1000.0 >= written);
        !since && !ended
    }

    /// The `done` waiting for this thread's agent, when it is the last thing a person wrote there.
    pub(super) fn waiting_done(&self, root_ts: &str) -> Option<InboundMsg> {
        let last = self.pending.get(root_ts)?.iter().rev().find(|m| m.from_agent.is_none())?;
        let owner = !self.access.owner.is_empty() && last.user.as_deref() == Some(self.access.owner.as_str());
        let body = crate::bridge::command::Message::new(&last.text, self.bot_user_id.as_deref());
        (owner && crate::bridge::command::Cmd::parse(&body, self.deps.agent.as_ref()) == Some(crate::bridge::command::Cmd::Done))
            .then(|| last.clone())
    }

    /// What Linear said about the issue of a thread a person wrote `done` in.
    pub(super) async fn on_done_looked(&mut self, msg: InboundMsg, root_ts: String, issue: String, look: Look) {
        let key = ThreadKey::new(&msg.channel, &root_ts);
        let ctx = crate::log::LogCtx { session_id: None, thread_key: Some(key.clone()) };
        self.done_looking.remove(&msg.ts);
        let check = self.threads.get(&root_ts).and_then(|e| e.done_check);
        // Told what is left and still `done`; or the agent the first one went to is gone without an answer
        let insisted = check == Some(DoneCheck::Told) || (check == Some(DoneCheck::Asked) && !self.agent_running(&root_ts));
        ctx.info("bridge", &format!("done: {issue} is {look:?} (earlier done: {check:?}) msg={}", msg.ts));
        let state = match &look {
            Look::Open { state } if !insisted => state.clone(),
            _ => {
                self.user_exit(&msg, &key, &root_ts, true, left_open_line(&issue, &look), &ctx).await;
                return;
            }
        };
        let account = self.message_account(&msg.channel, &root_ts);
        if self.deps.clock.now_ms() < self.limit_of(&account) {
            self.set_done_check(&root_ts, Some(DoneCheck::Told), &ctx);
            let text = format!("{}\n{}", limited_line(&issue, &state), how_to_end_line(Holds::Ends));
            self.post(&msg.channel, &root_ts, text, &key);
            return;
        }
        self.set_done_check(&root_ts, Some(DoneCheck::Asked), &ctx);
        self.done_notes.insert(msg.ts.clone(), done_note(&OpenIssue { id: issue, state: Some(state) }));
        self.on_inbound(&msg).await;
    }

    /// The agent answered in this thread: a `done` it was handed is answered too.
    ///
    /// What the person was told holds only while it is the last thing said to them: a later reply
    /// (`new_reply`) may ask for something else, which the next `done` would then be about.
    pub(super) fn done_answered(&mut self, root_ts: &str, holds: Option<Holds>, new_reply: bool, ctx: &crate::log::LogCtx) {
        let now = self.threads.get(root_ts).and_then(|e| e.done_check);
        match holds {
            Some(Holds::Ends) => self.set_done_check(root_ts, Some(DoneCheck::Told), ctx),
            Some(Holds::DidIt) => self.set_done_check(root_ts, Some(DoneCheck::ToldToDo), ctx),
            None if new_reply || now == Some(DoneCheck::Asked) => self.set_done_check(root_ts, None, ctx),
            None => {}
        }
    }

    /// Writes where the thread stands, only when it changes.
    pub(super) fn set_done_check(&mut self, root_ts: &str, to: Option<DoneCheck>, ctx: &crate::log::LogCtx) {
        let Some(mut entry) = self.threads.get(root_ts).cloned().filter(|e| e.done_check != to) else { return };
        entry.done_check = to;
        self.threads.upsert(root_ts, entry);
        if let Err(e) = self.threads.save() {
            ctx.error("bridge", &format!("threads.json save failed: {e}"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linears_answers_are_told_apart() {
        let state = |t: &str| parse(format!(r#"{{"data":{{"issue":{{"state":{{"name":"N","type":"{t}"}}}}}}}}"#).as_bytes());
        for t in ["completed", "canceled", "duplicate"] {
            assert_eq!(state(t), Look::Closed, "{t}");
        }
        for t in ["backlog", "unstarted", "started", "triage", "something new"] {
            assert_eq!(state(t), Look::Open { state: "N".into() }, "{t}");
        }
        assert_eq!(parse(br#"{"errors":[{"message":"Entity not found: Issue"}],"data":null}"#), Look::Missing);
        assert!(matches!(parse(br#"{"errors":[{"message":"Authentication required"}]}"#), Look::Unreadable { .. }));
        assert!(matches!(parse(b"<html>"), Look::Unreadable { .. }));
    }

    #[test]
    fn a_thread_carries_the_issue_it_is_named_after() {
        let titled = |t: &str| thread_issue(&ThreadEntry { title: Some(t.into()), ..Default::default() });
        assert_eq!(titled("WORK-7 the slide").as_deref(), Some("WORK-7"));
        assert_eq!(titled("the slide of WORK-7"), None, "only mentioned");
        for opening in ["OPS-3 look at this", "<@U1> OPS-3 look at this", "<@U1> <@U2|x>  OPS-3 look"] {
            let opened = ThreadEntry { topic: Some(opening.into()), ..Default::default() };
            assert_eq!(thread_issue(&opened).as_deref(), Some("OPS-3"), "{opening}");
        }
        let cut = ThreadEntry { topic: Some("<@U1".into()), ..Default::default() };
        assert_eq!(thread_issue(&cut), None);
        assert_eq!(thread_issue(&ThreadEntry::default()), None);
    }

    /// Off without the setting, and a key file that is missing or empty is "could not be read" —
    /// never "closed", which would end the thread without a word.
    #[tokio::test]
    async fn a_bad_key_file_is_unreadable_not_closed() {
        let path = std::env::temp_dir().join(format!("agentgw-done-check-{}", std::process::id()));
        std::fs::create_dir_all(&path).unwrap();
        let t = Linear { dir: crate::state_dir::StateDir::at(path.clone()) };
        std::fs::write(path.join(".env"), format!("{KEY_FILE_KEY}=\n")).unwrap();
        assert_eq!(t.look("WORK-7").await, Look::Off);
        std::fs::write(path.join(".env"), format!("{KEY_FILE_KEY}={}\n", path.join("none").display())).unwrap();
        assert!(matches!(t.look("WORK-7").await, Look::Unreadable { .. }));
        let _ = std::fs::remove_dir_all(&path);
    }

    #[test]
    fn the_answer_crosses_the_link_as_it_was() {
        for l in [Look::Off, Look::Missing, Look::Closed, Look::Open { state: "Todo".into() }, Look::Unreadable { why: "x".into() }] {
            let v = serde_json::to_value(&l).unwrap();
            assert_eq!(serde_json::from_value::<Look>(v).unwrap(), l);
        }
    }
}
