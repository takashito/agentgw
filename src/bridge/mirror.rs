//! The asked thread's progress, copied into the thread that asked for it.
//!
//! A thread another channel's agent asked for draws its progress message (the sticky) in its own
//! thread. The person following the work sits in the asking thread, and a bare "Progress from #x"
//! link sent them away to read it. So the Bridge running the asked agent keeps **one post per ask**
//! in the asking thread and rewrites it: a heading with the link, the latest progress report
//! (`reply` with `kind: progress`), and the sticky's rows under it.
//!
//! Pure state, like [`crate::chat::slack::StickyBoard`]: the Bridge feeds it, asks what to draw
//! (`take_dirty`) and does the Slack calls itself.
//!
//! What it promises:
//! - **One post per ask round.** Each turn's sticky replaces the one before in the same post. A
//!   final answer **deletes the post** (the answer itself is the news; a "done" copy left above it
//!   only repeated it) and lets it go; work after that opens a new one below it. A close before an
//!   answer leaves the post, drawn as stopped.
//! - **No post for a quick answer.** The post opens with the first progress report, or once the
//!   asked thread has been at work for [`OPEN_AFTER_MS`] — an ask answered in a minute adds nothing.
//! - **Bounded.** Diffs are left out, at most [`MAX_STICKY_BLOCKS`] blocks of the sticky (the newest)
//!   are kept and the whole message stays under [`MAX_BYTES`] — a post Slack refuses as too long
//!   would freeze.
//! - **Paced.** One rewrite per post every [`MIN_GAP_MS`] at most.
//! - **Kept at the bottom.** A post rewritten in place sinks out of sight as the asking thread goes
//!   on. When the copy changes and other posts have come after it, it is posted again at the bottom
//!   and the old one deleted (so there is still one) — **only for a new progress report or a change
//!   of plan**. A change in the sticky's rows is written in place: each move is a new reply people
//!   are told of, and rows change all the time.
//! - **Masked.** Every text in the copy goes through [`crate::bridge::activity::redact`].
//! - **The direct asker only.** A chain of asks shows each level's work one level up.

use crate::chat::ThreadKey;
use serde_json::{Value, json};
use std::collections::HashMap;

/// A post is rewritten at most once in this long (ms). The sticky itself goes once a second; the
/// copy is read by someone checking in, not watching every row.
pub const MIN_GAP_MS: u64 = 3_000;
/// An ask with no progress report gets its post once its thread has been at work this long (ms).
pub const OPEN_AFTER_MS: u64 = 120_000;
/// The progress report is cut to this many lines…
pub const PROGRESS_LINES: usize = 6;
/// …and this many characters.
pub const PROGRESS_CHARS: usize = 600;
/// The plan is cut to this many characters.
pub const PLAN_CHARS: usize = 1_500;
/// The newest blocks of the sticky that are kept.
pub const MAX_STICKY_BLOCKS: usize = 8;
/// A running command's box is cut to this many characters.
pub const SECTION_CHARS: usize = 600;
/// The whole message, as JSON, stays under this (Slack refuses `msg_too_long` well above it).
pub const MAX_BYTES: usize = 8_000;

/// Where the copy goes and what the ask is called.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    pub channel: String,
    pub thread_ts: String,
    pub title: Option<String>,
}

#[derive(Debug)]
struct Mirror {
    to: Target,
    /// The post in the asking thread, once it is up.
    ts: Option<String>,
    /// A first post is out and its ts not back yet: nothing else is sent meanwhile.
    posting: bool,
    /// The link to the asked thread, fetched with the first post.
    link: Option<String>,
    progress: Option<String>,
    /// The agent's plan (its task list), one item per line (`bridge::plan::render`).
    plan: Option<String>,
    sticky: Vec<Value>,
    /// Open, or how it ended: an ended post is drawn once more in its last form and let go.
    end: End,
    dirty: bool,
    last_flush_ms: Option<u64>,
    since_ms: u64,
    /// A progress report came: the post opens without waiting for [`OPEN_AFTER_MS`].
    open_now: bool,
    /// A new progress report or a change of plan came since the copy was last put at the bottom.
    moved: bool,
    /// Some of what the agent wrote between steps was in another language than the thread the copy is
    /// in, and was left out of `sticky` (a line in the copy says where it is).
    left_out: bool,
    /// The language `sticky` was drawn in. The whole copy is drawn in it, so a copy never mixes two
    /// languages; when the thread's language changes, the rows are drawn again first.
    drawn: Option<crate::i18n::Lang>,
}

/// One post to draw: a new one when `ts` is `None`.
#[derive(Debug, Clone, PartialEq)]
pub struct Flush {
    pub key: ThreadKey,
    pub to: Target,
    pub ts: Option<String>,
    pub blocks: Value,
    /// The message's `text`: what a notification and a screen without blocks show. Masked like the blocks.
    pub text: String,
    /// How the post stands after this draw: an ended one gets no more.
    pub end: End,
    /// An update that is to go to the bottom instead when other posts came after it. The post is held
    /// (`posting`) until [`MirrorBook::set_posted`] says where it ended up.
    pub relocate: bool,
}

/// Whether a copy is still followed, and if not, why.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum End {
    #[default]
    Open,
    /// The ask was answered (the agent's final reply).
    Done,
    /// The exchange was closed (`end_ask`, `exit`, the asking thread closed) before an answer.
    Closed,
}

#[derive(Debug, Default)]
pub struct MirrorBook {
    mirrors: HashMap<ThreadKey, Mirror>,
    /// Copies let go since the last [`MirrorBook::take_released`]: their records are cleared.
    released: Vec<ThreadKey>,
    /// The records kept across a restart were read back ([`MirrorBook::restore`]).
    pub restored: bool,
}

impl MirrorBook {
    fn entry(&mut self, key: &ThreadKey, to: Target, now_ms: u64) -> &mut Mirror {
        let m = self.mirrors.entry(key.clone()).or_insert_with(|| Mirror {
            to: to.clone(),
            ts: None,
            posting: false,
            link: None,
            progress: None,
            plan: None,
            sticky: Vec::new(),
            end: End::Open,
            dirty: false,
            last_flush_ms: None,
            since_ms: now_ms,
            open_now: false,
            moved: false,
            left_out: false,
            drawn: None,
        });
        m.to = to;
        m
    }

    /// The asked thread drew its sticky: the copy follows.
    /// Whether the last progress message given ([`Self::on_sticky`]) had words of the agent left out.
    /// The language the rows given last ([`Self::on_sticky`]) were drawn in.
    pub fn drawn_in(&mut self, key: &ThreadKey, lang: crate::i18n::Lang) {
        if let Some(m) = self.mirrors.get_mut(key)
            && m.drawn != Some(lang)
        {
            m.drawn = Some(lang);
            m.dirty = true;
        }
    }

    /// Each copy with the thread it is posted in and the language its rows are drawn in.
    pub fn languages(&self) -> Vec<(ThreadKey, Target, Option<crate::i18n::Lang>)> {
        self.mirrors.iter().map(|(k, m)| (k.clone(), m.to.clone(), m.drawn)).collect()
    }

    pub fn left_out(&mut self, key: &ThreadKey, yes: bool) {
        if let Some(m) = self.mirrors.get_mut(key)
            && m.left_out != yes
        {
            m.left_out = yes;
            m.dirty = true;
        }
    }

    pub fn on_sticky(&mut self, key: &ThreadKey, to: Target, blocks: &Value, now_ms: u64) {
        let m = self.entry(key, to, now_ms);
        m.sticky = blocks.as_array().cloned().unwrap_or_default();
        m.dirty = true;
    }

    /// The asked agent sent a progress report.
    pub fn on_progress(&mut self, key: &ThreadKey, to: Target, text: &str, now_ms: u64) {
        let m = self.entry(key, to, now_ms);
        if m.progress.as_deref() != Some(text) {
            m.moved = true;
        }
        m.progress = Some(text.to_string());
        m.open_now = true;
        m.dirty = true;
    }

    /// The asked agent's plan changed (an item started, finished, added or taken away). Moves the
    /// copy to the bottom like a progress report: the asking thread was told of the step just now.
    pub fn on_plan(&mut self, key: &ThreadKey, to: Target, plan: &str, now_ms: u64) {
        let m = self.entry(key, to, now_ms);
        if m.plan.as_deref() == Some(plan) {
            return;
        }
        m.plan = Some(plan.to_string());
        m.moved = true;
        m.open_now = true;
        m.dirty = true;
    }

    /// The ask was answered. A post that is up is deleted on the next round; one never posted is dropped.
    pub fn on_done(&mut self, key: &ThreadKey) {
        let Some(m) = self.mirrors.get_mut(key) else { return };
        if m.ts.is_none() && !m.posting {
            self.mirrors.remove(key);
            return;
        }
        m.end = End::Done;
        m.dirty = true;
    }

    /// The exchange was closed before an answer: a post that is up is drawn once more as stopped, so
    /// it does not sit at ⏳ for ever; one never posted is dropped.
    pub fn close(&mut self, key: &ThreadKey) {
        let Some(m) = self.mirrors.get_mut(key) else { return };
        if m.end != End::Open {
            return;
        }
        if m.ts.is_none() && !m.posting {
            self.mirrors.remove(key);
            self.released.push(key.clone());
            return;
        }
        m.end = End::Closed;
        m.dirty = true;
    }

    /// A copy kept from before a restart: the same post goes on being rewritten. Nothing is drawn
    /// until something changes (or it ends).
    /// `plan` is the agent's plan as it stands (kept by `bridge::plan` across the restart): without
    /// it the copy's next redraw lost its plan until the agent's list changed again.
    #[allow(clippy::too_many_arguments)]
    pub fn restore(&mut self, key: &ThreadKey, to: Target, ts: String, link: Option<String>, progress: Option<String>, plan: Option<String>, now_ms: u64) {
        if self.mirrors.contains_key(key) {
            return;
        }
        let m = self.entry(key, to, now_ms);
        m.ts = Some(ts);
        m.link = link;
        m.progress = progress;
        m.plan = plan;
        m.open_now = true;
    }

    /// What to keep across a restart for each copy that is up: (asking channel, thread, post ts,
    /// link, the progress report as shown — cut and masked).
    pub fn records(&self) -> Vec<(ThreadKey, crate::bridge::state::AskCopy)> {
        self.mirrors
            .iter()
            .filter_map(|(k, m)| {
                let ts = m.ts.clone()?;
                Some((
                    k.clone(),
                    crate::bridge::state::AskCopy {
                        channel: m.to.channel.clone(),
                        thread_ts: m.to.thread_ts.clone(),
                        ts,
                        link: m.link.clone(),
                        progress: m.progress.as_deref().map(|p| crate::bridge::activity::redact(&clip_progress(p))),
                    },
                ))
            })
            .collect()
    }

    /// Copies let go since the last call, whose records are to be cleared.
    pub fn take_released(&mut self) -> Vec<ThreadKey> {
        std::mem::take(&mut self.released)
    }

    /// The threads being copied right now.
    pub fn keys(&self) -> Vec<ThreadKey> {
        self.mirrors.keys().cloned().collect()
    }

    pub fn set_posted(&mut self, key: &ThreadKey, ts: Option<String>, link: Option<String>) {
        let Some(m) = self.mirrors.get_mut(key) else { return };
        m.posting = false;
        if ts.is_none() {
            m.dirty = true; // tried again on the next round
            return;
        }
        m.ts = ts;
        if link.is_some() {
            m.link = link;
        }
    }

    /// Draw this post again on the next round (the link to the asked thread came with the first post).
    pub fn touch(&mut self, key: &ThreadKey) {
        if let Some(m) = self.mirrors.get_mut(key) {
            m.dirty = true;
        }
    }

    pub fn link(&self, key: &ThreadKey) -> Option<String> {
        self.mirrors.get(key).and_then(|m| m.link.clone())
    }

    /// What to draw now. A post that ended is let go once it is drawn; one answered ([`End::Done`]) is
    /// to be deleted, not drawn (its `blocks` and `text` are empty).
    pub fn take_dirty(&mut self, now_ms: u64) -> Vec<Flush> {
        let mut out = Vec::new();
        let mut finished = Vec::new();
        for (key, m) in self.mirrors.iter_mut() {
            if !m.dirty || m.posting {
                continue;
            }
            if m.end == End::Done {
                // Answered: the post comes down at once (no pacing — nothing is drawn). A first post
                // that failed has nothing to take down
                if let Some(ts) = m.ts.clone() {
                    out.push(Flush { key: key.clone(), to: m.to.clone(), ts: Some(ts), blocks: Value::Null, text: String::new(), end: End::Done, relocate: false });
                }
                finished.push(key.clone());
                continue;
            }
            if m.last_flush_ms.is_some_and(|t| now_ms.saturating_sub(t) < MIN_GAP_MS) {
                continue;
            }
            if m.ts.is_none() && !m.open_now && now_ms.saturating_sub(m.since_ms) < OPEN_AFTER_MS {
                continue;
            }
            let relocate = m.ts.is_some() && m.end == End::Open && m.moved;
            // A new post is at the bottom already
            if relocate || m.ts.is_none() {
                m.moved = false;
            }
            m.dirty = false;
            m.posting = m.ts.is_none() || relocate;
            m.last_flush_ms = Some(now_ms);
            // In the language of the thread it is copied into: the one its rows were drawn in, so the
            // heading and the rows never differ
            let lang = m.drawn.unwrap_or_else(|| crate::bridge::thread_lang::current(&m.to.channel, &m.to.thread_ts));
            let (blocks, text) = crate::i18n::with(lang, || (render(m), fallback(m)));
            out.push(Flush {
                key: key.clone(),
                to: m.to.clone(),
                ts: m.ts.clone(),
                blocks,
                text,
                end: m.end,
                relocate,
            });
            if m.end != End::Open && m.ts.is_some() {
                finished.push(key.clone());
            }
        }
        for k in finished {
            self.mirrors.remove(&k);
            self.released.push(k);
        }
        out
    }
}

/// The heading: what this post is, the link to the asked thread and the ask's name.
fn heading(link: Option<&str>, title: Option<&str>, end: End) -> String {
    let there = match link {
        Some(l) => format!("<{l}|{}>", crate::t!("the asked thread", "依頼先のスレッド")),
        None => crate::t!("the asked thread", "依頼先のスレッド"),
    };
    let about = title.filter(|t| !t.is_empty()).map(|t| format!(" — {t}")).unwrap_or_default();
    match end {
        End::Done => crate::t!(":white_check_mark: *Progress in {there}*{about} — answered, the reply is below", ":white_check_mark: *{there}の途中経過*{about} — 完了。返事はこの下"),
        End::Closed => crate::t!(":black_square_for_stop: *Progress in {there}*{about} — closed; nothing more is copied here", ":black_square_for_stop: *{there}の途中経過*{about} — 閉じられました。これ以上は写しません"),
        End::Open => crate::t!(":hourglass_flowing_sand: *Progress in {there}*{about}", ":hourglass_flowing_sand: *{there}の途中経過*{about}"),
    }
}

/// The message's `text`: the heading without the link, and the report's first line. Shown where the
/// blocks are not (a notification, a screen reader, `conversations.history` read as text).
fn fallback(m: &Mirror) -> String {
    let about = m.to.title.as_deref().filter(|t| !t.is_empty()).map(|t| format!(" — {t}")).unwrap_or_default();
    let head = match m.end {
        End::Done => crate::t!("✅ Progress in the asked thread{about} — answered", "✅ 依頼先のスレッドの途中経過{about} — 完了"),
        End::Closed => crate::t!("⏹ Progress in the asked thread{about} — closed", "⏹ 依頼先のスレッドの途中経過{about} — 閉じられました"),
        End::Open => crate::t!("⏳ Progress in the asked thread{about}", "⏳ 依頼先のスレッドの途中経過{about}"),
    };
    // The agent's report only when it is in the language the copy is drawn in (as in `render`)
    let lang = crate::i18n::lang();
    let first = m
        .progress
        .as_deref()
        .filter(|p| !crate::bridge::thread_lang::main_language(p).is_some_and(|l| l != lang))
        .and_then(|p| p.trim().lines().next())
        .map(|l| clip_chars(l, 150));
    let text = match first {
        Some(l) if !l.is_empty() => format!("{head}\n{l}"),
        _ => head,
    };
    crate::bridge::activity::redact(&text)
}

/// The first [`PROGRESS_LINES`] lines and [`PROGRESS_CHARS`] characters, closed with `…` when cut.
pub fn clip_progress(text: &str) -> String {
    let lines: Vec<&str> = text.trim().lines().collect();
    let mut out = lines.iter().take(PROGRESS_LINES).copied().collect::<Vec<_>>().join("\n");
    let mut cut = lines.len() > PROGRESS_LINES;
    if out.chars().count() > PROGRESS_CHARS {
        out = out.chars().take(PROGRESS_CHARS).collect();
        cut = true;
    }
    if cut {
        // An open fence would swallow the ellipsis and everything Slack draws after it
        if out.matches("```").count() % 2 == 1 {
            out.push_str("\n```");
        }
        out.push_str("\n…");
    }
    out
}

fn clip_chars(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut out: String = s.chars().take(n).collect();
    if out.matches("```").count() % 2 == 1 {
        out.push_str("\n```");
    }
    out.push('…');
    out
}

/// The sticky's blocks as the copy shows them: no diffs (the largest blocks, and the asked thread
/// has them), the running command's box cut, the newest [`MAX_STICKY_BLOCKS`] only.
fn sticky_blocks(blocks: &[Value]) -> Vec<Value> {
    let kept: Vec<Value> = blocks
        .iter()
        .filter(|b| !(b["type"] == "markdown" && b["text"].as_str().is_some_and(|t| t.contains("```diff"))))
        .map(|b| {
            let mut b = b.clone();
            if b["type"] == "section"
                && let Some(t) = b["text"]["text"].as_str()
            {
                b["text"]["text"] = json!(clip_chars(t, SECTION_CHARS));
            }
            b
        })
        .collect();
    let skip = kept.len().saturating_sub(MAX_STICKY_BLOCKS);
    kept.into_iter().skip(skip).collect()
}

/// Masks every text a block carries (`text` and `title`, at any depth).
pub fn redact_blocks(v: &mut Value) {
    match v {
        Value::Object(map) => {
            for (k, x) in map.iter_mut() {
                match x {
                    Value::String(s) if k == "text" || k == "title" => *s = crate::bridge::activity::redact(s),
                    _ => redact_blocks(x),
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(redact_blocks),
        _ => {}
    }
}

fn render(m: &Mirror) -> Value {
    // Masked before the heading goes on: the heading's link is ours, and a long permalink reads
    // to the masker like a token
    let mut body = Vec::new();
    // **Only words in the language of the thread the copy is in**: the agent's own report in another
    // language is left out like its words between steps, with a line saying where they are
    let lang = crate::i18n::lang();
    let foreign = |t: &str| crate::bridge::thread_lang::main_language(t).is_some_and(|l| l != lang);
    let mut left_out = m.left_out;
    if let Some(p) = m.progress.as_deref().filter(|p| !p.trim().is_empty()) {
        if foreign(p) {
            left_out = true;
        } else {
            body.push(json!({"type": "markdown", "text": clip_progress(p)}));
        }
    }
    if let Some(p) = m.plan.as_deref().filter(|p| !p.trim().is_empty()) {
        if foreign(p) {
            left_out = true;
        }
    }
    if let Some(p) = m.plan.as_deref().filter(|p| !p.trim().is_empty() && !foreign(p)) {
        let head = crate::t!("**Plan**", "**計画**");
        body.push(json!({"type": "markdown", "text": format!("{head}\n{}", clip_chars(p, PLAN_CHARS))}));
    }
    let mut rows = sticky_blocks(&m.sticky);
    let heading_block = json!({"type": "section", "text": {"type": "mrkdwn", "text": heading(m.link.as_deref(), m.to.title.as_deref(), m.end)}});
    let size = |body: &[Value], rows: &[Value]| -> usize {
        heading_block.to_string().len() + body.iter().chain(rows).map(|b| b.to_string().len()).sum::<usize>()
    };
    let mut dropped = 0;
    while !rows.is_empty() && size(&body, &rows) > MAX_BYTES {
        rows.remove(0);
        dropped += 1;
    }
    if dropped > 0 {
        body.push(json!({"type": "context", "elements": [{"type": "mrkdwn", "text": crate::t!("…({} earlier blocks are in the asked thread)", "…(前の{}件は依頼先のスレッドに)", dropped)}]}));
    }
    if left_out {
        let there = match m.link.as_deref() {
            Some(l) => format!("<{l}|{}>", crate::t!("the asked thread", "依頼先のスレッド")),
            None => crate::t!("the asked thread", "依頼先のスレッド"),
        };
        rows.push(json!({"type": "context", "elements": [{"type": "mrkdwn", "text": crate::t!(
            "(What the Claude there wrote is in {there})",
            "(依頼先の Claude の文は、{there}にあります)"
        )}]}));
    }
    let mut body = Value::Array(body.into_iter().chain(rows).collect());
    redact_blocks(&mut body);
    let mut all = vec![heading_block];
    all.extend(body.as_array().cloned().unwrap_or_default());
    Value::Array(all)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every text a block carries (`text` and `title`, at any depth), links and code taken out by the
    /// language check itself.
    fn all_texts(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::Object(map) => {
                for (k, x) in map {
                    match x {
                        Value::String(s) if k == "text" || k == "title" => out.push(s.clone()),
                        _ => all_texts(x, out),
                    }
                }
            }
            Value::Array(a) => a.iter().for_each(|x| all_texts(x, out)),
            _ => {}
        }
    }

    /// The thread the copy is in switches Japanese → English → Japanese: each rewrite of the copy is
    /// wholly in the language of the moment, frame and the agent's words alike.
    #[test]
    fn a_copy_rewritten_after_its_thread_switched_language_is_wholly_in_the_new_one() {
        use crate::chat::slack::sticky::{AgentRef, StickyBoard, ToolStatus};
        use crate::i18n::Lang;
        let asked = ThreadKey::new("C2", "2.1");
        let mut sticky = StickyBoard::default();
        let none = serde_json::Value::Null;
        sticky.upsert_tool(&asked, "t1", "Bash", "cargo test", ToolStatus::Done, &AgentRef::default(), &none);
        sticky.push_narration(&asked, "結果を見て、スレッドに報告します");
        sticky.push_narration(&asked, "Now I will look at the results and report back");
        let mut book = MirrorBook::default();
        let mut now = OPEN_AFTER_MS + 1;
        for (lang, other) in [(Lang::Ja, Lang::En), (Lang::En, Lang::Ja), (Lang::Ja, Lang::En)] {
            crate::bridge::thread_lang::set("C1", "1.1", lang);
            let foreign = |t: &str| crate::bridge::thread_lang::main_language(t).is_some_and(|l| l != lang);
            // First a rewrite before the rows are drawn again (the copy has not caught up with the
            // switch yet): still one language, the one its rows are in
            if now > OPEN_AFTER_MS + 1 {
                book.touch(&asked);
                let f = book.take_dirty(now).pop().unwrap_or_else(|| panic!("{lang:?}: nothing drawn"));
                now += MIN_GAP_MS + 1;
                let mut texts = vec![f.text.clone()];
                all_texts(&f.blocks, &mut texts);
                let langs: Vec<Lang> = texts.iter().filter_map(|t| crate::bridge::thread_lang::main_language(t)).collect();
                assert!(langs.windows(2).all(|w| w[0] == w[1]), "{lang:?} before the rows are drawn again: {texts:?}");
            }
            let (blocks, left) = sticky.blocks_in(&asked, lang, foreign).unwrap();
            book.on_sticky(&asked, to(), &blocks, 0);
            book.left_out(&asked, left);
            book.drawn_in(&asked, lang);
            book.on_progress(&asked, to(), "半分まで終わりました。試験は通っています。", 0);
            let f = book.take_dirty(now).pop().unwrap_or_else(|| panic!("{lang:?}: nothing drawn"));
            book.set_posted(&asked, Some("9.9".into()), Some("https://slack/C2/2.1".into()));
            now += MIN_GAP_MS + 1;
            let mut texts = vec![f.text.clone()];
            all_texts(&f.blocks, &mut texts);
            for t in &texts {
                assert_ne!(crate::bridge::thread_lang::main_language(t), Some(other), "{lang:?}: {t}\n{:#}", f.blocks);
            }
        }
    }

    /// The copy of an asked thread's progress, drawn for a Japanese and for an English asking thread,
    /// open and then closed: **every text in its blocks** is in that thread's language — the rows
    /// agentgw draws, the heading, the agent's report and the line that stands for what was left out.
    /// Text in neither language (a command, a path) may stay.
    #[test]
    fn a_copy_is_wholly_in_the_language_of_the_thread_it_is_in() {
        use crate::chat::slack::sticky::{AgentRef, StickyBoard, ToolStatus};
        use crate::i18n::Lang;
        let asked = ThreadKey::new("C2", "2.1");
        let mut sticky = StickyBoard::default();
        let none = serde_json::Value::Null;
        sticky.upsert_tool(&asked, "t1", "Read", "/src/a.rs", ToolStatus::Done, &AgentRef::default(), &none);
        sticky.upsert_tool(&asked, "t2", "Bash", "cargo test", ToolStatus::Done, &AgentRef::default(), &none);
        sticky.push_narration(&asked, "Now I will look at the results and report back to the thread");
        sticky.push_narration(&asked, "結果を見て、スレッドに報告します");
        sticky.upsert_tool(&asked, "t3", "Bash", "ls -la", ToolStatus::Pending, &AgentRef::default(), &none);
        for (lang, report, other) in [
            (Lang::Ja, "半分まで終わりました。試験は通っています。", Lang::En),
            (Lang::En, "Half way there; the tests pass so far.", Lang::Ja),
        ] {
            crate::bridge::thread_lang::set("C1", "1.1", lang);
            let foreign = |t: &str| crate::bridge::thread_lang::main_language(t).is_some_and(|l| l != lang);
            let (blocks, left) = sticky.blocks_in(&asked, lang, foreign).unwrap();
            assert!(left, "the agent's words in the other language were left out");
            let mut book = MirrorBook::default();
            book.on_sticky(&asked, to(), &blocks, 0);
            book.left_out(&asked, left);
            book.on_progress(&asked, to(), report, 0);
            // An English report in a Japanese thread is left out too (and the other way round)
            book.on_progress(&asked, to(), if lang == Lang::Ja { "Done with the first part of it now" } else { "最初の部分が終わりました" }, 0);
            book.on_progress(&asked, to(), report, 0);
            // The agent's own task list in the other language is left out as well
            let plan = if lang == Lang::Ja { "✓ 1. Read the code\n▶ 2. Change the parser\n○ 3. Run the tests" } else { "✓ 1. コードを読む\n▶ 2. 直す" };
            book.on_plan(&asked, to(), plan, 0);
            let open = book.take_dirty(OPEN_AFTER_MS + 1);
            book.set_posted(&asked, Some("9.9".into()), Some("https://slack/C2/2.1".into()));
            // Closed (an answered copy is deleted, not drawn)
            book.close(&asked);
            let closed = book.take_dirty(OPEN_AFTER_MS + MIN_GAP_MS + 2);
            for (when, flush) in [("open", open), ("closed", closed)] {
                let f = flush.first().unwrap_or_else(|| panic!("{lang:?} {when}: nothing drawn"));
                let mut texts = vec![f.text.clone()];
                all_texts(&f.blocks, &mut texts);
                for t in &texts {
                    assert_ne!(crate::bridge::thread_lang::main_language(t), Some(other), "{lang:?} {when}: {t}\n{:#}", f.blocks);
                }
                let joined = texts.join("\n");
                assert!(joined.contains("cargo test") || joined.contains("ls -la"), "commands stay: {joined}");
                let line = if lang == Lang::Ja { "依頼先の Claude の文は" } else { "What the Claude there wrote" };
                assert!(joined.contains(line), "{lang:?} {when}: the left-out line is there: {joined}");
            }
        }
    }

    fn key() -> ThreadKey {
        ThreadKey::new("C2", "2.1")
    }
    fn to() -> Target {
        Target { channel: "C1".into(), thread_ts: "1.1".into(), title: Some("the ask".into()) }
    }
    fn card(n: usize) -> Value {
        json!({"type": "task_card", "task_id": format!("t{n}"), "title": format!("Ran {n} commands"), "status": "complete",
            "details": {"type": "rich_text", "elements": [{"type": "rich_text_section", "elements": [{"type": "text", "text": "cargo test", "style": {"code": true}}]}]}})
    }

    #[test]
    fn a_quick_ask_gets_no_post_until_it_has_worked_a_while() {
        let mut b = MirrorBook::default();
        b.on_sticky(&key(), to(), &json!([card(1)]), 0);
        assert!(b.take_dirty(1_000).is_empty());
        assert_eq!(b.take_dirty(OPEN_AFTER_MS).len(), 1);
    }

    #[test]
    fn a_progress_report_opens_the_post_at_once_and_later_ones_rewrite_it() {
        let mut b = MirrorBook::default();
        b.on_sticky(&key(), to(), &json!([card(1)]), 0);
        b.on_progress(&key(), to(), "Half way: tests pass", 10);
        let f = b.take_dirty(10);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].ts, None);
        assert_eq!(f[0].to, to());
        let s = f[0].blocks.to_string();
        assert!(s.contains("Half way: tests pass") && s.contains("Ran 1 commands"), "{s}");
        // Nothing more while the first post is out
        b.on_progress(&key(), to(), "Second", 20);
        assert!(b.take_dirty(10_000).is_empty());
        b.set_posted(&key(), Some("1.5".into()), Some("https://slack/C2/2.1".into()));
        let f = b.take_dirty(10_000);
        assert_eq!(f[0].ts.as_deref(), Some("1.5"));
        let s = f[0].blocks.to_string();
        assert!(s.contains("Second") && !s.contains("Half way") && s.contains("https://slack/C2/2.1"), "{s}");
    }

    #[test]
    fn the_plan_shows_under_the_report_opens_the_post_and_moves_it_down() {
        let mut b = MirrorBook::default();
        b.on_progress(&key(), to(), "Half way", 0);
        b.on_plan(&key(), to(), "✓ 1. Read\n▶ 2. Change", 0);
        let f = b.take_dirty(0).remove(0);
        let s = f.blocks.to_string();
        assert!(s.contains("**Plan**\\n✓ 1. Read\\n▶ 2. Change"), "{s}");
        assert!(s.find("Half way").unwrap() < s.find("**Plan**").unwrap());
        b.set_posted(&key(), Some("1.5".into()), None);
        b.on_plan(&key(), to(), "✓ 1. Read\n✓ 2. Change", 10);
        let f = b.take_dirty(MIN_GAP_MS).remove(0);
        assert!(f.relocate, "a step goes to the bottom at once");
        b.on_plan(&key(), to(), "✓ 1. Read\n✓ 2. Change", 2 * MIN_GAP_MS);
        assert!(b.take_dirty(3 * MIN_GAP_MS).is_empty(), "the same plan draws nothing");
    }

    #[test]
    fn the_text_names_the_ask_and_says_when_it_is_done() {
        let mut b = MirrorBook::default();
        b.on_progress(&key(), to(), "Half way\nmore", 0);
        let f = b.take_dirty(0).remove(0);
        assert!(f.text.contains("the ask") && f.text.contains("Half way") && !f.text.contains("more"), "{}", f.text);
        assert_eq!(f.end, End::Open);
        b.set_posted(&key(), Some("1.5".into()), None);
        b.on_done(&key());
        let f = b.take_dirty(MIN_GAP_MS).remove(0);
        assert_eq!((f.end, f.ts.as_deref()), (End::Done, Some("1.5")), "the post to delete");
    }

    /// The plan kept across a restart is drawn again with the next report, not dropped.
    #[test]
    fn a_restored_copy_keeps_its_plan() {
        let mut b = MirrorBook::default();
        b.restore(&key(), to(), "1.5".into(), None, Some("first report".into()), Some("✓ 1. Read\n▶ 2. Change".into()), 10);
        b.on_progress(&key(), to(), "second report", 20);
        let s = b.take_dirty(MIN_GAP_MS + 20).remove(0).blocks.to_string();
        assert!(s.contains("second report") && s.contains("✓ 1. Read\\n▶ 2. Change"), "{s}");
    }

    /// A copy kept across a restart goes on in the same post, and its answer deletes that post.
    #[test]
    fn a_restored_copy_is_rewritten_in_place_and_deleted_once_answered() {
        let mut b = MirrorBook::default();
        b.on_progress(&key(), to(), "first report", 0);
        b.take_dirty(0);
        b.set_posted(&key(), Some("1.5".into()), Some("https://slack/C2/2.1".into()));
        let (_, rec) = b.records().remove(0);
        assert_eq!((rec.ts.as_str(), rec.progress.as_deref()), ("1.5", Some("first report")));
        // A restart: a new book, read back from the record
        let mut b = MirrorBook::default();
        b.restore(&key(), to(), rec.ts.clone(), rec.link.clone(), rec.progress.clone(), None, 10);
        assert!(b.take_dirty(10).is_empty(), "nothing to draw until something changes");
        b.on_done(&key());
        let f = b.take_dirty(20).remove(0);
        assert_eq!(f.ts.as_deref(), Some("1.5"), "the same post");
        assert_eq!(f.end, End::Done);
        assert_eq!(b.take_released(), vec![key()]);
        assert!(b.records().is_empty());
    }

    /// Closed before an answer: drawn once as stopped (never left at ⏳), then let go.
    #[test]
    fn a_closed_exchange_leaves_its_copy_stopped() {
        let mut b = MirrorBook::default();
        b.on_progress(&key(), to(), "a", 0);
        b.take_dirty(0);
        b.set_posted(&key(), Some("1.5".into()), None);
        b.close(&key());
        let f = b.take_dirty(MIN_GAP_MS).remove(0);
        assert_eq!(f.end, End::Closed);
        assert!(f.blocks.to_string().contains("black_square_for_stop") && f.text.contains("⏹"), "{}", f.text);
        assert!(b.keys().is_empty());
        assert_eq!(b.take_released(), vec![key()]);
        // A copy never posted is just dropped
        b.on_sticky(&key(), to(), &json!([card(1)]), 0);
        b.close(&key());
        assert!(b.take_dirty(OPEN_AFTER_MS * 2).is_empty());
    }

    /// **Only a new report or a change of plan moves the post to the bottom.** The sticky's rows
    /// change all the time; each move is a new reply people are told of, so rows are written in place
    /// however long it has been.
    #[test]
    fn only_a_new_report_or_plan_moves_the_post_down_and_rows_never_do() {
        const HOUR: u64 = 3_600_000;
        let mut b = MirrorBook::default();
        b.on_progress(&key(), to(), "a", 0);
        assert!(!b.take_dirty(0)[0].relocate, "a first post is at the bottom");
        b.set_posted(&key(), Some("1.5".into()), None);
        // The sticky's rows, right away and an hour on: rewritten in place both times
        b.on_sticky(&key(), to(), &json!([card(1)]), MIN_GAP_MS);
        let f = b.take_dirty(MIN_GAP_MS).remove(0);
        assert!(!f.relocate && f.ts.as_deref() == Some("1.5"));
        b.on_sticky(&key(), to(), &json!([card(2)]), HOUR);
        let f = b.take_dirty(HOUR).remove(0);
        assert!(!f.relocate, "rows never move it, however long it has been");
        // A new report moves it at once; held until it is known where the post went
        b.on_progress(&key(), to(), "b", HOUR + 1);
        let f = b.take_dirty(HOUR + MIN_GAP_MS).remove(0);
        assert!(f.relocate);
        b.on_sticky(&key(), to(), &json!([card(3)]), HOUR + MIN_GAP_MS + 1);
        assert!(b.take_dirty(HOUR + 2 * MIN_GAP_MS).is_empty(), "held while it moves");
        b.set_posted(&key(), Some("1.9".into()), None);
        // The rows that came meanwhile go into the new post, in place
        let f = b.take_dirty(HOUR + 2 * MIN_GAP_MS).remove(0);
        assert!(!f.relocate);
        assert_eq!(f.ts.as_deref(), Some("1.9"));
        // The same report again is no news; a change of plan moves it
        b.on_progress(&key(), to(), "b", HOUR + 3 * MIN_GAP_MS);
        assert!(!b.take_dirty(HOUR + 3 * MIN_GAP_MS)[0].relocate);
        b.on_plan(&key(), to(), "✓ 1. Read", HOUR + 4 * MIN_GAP_MS);
        assert!(b.take_dirty(HOUR + 4 * MIN_GAP_MS)[0].relocate, "a step moves it");
        b.set_posted(&key(), Some("2.0".into()), None);
        assert_eq!(b.records()[0].1.ts, "2.0");
    }

    #[test]
    fn rewrites_are_paced() {
        let mut b = MirrorBook::default();
        b.on_progress(&key(), to(), "a", 0);
        b.take_dirty(0);
        b.set_posted(&key(), Some("1.5".into()), None);
        b.on_progress(&key(), to(), "b", 100);
        assert!(b.take_dirty(MIN_GAP_MS - 1).is_empty());
        assert_eq!(b.take_dirty(MIN_GAP_MS).len(), 1);
    }

    /// **An answer deletes the copy** (at once, not paced) and forgets its record; the next round opens
    /// a new one.
    #[test]
    fn an_answer_deletes_the_post_and_the_next_round_opens_a_new_one() {
        let mut b = MirrorBook::default();
        b.on_progress(&key(), to(), "a", 0);
        b.take_dirty(0);
        b.set_posted(&key(), Some("1.5".into()), None);
        b.on_done(&key());
        let f = b.take_dirty(1);
        assert_eq!(f.len(), 1, "taken down at once, not after the pacing gap");
        assert_eq!((f[0].ts.as_deref(), f[0].end), (Some("1.5"), End::Done));
        assert!(f[0].blocks.is_null() && f[0].text.is_empty(), "nothing is drawn");
        assert!(b.keys().is_empty() && b.records().is_empty());
        assert_eq!(b.take_released(), vec![key()], "its record is cleared");
        assert!(b.take_dirty(MIN_GAP_MS).is_empty(), "deleted once");
        b.on_progress(&key(), to(), "again", MIN_GAP_MS + 1);
        assert_eq!(b.take_dirty(MIN_GAP_MS * 3)[0].ts, None);
    }

    #[test]
    fn an_answer_before_any_post_posts_nothing() {
        let mut b = MirrorBook::default();
        b.on_sticky(&key(), to(), &json!([card(1)]), 0);
        b.on_done(&key());
        assert!(b.take_dirty(OPEN_AFTER_MS * 2).is_empty());
        assert!(b.keys().is_empty());
    }

    /// Answered while the first post is still on its way: it is deleted once its ts is back; a first
    /// post that failed leaves nothing to delete.
    #[test]
    fn an_answer_during_the_first_post_deletes_it_once_it_is_up() {
        let mut b = MirrorBook::default();
        b.on_progress(&key(), to(), "a", 0);
        b.take_dirty(0);
        b.on_done(&key());
        assert!(b.take_dirty(1).is_empty(), "held while it is posted");
        b.set_posted(&key(), Some("1.5".into()), None);
        let f = b.take_dirty(2);
        assert_eq!((f[0].ts.as_deref(), f[0].end), (Some("1.5"), End::Done));
        let mut b = MirrorBook::default();
        b.on_progress(&key(), to(), "a", 0);
        b.take_dirty(0);
        b.on_done(&key());
        b.set_posted(&key(), None, None);
        assert!(b.take_dirty(MIN_GAP_MS).is_empty() && b.keys().is_empty());
    }

    #[test]
    fn a_failed_first_post_is_tried_again() {
        let mut b = MirrorBook::default();
        b.on_progress(&key(), to(), "a", 0);
        b.take_dirty(0);
        b.set_posted(&key(), None, None);
        assert_eq!(b.take_dirty(MIN_GAP_MS)[0].ts, None);
    }

    #[test]
    fn secrets_in_the_rows_and_the_report_are_masked() {
        let mut b = MirrorBook::default();
        let secret = "xoxb-1234567890-abcdefghijkl";
        let sticky = json!([
            {"type": "section", "text": {"type": "mrkdwn", "text": format!("*◌ Bash*\n```\nSLACK_BOT_TOKEN={secret} curl x\n```")}},
            {"type": "task_card", "task_id": "t1", "title": "Ran 1 command", "status": "complete",
             "details": {"type": "rich_text", "elements": [{"type": "rich_text_section", "elements": [{"type": "text", "text": format!("curl -H 'Authorization: Bearer {secret}'"), "style": {"code": true}}]}]}}
        ]);
        b.on_sticky(&key(), to(), &sticky, 0);
        b.on_progress(&key(), to(), &format!("token is {secret}"), 0);
        let f = b.take_dirty(0).remove(0);
        let s = f.blocks.to_string();
        assert!(!s.contains("1234567890-abcdefghijkl"), "{s}");
        assert!(s.contains("***"), "{s}");
        assert!(!f.text.contains("1234567890-abcdefghijkl") && f.text.contains("***"), "{}", f.text);
    }

    #[test]
    fn the_copy_leaves_diffs_out_and_keeps_the_newest_blocks() {
        let mut blocks: Vec<Value> = (0..20).map(card).collect();
        blocks.push(json!({"type": "markdown", "text": "*Edit* `a.rs` (+1 -1)\n```diff\n-a\n+b\n```"}));
        let kept = sticky_blocks(&blocks);
        assert_eq!(kept.len(), MAX_STICKY_BLOCKS);
        assert_eq!(kept.last().unwrap()["task_id"], "t19");
        assert!(!Value::Array(kept).to_string().contains("```diff"));
    }

    #[test]
    fn the_message_stays_under_the_size_cap() {
        let mut b = MirrorBook::default();
        let big = "x ".repeat(2_000);
        let blocks: Vec<Value> = (0..8).map(|n| json!({"type": "markdown", "text": format!("{n} {big}")})).collect();
        b.on_sticky(&key(), to(), &Value::Array(blocks), 0);
        b.on_progress(&key(), to(), &"line\n".repeat(50), 0);
        let v = b.take_dirty(0)[0].blocks.clone();
        assert!(v.to_string().len() <= MAX_BYTES + 1_000, "{}", v.to_string().len());
        assert!(v.to_string().contains("earlier blocks") || v.to_string().contains("前の"));
    }

    #[test]
    fn a_long_report_is_cut_to_six_lines_and_closes_an_open_fence() {
        let t = format!("one\n```\n{}", "row\n".repeat(20));
        let c = clip_progress(&t);
        assert_eq!(c.lines().filter(|l| *l == "row").count(), PROGRESS_LINES - 2);
        assert!(c.ends_with("```\n…"), "{c}");
        assert!(clip_progress(&"あ".repeat(700)).chars().count() <= PROGRESS_CHARS + 2);
        assert_eq!(clip_progress("short"), "short");
    }
}
