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
//!   final answer marks the post done and lets it go; work after that opens a new one below it.
//! - **No post for a quick answer.** The post opens with the first progress report, or once the
//!   asked thread has been at work for [`OPEN_AFTER_MS`] — an ask answered in a minute adds nothing.
//! - **Bounded.** Diffs are left out, at most [`MAX_STICKY_BLOCKS`] blocks of the sticky (the newest)
//!   are kept and the whole message stays under [`MAX_BYTES`] — a post Slack refuses as too long
//!   would freeze.
//! - **Paced.** One rewrite per post every [`MIN_GAP_MS`] at most.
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
    sticky: Vec<Value>,
    /// The ask was answered: the post is drawn once more, marked done, and let go.
    done: bool,
    dirty: bool,
    last_flush_ms: Option<u64>,
    since_ms: u64,
    /// A progress report came: the post opens without waiting for [`OPEN_AFTER_MS`].
    open_now: bool,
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
    /// This draw marks the post done (the last one it gets).
    pub done: bool,
}

#[derive(Debug, Default)]
pub struct MirrorBook {
    mirrors: HashMap<ThreadKey, Mirror>,
}

impl MirrorBook {
    fn entry(&mut self, key: &ThreadKey, to: Target, now_ms: u64) -> &mut Mirror {
        let m = self.mirrors.entry(key.clone()).or_insert_with(|| Mirror {
            to: to.clone(),
            ts: None,
            posting: false,
            link: None,
            progress: None,
            sticky: Vec::new(),
            done: false,
            dirty: false,
            last_flush_ms: None,
            since_ms: now_ms,
            open_now: false,
        });
        m.to = to;
        m
    }

    /// The asked thread drew its sticky: the copy follows.
    pub fn on_sticky(&mut self, key: &ThreadKey, to: Target, blocks: &Value, now_ms: u64) {
        let m = self.entry(key, to, now_ms);
        m.sticky = blocks.as_array().cloned().unwrap_or_default();
        m.dirty = true;
    }

    /// The asked agent sent a progress report.
    pub fn on_progress(&mut self, key: &ThreadKey, to: Target, text: &str, now_ms: u64) {
        let m = self.entry(key, to, now_ms);
        m.progress = Some(text.to_string());
        m.open_now = true;
        m.dirty = true;
    }

    /// The ask was answered. A post that is up is drawn once more as done; one never posted is dropped.
    pub fn on_done(&mut self, key: &ThreadKey) {
        let Some(m) = self.mirrors.get_mut(key) else { return };
        if m.ts.is_none() && !m.posting {
            self.mirrors.remove(key);
            return;
        }
        m.done = true;
        m.dirty = true;
    }

    /// The exchange was closed: the post is left as it last was.
    pub fn close(&mut self, key: &ThreadKey) {
        self.mirrors.remove(key);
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

    /// What to draw now. A post marked done is let go once it is drawn.
    pub fn take_dirty(&mut self, now_ms: u64) -> Vec<Flush> {
        let mut out = Vec::new();
        let mut finished = Vec::new();
        for (key, m) in self.mirrors.iter_mut() {
            if !m.dirty || m.posting || m.last_flush_ms.is_some_and(|t| now_ms.saturating_sub(t) < MIN_GAP_MS) {
                continue;
            }
            if m.ts.is_none() && !m.open_now && now_ms.saturating_sub(m.since_ms) < OPEN_AFTER_MS {
                continue;
            }
            m.dirty = false;
            m.posting = m.ts.is_none();
            m.last_flush_ms = Some(now_ms);
            out.push(Flush { key: key.clone(), to: m.to.clone(), ts: m.ts.clone(), blocks: render(m), text: fallback(m), done: m.done });
            if m.done && m.ts.is_some() {
                finished.push(key.clone());
            }
        }
        for k in finished {
            self.mirrors.remove(&k);
        }
        out
    }
}

/// The heading: what this post is, the link to the asked thread and the ask's name.
fn heading(link: Option<&str>, title: Option<&str>, done: bool) -> String {
    let there = match link {
        Some(l) => format!("<{l}|{}>", crate::t!("the asked thread", "依頼先のスレッド")),
        None => crate::t!("the asked thread", "依頼先のスレッド"),
    };
    let about = title.filter(|t| !t.is_empty()).map(|t| format!(" — {t}")).unwrap_or_default();
    if done {
        crate::t!(":white_check_mark: *Progress in {there}*{about} — answered, the reply is below", ":white_check_mark: *{there}の途中経過*{about} — 完了。返事はこの下")
    } else {
        crate::t!(":hourglass_flowing_sand: *Progress in {there}*{about}", ":hourglass_flowing_sand: *{there}の途中経過*{about}")
    }
}

/// The message's `text`: the heading without the link, and the report's first line. Shown where the
/// blocks are not (a notification, a screen reader, `conversations.history` read as text).
fn fallback(m: &Mirror) -> String {
    let about = m.to.title.as_deref().filter(|t| !t.is_empty()).map(|t| format!(" — {t}")).unwrap_or_default();
    let head = if m.done {
        crate::t!("✅ Progress in the asked thread{about} — answered", "✅ 依頼先のスレッドの途中経過{about} — 完了")
    } else {
        crate::t!("⏳ Progress in the asked thread{about}", "⏳ 依頼先のスレッドの途中経過{about}")
    };
    let first = m.progress.as_deref().and_then(|p| p.trim().lines().next()).map(|l| clip_chars(l, 150));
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
    if let Some(p) = m.progress.as_deref().filter(|p| !p.trim().is_empty()) {
        body.push(json!({"type": "markdown", "text": clip_progress(p)}));
    }
    let mut rows = sticky_blocks(&m.sticky);
    let heading_block = json!({"type": "section", "text": {"type": "mrkdwn", "text": heading(m.link.as_deref(), m.to.title.as_deref(), m.done)}});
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
    let mut body = Value::Array(body.into_iter().chain(rows).collect());
    redact_blocks(&mut body);
    let mut all = vec![heading_block];
    all.extend(body.as_array().cloned().unwrap_or_default());
    Value::Array(all)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn the_text_names_the_ask_and_says_when_it_is_done() {
        let mut b = MirrorBook::default();
        b.on_progress(&key(), to(), "Half way\nmore", 0);
        let f = b.take_dirty(0).remove(0);
        assert!(f.text.contains("the ask") && f.text.contains("Half way") && !f.text.contains("more"), "{}", f.text);
        assert!(!f.done);
        b.set_posted(&key(), Some("1.5".into()), None);
        b.on_done(&key());
        let f = b.take_dirty(MIN_GAP_MS).remove(0);
        assert!(f.done && f.text.contains("✅"), "{}", f.text);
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

    #[test]
    fn an_answer_marks_the_post_done_once_and_the_next_round_opens_a_new_one() {
        let mut b = MirrorBook::default();
        b.on_progress(&key(), to(), "a", 0);
        b.take_dirty(0);
        b.set_posted(&key(), Some("1.5".into()), None);
        b.on_done(&key());
        let f = b.take_dirty(MIN_GAP_MS);
        assert_eq!(f[0].ts.as_deref(), Some("1.5"));
        assert!(f[0].blocks.to_string().contains("white_check_mark"));
        assert!(b.keys().is_empty());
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
